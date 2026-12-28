//! Listens for aircraft and prints what is known about them, one JSON line a second:
//!   cargo run --example adsb_live -- [seconds] [gain_tenths_db]

use sdr_play_lib::adsb::{Receiver, FREQ_HZ};
use sdr_play_lib::{device::Radio, dsp};
use std::io::Write;
use std::time::{Duration, Instant};

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let secs: u64 = args.next().map_or(60, |s| s.parse().expect("seconds"));
    let gain: i32 = args.next().map_or(720, |s| s.parse().expect("gain"));

    let mut dev = Radio::open_default()?;
    dev.set_sample_rate(2_400_000)?;
    dev.tune(FREQ_HZ)?;
    dev.set_ppm(0)?;
    dev.set_gain(gain)?;
    let stream = dev.start_stream(65536, 64)?;

    let mut rx = Receiver::default();
    let mut dc = dsp::DcBlocker::default();
    let mut iq = Vec::new();
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        let block = stream
            .recv(Duration::from_secs(2))
            .map_err(|e| format!("stream: {e}"))?;
        dsp::u8_iq_to_complex(&block.iq, &mut iq);
        dc.process(&mut iq);
        if let Some(s) = rx.process(&iq) {
            let line = serde_json::to_string(&s).map_err(|e| e.to_string())?;
            let mut out = std::io::stdout().lock();
            writeln!(out, "{line}")
                .and_then(|_| out.flush())
                .map_err(|e| e.to_string())?;
        }
    }
    eprintln!("dropped samples: {}", stream.dropped_samples());
    Ok(())
}
