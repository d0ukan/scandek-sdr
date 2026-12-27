//! HackRF One support over plain USB (no libhackrf needed): receive, and a narrow-band
//! FM transmitter ([`HackRf::start_tx`]) for bench use into a dummy load.
//!
//! The rest of the app works on 8-bit unsigned I/Q at 2.4 MS/s, so the board runs four
//! times faster and [`Downsampler`] brings the stream to the same format:
//! - the oversampling keeps signals outside the band from folding into it,
//! - the board is tuned one output rate below the wanted centre and the samples are
//!   shifted back, which moves its DC spike and mirror images out of the band.
//!
//! In a wide view the board's whole band is handed out as well, and the 2.4 MS/s are cut
//! out of it wherever the listened channel is.

use super::{AdcLevel, Block, DeviceInfo, IqStream};
use crate::dsp::filter::lowpass;
use crate::dsp::Complex32;
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient};
use nusb::{Interface, MaybeFuture};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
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
const SET_TXVGA_GAIN: u8 = 21;
const ANTENNA_ENABLE: u8 = 23;
const RESET: u8 = 30;
const MODE_OFF: u16 = 0;
const MODE_RECEIVE: u16 = 1;
const MODE_TRANSMIT: u16 = 2;

const RX_ENDPOINT: u8 = 0x81;
const TX_ENDPOINT: u8 = 0x02;
const TRANSFERS: usize = 4;
const TIMEOUT: Duration = Duration::from_millis(500);

