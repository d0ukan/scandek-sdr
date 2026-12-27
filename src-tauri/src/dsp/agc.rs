//! Software gain control for the receiver front end.
//!
//! The tuner's own AGC does not back off enough for a handheld transmitting a few
//! metres away. Worse, the tuner's LNA/mixer distort a strong signal well before the
//! 8-bit ADC clips, which smears 4FSK symbols and breaks digital decoding. So this
//! controller keeps generous headroom: it steps the manual tuner gain down as soon as
//! the block RMS gets high (and fast on clipping), and climbs slowly while the
//! signal stays small.

use std::time::{Duration, Instant};

/// Clipped-sample fraction that counts as hard overload (big step down).
const CLIP_LIMIT: f32 = 0.0005;
/// Block RMS (of full scale 1.0) above which we step down: keeps ~12 dB headroom.
const HIGH_RMS: f32 = 0.25;
/// Block RMS below which we may add gain.
const LOW_RMS: f32 = 0.06;
const DOWN_INTERVAL: Duration = Duration::from_millis(60);
const UP_INTERVAL: Duration = Duration::from_millis(1500);

/// Clipped fraction that means a manual gain is too high.
const OVERLOAD_CLIP: f32 = 0.01;
/// It has to last this many blocks (~2 s), so a radio keyed next to the antenna or a
/// single burst does not count.
const OVERLOAD_BLOCKS: u32 = 150;

/// Watches a manual gain setting for a receiver that is overloaded all the time.
#[derive(Default)]
pub struct OverloadWatch {
    blocks: u32,
    reported: bool,
}

impl OverloadWatch {
    /// Feeds the level of one block (see [`measure`]); true once, when the overload has
    /// lasted long enough.
    pub fn update(&mut self, (clipped, _): (f32, f32)) -> bool {
        if self.reported {
            return false;
        }
        if clipped < OVERLOAD_CLIP {
            self.blocks = 0;
            return false;
        }
        self.blocks += 1;
        self.reported = self.blocks >= OVERLOAD_BLOCKS;
        self.reported
    }
}

pub struct AutoGain {
    /// Supported gains, tenths of a dB, ascending.
    gains: Vec<i32>,
    idx: usize,
    last_change: Instant,
    quiet_since: Instant,
}

/// (clipped fraction, RMS of full scale) of a raw u8 I/Q block.
pub fn measure(raw: &[u8]) -> (f32, f32) {
    let mut clipped = 0usize;
    let mut sum = 0f64;
    for &b in raw {
        if b == 0 || b == 255 {
            clipped += 1;
        }
        let v = (b as f32 - 127.5) / 127.5;
        sum += (v * v) as f64;
    }
    // Two bytes per complex sample: RMS of the complex magnitude.
    let n = raw.len() as f64;
    (clipped as f32 / n as f32, ((sum / n) * 2.0).sqrt() as f32)
}

/// The same for a block of signed samples (as raw bytes).
pub fn measure_i8(raw: &[u8]) -> (f32, f32) {
    let mut clipped = 0usize;
    let mut sum = 0u64;
    for &b in raw {
        let v = b as i8 as i32;
        clipped += (v == 127 || v == -128) as usize;
        sum += (v * v) as u64;
    }
    let n = raw.len().max(1) as f64;
    let rms = (sum as f64 / n * 2.0).sqrt() / 127.5;
    (clipped as f32 / n as f32, rms as f32)
}

impl AutoGain {
    /// Starts near `start_tenths` (e.g. 300 = 30 dB).
    pub fn new(mut gains: Vec<i32>, start_tenths: i32) -> Option<Self> {
        if gains.is_empty() {
            return None;
        }
        gains.sort_unstable();
        let idx = gains.iter().rposition(|&g| g <= start_tenths).unwrap_or(0);
        let now = Instant::now();
        Some(Self {
            gains,
            idx,
            last_change: now,
            quiet_since: now,
        })
    }

    pub fn gain(&self) -> i32 {
        self.gains[self.idx]
    }

