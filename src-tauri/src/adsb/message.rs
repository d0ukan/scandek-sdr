//! Reads Mode S messages: broadcasts (DF 17/18), and the address, altitude or squawk in
//! the replies aircraft give to ground radars.

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub icao: u32,
    /// Length, 56 or 112.
    pub bits: usize,
    pub data: Data,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    /// Only says that the aircraft is there.
    None,
    Callsign(String),
    Squawk(String),
    /// Feet.
    Altitude(i32),
    /// Taxiing or parked.
    Ground,
    Velocity {
        speed_kt: Option<f32>,
        track: Option<f32>,
        climb_fpm: Option<i32>,
    },
    Position {
        altitude_ft: Option<i32>,
        cpr: Cpr,
    },
}

/// Half of a position ("compact position reporting"): where within a zone. Even and odd
/// reports use slightly different zones, so that two of them give the zone as well.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cpr {
    pub odd: bool,
    /// Fractions of a zone, 0..1.
    pub lat: f64,
    pub lon: f64,
}

/// Whether [`read`] could do anything with a message of this type.
pub fn possible(df: u8, trust: bool) -> bool {
    matches!(df, 11 | 17 | 18) || (trust && matches!(df, 0 | 4 | 5 | 16 | 20 | 21))
}

/// Checks and reads a message. `trust`: received well enough to believe messages that
/// are not fully protected against errors. `known`: address of an aircraft heard before.
pub fn read(msg: &[u8; 14], trust: bool, known: impl Fn(u32) -> bool) -> Option<Message> {
    let mut msg = *msg;
    let df = msg[0] >> 3;
    let len = if df >= 16 { 14 } else { 7 };
    // An all-zero message passes every check.
    if msg[..len].iter().all(|&b| b == 0) {
        return None;
    }
    let rest = remainder(&msg[..len]);
    let address = |m: &[u8; 14]| u32::from_be_bytes([0, m[1], m[2], m[3]]);
    let done = |icao, data| {
        Some(Message {
            icao,
            bits: len * 8,
            data,
        })
    };
    match df {
        17 | 18 => {
            if rest != 0 {
                // One wrong bit can be found, but noise passes for that now and then.
                let bit = wrong_bit(rest)?;
                msg[bit / 8] ^= 0x80 >> (bit % 8);
                if !known(address(&msg)) {
                    return None;
                }
            }
            // DF 18 also carries other things than aircraft addresses.
            if df == 18 && msg[0] & 7 > 1 {
                return None;
            }
            done(address(&msg), broadcast(&msg[4..11]))
        }
        // The low bits may carry the number of the radar that asked.
        11 if rest == 0 || (rest < 80 && known(address(&msg))) => done(address(&msg), Data::None),
        // The check sum is mixed with the address: what is left over is the address.
        0 | 4 | 5 | 16 | 20 | 21 if trust && known(rest) => {
            let field = (msg[2] as u32 & 0x1F) << 8 | msg[3] as u32;
            let data = if df == 5 || df == 21 {
                Data::Squawk(squawk(field))
            } else {
                altitude13(field).map_or(Data::None, Data::Altitude)
            };
            done(rest, data)
        }
        _ => None,
    }
}

/// Remainder of the Mode S check: 0 for an intact broadcast.
fn remainder(msg: &[u8]) -> u32 {
    let (data, parity) = msg.split_at(msg.len() - 3);
    let mut crc = 0u32;
    for &b in data {
        crc ^= (b as u32) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100_0000 != 0 {
                crc ^= 0x1FF_F409;
            }
        }
    }
    crc ^ u32::from_be_bytes([0, parity[0], parity[1], parity[2]])
}

/// Which bit of a 112-bit message has to be flipped to explain this remainder. The first
/// five, the message type, were already relied on.
fn wrong_bit(rest: u32) -> Option<usize> {
    static TABLE: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        (0..112)
            .map(|k| {
                let mut m = [0u8; 14];
                m[k / 8] = 0x80 >> (k % 8);
                remainder(&m)
            })
            .collect()
    });
    (5..112).find(|&k| t[k] == rest)
}

