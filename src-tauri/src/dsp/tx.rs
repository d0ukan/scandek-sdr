//! Narrow-band FM modulator: microphone audio -> signed 8-bit I/Q at the board's rate,
//! ready to transmit. Constant envelope (FM), so the amplitude never clips.
//!
//! The audio is resampled to the output rate on the fly (a fractional step), so the
//! microphone may run at any rate. When no audio is waiting the carrier goes out plain.

use std::f32::consts::TAU;

/// Peak of each I and Q sample (of 127): leaves headroom below full scale.
const AMPLITUDE: f32 = 100.0;

pub struct FmModulator {
    out_rate: u32,
    /// Audio samples advanced per output sample.
    step: f32,
    /// Phase deviation per output sample at full-scale (±1.0) audio.
    dev_per_sample: f32,
    /// Carrier phase, radians.
    phase: f32,
    /// Position between `cur` and `nxt`, 0..1.
    frac: f32,
    cur: f32,
    nxt: f32,
    /// One-pole low-pass state, to keep the audio inside the channel.
    lp: f32,
    lp_k: f32,
}

impl FmModulator {
    /// `deviation_hz`: peak frequency swing at full-scale audio (≈3 kHz for narrow FM).
    pub fn new(audio_rate: u32, out_rate: u32, deviation_hz: f32) -> Self {
        // One-pole cutoff ~3 kHz, so speech passes and hiss above the channel does not.
        let cutoff = 3_000.0;
        let lp_k = 1.0 - (-TAU * cutoff / audio_rate as f32).exp();
        Self {
            out_rate,
            step: audio_rate as f32 / out_rate as f32,
            dev_per_sample: TAU * deviation_hz / out_rate as f32,
            phase: 0.0,
            frac: 0.0,
            cur: 0.0,
            nxt: 0.0,
            lp: 0.0,
            lp_k,
        }
    }

    /// Fills `out` (interleaved signed-8-bit I/Q, as bytes) with the modulation of the
    /// audio drawn from `pop`. `pop` returns `None` when no audio is waiting; the carrier
    /// then rings down to silence instead of clicking.
    pub fn fill(&mut self, mut pop: impl FnMut() -> Option<f32>, out: &mut [u8]) {
        for pair in out.chunks_exact_mut(2) {
            let audio = self.cur + self.frac * (self.nxt - self.cur);
            self.lp += self.lp_k * (audio - self.lp);
            self.phase += self.dev_per_sample * self.lp.clamp(-1.0, 1.0);
            if self.phase > TAU {
                self.phase -= TAU;
            } else if self.phase < 0.0 {
                self.phase += TAU;
            }
            pair[0] = (AMPLITUDE * self.phase.cos()) as i8 as u8;
            pair[1] = (AMPLITUDE * self.phase.sin()) as i8 as u8;
            self.frac += self.step;
            while self.frac >= 1.0 {
                self.frac -= 1.0;
                self.cur = self.nxt;
                // No audio waiting: drift to zero so the carrier is clean, not clicking.
                self.nxt = pop().unwrap_or(0.0);
            }
        }
    }

    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::demod::{Demodulator, Mode};
    use crate::dsp::{i8_iq_to_complex, noise::NoiseDetector};

    /// Modulates a tone, demodulates it back with the receiver's own FM path, and
    /// returns the recovered audio (at the demodulator's audio rate).
    fn round_trip(tone_hz: f32, deviation_hz: f32) -> (Vec<f32>, u32) {
        let (audio_rate, out_rate) = (48_000u32, 2_400_000u32);
        let mut m = FmModulator::new(audio_rate, out_rate, deviation_hz);
        // One tenth of a second of a tone.
        let n_audio = audio_rate as usize / 10;
        let tone: Vec<f32> = (0..n_audio)
            .map(|i| 0.8 * (TAU * tone_hz * i as f32 / audio_rate as f32).sin())
            .collect();
        let mut fed = tone.iter().copied();
        let mut bytes = vec![0u8; out_rate as usize / 10 * 2];
        m.fill(|| fed.next(), &mut bytes);

        let mut iq = Vec::new();
        i8_iq_to_complex(&bytes, &mut iq);
        let mut demod = Demodulator::new(Mode::Nfm, out_rate, 0.0);
        let mut audio = Vec::new();
        for b in iq.chunks(32_768) {
            demod.process(b, &mut audio);
        }
        (audio, demod.audio_rate())
    }

    #[test]
    fn a_tone_survives_being_transmitted_and_received() {
        let (audio, rate) = round_trip(1_000.0, 3_000.0);
        // Skip the demodulator's start-up, then count zero crossings to get the pitch.
        let tail = &audio[audio.len() / 3..];
        let crossings = tail
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        let freq = crossings as f32 * rate as f32 / tail.len() as f32;
        assert!((freq - 1_000.0).abs() < 80.0, "recovered {freq} Hz");
    }

    #[test]
    fn transmitted_speech_is_not_mistaken_for_hiss() {
        // Half a second of a tone, enough for the hiss detector to decide.
        let (audio_rate, out_rate) = (48_000u32, 2_400_000u32);
        let mut m = FmModulator::new(audio_rate, out_rate, 3_000.0);
        let mut phase = 0.0f32;
        let mut bytes = vec![0u8; out_rate as usize / 2 * 2];
        m.fill(
            || {
                phase += TAU * 1_000.0 / audio_rate as f32;
                Some(0.8 * phase.sin())
            },
            &mut bytes,
        );
        let mut iq = Vec::new();
        i8_iq_to_complex(&bytes, &mut iq);
        let mut demod = Demodulator::new(Mode::Nfm, out_rate, 0.0);
        let mut det = NoiseDetector::default();
        let mut audio = Vec::new();
        for b in iq.chunks(32_768) {
            audio.clear();
            demod.process(b, &mut audio);
            det.push(&audio, demod.audio_rate());
        }
        assert_eq!(det.noisy(), Some(false));
    }

    #[test]
    fn the_carrier_has_a_constant_envelope() {
        let mut m = FmModulator::new(48_000, 2_400_000, 3_000.0);
        let mut bytes = vec![0u8; 20_000];
        m.fill(|| Some(0.5), &mut bytes);
        for pair in bytes.chunks_exact(2) {
            let i = pair[0] as i8 as f32;
            let q = pair[1] as i8 as f32;
            assert!((i.hypot(q) - AMPLITUDE).abs() < 2.0, "{i},{q}");
        }
    }

    #[test]
    fn louder_audio_swings_the_frequency_further() {
        let soft = round_trip(1_000.0, 1_000.0).0;
        let loud = round_trip(1_000.0, 5_000.0).0;
        let rms = |a: &[f32]| (a.iter().map(|x| x * x).sum::<f32>() / a.len() as f32).sqrt();
        assert!(
            rms(&loud) > 1.3 * rms(&soft),
            "{} vs {}",
            rms(&loud),
            rms(&soft)
        );
    }
}
