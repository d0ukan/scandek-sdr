//! Hardware smoke test without the UI:
//!   cargo run --example probe -- [center_hz] [vfo_offset_hz] [nfm|am|wfm] [seconds] [audio]
//! Opens the first receiver (or number SDR_DEVICE), streams, and prints spectrum and channel statistics.
//! Pass `audio` as the last argument to also play the demodulated sound.

use sdr_play_lib::device::{list_devices, Radio};
use sdr_play_lib::dsp::demod::Mode;
use sdr_play_lib::engine::{Command, Engine, EngineConfig};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let center: u32 = args
        .first()
        .map(|s| s.parse().unwrap())
        .unwrap_or(100_000_000);
    let offset: i32 = args.get(1).map(|s| s.parse().unwrap()).unwrap_or(0);
    let mode = match args.get(2).map(String::as_str) {
        Some("am") => Mode::Am,
        Some("wfm") => Mode::Wfm,
        Some("digital") => Mode::Digital,
        _ => Mode::Nfm,
    };
    let secs: u64 = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(3);
    let audio = args.get(4).is_some_and(|s| s == "audio");

    println!("devices: {:?}", list_devices());
    let dev = Radio::open_default()?;
    println!("tuner: {}", dev.tuner_name());

    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = frames.clone();
    let cfg = EngineConfig {
        center_hz: center,
        vfo_offset_hz: offset,
        mode,
        audio,
        // Centred on 1090 MHz: list the aircraft.
        on_adsb: Some(sdr_play_lib::adsb::AdsbSink(Arc::new(|s| {
            println!("ads-b: {} messages", s.messages);
            for a in s.aircraft {
                println!("  {a:?}");
            }
        }))),
        ..Default::default()
    };
    let engine = Engine::start(
        dev,
        cfg,
        Box::new(move |f| sink.lock().unwrap().push(f)),
        Box::new(|e, fatal| eprintln!("{}: {e}", if fatal { "error" } else { "warning" })),
        std::sync::Arc::new(|ev| {
            if let sdr_play_lib::decoder::ApiEvent::Calls(calls) = ev {
                println!("calls: {calls:?}");
            }
        }),
        Box::new(|_| {}),
    )?;
    // SDR_VIEW=<width_hz>:<center_hz>: widen the view on the way, for receivers that can.
    if let Ok(v) = std::env::var("SDR_VIEW") {
        let (w, c) = v
            .split_once(':')
            .ok_or("SDR_VIEW: <width_hz>:<center_hz>")?;
        std::thread::sleep(Duration::from_secs(1));
        engine.send(Command::SetView {
            width_hz: w.parse().unwrap(),
            center_hz: c.parse().unwrap(),
        })?;
    }
    std::thread::sleep(Duration::from_secs(secs));
    drop(engine);

    let frames = frames.lock().unwrap();
    println!(
        "frames: {} ({:.1} fps)",
        frames.len(),
        frames.len() as f64 / secs as f64
    );
    if let Some(f) = frames.last() {
        let mut sorted = f.bins_db.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("gain {} (auto: {})", f.gain_tenths, f.auto_gain);
        println!(
            "spectrum dBFS: floor {:.1}  max {:.1}",
            sorted[sorted.len() / 5],
            sorted[sorted.len() - 1]
        );
        let n = f.bins_db.len();
        let peak = (0..n).max_by(|&a, &b| f.bins_db[a].total_cmp(&f.bins_db[b]));
        println!(
            "view {:.4} MHz, {:.1} MHz wide, strongest at {:.4} MHz",
            f.center_hz as f64 / 1e6,
            f.sample_rate as f64 / 1e6,
            (f.center_hz as f64 + (peak.unwrap() as f64 / n as f64 - 0.5) * f.sample_rate as f64)
                / 1e6
        );
        println!(
            "channel @ {:.4} MHz ({mode:?}): {:.1} dBFS, squelch open: {}",
            (f.center_hz as f64 + f.vfo_offset_hz as f64) / 1e6,
            f.channel_db,
            f.squelch_open
        );
    }
    Ok(())
}