/// The 56-bit payload of a broadcast.
fn broadcast(me: &[u8]) -> Data {
    let all = me.iter().fold(0u64, |a, &b| a << 8 | b as u64);
    // Bits counted from 0 at the front, as in the specification minus one.
    let get = |from: u32, len: u32| (all >> (56 - from - len)) & ((1 << len) - 1);
    match get(0, 5) {
        1..=4 => {
            const SET: &[u8; 64] =
                b"#ABCDEFGHIJKLMNOPQRSTUVWXYZ##### ###############0123456789######";
            let s: String = (0..8)
                .map(|i| SET[get(8 + 6 * i, 6) as usize] as char)
                .collect();
            if s.contains('#') {
                Data::None
            } else {
                Data::Callsign(s.trim().into())
            }
        }
        5..=8 => Data::Ground,
        tc @ (9..=18 | 20..=22) => Data::Position {
            // 20-22 give the height above the ellipsoid in metres instead.
            altitude_ft: (tc <= 18).then(|| altitude12(get(8, 12) as u32)).flatten(),
            cpr: Cpr {
                odd: get(21, 1) == 1,
                lat: get(22, 17) as f64 / 131_072.0,
                lon: get(39, 17) as f64 / 131_072.0,
            },
        },
        19 => {
            let kind = get(5, 3);
            let climb = get(37, 9) as i32;
            let climb_fpm = (climb != 0).then(|| {
                let v = (climb - 1) * 64;
                if get(36, 1) == 1 {
                    -v
                } else {
                    v
                }
            });
            // 2 and 4 are for supersonic aircraft, in steps of 4 knots.
            let unit = if kind == 2 || kind == 4 { 4.0 } else { 1.0 };
            match kind {
                1 | 2 => {
                    let (ew, ns) = (get(14, 10) as f32, get(25, 10) as f32);
                    let moving = (ew != 0.0 && ns != 0.0).then(|| {
                        let sign = |b| if get(b, 1) == 1 { -unit } else { unit };
                        let (x, y) = ((ew - 1.0) * sign(13), (ns - 1.0) * sign(24));
                        (x.hypot(y), x.atan2(y).to_degrees().rem_euclid(360.0))
                    });
                    Data::Velocity {
                        speed_kt: moving.map(|m| m.0),
                        track: moving.map(|m| m.1),
                        climb_fpm,
                    }
                }
                3 | 4 => {
                    let v = get(25, 10) as f32;
                    Data::Velocity {
                        speed_kt: (v != 0.0).then(|| (v - 1.0) * unit),
                        track: (get(13, 1) == 1).then(|| get(14, 10) as f32 * 360.0 / 1024.0),
                        climb_fpm,
                    }
                }
                _ => Data::None,
            }
        }
        28 if get(5, 3) == 1 => Data::Squawk(squawk(get(11, 13) as u32)),
        _ => Data::None,
    }
}

/// Altitude in steps of 25 feet; the older 100-foot code is not read.
fn altitude12(v: u32) -> Option<i32> {
    (v & 0x10 != 0).then(|| (((v >> 5) << 4 | v & 0xF) * 25) as i32 - 1000)
}

/// The same with the metric flag in the middle.
fn altitude13(v: u32) -> Option<i32> {
    if v & 0x40 != 0 {
        return None;
    }
    altitude12((v & 0x1F80) >> 1 | v & 0x3F)
}

/// Four octal digits, their bits interleaved as C1 A1 C2 A2 C4 A4 - B1 D1 B2 D2 B4 D4.
fn squawk(v: u32) -> String {
    let digit = |b: [u32; 3]| {
        b.iter()
            .enumerate()
            .map(|(i, &p)| (v >> p & 1) << i)
            .sum::<u32>()
    };
    let (a, b) = (digit([11, 9, 7]), digit([5, 3, 1]));
    let (c, d) = (digit([12, 10, 8]), digit([4, 2, 0]));
    format!("{a}{b}{c}{d}")
}

/// Number of longitude zones at a latitude.
fn zones(lat: f64) -> f64 {
    let lat = lat.abs();
    if lat >= 87.0 {
        return if lat > 87.0 { 1.0 } else { 2.0 };
    }
    let a = 1.0 - (std::f64::consts::PI / 30.0).cos();
    let c = lat.to_radians().cos();
    (std::f64::consts::TAU / (1.0 - a / (c * c)).acos()).floor()
}

fn wrap_lon(lon: f64) -> f64 {
    (lon + 180.0).rem_euclid(360.0) - 180.0
}

/// Position from an even and an odd report; `odd_last` says which one is newer.
pub fn cpr_global(even: Cpr, odd: Cpr, odd_last: bool) -> Option<(f64, f64)> {
    let j = (59.0 * even.lat - 60.0 * odd.lat + 0.5).floor();
    let south = |l: f64| if l >= 270.0 { l - 360.0 } else { l };
    let lat_even = south(6.0 * (j.rem_euclid(60.0) + even.lat));
    let lat_odd = south(360.0 / 59.0 * (j.rem_euclid(59.0) + odd.lat));
    let n = zones(lat_even);
    // Crossed into another zone between the two reports: wait for the next.
    if lat_even.abs() > 90.0 || lat_odd.abs() > 90.0 || n != zones(lat_odd) {
        return None;
    }
    let m = (even.lon * (n - 1.0) - odd.lon * n + 0.5).floor();
    let (lat, frac, count) = if odd_last {
        (lat_odd, odd.lon, (n - 1.0).max(1.0))
    } else {
        (lat_even, even.lon, n.max(1.0))
    };
    let lon = 360.0 / count * (m.rem_euclid(count) + frac);
    Some((lat, wrap_lon(lon)))
}