/// Board samples per output sample, unless the view is wide.
const OVERSAMPLE: u32 = 4;
/// Passes the wanted band (1.0-3.4 MHz off the board's centre), stops what would fold into it.
const BASEBAND_FILTER_HZ: u32 = 8_000_000;
/// Wide views as multiples of the output rate, with the board's filter for each.
const WIDE: [(u32, u32); 2] = [(4, 7_000_000), (8, 15_000_000)];
/// In a wide view the listened frequency stays this far from the edge...
const EDGE_HZ: i64 = 300_000;
/// ...and this far from the DC spike in the middle; otherwise the board is retuned.
const DC_HZ: i64 = 100_000;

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
    /// Width of the view: `rate`, or a multiple of it.
    view: u32,
    /// Centre of the output.
    center: u32,
    /// Centre of the view.
    view_center: u32,
    /// `center` - `view_center`, for the USB thread.
    shift: Arc<AtomicI32>,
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
            view: 0,
            center: 0,
            view_center: 0,
            shift: Default::default(),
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
        self.rate = rate;
        self.set_view(rate)
    }

    /// Widths of the view on offer, narrowest first.
    pub fn views(&self) -> Vec<u32> {
        std::iter::once(self.rate)
            .chain(WIDE.iter().map(|w| w.0 * self.rate))
            .collect()
    }

    /// Takes effect with the next [`start_stream`](Self::start_stream); tune afterwards.
    pub fn set_view(&mut self, view: u32) -> Result<(), String> {
        let (board_rate, bw) = if view == self.rate {
            (self.rate * OVERSAMPLE, BASEBAND_FILTER_HZ)
        } else {
            let w = WIDE.iter().find(|w| w.0 * self.rate == view);
            (view, w.ok_or("unsupported view width")?.1)
        };
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&board_rate.to_le_bytes());
        data[4..].copy_from_slice(&1u32.to_le_bytes());
        self.out(SAMPLE_RATE_SET, 0, 0, &data)?;
        self.out(
            BASEBAND_FILTER_SET,
            (bw & 0xffff) as u16,
            (bw >> 16) as u16,
            &[],
        )?;
        self.view = view;
        Ok(())
    }

    pub fn sample_rate(&self) -> u32 {
        self.rate
    }

    /// Moves the output to `hz`, where `listen_hz` is what is listened to. A wide view
    /// stays where it is if that is inside.
    pub fn set_center_freq(&mut self, hz: u32, listen_hz: u32) -> Result<(), String> {
        if stays(self.view, self.rate, self.view_center, listen_hz) {
            self.set_center(hz);
            return Ok(());
        }
        self.tune(hz)
    }

    fn set_center(&mut self, hz: u32) {
        self.center = hz;
        let shift = hz as i64 - self.view_center as i64;
        self.shift.store(shift as i32, Ordering::Relaxed);
    }

    /// Puts both the output and the view at `hz`.
    pub fn tune(&mut self, hz: u32) -> Result<(), String> {
        let below = if self.view == self.rate { self.rate } else { 0 };
        let lo = board_freq(hz, below, self.ppm).ok_or("HackRF 1 MHz altına inemez")?;
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&((lo / 1_000_000) as u32).to_le_bytes());
        data[4..].copy_from_slice(&((lo % 1_000_000) as u32).to_le_bytes());
        self.out(SET_FREQ, 0, 0, &data)?;
        self.view_center = hz;
        self.set_center(hz);
        Ok(())
    }

    pub fn center_freq(&self) -> u32 {
        self.center
    }

    /// (centre, width) of the view.
    pub fn view(&self) -> (u32, u32) {
        (self.view_center, self.view)
    }

    pub fn set_ppm(&mut self, ppm: i32) -> Result<(), String> {
        self.ppm = ppm;
        if self.center == 0 {
            return Ok(());
        }
        let center = self.center;
        self.tune(self.view_center)?;
        self.set_center(center);
        Ok(())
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
        let (rate, shift) = (self.rate, self.shift.clone());
        let wide = self.view != self.rate;
        let factor = if wide {
            self.view / self.rate
        } else {
            OVERSAMPLE
        };
        let handle = std::thread::Builder::new()
            .name("hackrf-usb".into())
            .spawn(move || {
                let mut down = Downsampler::new(rate, factor as usize, wide);
                for _ in 0..TRANSFERS {
                    let b = ep.allocate((buf_len * factor) as usize);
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
                    let block = Block {
                        iq: down.process(&done.buffer, shift.load(Ordering::Relaxed)),
                        wide: if wide {
                            done.buffer.to_vec()
                        } else {
                            Vec::new()
                        },
                    };
                    ep.submit(done.buffer);
                    let samples = block.iq.len() as u64 / 2;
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

    /// TX VGA gain, 0-47 dB (coarser steps on the board). Low keeps the output clean.
    pub fn set_tx_gain(&self, db: u32) -> Result<(), String> {
        self.gain_request(SET_TXVGA_GAIN, db.min(47) as u16)
    }

    /// Transmits narrow-band FM at `freq_hz`. `fill` is called on a background thread to
    /// provide each block of interleaved signed-8-bit I/Q (it must fill the whole slice);
    /// dropping the returned [`TxStream`] stops the transmitter. The board is half duplex,
    /// so any receive stream must be stopped first.
    ///
    /// Only the on-board amplifier chain is used (the extra RF amp stays off). Meant for a
    /// 50 Ω dummy load; transmitting needs the right authorisation and a legal frequency.
    pub fn start_tx(
        &mut self,
        freq_hz: u32,
        rate: u32,
        tx_gain_db: u32,
        mut fill: impl FnMut(&mut [u8]) + Send + 'static,
    ) -> Result<TxStream, String> {
        // Board exactly on the frequency, baseband at DC (no receive offset trick).
        self.rate = rate;
        self.view = rate;
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&rate.to_le_bytes());
        data[4..].copy_from_slice(&1u32.to_le_bytes());
        self.out(SAMPLE_RATE_SET, 0, 0, &data)?;
        let bw = 1_750_000u32;
        self.out(
            BASEBAND_FILTER_SET,
            (bw & 0xffff) as u16,
            (bw >> 16) as u16,
            &[],
        )?;
        let lo = board_freq(freq_hz, 0, self.ppm).ok_or("HackRF 1 MHz altına inemez")?;
        let mut f = [0u8; 8];
        f[..4].copy_from_slice(&((lo / 1_000_000) as u32).to_le_bytes());
        f[4..].copy_from_slice(&((lo % 1_000_000) as u32).to_le_bytes());
        self.out(SET_FREQ, 0, 0, &f)?;
        self.center = freq_hz;
        self.view_center = freq_hz;
        self.out(AMP_ENABLE, 0, 0, &[])?;
        self.out(ANTENNA_ENABLE, 0, 0, &[])?;
        self.set_tx_gain(tx_gain_db)?;

        let mut ep = self
            .usb
            .endpoint::<Bulk, Out>(TX_ENDPOINT)
            .map_err(|e| format!("HackRF TX: {e}"))?;
        self.out(SET_TRANSCEIVER_MODE, MODE_TRANSMIT, 0, &[])?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let iface = self.usb.clone();
        // ~20 ms of I/Q per block (two bytes a sample at the board rate).
        let chunk = (rate as usize / 50) * 2;
        let handle = std::thread::Builder::new()
            .name("hackrf-tx".into())
            .spawn(move || {
                let mut scratch = vec![0u8; chunk];
                for _ in 0..TRANSFERS {
                    fill(&mut scratch);
                    let mut b = ep.allocate(chunk);
                    b.extend_from_slice(&scratch);
                    ep.submit(b);
                }
                while !stopped.load(Ordering::Relaxed) {
                    let Some(done) = ep.wait_next_complete(Duration::from_millis(200)) else {
                        continue;
                    };
                    if done.status.is_err() {
                        break;
                    }
                    let mut b = done.buffer;
                    b.clear();
                    fill(&mut scratch);
                    b.extend_from_slice(&scratch);
                    ep.submit(b);
                }
                ep.cancel_all();
                while ep.pending() > 0 && ep.wait_next_complete(TIMEOUT).is_some() {}
                // Stop transmitting the moment the button is let go.
                let c = ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request: SET_TRANSCEIVER_MODE,
                    value: MODE_OFF,
                    index: 0,
                    data: &[],
                };
                let _ = iface.control_out(c, TIMEOUT).wait();
            })
            .map_err(|e| e.to_string())?;
        Ok(TxStream {
            stop,
            handle: Some(handle),
        })
    }
}

/// Transmitting; dropping it stops the carrier and frees the board.
pub struct TxStream {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for TxStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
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

/// Whether a wide view around `view_center` can stay there for listening to `listen_hz`.
fn stays(view: u32, rate: u32, view_center: u32, listen_hz: u32) -> bool {
    let off = (listen_hz as i64 - view_center as i64).abs();
    view != rate && off >= DC_HZ && off <= view as i64 / 2 - EDGE_HZ
}

/// What to tune the board to for a wanted centre: `below` it, corrected for a clock that
/// runs `ppm` fast (same sign as librtlsdr).
fn board_freq(center: u32, below: u32, ppm: i32) -> Option<u64> {
    let lo = (center as f64 - below as f64) / (1.0 + ppm as f64 * 1e-6);
    (lo >= 1e6).then(|| lo.round() as u64)
}

/// Low-pass filter that keeps every `factor`-th output, on split I and Q.
struct Decimator {
    taps: Vec<f32>,
    factor: usize,
    re: Vec<f32>,
    im: Vec<f32>,
}

impl Decimator {
    /// `taps.len()` must be a multiple of 8.
    fn new(taps: Vec<f32>, factor: usize) -> Self {
        assert!(taps.len() % 8 == 0);
        let hist = vec![0.0; taps.len() - 1];
        Self {
            taps,
            factor,
            re: hist.clone(),
            im: hist,
        }
    }

    /// Filters what was appended to `re` and `im` into `out` as unsigned 8-bit I/Q.
    fn run(&mut self, out: &mut Vec<u8>) {
        let n = self.taps.len();
        let mut s = 0;
        while s + n <= self.re.len() {
            // Saturating casts: +127.5 is the format's zero, +0.5 rounds.
            out.push((dot(&self.re[s..s + n], &self.taps) + 128.0) as u8);
            out.push((dot(&self.im[s..s + n], &self.taps) + 128.0) as u8);
            s += self.factor;
        }
        self.re.drain(..s);
        self.im.drain(..s);
    }
}

/// Eight running sums, so the compiler can use vector instructions.
fn dot(x: &[f32], taps: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    for (x, t) in x.chunks_exact(8).zip(taps.chunks_exact(8)) {
        for k in 0..8 {
            acc[k] += x[k] * t[k];
        }
    }
    acc.iter().sum()
}

/// Samples mixed with one precomputed run of the oscillator.
const MIX: usize = 64;

/// Board samples (signed 8-bit I/Q) to the app's format: shift the wanted centre to
/// zero, low-pass, keep every `factor`-th sample.
struct Downsampler {
    fir: Decimator,
    /// `None`: shift down by a quarter of the board's rate, which needs no oscillator.
    mixer: Option<Mixer>,
}

struct Mixer {
    board_rate: f64,
    shift_hz: i32,
    /// The oscillator over [`MIX`] samples, starting at phase zero.
    run: Vec<Complex32>,
    /// Turns (0..1) at the next sample.
    phase: f64,
}

impl Mixer {
    fn new(board_rate: u32) -> Self {
        Self {
            board_rate: board_rate as f64,
            shift_hz: 0,
            run: vec![Complex32::new(1.0, 0.0); MIX],
            phase: 0.0,
        }
    }

    fn set_shift(&mut self, hz: i32) {
        if hz == self.shift_hz {
            return;
        }
        self.shift_hz = hz;
        for (i, r) in self.run.iter_mut().enumerate() {
            *r = turn(-(hz as f64) * i as f64 / self.board_rate);
        }
    }
}

/// e^(j 2 pi t)
fn turn(t: f64) -> Complex32 {
    let a = std::f64::consts::TAU * t.rem_euclid(1.0);
    Complex32::new(a.cos() as f32, a.sin() as f32)
}

impl Downsampler {
    /// `factor`: board samples per output sample. `wide`: the wanted centre is anywhere
    /// in the board's band instead of a quarter of its rate up.
    fn new(rate: u32, factor: usize, wide: bool) -> Self {
        let taps = lowpass(20 * factor, 0.5 / factor as f32);
        Self {
            fir: Decimator::new(taps, factor),
            mixer: wide.then(|| Mixer::new(rate * factor as u32)),
        }
    }

    /// `raw` holds whole groups of four samples (USB packets are 512 bytes), so the
    /// rotation 1, -j, -1, j starts over with every call. `shift_hz` is where the wanted
    /// centre is, seen from the board's; used in wide mode only.
    fn process(&mut self, raw: &[u8], shift_hz: i32) -> Vec<u8> {
        let (re, im) = (&mut self.fir.re, &mut self.fir.im);
        let v = |b: u8| b as i8 as f32;
        match &mut self.mixer {
            None => {
                for g in raw.chunks_exact(8) {
                    re.extend([v(g[0]), v(g[3]), -v(g[4]), -v(g[7])]);
                    im.extend([v(g[1]), -v(g[2]), -v(g[5]), v(g[6])]);
                }
            }
            Some(m) => {
                m.set_shift(shift_hz);
                let step = -(m.shift_hz as f64) * MIX as f64 / m.board_rate;
                for g in raw.chunks_exact(2 * MIX) {
                    let start = turn(m.phase);
                    m.phase = (m.phase + step).rem_euclid(1.0);
                    let (mut r, mut i) = ([0f32; MIX], [0f32; MIX]);
                    for k in 0..MIX {
                        let o = m.run[k];
                        let (or, oi) = (
                            o.re * start.re - o.im * start.im,
                            o.re * start.im + o.im * start.re,
                        );
                        let (x, y) = (v(g[2 * k]), v(g[2 * k + 1]));
                        r[k] = x * or - y * oi;
                        i[k] = x * oi + y * or;
                    }
                    re.extend_from_slice(&r);
                    im.extend_from_slice(&i);
                }
            }
        }
        let mut out = Vec::with_capacity(raw.len() / self.fir.factor + 2);
        self.fir.run(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// Board samples of a tone `hz` away from the board's own centre.
    fn tone(hz: f64, amp: f64, n: usize) -> Vec<u8> {
        tone_at(9.6e6, hz, amp, n)
    }

    fn tone_at(rate: f64, hz: f64, amp: f64, n: usize) -> Vec<u8> {
        (0..n)
            .flat_map(|i| {
                let p = TAU * hz * i as f64 / rate;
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
        let mut d = Downsampler::new(2_400_000, 4, false);
        // In blocks, as from USB.
        raw.chunks(16384).flat_map(|b| d.process(b, 0)).collect()
    }

    #[test]
    fn a_quarter_of_the_samples_come_out() {
        for (factor, wide) in [(4, false), (4, true), (8, true)] {
            let mut d = Downsampler::new(2_400_000, factor, wide);
            let raw = vec![0; 65_536 * factor];
            d.process(&raw, 0);
            assert_eq!(d.process(&raw, 0).len(), 65_536);
        }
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
    fn wide_view_cuts_out_the_listened_part() {
        // A station 5.3 MHz below the board's centre, output centred 0.25 MHz above it.
        let raw = tone_at(19.2e6, -5.3e6, 100.0, 262_144);
        let mut d = Downsampler::new(2_400_000, 8, true);
        let out: Vec<u8> = raw
            .chunks(32_768)
            .flat_map(|b| d.process(b, -5_050_000))
            .collect();
        assert!(level(&out, -250e3) > 90.0);
        // Its neighbours 1.6 MHz further on and the DC spike are not in there.
        for hz in [-6.65e6, 0.0] {
            let raw = tone_at(19.2e6, hz, 100.0, 262_144);
            let mut d = Downsampler::new(2_400_000, 8, true);
            let out = d.process(&raw, -5_050_000);
            let e: f64 = out[400..].iter().map(|&b| (b as f64 - 127.5).powi(2)).sum();
            assert!((e / out.len() as f64).sqrt() < 1.0, "{hz}");
        }
    }

    #[test]
    fn wide_view_moves_only_when_it_has_to() {
        let v = |listen| stays(19_200_000, 2_400_000, 440_000_000, listen);
        assert!(v(433_500_000) && v(449_000_000));
        assert!(!v(449_500_000)); // too close to the edge
        assert!(!v(440_050_000)); // on the DC spike
        assert!(!stays(2_400_000, 2_400_000, 440_000_000, 440_500_000)); // not wide
    }

    #[test]
    fn keeps_up_with_the_board() {
        for (factor, wide) in [(4, false), (4, true), (8, true)] {
            let n = 32_768 * factor; // 13.65 ms
            let raw = tone(2.5e6, 60.0, n);
            let mut d = Downsampler::new(2_400_000, factor, wide);
            let t = std::time::Instant::now();
            for _ in 0..20 {
                d.process(&raw, 1_234_567);
            }
            let load = t.elapsed().as_secs_f64() / (20.0 * 32_768.0 / 2.4e6);
            println!(
                "load x{factor} wide {wide}: {:.0}% of one core",
                load * 100.0
            );
            assert!(load < 0.8, "{load}");
        }
    }
}
