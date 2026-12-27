//! Tauri commands exposed to the UI.

use crate::calllog::{self, CallLog, CallRow, Filter, FreqRow, RecordingRow};
use crate::decoder::ApiEvent;
use crate::device::{self, DeviceInfo, Radio};
use crate::dsp::demod::Mode;
use crate::engine::{Command, Engine, EngineConfig, ScanEvent};
use crate::scanner::ScanConfig;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Emitter, State};

#[derive(Default)]
pub struct AppState {
    engine: Mutex<Option<Engine>>,
    log: Mutex<Option<Arc<CallLog>>>,
    /// Record every transmission to a WAV file.
    record_calls: Arc<AtomicBool>,
}

impl AppState {
    /// The call log, opened on first use.
    fn log(&self) -> Result<Arc<CallLog>, String> {
        let mut g = self.log.lock().unwrap();
        if g.is_none() {
            *g = Some(Arc::new(CallLog::open(
                &calllog::log_dir().join("calls.db"),
            )?));
        }
        Ok(g.as_ref().unwrap().clone())
    }

    fn stop_engine(&self) {
        *self.engine.lock().unwrap() = None;
        if let Some(l) = self.log.lock().unwrap().as_ref() {
            l.close_all();
        }
    }

    fn send(&self, cmd: Command) -> Result<(), String> {
        let guard = self.engine.lock().unwrap();
        match guard.as_ref() {
            Some(e) if e.is_running() => e.send(cmd),
            _ => Err("receiver is not running".into()),
        }
    }
}

/// Scanner activity on its way to the log. Written by its own thread, so a slow disk
/// never stalls the receiver.
enum Activity {
    Scan(ScanEvent),
    Label(String),
}

/// Runs until every sender is gone (the receiver stopped).
fn activity_writer(log: Arc<CallLog>, rx: std::sync::mpsc::Receiver<Activity>) {
    // Released by Windows when this thread ends.
    keep_awake();
    let mut held = None;
    for a in rx {
        match a {
            Activity::Scan(ScanEvent::Hits { hits }) => {
                let hits: Vec<_> = hits.iter().map(|h| (h.freq_hz, h.level_db)).collect();
                log.on_hits(&hits);
            }
            Activity::Scan(ScanEvent::Held {
                freq_hz,
                duration_ms,
            }) => log.on_held(freq_hz, duration_ms),
            Activity::Scan(ScanEvent::Status { state, freq_hz }) => {
                held = (state == "holding").then_some(freq_hz);
            }
            Activity::Label(l) => {
                if let Some(f) = held {
                    log.on_label(f, &l);
                }
            }
            _ => {}
        }
    }
}