    /// Looks at the level of one block (see [`measure`]); returns a new gain to apply, if any.
    pub fn update(&mut self, (clip_frac, rms): (f32, f32)) -> Option<i32> {
        let now = Instant::now();

        if clip_frac > CLIP_LIMIT || rms > HIGH_RMS {
            self.quiet_since = now;
            if self.idx > 0 && now - self.last_change >= DOWN_INTERVAL {
                // Bigger steps the further over we are, so a keyed-up handheld is
                // brought down within a few blocks instead of half a second.
                let step = if clip_frac > 0.01 {
                    3
                } else if rms > 2.0 * HIGH_RMS {
                    2
                } else {
                    1
                };
                self.idx = self.idx.saturating_sub(step);
                self.last_change = now;
                return Some(self.gain());
            }
            return None;
        }
        if rms >= LOW_RMS {
            self.quiet_since = now;
            return None;
        }
        if self.idx + 1 < self.gains.len()
            && now - self.quiet_since >= UP_INTERVAL
            && now - self.last_change >= UP_INTERVAL
        {
            self.idx += 1;
            self.last_change = now;
            self.quiet_since = now;
            return Some(self.gain());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gains() -> Vec<i32> {
        vec![
            0, 9, 14, 27, 37, 77, 87, 125, 144, 157, 166, 197, 207, 229, 254, 280, 297, 328, 338,
            364, 372, 386, 402, 421, 434, 439, 445, 480, 496,
        ]
    }

    /// Constant-magnitude block with per-component amplitude `a` (of 127.5).
    fn block(a: f32) -> Vec<u8> {
        (0..1000)
            .map(|i| (127.5 + if i % 2 == 0 { a } else { -a }).round() as u8)
            .collect()
    }

    #[test]
    fn signed_samples_measure_the_same() {
        let u = block(51.0);
        let s: Vec<u8> = u.iter().map(|&b| (b as i32 - 128) as i8 as u8).collect();
        let (a, b) = (measure(&u), measure_i8(&s));
        assert!((a.1 - b.1).abs() < 0.01 && b.0 == 0.0, "{a:?} {b:?}");
        assert_eq!(measure_i8(&[127, 128, 0, 0]).0, 0.5);
    }

    #[test]
    fn overload_is_reported_once_and_only_when_it_lasts() {
        let clipped = measure(&[255u8; 1000]);
        let fine = measure(&[140u8; 1000]);
        let mut w = OverloadWatch::default();
        for _ in 0..OVERLOAD_BLOCKS - 1 {
            assert!(!w.update(clipped));
        }
        assert!(!w.update(fine));
        let n = (0..1000).filter(|_| w.update(clipped)).count();
        assert_eq!(n, 1);
    }

    #[test]
    fn backs_off_hard_on_clipping() {
        let mut a = AutoGain::new(gains(), 300).unwrap();
        assert_eq!(a.gain(), 297);
        let clipped: Vec<u8> = (0..1000)
            .map(|i| if i % 2 == 0 { 255 } else { 0 })
            .collect();
        a.last_change -= DOWN_INTERVAL;
        assert_eq!(a.update(measure(&clipped)), Some(229)); // 3 steps down on heavy clipping
        assert_eq!(a.update(measure(&clipped)), None); // rate-limited
    }

    #[test]
    fn backs_off_on_high_level_without_clipping() {
        let mut a = AutoGain::new(gains(), 300).unwrap();
        a.last_change -= DOWN_INTERVAL;
        // complex RMS ~0.28, no clipping: one step down
        assert_eq!(a.update(measure(&block(25.0))), Some(280));
        // complex RMS ~0.57 (> 2x the limit): two steps down
        a.last_change -= DOWN_INTERVAL;
        assert_eq!(a.update(measure(&block(51.0))), Some(229));
    }

    #[test]
    fn climbs_slowly_when_quiet() {
        let mut a = AutoGain::new(gains(), 300).unwrap();
        let quiet = block(2.0);
        assert_eq!(a.update(measure(&quiet)), None);
        a.quiet_since -= UP_INTERVAL;
        a.last_change -= UP_INTERVAL;
        assert_eq!(a.update(measure(&quiet)), Some(328));
    }

    #[test]
    fn holds_in_the_target_window() {
        let mut a = AutoGain::new(gains(), 300).unwrap();
        a.quiet_since -= UP_INTERVAL;
        a.last_change -= UP_INTERVAL;
        // complex RMS ~0.14: between LOW_RMS and HIGH_RMS
        assert_eq!(a.update(measure(&block(13.0))), None);
    }
}
