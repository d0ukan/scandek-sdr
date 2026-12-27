//! HackRF One receive support over plain USB (no libhackrf needed). Receive only:
//! nothing in here can switch the board to transmit.
//!
//! The rest of the app works on 8-bit unsigned I/Q at 2.4 MS/s, so the board runs four
//! times faster and [`Downsampler`] brings the stream to the same format:
//! - the oversampling keeps signals outside the band from folding into it,
//! - the board is tuned one output rate below the wanted centre and the samples are
//!   shifted back, which moves its DC spike and mirror images out of the band.

use super::{AdcLevel, DeviceInfo, IqStream};
use crate::dsp::filter::{lowpass, FirDecimator};
use crate::dsp::Complex32;
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Recipient};
use nusb::{Interface, MaybeFuture};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const VENDOR: u16 = 0x1d50;
/// HackRF One, Jawbreaker, rad1o.
const PRODUCTS: [u16; 3] = [0x6089, 0x604b, 0xcc15];

// Vendor requests of the HackRF firmware.
const SET_TRANSCEIVER_MODE: u8 = 1;
const SAMPLE_RATE_SET: u8 = 6;
const BASEBAND_FILTER_SET: u8 = 7;
const SET_FREQ: u8 = 16;
const AMP_ENABLE: u8 = 17;
const SET_LNA_GAIN: u8 = 19;
const SET_VGA_GAIN: u8 = 20;
const ANTENNA_ENABLE: u8 = 23;
const RESET: u8 = 30;
const MODE_OFF: u16 = 0;
const MODE_RECEIVE: u16 = 1;

const RX_ENDPOINT: u8 = 0x81;
const TRANSFERS: usize = 4;
const TIMEOUT: Duration = Duration::from_millis(500);

/// Board samples per output sample.
const OVERSAMPLE: u32 = 4;
/// Passes the wanted band (1.0-3.4 MHz off the board's centre), stops what would fold into it.
const BASEBAND_FILTER_HZ: u32 = 8_000_000;

/// (total dB, LNA dB, VGA dB). The LNA rises first: it sets the noise figure. The extra
/// RF amplifier stays off, it overloads easily and is the part that gets damaged.
const GAINS: [(i32, u16, u16); 16] = [
    (4, 0, 4),
    (12, 8, 4),
    (18, 8, 10),
    (26, 16, 10),
    (32, 16, 16),
    (40, 24, 16),
    (44, 24, 20),
    (52, 32, 20),
    (56, 32, 24),
    (64, 40, 24),
    (68, 40, 28),
    (72, 40, 32),
    (76, 40, 36),
    (80, 40, 40),
    (86, 40, 46),
    (92, 40, 52),
];

/// A PortaPack showing its own (Mayhem) screen. It is a serial port with a command line
/// then, and one of the commands turns it into a plain HackRF until it is restarted.
const PORTAPACK: u16 = 0x6018;
/// How long the board may take to come back as a HackRF.
const SWITCH_TIME: Duration = Duration::from_secs(12);

/// Serial ports of connected PortaPacks.
fn portapacks() -> Vec<String> {
    let mut ports: Vec<String> = serialport::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            matches!(&p.port_type, serialport::SerialPortType::UsbPort(u)
                if u.vid == VENDOR && u.pid == PORTAPACK)
        })
        .map(|p| p.port_name)
        .collect();
    ports.sort();
    ports
}

/// Tells a PortaPack to become a HackRF. It drops off the USB bus and comes back.
fn switch_portapack(port: &str) -> Result<(), String> {
    use std::io::Write;
    let err = |e: &dyn std::fmt::Display| format!("PortaPack ({port}): {e}");
    let mut p = serialport::new(port, 115_200)
        .timeout(Duration::from_secs(1))
        .open()
        .map_err(|e| err(&e))?;
    p.write_data_terminal_ready(true).map_err(|e| err(&e))?;
    // The empty line ends anything half typed.
    p.write_all(b"\r\nhackrf\r\n").map_err(|e| err(&e))?;
    let _ = p.flush();
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}

/// Switches a PortaPack over and waits for the HackRF that appears.
fn board_from_portapack() -> Result<nusb::DeviceInfo, String> {
    let known: Vec<_> = boards().iter().map(|b| b.id()).collect();
    if portapacks().is_empty() {
        return Err("HackRF bulunamadı".into());
    }
    let start = Instant::now();
    let mut asked: Option<Instant> = None;
    let mut problem = String::new();
    while start.elapsed() < SWITCH_TIME {
        if let Some(b) = boards().into_iter().find(|b| !known.contains(&b.id())) {
            return Ok(b);
        }
        // Again after a while: right after power-up it does not listen yet.
        if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(4)) {
            if let Some(port) = portapacks().first() {
                asked = Some(Instant::now());
                problem = switch_portapack(port).err().unwrap_or_default();
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "PortaPack HackRF moduna geçmedi, menüsünden HackRF'i seç. {problem}"
    ))
}