/// Keeps the computer (not the screen) from going to sleep while the calling thread
/// lives, so an overnight scan keeps running.
fn keep_awake() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn SetThreadExecutionState(flags: u32) -> u32;
        }
        const ES_CONTINUOUS: u32 = 0x8000_0000;
        const ES_SYSTEM_REQUIRED: u32 = 1;
        // SAFETY: plain Win32 call with documented flags, no pointers.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartArgs {
    pub device_index: u32,
    #[serde(flatten)]
    pub config: EngineConfig,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartInfo {
    pub tuner: String,
    /// Tenths of a dB.
    pub gains: Vec<i32>,
    pub sample_rate: u32,
    /// Widths of the spectrum view on offer, Hz, narrowest first.
    pub views: Vec<u32>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct EngineMessage {
    message: String,
    fatal: bool,
}

#[tauri::command]
pub fn list_devices() -> Vec<DeviceInfo> {
    device::list_devices()
}

// Off the main thread: switching a PortaPack over takes a few seconds.
#[tauri::command(async)]
pub fn start(
    app: AppHandle,
    state: State<'_, AppState>,
    args: StartArgs,
    on_frame: Channel,
) -> Result<StartInfo, String> {
    // Close any previous session first so the device is free.
    state.stop_engine();
    let mut guard = state.engine.lock().unwrap();
    let log = state.log()?;
    let listen = Arc::new(AtomicU32::new(0));
    let mut config = args.config;
    config.listen_hz = Some(listen.clone());
    let (aprs_log, aprs_app) = (log.clone(), app.clone());
    let ident_app = app.clone();
    let (act_tx, act_rx) = std::sync::mpsc::channel();
    let ident_tx = act_tx.clone();
    let act_log = log.clone();
    std::thread::spawn(move || activity_writer(act_log, act_rx));
    let (voice_tx, voice_rx) = std::sync::mpsc::channel();
    let recorder = crate::recorder::Recorder::new(log.clone(), voice_dir());
    let (rec_on, rec_app) = (state.record_calls.clone(), app.clone());
    std::thread::spawn(move || {
        recorder.run(voice_rx, rec_on, |message| {
            let fatal = false;
            let _ = rec_app.emit("engine-message", EngineMessage { message, fatal });
        })
    });
    config.on_voice = Some(crate::recorder::VoiceSink(Arc::new(move |v| {
        let _ = voice_tx.send(v);
    })));
    config.on_ident = Some(crate::ident::IdentSink(Arc::new(move |id| {
        if id.family != "none" {
            let _ = ident_tx.send(Activity::Label(id.label.clone()));
        }
        let _ = ident_app.emit("signal-ident", id);
    })));
    config.on_aprs = Some(crate::aprs::AprsSink(Arc::new(move |p| {
        aprs_log.on_aprs(&p);
        let _ = aprs_app.emit("aprs-packet", p);
    })));

    let adsb_app = app.clone();
    config.on_adsb = Some(crate::adsb::AdsbSink(Arc::new(move |s| {
        let _ = adsb_app.emit("adsb", s);
    })));

    let mut dev = Radio::open(args.device_index)?;
    let tuner = dev.tuner_name().to_string();
    let gains = dev.tuner_gains();
    let sample_rate = config.sample_rate;
    dev.set_sample_rate(sample_rate)?;
    let views = dev.views();

    let calls_app = app.clone();
    let scan_app = app.clone();
    let engine = Engine::start(
        dev,
        config,
        Box::new(move |frame| {
            let _ = on_frame.send(InvokeResponseBody::Raw(frame.to_bytes()));
        }),
        Box::new(move |message, fatal| {
            eprintln!("engine: {message}");
            let _ = app.emit("engine-message", EngineMessage { message, fatal });
        }),
        Arc::new(move |ev: ApiEvent| {
            let _ = match ev {
                ApiEvent::Calls(calls) => {
                    log.on_calls(&calls, listen.load(Ordering::Relaxed));
                    calls_app.emit("decoder-calls", calls)
                }
                ApiEvent::Quality(q) => {
                    log.on_quality(&q);
                    calls_app.emit("decoder-quality", q)
                }
            };
        }),
        Box::new(move |ev: ScanEvent| {
            let _ = act_tx.send(Activity::Scan(ev.clone()));
            let _ = scan_app.emit("scan-event", ev);
        }),
    )?;
    *guard = Some(engine);
    Ok(StartInfo {
        tuner,
        gains,
        sample_rate,
        views,
    })
}

#[tauri::command]
pub fn stop(state: State<'_, AppState>) {
    state.stop_engine();
}

#[tauri::command]
pub fn aprs_query(
    state: State<'_, AppState>,
    filter: Filter,
) -> Result<Vec<crate::aprs::AprsPacket>, String> {
    state.log()?.aprs_query(&filter)
}

#[tauri::command]
pub fn set_aprs(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state.send(Command::SetAprs(on))
}

#[tauri::command]
pub fn log_query(state: State<'_, AppState>, filter: Filter) -> Result<Vec<CallRow>, String> {
    state.log()?.query(&filter)
}

#[tauri::command]
pub fn set_call_recording(state: State<'_, AppState>, on: bool) {
    state.record_calls.store(on, Ordering::Relaxed);
}

#[tauri::command]
pub fn recordings_query(
    state: State<'_, AppState>,
    filter: Filter,
) -> Result<Vec<RecordingRow>, String> {
    state.log()?.recordings(&filter)
}

/// The WAV file of one recorded transmission.
#[tauri::command]
pub fn recording_audio(
    state: State<'_, AppState>,
    id: i64,
) -> Result<tauri::ipc::Response, String> {
    let path = voice_dir().join(state.log()?.recording_path(id)?);
    std::fs::read(&path)
        .map(tauri::ipc::Response::new)
        .map_err(|_| format!("Ses dosyası bulunamadı: {}", path.display()))
}

#[tauri::command]
pub fn open_voice_dir() -> Result<(), String> {
    open_folder(voice_dir())
}

/// Per-frequency totals of scanner activity and calls.
#[tauri::command]
pub fn freq_summary(state: State<'_, AppState>, filter: Filter) -> Result<Vec<FreqRow>, String> {
    state.log()?.summary(&filter)
}

/// Exports the call log (`logs/cagrilar-<unix>.csv`) or, with `summary`, the
/// per-frequency totals (`logs/frekanslar-<unix>.csv`); returns the file path.
#[tauri::command]
pub fn log_export(
    state: State<'_, AppState>,
    filter: Filter,
    summary: bool,
) -> Result<String, String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = calllog::log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = std::fs::canonicalize(&dir).unwrap_or(dir).join(format!(
        "{}-{ts}.csv",
        if summary { "frekanslar" } else { "cagrilar" }
    ));
    let log = state.log()?;
    if summary {
        log.export_summary_csv(&filter, &path)?;
    } else {
        log.export_csv(&filter, &path)?;
    }
    Ok(path
        .display()
        .to_string()
        .trim_start_matches(r"\\?\")
        .to_string())
}

/// Opens the log folder in the file manager.
#[tauri::command]
pub fn open_log_dir() -> Result<(), String> {
    open_folder(calllog::log_dir())
}

/// Opens the raw I/Q recordings folder in the file manager.
#[tauri::command]
pub fn open_recordings_dir() -> Result<(), String> {
    open_folder(recordings_dir())
}

/// Recorded transmissions, one folder per day.
fn voice_dir() -> std::path::PathBuf {
    recordings_dir().join("ses")
}

fn recordings_dir() -> std::path::PathBuf {
    std::env::var("SDR_PLAY_REC_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("recordings")
        })
}

