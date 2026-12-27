//! Transmit the microphone as narrow-band FM through a HackRF, for bench use:
//!   cargo run --example transmit -- <freq_hz> [seconds] [tx_gain_db] [deviation_hz]
//!
//! FOR A 50 Ω DUMMY LOAD. Transmitting on a real antenna needs the right authorisation
//! and a frequency you are allowed to use. The program never checks this; you are.

use ringbuf::traits::Consumer;
use sdr_play_lib::audio::AudioIn;
use sdr_play_lib::device::hackrf::HackRf;
use sdr_play_lib::dsp::tx::FmModulator;
use std::time::Duration;

const RATE: u32 = 2_400_000;

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let freq: u32 = a
        .first()
        .ok_or("freq_hz")?
        .parse()
        .map_err(|e| format!("freq: {e}"))?;
    let secs: u64 = a.get(1).map(|s| s.parse().unwrap()).unwrap_or(15);
    let gain: u32 = a.get(2).map(|s| s.parse().unwrap()).unwrap_or(20);
    let deviation: f32 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(3_000.0);

    let n = std::env::var("SDR_DEVICE")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map_or(0, |v| v.saturating_sub(100) as usize);
    let mut dev = HackRf::open_nth(n)?;

    let (mic, mut audio) = AudioIn::new()?;
    let mut modulator = FmModulator::new(mic.rate(), RATE, deviation);

    eprintln!(
        "!! TRANSMITTING on {:.4} MHz for {secs} s",
        freq as f64 / 1e6
    );
    eprintln!(
        "!! TX VGA gain {gain} dB, deviation {deviation:.0} Hz, mic {} Hz",
        mic.rate()
    );
    eprintln!("!! Dummy load only. Speak into the microphone; listen on your radio in FM.");

    let _tx = dev.start_tx(freq, RATE, gain, move |out| {
        modulator.fill(|| audio.try_pop(), out);
    })?;

    std::thread::sleep(Duration::from_secs(secs));
    eprintln!("done");
    Ok(())
}
