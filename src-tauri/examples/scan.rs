//! Headless scanner test:
//!   cargo run --example scan -- <start_hz> <end_hz> [seconds] [threshold_db] [max_hold_s] [record_dir]
//! Sweeps the band with the engine's scanner and prints hits, holds and sweep times.

use sdr_play_lib::calllog::CallLog;
use sdr_play_lib::decoder::Protocols;
use sdr_play_lib::device::Radio;
use sdr_play_lib::dsp::demod::Mode;
use sdr_play_lib::engine::{Command, Engine, EngineConfig, ScanEvent};
use sdr_play_lib::ident::IdentSink;
use sdr_play_lib::recorder::{Recorder, VoiceSink};
use sdr_play_lib::scanner::ScanConfig;
use std::sync::Arc;
use std::time::Duration;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let start: u32 = a
        .first()
        .ok_or("start_hz")?
        .parse()
        .map_err(|e| format!("{e}"))?;
    let end: u32 = a
        .get(1)
        .ok_or("end_hz")?
        .parse()
        .map_err(|e| format!("{e}"))?;
    let secs: u64 = a.get(2).map(|s| s.parse().unwrap()).unwrap_or(10);
    let thr: f32 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(10.0);
    let max_hold: u32 = a.get(4).map(|s| s.parse().unwrap()).unwrap_or(0);

    let dev = Radio::open_default()?;
    let mut writer = None;
    let on_voice = match a.get(5).map(std::path::PathBuf::from) {
        Some(dir) => {
            let (tx, rx) = std::sync::mpsc::channel();
            let log = Arc::new(CallLog::open(&dir.join("calls.db"))?);
            let rec = Recorder::new(log, dir);
            writer = Some(std::thread::spawn(move || {
                rec.run(rx, Arc::new(true.into()), |e| eprintln!("error: {e}"))
            }));
            Some(VoiceSink(Arc::new(move |v| {
                let _ = tx.send(v);
            })))
        }
        None => None,
    };
    let digital = std::env::var("SCAN_DIGITAL").is_ok();
    let am = std::env::var("SCAN_AM").is_ok();
    let cfg = EngineConfig {
        on_voice,
        gain: std::env::var("SCAN_GAIN").ok().and_then(|g| g.parse().ok()),
        center_hz: start,
        // SCAN_DIGITAL=1: P25 + FM in digital mode, like the app's usual setting.
        // SCAN_AM=1: air band.
        mode: match (digital, am) {
            (true, _) => Mode::Digital,
            (_, true) => Mode::Am,
            _ => Mode::Nfm,
        },
        protocols: Protocols(Protocols::P25 | Protocols::FM),
        on_ident: Some(IdentSink(Arc::new(|id| {
            println!("        {} ({})", id.label, id.family)
        }))),
        audio: false,
        ..Default::default()
    };
    let t0 = std::time::Instant::now();
    let engine = Engine::start(
        dev,
        cfg,
        Box::new(|f| {
            // Tuner gain once in a while (25 frames/s).
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 75 == 74 {
                println!("        gain {:.1} dB", f.gain_tenths as f32 / 10.0);
            }
        }),
        Box::new(|e, fatal| eprintln!("{}: {e}", if fatal { "error" } else { "warning" })),
        std::sync::Arc::new(|_| {}),
        Box::new(move |ev| match ev {
            ScanEvent::Status { state, freq_hz } if state != "sweeping" => {
                println!(
                    "{:6.2}s {state} {:.4} MHz",
                    t0.elapsed().as_secs_f64(),
                    freq_hz as f64 / 1e6
                )
            }
            ScanEvent::Hits { hits } => println!(
                "{:6.2}s hits: {}",
                t0.elapsed().as_secs_f64(),
                hits.iter()
                    .map(|h| format!("{:.4} (+{:.0} dB)", h.freq_hz as f64 / 1e6, h.level_db))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ScanEvent::Held {
                freq_hz,
                duration_ms,
            } => println!(
                "{:6.2}s left {:.4} MHz after {duration_ms} ms",
                t0.elapsed().as_secs_f64(),
                freq_hz as f64 / 1e6
            ),
            ScanEvent::Sweep { duration_ms } => println!(
                "{:6.2}s sweep done in {duration_ms} ms",
                t0.elapsed().as_secs_f64()
            ),
            _ => {}
        }),
    )?;
    // SCAN_VIEW: width of the view in Hz, for receivers that have a wide one.
    if let Ok(v) = std::env::var("SCAN_VIEW") {
        engine.send(Command::SetView {
            width_hz: v.parse().unwrap(),
            center_hz: start,
        })?;
    }
    engine.send(Command::StartScan(ScanConfig {
        start_hz: start,
        end_hz: end,
        raster_hz: if am { 8_333 } else { 12_500 },
        threshold_db: thr,
        hang_ms: 2000,
        skip_carriers: true,
        undecoded: Default::default(),
        channels: Vec::new(),
        max_hold_ms: max_hold * 1000,
    }))?;
    // SCAN_RESET=1: restart a HackRF halfway, to see the scan resume.
    if std::env::var("SCAN_RESET").is_ok() {
        std::thread::sleep(Duration::from_secs(5));
        println!(
            "{:6.2}s restarting the receiver",
            t0.elapsed().as_secs_f64()
        );
        engine.send(Command::ResetDevice)?;
    }
    std::thread::sleep(Duration::from_secs(secs));
    drop(engine);
    if let Some(w) = writer {
        let _ = w.join();
    }
    Ok(())
}
