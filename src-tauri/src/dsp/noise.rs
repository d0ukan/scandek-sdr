//! Tells FM receiver hiss from a real signal, like the noise squelch of a radio.
//!
//! With no carrier the discriminator puts out loud noise that is flat across the audio
//! band. Voice, silence on a carrier and digital symbols are quieter, or have most of
//! their energy at low frequencies.

/// Rate the detector works at.
const RATE: u32 = 8_000;
/// Samples per decision (0.2 s).
const WINDOW: usize = 1_600;
/// Hiss measures 0.58 (1.0 = 5 kHz deviation); signals rarely exceed 0.4.
const MIN_RMS: f32 = 0.42;
/// Sample-to-sample change relative to the level: hiss 0.82-0.98, 4FSK 0.5, voice below.
const MIN_ROUGHNESS: f32 = 0.7;

#[derive(Default)]
pub struct NoiseDetector {
    prev: f32,
    n: usize,
    sum: f32,
    sq: f32,
    diff: f32,
    noisy: Option<bool>,
}

impl NoiseDetector {
    /// Forgets everything (channel changed).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Latest decision, or `None` until enough audio was heard.
    pub fn noisy(&self) -> Option<bool> {
        self.noisy
    }

    /// Feeds FM discriminator audio (1.0 = 5 kHz deviation).
    pub fn push(&mut self, audio: &[f32], rate: u32) {
        let k = (rate / RATE).max(1) as usize;
        for c in audio.chunks(k) {
            let x = c.iter().sum::<f32>() / c.len() as f32;
            self.sum += x;
            self.sq += x * x;
            self.diff += (x - self.prev).powi(2);
            self.prev = x;
            self.n += 1;
            if self.n == WINDOW {
                let n = WINDOW as f32;
                let var = (self.sq / n - (self.sum / n).powi(2)).max(0.0);
                let rough = self.diff / n / (2.0 * var + 1e-9);
                self.noisy = Some(var.sqrt() > MIN_RMS && rough > MIN_ROUGHNESS);
                (self.n, self.sum, self.sq, self.diff) = (0, 0.0, 0.0, 0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::demod::{Demodulator, Mode};
    use rustfft::num_complex::Complex32;

    /// Runs one second of FM (400 Hz + 2 kHz audio) plus noise through the real chain.
    fn run(signal: f32, noise: f32) -> Option<bool> {
        let rate = 2_400_000;
        let mut seed = 1u32;
        let mut rnd = || {
            // Sum of uniforms: close enough to Gaussian.
            (0..6)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed as f32 / u32::MAX as f32 - 0.5
                })
                .sum::<f32>()
        };
        let mut phase = 0f32;
        let iq: Vec<Complex32> = (0..rate)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let tau = std::f32::consts::TAU;
                let f = 1_500.0 * (tau * 400.0 * t).sin() + 700.0 * (tau * 2_000.0 * t).sin();
                phase = (phase + tau * f / rate as f32) % tau;
                Complex32::from_polar(signal, phase) + Complex32::new(rnd(), rnd()) * noise
            })
            .collect();
        let mut d = Demodulator::new(Mode::Digital, rate, 0.0);
        let mut det = NoiseDetector::default();
        let mut audio = Vec::new();
        for b in iq.chunks(32_768) {
            d.process(b, &mut audio);
            det.push(&audio, d.audio_rate());
        }
        det.noisy()
    }

    #[test]
    fn hiss_is_noise_and_voice_is_not() {
        assert_eq!(run(0.0, 0.1), Some(true));
        assert_eq!(run(0.1, 0.0), Some(false));
        // About 13 dB over the noise in the channel: weak but readable.
        assert_eq!(run(0.035, 0.1), Some(false));
        assert_eq!(NoiseDetector::default().noisy(), None);
    }
}