fn open_folder(dir: std::path::PathBuf) -> Result<(), String> {
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let shown = dir
        .display()
        .to_string()
        .trim_start_matches(r"\\?\")
        .to_string();
    open_with_shell(&shown)
}

/// Opens a received station's position on OpenStreetMap in the default browser.
#[tauri::command]
pub fn open_map(lat: f64, lon: f64) -> Result<(), String> {
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err("invalid position".into());
    }
    open_with_shell(&format!(
        "https://www.openstreetmap.org/?mlat={lat:.5}&mlon={lon:.5}#map=14/{lat:.5}/{lon:.5}"
    ))
}

/// Folder or URL -> the system's default handler.
fn open_with_shell(target: &str) -> Result<(), String> {
    #[cfg(windows)]
    let opener = "explorer";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let opener = "xdg-open";
    std::process::Command::new(opener)
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_tuning(
    state: State<'_, AppState>,
    center_hz: u32,
    vfo_offset_hz: i32,
) -> Result<(), String> {
    state.send(Command::SetTuning {
        center_hz,
        vfo_offset_hz,
    })
}

/// Shows `width_hz` of spectrum (one of `StartInfo::views`) around `center_hz`.
#[tauri::command]
pub fn set_view(state: State<'_, AppState>, width_hz: u32, center_hz: u32) -> Result<(), String> {
    state.send(Command::SetView {
        width_hz,
        center_hz,
    })
}

#[tauri::command]
pub fn set_gain(state: State<'_, AppState>, gain: Option<i32>) -> Result<(), String> {
    state.send(Command::SetGain(gain))
}

#[tauri::command]
pub fn set_ppm(state: State<'_, AppState>, ppm: i32) -> Result<(), String> {
    state.send(Command::SetPpm(ppm))
}

#[tauri::command]
pub fn set_fft_size(state: State<'_, AppState>, size: usize) -> Result<(), String> {
    state.send(Command::SetFftSize(size))
}

#[tauri::command]
pub fn set_mode(state: State<'_, AppState>, mode: Mode) -> Result<(), String> {
    state.send(Command::SetMode(mode))
}

#[tauri::command]
pub fn set_squelch(state: State<'_, AppState>, squelch_db: Option<f32>) -> Result<(), String> {
    state.send(Command::SetSquelch(squelch_db))
}

/// Starts a raw I/Q recording. The file name carries the tuning so it can be replayed:
/// `<center_hz>_<vfo_offset_hz>_<unix_time>.iq` (u8 interleaved, sample rate 2.4 MS/s).
#[tauri::command]
pub fn start_recording(
    state: State<'_, AppState>,
    center_hz: u32,
    vfo_offset_hz: i32,
) -> Result<String, String> {
    let dir = recordings_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("{center_hz}_{vfo_offset_hz}_{ts}.iq"));
    let shown = std::fs::canonicalize(&dir)
        .unwrap_or(dir)
        .join(path.file_name().unwrap());
    state.send(Command::StartRecording(path))?;
    Ok(shown
        .display()
        .to_string()
        .trim_start_matches(r"\\?\")
        .to_string())
}

#[tauri::command]
pub fn stop_recording(state: State<'_, AppState>) -> Result<(), String> {
    state.send(Command::StopRecording)
}

/// Scan to start by itself when the app opens: `SDR_PLAY_SCAN=158-160` (MHz)
/// or `SDR_PLAY_SCAN=158-160:p25,fm:10` (protocols, threshold in dB).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupScan {
    start_mhz: f64,
    end_mhz: f64,
    /// Empty: keep the user's selection.
    protocols: Vec<String>,
    /// None: keep the user's threshold.
    threshold_db: Option<f32>,
}

