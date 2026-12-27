//! Reads aircraft from raw I/Q files (u8 interleaved, 2.4 MS/s, centred on 1090 MHz):
//!   cargo run --example adsb -- <file>...

use sdr_play_lib::adsb::demod::Demodulator;
use sdr_play_lib::dsp;
use std::collections::BTreeMap;

fn main() -> Result<(), String> {
    for path in std::env::args().skip(1) {
        let raw = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
        let mut demod = Demodulator::default();
        let mut dc = dsp::DcBlocker::default();
        let mut iq = Vec::new();
        let mut seen: BTreeMap<u32, u32> = BTreeMap::new();
        let mut long = 0;
        let t = std::time::Instant::now();
        for block in raw.chunks(65536) {
            dsp::u8_iq_to_complex(block, &mut iq);
            dc.process(&mut iq);
            let found = demod.process(&iq, |a| seen.get(&a).is_some_and(|n| *n >= 2));
            for m in found {
                *seen.entry(m.icao).or_default() += 1;
                long += (m.bits == 112) as u32;
            }
        }
        let secs = raw.len() as f64 / 4.8e6;
        let list: Vec<String> = seen
            .iter()
            .filter(|(_, n)| **n >= 2)
            .map(|(a, n)| format!("{a:06X}:{n}"))
            .collect();
        println!(
            "{path}: {secs:.0} s, {} messages ({long} long), load {:.0}%, {}",
            seen.values().sum::<u32>(),
            100.0 * t.elapsed().as_secs_f64() / secs,
            list.join(" ")
        );
    }
    Ok(())
}