fn boards() -> Vec<nusb::DeviceInfo> {
    match nusb::list_devices().wait() {
        Ok(l) => l
            .filter(|d| d.vendor_id() == VENDOR && PRODUCTS.contains(&d.product_id()))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Connected boards, numbered from `first_index`; PortaPacks that still have to be
/// switched over come last.
pub fn list(first_index: u32) -> Vec<DeviceInfo> {
    let mut all: Vec<DeviceInfo> = boards()
        .iter()
        .zip(first_index..)
        .map(|(d, index)| DeviceInfo {
            index,
            name: "HackRF".into(),
            manufacturer: d.manufacturer_string().unwrap_or_default().into(),
            product: d.product_string().unwrap_or("HackRF One").into(),
            // Mostly zeros in front; the end tells boards apart.
            serial: short_serial(d.serial_number().unwrap_or_default()),
        })
        .collect();
    for port in portapacks() {
        all.push(DeviceInfo {
            index: first_index + all.len() as u32,
            name: "HackRF".into(),
            manufacturer: String::new(),
            product: "HackRF One (Mayhem)".into(),
            serial: port,
        });
    }
    all
}

fn short_serial(s: &str) -> String {
    let skip = s.chars().count().saturating_sub(8);
    s.chars().skip(skip).collect()
}

pub struct HackRf {
    usb: Interface,
    serial: String,
    /// Output rate, a quarter of the board's.
    rate: u32,
    center: u32,
    ppm: i32,
}

impl HackRf {
    pub fn open_nth(n: usize) -> Result<Self, String> {
        match boards().get(n) {
            Some(b) => Self::open_board(b),
            None => Self::open_board(&board_from_portapack()?),
        }
    }

    /// The board with this serial number, wherever it is plugged in now.
    pub fn open_serial(serial: &str) -> Result<Self, String> {
        let b = boards();
        match b
            .iter()
            .find(|d| d.serial_number().unwrap_or_default() == serial)
        {
            Some(b) => Self::open_board(b),
            None => {
                // Back with power, but on its own screen: found at a later try.
                if let Some(port) = portapacks().first() {
                    switch_portapack(port)?;
                }
                Err("HackRF bulunamadı".into())
            }
        }
    }

    fn open_board(d: &nusb::DeviceInfo) -> Result<Self, String> {
        let usb = d
            .open()
            .wait()
            .and_then(|dev| dev.claim_interface(0).wait())
            .map_err(|e| {
                format!(
                    "HackRF açılamadı ({e}); başka bir program kullanıyor olabilir ya da WinUSB sürücüsü eksik"
                )
            })?;
        let h = Self {
            usb,
            serial: d.serial_number().unwrap_or_default().into(),
            rate: 0,
            center: 0,
            ppm: 0,
        };
        // Whatever the last program left on: stop, no antenna power, no RF amplifier.
        h.out(SET_TRANSCEIVER_MODE, MODE_OFF, 0, &[])?;
        h.out(ANTENNA_ENABLE, 0, 0, &[])?;
        h.out(AMP_ENABLE, 0, 0, &[])?;
        Ok(h)
    }

    /// Restarts the board, as if it was unplugged.
    pub fn reset(&self) -> Result<(), String> {
        self.out(RESET, 0, 0, &[])
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    fn out(&self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<(), String> {
        let c = ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            data,
        };
        self.usb
            .control_out(c, TIMEOUT)
            .wait()
            .map_err(|e| format!("HackRF request {request} failed: {e}"))
    }

    fn gain_request(&self, request: u8, db: u16) -> Result<(), String> {
        let c = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value: 0,
            index: db,
            length: 1,
        };
        match self.usb.control_in(c, TIMEOUT).wait() {
            Ok(r) if r.first().is_some_and(|&ok| ok != 0) => Ok(()),
            Ok(_) => Err(format!("HackRF refused gain {db} dB")),
            Err(e) => Err(format!("HackRF request {request} failed: {e}")),
        }
    }

    /// Supported gains in tenths of a dB.
    pub fn gains() -> Vec<i32> {
        GAINS.iter().map(|g| g.0 * 10).collect()
    }

    pub fn set_sample_rate(&mut self, rate: u32) -> Result<(), String> {
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&(rate * OVERSAMPLE).to_le_bytes());
        data[4..].copy_from_slice(&1u32.to_le_bytes());
        self.out(SAMPLE_RATE_SET, 0, 0, &data)?;
        let bw = BASEBAND_FILTER_HZ;
        self.out(
            BASEBAND_FILTER_SET,
            (bw & 0xffff) as u16,
            (bw >> 16) as u16,
            &[],
        )?;
        self.rate = rate;
        Ok(())
    }

    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    pub fn set_center_freq(&mut self, hz: u32) -> Result<(), String> {
        let lo = board_freq(hz, self.rate, self.ppm).ok_or("HackRF 1 MHz altına inemez")?;
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&((lo / 1_000_000) as u32).to_le_bytes());
        data[4..].copy_from_slice(&((lo % 1_000_000) as u32).to_le_bytes());
        self.out(SET_FREQ, 0, 0, &data)?;
        self.center = hz;
        Ok(())
    }

    pub fn center_freq(&self) -> u32 {
        self.center
    }

    pub fn set_ppm(&mut self, ppm: i32) -> Result<(), String> {
        self.ppm = ppm;
        if self.center == 0 {
            return Ok(());
        }
        self.set_center_freq(self.center)
    }

    /// Total gain in tenths of a dB; the nearest supported setting is used.
    pub fn set_gain(&mut self, tenths: i32) -> Result<(), String> {
        let (_, lna, vga) = nearest_gain(tenths);
        self.gain_request(SET_LNA_GAIN, lna)?;
        self.gain_request(SET_VGA_GAIN, vga)
    }

    /// `buf_len` is the size of the blocks handed out, as for the RTL-SDR.
    pub fn start_stream(&mut self, buf_len: u32, queue: usize) -> Result<IqStream, String> {
        let mut ep = self
            .usb
            .endpoint::<Bulk, In>(RX_ENDPOINT)
            .map_err(|e| format!("HackRF stream: {e}"))?;
        self.out(SET_TRANSCEIVER_MODE, MODE_RECEIVE, 0, &[])?;
        let (tx, rx) = mpsc::sync_channel(queue);
        let dropped = Arc::new(AtomicU64::new(0));
        let level = Arc::new(AdcLevel::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (lost, adc, stopped) = (dropped.clone(), level.clone(), stop.clone());
        let handle = std::thread::Builder::new()
            .name("hackrf-usb".into())
            .spawn(move || {
                let mut down = Downsampler::new();
                for _ in 0..TRANSFERS {
                    let b = ep.allocate((buf_len * OVERSAMPLE) as usize);
                    ep.submit(b);
                }
                while !stopped.load(Ordering::Relaxed) {
                    // A stall is noticed by the consumer, which then drops the stream.
                    let Some(done) = ep.wait_next_complete(Duration::from_millis(200)) else {
                        continue;
                    };
                    if done.status.is_err() {
                        break; // unplugged; closing the channel tells the consumer
                    }
                    adc.set(super::super::dsp::agc::measure_i8(&done.buffer));
                    let block = down.process(&done.buffer);
                    ep.submit(done.buffer);
                    let samples = block.len() as u64 / 2;
                    if tx.try_send(block).is_err() {
                        lost.fetch_add(samples, Ordering::Relaxed);
                    }
                }
                ep.cancel_all();
                while ep.pending() > 0 && ep.wait_next_complete(TIMEOUT).is_some() {}
            })
            .map_err(|e| e.to_string())?;
        Ok(IqStream {
            rx,
            dropped,
            level: Some(level),
            _guard: Box::new(StreamGuard {
                stop,
                handle: Some(handle),
            }),
        })
    }
}

impl Drop for HackRf {
    fn drop(&mut self) {
        let _ = self.out(SET_TRANSCEIVER_MODE, MODE_OFF, 0, &[]);
    }
}

struct StreamGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn nearest_gain(tenths: i32) -> (i32, u16, u16) {
    *GAINS
        .iter()
        .min_by_key(|g| (g.0 * 10 - tenths).abs())
        .unwrap()
}

/// What to tune the board to for a wanted centre: one output rate lower, corrected for
/// a clock that runs `ppm` fast (same sign as librtlsdr).
fn board_freq(center: u32, rate: u32, ppm: i32) -> Option<u64> {
    let lo = (center as f64 - rate as f64) / (1.0 + ppm as f64 * 1e-6);
    (lo >= 1e6).then(|| lo.round() as u64)
}

/// Board samples (signed 8-bit I/Q) to the app's format: shift down by a quarter of the
/// board's rate, low-pass, keep every fourth sample.
struct Downsampler {
    fir: FirDecimator<Complex32>,
    shifted: Vec<Complex32>,
    out: Vec<Complex32>,
}

impl Downsampler {
    fn new() -> Self {
        Self {
            fir: FirDecimator::new(lowpass(80, 0.5 / OVERSAMPLE as f32), OVERSAMPLE as usize),
            shifted: Vec::new(),
            out: Vec::new(),
        }
    }

    /// `raw` holds whole groups of four samples (USB packets are 512 bytes), so the
    /// rotation 1, -j, -1, j starts over with every call.
    fn process(&mut self, raw: &[u8]) -> Vec<u8> {
        self.shifted.clear();
        for g in raw.chunks_exact(8) {
            let v = |i: usize| g[i] as i8 as f32;
            self.shifted.extend([
                Complex32::new(v(0), v(1)),
                Complex32::new(v(3), -v(2)),
                Complex32::new(-v(4), -v(5)),
                Complex32::new(-v(7), v(6)),
            ]);
        }
        self.out.clear();
        self.fir.process(&self.shifted, &mut self.out);
        // Saturating casts: +127.5 is the format's zero, +0.5 rounds.
        self.out
            .iter()
            .flat_map(|c| [(c.re + 128.0) as u8, (c.im + 128.0) as u8])
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// Board samples of a tone `hz` away from the board's own centre.
    fn tone(hz: f64, amp: f64, n: usize) -> Vec<u8> {
        (0..n)
            .flat_map(|i| {
                let p = TAU * hz * i as f64 / 9.6e6;
                [(amp * p.cos()) as i8 as u8, (amp * p.sin()) as i8 as u8]
            })
            .collect()
    }

    /// Amplitude at `hz` from the wanted centre in the 2.4 MS/s output.
    fn level(out: &[u8], hz: f64) -> f64 {
        let s = &out[200..]; // past the filter's start
        let (mut re, mut im) = (0.0, 0.0);
        for (k, p) in s.chunks_exact(2).enumerate() {
            let (i, q) = (p[0] as f64 - 127.5, p[1] as f64 - 127.5);
            let a = -TAU * hz * k as f64 / 2.4e6;
            re += i * a.cos() - q * a.sin();
            im += i * a.sin() + q * a.cos();
        }
        re.hypot(im) / (s.len() / 2) as f64
    }

    fn run(raw: &[u8]) -> Vec<u8> {
        let mut d = Downsampler::new();
        // In blocks, as from USB.
        raw.chunks(16384).flat_map(|b| d.process(b)).collect()
    }

    #[test]
    fn a_quarter_of_the_samples_come_out() {
        let mut d = Downsampler::new();
        d.process(&[0; 262_144]);
        assert_eq!(d.process(&[0; 262_144]).len(), 65_536);
    }

    #[test]
    fn wanted_band_lands_where_it_should() {
        // +300 kHz and -900 kHz from the wanted centre.
        for hz in [300e3, -900e3] {
            let out = run(&tone(2.4e6 + hz, 100.0, 65536));
            let l = level(&out, hz);
            assert!(l > 90.0, "{hz}: {l}");
            assert!(level(&out, -hz) < 1.0);
        }
    }

    #[test]
    fn dc_and_neighbours_do_not_fold_in() {
        // The board's own DC spike, its mirror image and a strong station next door:
        // each would fold to `alias` without the filter.
        for (hz, alias) in [(0.0, 0.0), (-2.4e6, 0.0), (2.4e6 + 1.6e6, -0.8e6)] {
            let out = run(&tone(hz, 100.0, 65536));
            let l = level(&out, alias);
            assert!(l < 1.0, "{hz}: {l}");
        }
    }

    #[test]
    fn board_is_tuned_below_the_band() {
        assert_eq!(board_freq(159_000_000, 2_400_000, 0), Some(156_600_000));
        assert_eq!(board_freq(1_002_400_000, 2_400_000, 10), Some(999_990_000));
        assert_eq!(board_freq(3_000_000, 2_400_000, 0), None);
    }

    #[test]
    fn gains_are_ones_the_board_accepts() {
        for (total, lna, vga) in GAINS {
            assert_eq!(total, (lna + vga) as i32);
            assert!(lna <= 40 && lna % 8 == 0 && vga <= 62 && vga % 2 == 0);
        }
        assert!(GAINS.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(nearest_gain(560), (56, 32, 24));
        assert_eq!(nearest_gain(-10), (4, 0, 4));
    }

    #[test]
    fn keeps_up_with_the_board() {
        let raw = tone(2.5e6, 60.0, 131_072); // 13.65 ms
        let mut d = Downsampler::new();
        let t = std::time::Instant::now();
        for _ in 0..20 {
            d.process(&raw);
        }
        let load = t.elapsed().as_secs_f64() / (20.0 * 131_072.0 / 9.6e6);
        println!("downsampler load: {:.0}% of one core", load * 100.0);
        assert!(load < 0.8, "{load}");
    }
}
