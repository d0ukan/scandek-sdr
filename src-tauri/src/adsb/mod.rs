//! ADS-B receiver: aircraft broadcasting their position on 1090 MHz (Mode S).
//!
//! [`demod`] finds the pulse-position-modulated messages in the 2.4 MS/s stream,
//! [`message`] reads them and [`Receiver`] keeps one entry per aircraft.

pub mod demod;
pub mod message;

use demod::Demodulator;
use message::{cpr_global, cpr_local, Cpr, Data, Message};
use serde::Serialize;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const FREQ_HZ: u32 = 1_090_000_000;

/// An aircraft disappears from the list after this long without a message.
const FORGET_AFTER: Duration = Duration::from_secs(60);
/// An even and an odd position report belong together within this time.
const PAIR_WINDOW: Duration = Duration::from_secs(10);
/// A known position helps to read single reports for this long.
const POSITION_VALID: Duration = Duration::from_secs(60);
/// A single report is placed near the other aircraft if it ends up this close, in
/// degrees of latitude. The next place it could mean is 6 degrees off, out of range.
const NEARBY: f64 = 2.0;
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// Messages needed before an aircraft is believed to exist.
const MIN_MESSAGES: u32 = 2;

/// What is known about one aircraft.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Aircraft {
    /// 24-bit address, six hex digits.
    pub icao: String,
    pub callsign: String,
    pub squawk: String,
    pub altitude_ft: Option<i32>,
    pub speed_kt: Option<f32>,
    /// Degrees from north.
    pub track: Option<f32>,
    /// Feet per minute, positive = climbing.
    pub climb_fpm: Option<i32>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub on_ground: bool,
    pub messages: u32,
    /// Seconds since the last message.
    pub age_s: f32,
    /// Seconds since the last position.
    pub position_age_s: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub aircraft: Vec<Aircraft>,
    /// Messages in the last second.
    pub messages: u32,
}

/// Receives the list of aircraft once a second (engine thread).
#[derive(Clone)]
pub struct AdsbSink(pub std::sync::Arc<dyn Fn(Snapshot) + Send + Sync>);

impl std::fmt::Debug for AdsbSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdsbSink")
    }
}

struct Track {
    info: Aircraft,
    seen: Instant,
    positioned: Option<Instant>,
    /// Latest even and odd position report.
    cpr: [Option<(Cpr, Instant)>; 2],
}

pub struct Receiver {
    demod: Demodulator,
    tracks: HashMap<u32, Track>,
    /// Middle of the positions so far, so roughly where the antenna is.
    home: Option<(f64, f64)>,
    messages: u32,
    last_report: Instant,
}

impl Default for Receiver {
    fn default() -> Self {
        Self {
            demod: Demodulator::default(),
            tracks: HashMap::new(),
            home: None,
            messages: 0,
            last_report: Instant::now(),
        }
    }
}

impl Receiver {
    /// Feeds 2.4 MS/s samples centred on [`FREQ_HZ`]; returns the list when it is due.
    pub fn process(&mut self, iq: &[crate::dsp::Complex32]) -> Option<Snapshot> {
        let now = Instant::now();
        let tracks = &self.tracks;
        let found = self.demod.process(iq, |icao| {
            tracks
                .get(&icao)
                .is_some_and(|t| t.info.messages >= MIN_MESSAGES)
        });
        for m in found {
            self.on_message(m, now);
        }
        if now - self.last_report < REPORT_EVERY {
            return None;
        }
        self.last_report = now;
        Some(self.snapshot(now))
    }

    fn snapshot(&mut self, now: Instant) -> Snapshot {
        self.tracks.retain(|_, t| now - t.seen < FORGET_AFTER);
        let mut aircraft: Vec<Aircraft> = self
            .tracks
            .values()
            .filter(|t| t.info.messages >= MIN_MESSAGES)
            .map(|t| Aircraft {
                age_s: (now - t.seen).as_secs_f32(),
                position_age_s: t.positioned.map(|p| (now - p).as_secs_f32()),
                ..t.info.clone()
            })
            .collect();
        aircraft.sort_by(|a, b| a.icao.cmp(&b.icao));
        Snapshot {
            aircraft,
            messages: std::mem::take(&mut self.messages),
        }
    }

    fn on_message(&mut self, m: Message, now: Instant) {
        self.messages += 1;
        let t = self.tracks.entry(m.icao).or_insert_with(|| Track {
            info: Aircraft {
                icao: format!("{:06X}", m.icao),
                ..Default::default()
            },
            seen: now,
            positioned: None,
            cpr: [None, None],
        });
        t.seen = now;
        t.info.messages += 1;
        match m.data {
            Data::None => {}
            Data::Callsign(c) => t.info.callsign = c,
            Data::Squawk(s) => t.info.squawk = s,
            Data::Altitude(a) => t.info.altitude_ft = Some(a),
            Data::Ground => t.info.on_ground = true,
            Data::Velocity {
                speed_kt,
                track,
                climb_fpm,
            } => {
                t.info.on_ground = false;
                t.info.speed_kt = speed_kt.or(t.info.speed_kt);
                t.info.track = track.or(t.info.track);
                t.info.climb_fpm = climb_fpm.or(t.info.climb_fpm);
            }
            Data::Position { altitude_ft, cpr } => {
                t.info.on_ground = false;
                t.info.altitude_ft = altitude_ft.or(t.info.altitude_ft);
                if t.place(cpr, now, self.home) {
                    let (lat, lon) = (t.info.lat.unwrap(), t.info.lon.unwrap());
                    let h = self.home.get_or_insert((lat, lon));
                    h.0 += 0.02 * (lat - h.0);
                    h.1 += 0.02 * (lon - h.1);
                }
            }
        }
    }
}

