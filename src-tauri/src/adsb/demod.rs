//! Finds Mode S messages in 2.4 MS/s samples.
//!
//! A message is a preamble of four half-microsecond pulses followed by 56 or 112 bits of
//! one microsecond; a one has its pulse in the first half, a zero in the second. At
//! 2.4 MS/s half a bit is 1.2 samples, so pulse energies are read from a running sum,
//! which can be evaluated between samples.

use super::message::{self, Message};
use crate::dsp::Complex32;

/// Samples per microsecond.
const US: f32 = 2.4;
const HALF: f32 = US / 2.0;
/// Preamble pulses, microseconds from the start.
const PULSES: [f32; 4] = [0.0, 1.0, 3.5, 4.5];
/// Data starts this long after the start.
const DATA: f32 = 8.0;
/// Longest message in samples, with room for the search around the start.
const SPAN: usize = 292;
/// The pulses have to be this much stronger than the gaps between them.
const MIN_CONTRAST: f32 = 1.6;
/// Short replies are only protected by the address they are for, so they have to be
/// received better than a full broadcast to be believed.
const REPLY_CONTRAST: f32 = 2.5;

#[derive(Default)]
pub struct Demodulator {
    mag: Vec<f32>,
    /// `sum[i]`: sum of `mag[..i]`.
    sum: Vec<f64>,
}

impl Demodulator {
    /// `known` tells whether an address belongs to an aircraft heard before.
    pub fn process(&mut self, iq: &[Complex32], known: impl Fn(u32) -> bool) -> Vec<Message> {
        self.mag.extend(iq.iter().map(|c| c.norm()));
        let mut found = Vec::new();
        if self.mag.len() <= SPAN {
            return found;
        }
        self.sum.clear();
        self.sum.push(0.0);
        let mut s = 0f64;
        for m in &self.mag {
            s += *m as f64;
            self.sum.push(s);
        }
        let end = self.mag.len() - SPAN;
        // From 1, so the search can look one sample back.
        let mut i = 1;
        let mut here = self.contrast(i as f32);
        while i < end {
            let next = self.contrast(i as f32 + 1.0);
            let mut step = 1;
            // Only where the preamble fits best.
            if here >= MIN_CONTRAST && here >= next {
                if let Some((m, len)) = self.read_near(i, &known) {
                    found.push(m);
                    step = len;
                }
            }
            i += step;
            here = if step == 1 {
                next
            } else {
                self.contrast(i.min(end) as f32)
            };
        }
        self.mag.drain(..end - 1);
        found
    }

    /// Running sum up to position `x`, which may lie between samples.
    #[inline]
    fn upto(&self, x: f32) -> f64 {
        let i = x as usize;
        self.sum[i] + (x - i as f32) as f64 * self.mag[i] as f64
    }

    #[inline]
    fn energy(&self, from: f32, len: f32) -> f32 {
        (self.upto(from + len) - self.upto(from)) as f32
    }

    /// Mean level in the preamble's pulses over that in its gaps.
    #[inline]
    fn contrast(&self, at: f32) -> f32 {
        let pulses: f32 = PULSES.iter().map(|p| self.energy(at + p * US, HALF)).sum();
        // Everything from the first pulse to the data that is not a pulse.
        let rest = self.energy(at, DATA * US) - pulses;
        let gaps = DATA * US - 4.0 * HALF;
        (pulses / (4.0 * HALF)) / (rest / gaps + 1e-9)
    }

    /// Reads a message that starts within half a sample of `i`; also returns its length.
    fn read_near(&self, i: usize, known: &impl Fn(u32) -> bool) -> Option<(Message, usize)> {
        let mut tries = [-0.4f32, -0.2, 0.0, 0.2, 0.4].map(|d| {
            let at = i as f32 + d;
            (self.contrast(at), at)
        });
        tries.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (n, (contrast, at)) in tries.into_iter().enumerate() {
            // Most of what looks like a start is noise: check the message type first.
            let mut bytes = [0u8; 14];
            self.bits(at, 0, &mut bytes);
            if !message::possible(bytes[0] >> 3, n == 0 && contrast >= REPLY_CONTRAST) {
                continue;
            }
            for k in 1..14 {
                self.bits(at, k, &mut bytes);
            }
            // Only the best fit for what an error could easily pass for.
            let trust = n == 0 && contrast >= REPLY_CONTRAST;
            if let Some(m) = message::read(&bytes, trust, known) {
                let us = DATA + m.bits as f32;
                return Some((m, (us * US) as usize));
            }
        }
        None
    }

    /// Reads byte `n` of the message that starts at `at`.
    fn bits(&self, at: f32, n: usize, out: &mut [u8; 14]) {
        for k in 8 * n..8 * n + 8 {
            let s = at + (DATA + k as f32) * US;
            let mid = self.upto(s + HALF);
            if mid - self.upto(s) > self.upto(s + US) - mid {
                out[n] |= 0x80 >> (k % 8);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Adds a message starting at sample `at` (may lie between samples).
    pub fn add_message(iq: &mut [Complex32], at: f64, hex: &str, amp: f32) {
        let us = US as f64;
        let mut pulses: Vec<f64> = PULSES.iter().map(|&p| p as f64).collect();
        let bits = hex.len() * 4;
        for k in 0..bits {
            let nibble = hex.as_bytes()[k / 4] as char;
            let one = nibble.to_digit(16).unwrap() >> (3 - k % 4) & 1 == 1;
            pulses.push(8.0 + k as f64 + if one { 0.0 } else { 0.5 });
        }
        for p in pulses {
            let (a, b) = (at + p * us, at + (p + 0.5) * us);
            for (n, s) in iq
                .iter_mut()
                .enumerate()
                .take(b as usize + 1)
                .skip(a as usize)
            {
                // Share of this sample covered by the pulse, with a turning carrier.
                let part = (b.min(n as f64 + 1.0) - a.max(n as f64)).max(0.0) as f32;
                *s += Complex32::from_polar(amp * part, 0.4 * n as f32);
            }
        }
    }

    #[test]
    fn reads_at_every_phase() {
        for k in 0..20 {
            let mut iq = vec![Complex32::new(0.01, 0.0); 1000];
            add_message(
                &mut iq,
                200.0 + k as f64 / 20.0,
                "8D4840D6202CC371C32CE0576098",
                0.3,
            );
            let m = Demodulator::default().process(&iq, |_| false);
            assert_eq!(m.len(), 1, "phase {k}");
            assert_eq!(m[0].icao, 0x4840D6);
        }
    }

    #[test]
    fn replies_count_only_for_known_aircraft() {
        let mut iq = vec![Complex32::new(0.01, 0.0); 1000];
        add_message(&mut iq, 300.3, "2A00516D492B80", 0.3);
        assert!(Demodulator::default().process(&iq, |_| false).is_empty());
        let m = Demodulator::default().process(&iq, |_| true);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].data, message::Data::Squawk("0356".into()));
    }
}