#[tauri::command]
pub fn startup_scan() -> Option<StartupScan> {
    parse_startup_scan(&std::env::var("SDR_PLAY_SCAN").ok()?)
}

fn parse_startup_scan(s: &str) -> Option<StartupScan> {
    let mut parts = s.split(':');
    let range = parts.next()?;
    let protocols = parts.next().unwrap_or("");
    let threshold_db = match parts.next() {
        Some(t) => Some(t.trim().parse().ok()?),
        None => None,
    };
    let (start, end) = range.split_once('-')?;
    Some(StartupScan {
        start_mhz: start.trim().parse().ok()?,
        end_mhz: end.trim().parse().ok()?,
        protocols: protocols
            .split(',')
            .map(|p| p.trim().to_lowercase())
            .filter(|p| !p.is_empty())
            .collect(),
        threshold_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_startup_scan() {
        let s = parse_startup_scan("158-160.5:P25, fm").unwrap();
        assert_eq!((s.start_mhz, s.end_mhz), (158.0, 160.5));
        assert_eq!(s.protocols, ["p25", "fm"]);
        assert!(parse_startup_scan("158-160").unwrap().protocols.is_empty());
        assert_eq!(s.threshold_db, None);
        let s = parse_startup_scan("158-160:p25:10").unwrap();
        assert_eq!(s.threshold_db, Some(10.0));
        assert!(parse_startup_scan("158").is_none());
        assert!(parse_startup_scan("158-160:p25:x").is_none());
    }
}

#[tauri::command]
pub fn start_scan(state: State<'_, AppState>, config: ScanConfig) -> Result<(), String> {
    if config.end_hz <= config.start_hz || config.raster_hz == 0 {
        return Err("invalid scan range".into());
    }
    eprintln!(
        "scan: {:.4}-{:.4} MHz, threshold {} dB",
        config.start_hz as f64 / 1e6,
        config.end_hz as f64 / 1e6,
        config.threshold_db
    );
    state.send(Command::StartScan(config))
}

#[tauri::command]
pub fn stop_scan(state: State<'_, AppState>) -> Result<(), String> {
    state.send(Command::StopScan)
}

#[tauri::command]
pub fn scan_skip(state: State<'_, AppState>) -> Result<(), String> {
    state.send(Command::ScanSkip)
}

#[tauri::command]
pub fn set_protocols(
    state: State<'_, AppState>,
    protocols: crate::decoder::Protocols,
) -> Result<(), String> {
    state.send(Command::SetProtocols(protocols))
}

#[tauri::command]
pub fn set_scan_threshold(state: State<'_, AppState>, db: f32) -> Result<(), String> {
    state.send(Command::SetScanThreshold(db.clamp(3.0, 40.0)))
}

#[tauri::command]
pub fn set_lockouts(state: State<'_, AppState>, freqs: Vec<u32>) -> Result<(), String> {
    state.send(Command::SetLockouts(freqs))
}

#[tauri::command]
pub fn set_volume(state: State<'_, AppState>, volume: f32) -> Result<(), String> {
    state.send(Command::SetVolume(volume))
}