impl Track {
    /// Works out the position; false if this report is not enough for that.
    fn place(&mut self, cpr: Cpr, now: Instant, home: Option<(f64, f64)>) -> bool {
        self.cpr[cpr.odd as usize] = Some((cpr, now));
        let known = self
            .positioned
            .filter(|p| now - *p < POSITION_VALID)
            .and(self.info.lat.zip(self.info.lon));
        let pos = match known {
            Some(near) => {
                let p = cpr_local(cpr, near);
                // Further than anything flies in the time: the old position was wrong.
                if (p.0 - near.0).abs() > 1.0 {
                    self.positioned = None;
                    return false;
                }
                Some(p)
            }
            None => match self.cpr {
                [Some((even, a)), Some((odd, b))] if a.max(b) - a.min(b) < PAIR_WINDOW => {
                    cpr_global(even, odd, cpr.odd)
                }
                // Weak aircraft rarely get two reports through in a row.
                _ => home.and_then(|h| {
                    let p = cpr_local(cpr, h);
                    let east = (p.1 - h.1) * h.0.to_radians().cos();
                    ((p.0 - h.0).hypot(east) < NEARBY).then_some(p)
                }),
            },
        };
        if let Some((lat, lon)) = pos {
            self.info.lat = Some(lat);
            self.info.lon = Some(lon);
            self.positioned = Some(now);
        }
        pos.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::Complex32;

    /// The messages as they arrive over the air, with noise, spread over a second.
    fn on_air(messages: &[&str], noise: f32) -> Vec<Complex32> {
        let mut seed = 7u32;
        let mut rnd = || {
            // Sum of uniform values: close enough to Gaussian.
            (0..6)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
                })
                .sum::<f32>()
        };
        let mut iq: Vec<Complex32> = (0..40_000)
            .map(|_| Complex32::new(rnd(), rnd()) * noise)
            .collect();
        for (k, m) in messages.iter().enumerate() {
            // Never on a sample boundary, always another phase.
            demod::tests::add_message(
                &mut iq,
                1000.0 + 5000.0 * k as f64 + 0.37 * k as f64,
                m,
                0.3,
            );
        }
        iq
    }

    #[test]
    fn follows_an_aircraft() {
        let msgs = [
            "8D40621D58C386435CC412692AD6",
            "8D40621D58C382D690C8AC2863A7",
            "8D485020994409940838175B284F",
            "8D485020994409940838175B284F",
            "8D4840D6202CC371C32CE0576098",
        ];
        let mut r = Receiver::default();
        // In blocks that cut through messages.
        for b in on_air(&msgs, 0.03).chunks(3_333) {
            r.process(b);
        }
        let s = r.snapshot(Instant::now());
        assert_eq!(s.messages, 5);
        // The aircraft heard only once is not shown yet.
        assert_eq!(s.aircraft.len(), 2, "{s:?}");
        let a = &s.aircraft[0];
        assert_eq!((a.icao.as_str(), a.altitude_ft), ("40621D", Some(38000)));
        assert!((a.lat.unwrap() - 52.2572).abs() < 1e-3 && (a.lon.unwrap() - 3.9194).abs() < 1e-3);
        let b = &s.aircraft[1];
        assert_eq!(b.icao, "485020");
        assert!((b.speed_kt.unwrap() - 159.2).abs() < 0.1);
    }

    #[test]
    fn one_report_is_enough_near_a_known_place() {
        let mut r = Receiver::default();
        let msg = "8D40621D58C382D690C8AC2863A7";
        let place = |r: &mut Receiver| {
            r.process(&on_air(&[msg, msg], 0.03));
            r.snapshot(Instant::now()).aircraft[0].lat
        };
        assert_eq!(place(&mut r), None);
        // The other side of the continent: it cannot be told which zone is meant.
        r.home = Some((38.0, 30.0));
        assert_eq!(place(&mut r), None);
        r.home = Some((51.5, 5.0));
        assert!((place(&mut r).unwrap() - 52.2572).abs() < 1e-3);
    }

    #[test]
    fn noise_makes_no_aircraft() {
        let mut r = Receiver::default();
        for _ in 0..20 {
            for b in on_air(&[], 0.1).chunks(32_768) {
                r.process(b);
            }
        }
        assert!(r.snapshot(Instant::now()).aircraft.is_empty());
    }

    #[test]
    fn keeps_up() {
        let iq = on_air(&["8D4840D6202CC371C32CE0576098"], 0.1);
        let mut r = Receiver::default();
        let t = Instant::now();
        for _ in 0..30 {
            r.process(&iq);
        }
        let load = t.elapsed().as_secs_f64() / (30.0 * iq.len() as f64 / 2.4e6);
        println!("ads-b load: {:.0}% of one core", load * 100.0);
        assert!(load < 0.7, "{load}");
    }
}
