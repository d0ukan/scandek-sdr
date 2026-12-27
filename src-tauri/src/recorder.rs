//! Records every transmission heard to its own WAV file (8 kHz mono) and adds it to
//! the call log. Runs on its own thread; the engine only hands over audio blocks.

use crate::calllog::{local_time, CallLog, NewRecording};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const RATE: u32 = 8_000;
/// Silence that ends a transmission, ms.
const GAP_MS: i64 = 1_500;
/// Shorter audio is squelch noise, not speech.
const MIN_SAMPLES: usize = RATE as usize / 2;
/// A signal that never stops is split into files of this length (10 min).
pub const MAX_SECONDS: usize = 600;
/// Public-safety band in Turkey: never recorded.
const NOT_RECORDED: std::ops::Range<u32> = 380_000_000..400_000_000;

/// A block of audible audio at [`RATE`].
pub struct Voice {
    pub freq_hz: u32,
    /// "FM", "AM" or "" for decoded digital voice (the protocol comes from the log).
    pub kind: &'static str,
    pub samples: Vec<f32>,
}

/// Receives audible audio (engine thread).
#[derive(Clone)]
pub struct VoiceSink(pub Arc<dyn Fn(Voice) + Send + Sync>);

impl std::fmt::Debug for VoiceSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VoiceSink")
    }
}

struct Segment {
    freq_hz: u32,
    kind: &'static str,
    start: i64,
    last: i64,
    pcm: Vec<i16>,
}

pub struct Recorder {
    log: Arc<CallLog>,
    dir: PathBuf,
    seg: Option<Segment>,
}

impl Recorder {
    pub fn new(log: Arc<CallLog>, dir: PathBuf) -> Self {
        Self {
            log,
            dir,
            seg: None,
        }
    }

    /// Runs until every sender is gone (receiver stopped). Returns through `on_error`
    /// when a file cannot be written.
    pub fn run(mut self, rx: Receiver<Voice>, enabled: Arc<AtomicBool>, on_error: impl Fn(String)) {
        loop {
            let res = match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(v) if enabled.load(Ordering::Relaxed) => self.push(v, now_ms()),
                Ok(_) => self.finish(),
                Err(RecvTimeoutError::Timeout) => self.tick(now_ms()),
                Err(RecvTimeoutError::Disconnected) => {
                    if let Err(e) = self.finish() {
                        on_error(e);
                    }
                    return;
                }
            };
            if let Err(e) = res {
                on_error(e);
            }
        }
    }

    fn push(&mut self, v: Voice, now: i64) -> Result<(), String> {
        if NOT_RECORDED.contains(&v.freq_hz) {
            return self.finish();
        }
        let ended = self.seg.as_ref().is_some_and(|s| {
            s.freq_hz != v.freq_hz
                || s.kind != v.kind
                || now - s.last > GAP_MS
                || s.pcm.len() >= MAX_SECONDS * RATE as usize
        });
        let res = if ended { self.finish() } else { Ok(()) };
        let s = self.seg.get_or_insert_with(|| Segment {
            freq_hz: v.freq_hz,
            kind: v.kind,
            start: now - v.samples.len() as i64 * 1000 / RATE as i64,
            last: now,
            pcm: Vec::new(),
        });
        s.last = now;
        s.pcm.extend(
            v.samples
                .iter()
                .map(|x| (x.clamp(-1.0, 1.0) * i16::MAX as f32) as i16),
        );
        res
    }

    fn tick(&mut self, now: i64) -> Result<(), String> {
        if self.seg.as_ref().is_some_and(|s| now - s.last > GAP_MS) {
            return self.finish();
        }
        Ok(())
    }

    /// Writes the current transmission to disk and to the log.
    fn finish(&mut self) -> Result<(), String> {
        let Some(s) = self.seg.take() else {
            return Ok(());
        };
        if s.pcm.len() < MIN_SAMPLES {
            return Ok(());
        }
        let call = self.log.call_at(s.freq_hz, s.start, s.last);
        let protocol = match (&call, s.kind) {
            (_, k) if !k.is_empty() => k.to_string(),
            (Some(c), _) => c.0.clone(),
            _ => "Dijital".into(),
        };
        let (talkgroup, source) = match call {
            Some(c) if s.kind.is_empty() => (c.1, c.2),
            _ => Default::default(),
        };
        // "2026-12-27 22:41:05" -> folder 2026-12-27, file 22-41-05_433.50000_P25_TG1.wav
        let time = local_time(s.start);
        let (day, clock) = time.split_once(' ').unwrap_or(("kayit", &time));
        let mut name = format!(
            "{}_{:.5}_{}",
            clock.replace(':', "-"),
            s.freq_hz as f64 / 1e6,
            safe(&protocol)
        );
        if !talkgroup.is_empty() {
            name += &format!("_TG{}", safe(&talkgroup));
        }
        // The millisecond part keeps two overs within one second apart.
        let rel = format!("{day}/{name}_{:03}.wav", s.start.rem_euclid(1000));
        write_wav(&self.dir.join(&rel), &s.pcm)?;
        self.log.add_recording(&NewRecording {
            start_ms: s.start,
            end_ms: s.last,
            freq_hz: s.freq_hz,
            protocol,
            talkgroup,
            source,
            duration_ms: s.pcm.len() as i64 * 1000 / RATE as i64,
            path: rel,
        })
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Text that came over the air, reduced to characters that are safe in a file name.
fn safe(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(24)
        .collect()
}

fn write_wav(path: &Path, pcm: &[i16]) -> Result<(), String> {
    let bytes = pcm.len() as u32 * 2;
    let mut out = Vec::with_capacity(44 + bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    std::fs::write(path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calllog::Filter;

    fn voice(freq_hz: u32, kind: &'static str, ms: usize) -> Voice {
        Voice {
            freq_hz,
            kind,
            samples: vec![0.25; ms * 8],
        }
    }

    #[test]
    fn one_file_per_transmission() {
        let dir = std::env::temp_dir().join(format!("scandek-rec-{}", std::process::id()));
        let log = Arc::new(CallLog::in_memory());
        let mut r = Recorder::new(log.clone(), dir.clone());
        let t = 1_800_000_000_000;
        // One over in two blocks, a pause, a second over, then another channel.
        r.push(voice(433_500_000, "FM", 1000), t).unwrap();
        r.push(voice(433_500_000, "FM", 1000), t + 1000).unwrap();
        r.tick(t + 1500).unwrap();
        r.push(voice(433_500_000, "FM", 1000), t + 5000).unwrap();
        r.push(voice(446_006_250, "FM", 1000), t + 5500).unwrap();
        // Too short, and a band that is not recorded.
        r.push(voice(433_000_000, "FM", 100), t + 9000).unwrap();
        r.push(voice(390_000_000, "", 3000), t + 12000).unwrap();
        r.finish().unwrap();

        let rows = log.recordings(&Filter::default()).unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[2].duration_ms, 2000);
        let wav = std::fs::read(dir.join(log.recording_path(rows[2].id).unwrap())).unwrap();
        assert_eq!(wav.len(), 44 + 2 * 16_000);
        assert_eq!(&wav[..4], b"RIFF");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(safe("../../a b:1"), "ab1");
    }
}