/// Position from one report, given where the aircraft was a moment ago.
pub fn cpr_local(c: Cpr, near: (f64, f64)) -> (f64, f64) {
    let nearest = |size: f64, frac: f64, at: f64| size * ((at / size - frac).round() + frac);
    let lat = nearest(360.0 / if c.odd { 59.0 } else { 60.0 }, c.lat, near.0);
    let count = (zones(lat) - if c.odd { 1.0 } else { 0.0 }).max(1.0);
    (lat, wrap_lon(nearest(360.0 / count, c.lon, near.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> [u8; 14] {
        let mut m = [0u8; 14];
        for (i, b) in m.iter_mut().enumerate().take(hex.len() / 2) {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        m
    }

    fn data(hex: &str) -> Data {
        read(&bytes(hex), true, |_| true).unwrap().data
    }

    // Example messages from "The 1090 Megahertz Riddle" (J. Sun).
    #[test]
    fn reads_the_callsign() {
        let m = read(&bytes("8D4840D6202CC371C32CE0576098"), false, |_| false).unwrap();
        assert_eq!(m.icao, 0x4840D6);
        assert_eq!(m.data, Data::Callsign("KLM1023".into()));
    }

    #[test]
    fn finds_the_position() {
        let get = |hex| match data(hex) {
            Data::Position { altitude_ft, cpr } => {
                assert_eq!(altitude_ft, Some(38000));
                cpr
            }
            d => panic!("{d:?}"),
        };
        let even = get("8D40621D58C382D690C8AC2863A7");
        let odd = get("8D40621D58C386435CC412692AD6");
        assert!(!even.odd && odd.odd);
        let near =
            |p: (f64, f64), q: (f64, f64)| (p.0 - q.0).abs() < 1e-4 && (p.1 - q.1).abs() < 1e-4;
        assert!(near(
            cpr_global(even, odd, false).unwrap(),
            (52.25720, 3.91937)
        ));
        assert!(near(cpr_local(even, (52.0, 4.2)), (52.25720, 3.91937)));
        let o = cpr_global(even, odd, true).unwrap();
        assert!(near(cpr_local(odd, (52.258, 3.918)), o));
    }

    #[test]
    fn positions_survive_the_round_trip_everywhere() {
        // Encodes as the aircraft does.
        let enc = |lat: f64, lon: f64, odd: bool| {
            let d = 360.0 / if odd { 59.0 } else { 60.0 };
            let y = (lat.rem_euclid(d) / d * 131072.0).round();
            let rlat = d * (y / 131072.0 + (lat / d).floor());
            let n = (zones(rlat) - odd as u32 as f64).max(1.0);
            let d = 360.0 / n;
            let x = (lon.rem_euclid(d) / d * 131072.0).round();
            Cpr {
                odd,
                lat: y % 131072.0 / 131072.0,
                lon: x % 131072.0 / 131072.0,
            }
        };
        for (lat, lon) in [
            (41.0, 29.0),
            (39.9, 32.85),
            (-33.9, 151.2),
            (0.5, -78.0),
            (64.1, -21.9),
        ] {
            let (e, o) = (enc(lat, lon, false), enc(lat, lon, true));
            for p in [
                cpr_global(e, o, false).unwrap(),
                cpr_global(e, o, true).unwrap(),
                cpr_local(o, (lat + 0.3, lon - 0.3)),
            ] {
                assert!(
                    (p.0 - lat).abs() < 1e-3 && (p.1 - lon).abs() < 1e-3,
                    "{lat} {lon}: {p:?}"
                );
            }
        }
    }

    #[test]
    fn reads_speed_and_climb() {
        let near = |a: Option<f32>, b: f32| (a.unwrap() - b).abs() < 0.05;
        let Data::Velocity {
            speed_kt,
            track,
            climb_fpm,
        } = data("8D485020994409940838175B284F")
        else {
            panic!()
        };
        assert!(near(speed_kt, 159.20) && near(track, 182.88) && climb_fpm == Some(-832));
        let Data::Velocity {
            speed_kt,
            track,
            climb_fpm,
        } = data("8DA05F219B06B6AF189400CBC33F")
        else {
            panic!()
        };
        assert!(near(speed_kt, 375.0) && near(track, 243.98) && climb_fpm == Some(-2304));
    }

    #[test]
    fn reads_replies_to_radars() {
        assert_eq!(data("2A00516D492B80"), Data::Squawk("0356".into()));
        assert_eq!(data("2000171806A983"), Data::Altitude(36000));
        // Not believed when the aircraft is unknown.
        assert!(read(&bytes("2A00516D492B80"), true, |_| false).is_none());
    }

    #[test]
    fn repairs_one_wrong_bit_for_known_aircraft_only() {
        let mut m = bytes("8D4840D6202CC371C32CE0576098");
        m[6] ^= 0x10;
        assert!(read(&m, true, |_| false).is_none());
        let r = read(&m, true, |a| a == 0x4840D6).unwrap();
        assert_eq!(r.data, Data::Callsign("KLM1023".into()));
        m[9] ^= 0x01;
        assert!(read(&m, true, |a| a == 0x4840D6).is_none());
    }
}
