//! SDR receivers: RTL-SDR (safe wrapper around librtlsdr) and HackRF One.

mod ffi;
pub mod hackrf;

use hackrf::HackRf;

use serde::Serialize;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub index: u32,
    pub name: String,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
}

/// HackRF boards are numbered from here, so plugging in an RTL-SDR does not renumber them.
const HACKRF_INDEX: u32 = 100;

/// Every connected receiver, RTL-SDRs first.
pub fn list_devices() -> Vec<DeviceInfo> {
    let mut all = list_rtlsdr();
    all.extend(hackrf::list(HACKRF_INDEX));
    all
}

/// Finds the same receiver again after it was unplugged.
#[derive(Clone)]
pub enum DeviceId {
    Rtl(u32),
    /// Serial number.
    HackRf(String),
    #[cfg(test)]
    Fake(fake::Fake),
}

impl DeviceId {
    pub fn open(&self) -> Result<Radio, String> {
        match self {
            Self::Rtl(i) => Ok(Radio::Rtl(RtlSdr::open(*i)?, *i)),
            Self::HackRf(s) => Ok(Radio::HackRf(HackRf::open_serial(s)?)),
            #[cfg(test)]
            Self::Fake(f) => f.open(),
        }
    }
}

/// An open receiver of any kind. All deliver interleaved unsigned 8-bit I/Q.
pub enum Radio {
    Rtl(RtlSdr, u32),
    HackRf(HackRf),
    #[cfg(test)]
    Fake(fake::Fake),
}

/// Runs the same call on whichever receiver it is.
macro_rules! each {
    ($radio:expr, $d:ident => $call:expr, fake => $fake:expr) => {
        match $radio {
            Radio::Rtl($d, _) => $call,
            Radio::HackRf($d) => $call,
            #[cfg(test)]
            Radio::Fake(_) => $fake,
        }
    };
}

impl Radio {
    /// `index` as given by [`list_devices`].
    pub fn open(index: u32) -> Result<Self, String> {
        match index.checked_sub(HACKRF_INDEX) {
            Some(n) => Ok(Self::HackRf(HackRf::open_nth(n as usize)?)),
            None => DeviceId::Rtl(index).open(),
        }
    }

    /// The receiver numbered by the environment variable `SDR_DEVICE`, else the first one.
    pub fn open_default() -> Result<Self, String> {
        let index = match std::env::var("SDR_DEVICE") {
            Ok(i) => i.parse().map_err(|_| "SDR_DEVICE is not a number")?,
            Err(_) => list_devices().first().ok_or("no receiver found")?.index,
        };
        Self::open(index)
    }

    pub fn id(&self) -> DeviceId {
        match self {
            Self::Rtl(_, i) => DeviceId::Rtl(*i),
            Self::HackRf(h) => DeviceId::HackRf(h.serial().into()),
            #[cfg(test)]
            Self::Fake(f) => DeviceId::Fake(f.clone()),
        }
    }

    pub fn tuner_name(&self) -> &'static str {
        match self {
            Self::Rtl(d, _) => d.tuner_name(),
            Self::HackRf(_) => "HackRF",
            #[cfg(test)]
            Self::Fake(_) => "fake",
        }
    }

    /// Supported gains in tenths of a dB.
    pub fn tuner_gains(&self) -> Vec<i32> {
        match self {
            Self::Rtl(d, _) => d.tuner_gains(),
            Self::HackRf(_) => HackRf::gains(),
            #[cfg(test)]
            Self::Fake(_) => vec![0, 100, 200],
        }
    }

    /// Clocks inside the receiver whose harmonics show up as carriers that are not there.
    pub fn clocks(&self) -> Vec<u32> {
        match self {
            // Reference, and half the slowest sample rate of the converter.
            Self::HackRf(d) => vec![10_000_000, 2 * d.sample_rate()],
            _ => Vec::new(),
        }
    }

    /// Restarts the receiver as if it was unplugged, to test that reception resumes.
    pub fn reset(&self) -> Result<(), String> {
        match self {
            Self::HackRf(d) => d.reset(),
            _ => Err("only a HackRF can be restarted".into()),
        }
    }

    /// Where automatic gain starts, tenths of a dB.
    pub fn start_gain(&self) -> i32 {
        match self {
            Self::HackRf(_) => 560,
            _ => 300,
        }
    }

    pub fn set_sample_rate(&mut self, rate: u32) -> Result<(), String> {
        each!(self, d => d.set_sample_rate(rate), fake => Ok(()))
    }

    pub fn sample_rate(&self) -> u32 {
        each!(self, d => d.sample_rate(), fake => 2_400_000)
    }

    /// Moves the output to `hz`, where `listen_hz` is what is listened to. A wide view
    /// stays where it is if that is inside.
    pub fn set_center_freq(&mut self, hz: u32, listen_hz: u32) -> Result<(), String> {
        match self {
            Self::HackRf(d) => d.set_center_freq(hz, listen_hz),
            _ => self.tune(hz),
        }
    }

    /// Widths of the view on offer, narrowest (the sample rate) first.
    pub fn views(&self) -> Vec<u32> {
        match self {
            Self::HackRf(d) => d.views(),
            _ => vec![self.sample_rate()],
        }
    }

    /// Takes effect with the next [`start_stream`](Self::start_stream); tune afterwards.
    pub fn set_view(&mut self, width: u32) -> Result<(), String> {
        match self {
            Self::HackRf(d) => d.set_view(width),
            _ => Ok(()),
        }
    }

    /// (centre, width) of the view: what a [`Block`] shows.
    pub fn view(&self) -> (u32, u32) {
        match self {
            Self::HackRf(d) => d.view(),
            _ => (self.center_freq(), self.sample_rate()),
        }
    }

    /// Puts both the output and the view at `hz`.
    pub fn tune(&mut self, hz: u32) -> Result<(), String> {
        match self {
            Self::Rtl(d, _) => d.set_center_freq(hz),
            Self::HackRf(d) => d.tune(hz),
            #[cfg(test)]
            Self::Fake(f) => f.tune(hz),
        }
    }

    pub fn center_freq(&self) -> u32 {
        match self {
            Self::Rtl(d, _) => d.center_freq(),
            Self::HackRf(d) => d.center_freq(),
            #[cfg(test)]
            Self::Fake(f) => f.tuned(),
        }
    }

    pub fn set_ppm(&mut self, ppm: i32) -> Result<(), String> {
        each!(self, d => d.set_ppm(ppm), fake => Ok(()))
    }

    /// Manual gain in tenths of a dB.
    pub fn set_gain(&mut self, tenths: i32) -> Result<(), String> {
        match self {
            Self::Rtl(d, _) => d.set_gain(Some(tenths)),
            Self::HackRf(d) => d.set_gain(tenths),
            #[cfg(test)]
            Self::Fake(f) => {
                f.0.lock().unwrap().gain = tenths;
                Ok(())
            }
        }
    }

    /// Starts streaming blocks of `buf_len` bytes (a multiple of 512). `queue` is the
    /// number of blocks buffered between the USB thread and the consumer. The stream
    /// must be dropped before the radio.
    pub fn start_stream(&mut self, buf_len: u32, queue: usize) -> Result<IqStream, String> {
        match self {
            Self::Rtl(d, _) => d.start_stream(32, buf_len, queue),
            Self::HackRf(d) => d.start_stream(buf_len, queue),
            #[cfg(test)]
            Self::Fake(f) => f.start_stream(buf_len),
        }
    }
}

fn list_rtlsdr() -> Vec<DeviceInfo> {
    let count = unsafe { ffi::rtlsdr_get_device_count() };
    (0..count)
        .map(|index| {
            let name = unsafe { cstr(ffi::rtlsdr_get_device_name(index)) };
            let mut m = [0 as c_char; 256];
            let mut p = [0 as c_char; 256];
            let mut s = [0 as c_char; 256];
            let ok = unsafe {
                ffi::rtlsdr_get_device_usb_strings(
                    index,
                    m.as_mut_ptr(),
                    p.as_mut_ptr(),
                    s.as_mut_ptr(),
                )
            } == 0;
            let (manufacturer, product, serial) = if ok {
                unsafe { (cstr(m.as_ptr()), cstr(p.as_ptr()), cstr(s.as_ptr())) }
            } else {
                Default::default()
            };
            DeviceInfo {
                index,
                name,
                manufacturer,
                product,
                serial,
            }
        })
        .collect()
}

unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

fn check(op: &str, rc: c_int) -> Result<(), String> {
    if rc < 0 {
        Err(format!("{op} failed (rc={rc})"))
    } else {
        Ok(())
    }
}

/// An open RTL-SDR device. Closed on drop.
pub struct RtlSdr {
    dev: ffi::rtlsdr_dev_t,
}

// The handle is only ever used from one thread at a time (moved into the reader thread).
unsafe impl Send for RtlSdr {}

impl RtlSdr {
    pub fn open(index: u32) -> Result<Self, String> {
        let mut dev: ffi::rtlsdr_dev_t = std::ptr::null_mut();
        let rc = unsafe { ffi::rtlsdr_open(&mut dev, index) };
        if rc < 0 || dev.is_null() {
            return Err(format!(
                "cannot open device {index} (rc={rc}); is it in use by another program, and is the WinUSB driver installed?"
            ));
        }
        Ok(Self { dev })
    }

    pub fn tuner_name(&self) -> &'static str {
        match unsafe { ffi::rtlsdr_get_tuner_type(self.dev) } {
            1 => "E4000",
            2 => "FC0012",
            3 => "FC0013",
            4 => "FC2580",
            5 => "R820T",
            6 => "R828D",
            _ => "unknown",
        }
    }

    /// Supported tuner gains in tenths of a dB.
    pub fn tuner_gains(&self) -> Vec<i32> {
        let n = unsafe { ffi::rtlsdr_get_tuner_gains(self.dev, std::ptr::null_mut()) };
        if n <= 0 {
            return Vec::new();
        }
        let mut gains = vec![0 as c_int; n as usize];
        unsafe { ffi::rtlsdr_get_tuner_gains(self.dev, gains.as_mut_ptr()) };
        gains
    }

    pub fn set_sample_rate(&mut self, rate: u32) -> Result<(), String> {
        check("set_sample_rate", unsafe {
            ffi::rtlsdr_set_sample_rate(self.dev, rate)
        })
    }

    pub fn sample_rate(&self) -> u32 {
        unsafe { ffi::rtlsdr_get_sample_rate(self.dev) }
    }

    pub fn set_center_freq(&mut self, hz: u32) -> Result<(), String> {
        check("set_center_freq", unsafe {
            ffi::rtlsdr_set_center_freq(self.dev, hz)
        })
    }

    pub fn center_freq(&self) -> u32 {
        unsafe { ffi::rtlsdr_get_center_freq(self.dev) }
    }

    pub fn set_ppm(&mut self, ppm: i32) -> Result<(), String> {
        let rc = unsafe { ffi::rtlsdr_set_freq_correction(self.dev, ppm) };
        // -2 means "already set to this value".
        if rc == -2 {
            return Ok(());
        }
        check("set_freq_correction", rc)
    }

    /// `None` = automatic gain; `Some(g)` = manual gain in tenths of a dB.
    pub fn set_gain(&mut self, gain: Option<i32>) -> Result<(), String> {
        match gain {
            None => {
                // Tuner AGC only. The RTL2832's digital AGC stays off: it rescales the
                // samples continuously, which pumps levels and hurts digital decoding.
                check("set_agc_mode", unsafe {
                    ffi::rtlsdr_set_agc_mode(self.dev, 0)
                })?;
                check("set_tuner_gain_mode", unsafe {
                    ffi::rtlsdr_set_tuner_gain_mode(self.dev, 0)
                })
            }
            Some(g) => {
                check("set_agc_mode", unsafe {
                    ffi::rtlsdr_set_agc_mode(self.dev, 0)
                })?;
                check("set_tuner_gain_mode", unsafe {
                    ffi::rtlsdr_set_tuner_gain_mode(self.dev, 1)
                })?;
                check("set_tuner_gain", unsafe {
                    ffi::rtlsdr_set_tuner_gain(self.dev, g)
                })
            }
        }
    }

    pub fn set_bias_tee(&mut self, on: bool) -> Result<(), String> {
        check("set_bias_tee", unsafe {
            ffi::rtlsdr_set_bias_tee(self.dev, on as c_int)
        })
    }

    pub fn reset_buffer(&mut self) -> Result<(), String> {
        check("reset_buffer", unsafe {
            ffi::rtlsdr_reset_buffer(self.dev)
        })
    }

    /// Blocking read of interleaved unsigned 8-bit I/Q. `buf.len()` must be a multiple of 512.
    pub fn read_sync(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let mut n: c_int = 0;
        let rc = unsafe {
            ffi::rtlsdr_read_sync(
                self.dev,
                buf.as_mut_ptr().cast(),
                buf.len() as c_int,
                &mut n,
            )
        };
        check("read_sync", rc)?;
        Ok(n as usize)
    }
}

/// Raw device pointer shared with the streaming thread. librtlsdr allows control
/// calls (tuning, gain) from one thread while another runs `read_async`.
#[derive(Clone, Copy)]
struct DevPtr(ffi::rtlsdr_dev_t);
unsafe impl Send for DevPtr {}

/// What arrived in about 14 ms.
pub struct Block {
    /// Interleaved unsigned 8-bit I/Q at the sample rate.
    pub iq: Vec<u8>,
    /// Wide view: the whole of it, interleaved *signed* 8-bit I/Q. Else empty.
    pub wide: Vec<u8>,
}

struct AsyncCtx {
    tx: SyncSender<Block>,
    dropped: Arc<AtomicU64>,
}

unsafe extern "C" fn on_async_block(buf: *mut u8, len: u32, ctx: *mut c_void) {
    let ctx = &*(ctx as *const AsyncCtx);
    let data = Block {
        iq: std::slice::from_raw_parts(buf, len as usize).to_vec(),
        wide: Vec::new(),
    };
    if ctx.tx.try_send(data).is_err() {
        // Consumer fell behind: count it instead of stalling the USB transfers.
        ctx.dropped.fetch_add(len as u64 / 2, Ordering::Relaxed);
    }
}

/// Continuous I/Q stream from a dedicated USB thread (`rtlsdr_read_async`).
///
/// Unlike `read_sync` from the processing thread, the device is serviced with many
/// queued transfers, so short processing pauses never lose samples. Dropping the
/// stream stops it; it must be dropped before the `RtlSdr` it came from.
pub struct IqStream {
    rx: Receiver<Block>,
    dropped: Arc<AtomicU64>,
    /// Set when the blocks are not the converter's own samples.
    level: Option<Arc<AdcLevel>>,
    /// Stops the USB thread when dropped.
    _guard: Box<dyn std::any::Any>,
}

/// (clipped fraction, RMS) at the receiver's converter, for the gain control.
#[derive(Default)]
struct AdcLevel(AtomicU32, AtomicU32);

impl AdcLevel {
    fn set(&self, (clip, rms): (f32, f32)) {
        self.0.store(clip.to_bits(), Ordering::Relaxed);
        self.1.store(rms.to_bits(), Ordering::Relaxed);
    }

    fn get(&self) -> (f32, f32) {
        (
            f32::from_bits(self.0.load(Ordering::Relaxed)),
            f32::from_bits(self.1.load(Ordering::Relaxed)),
        )
    }
}

struct RtlGuard {
    dev: DevPtr,
    handle: Option<JoinHandle<()>>,
}

impl IqStream {
    /// One that has already broken off.
    pub fn ended() -> Self {
        Self {
            rx: mpsc::sync_channel(0).1,
            dropped: Default::default(),
            level: None,
            _guard: Box::new(()),
        }
    }

    /// Next block. `Err(Timeout)` if the device stalls,
    /// `Err(Disconnected)` if streaming ended (e.g. device unplugged).
    pub fn recv(&self, timeout: Duration) -> Result<Block, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Complex samples discarded because the consumer could not keep up.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// (clipped fraction, RMS of full scale) at the converter; `raw` is the block just
    /// received, which is measured itself where it comes straight from the converter.
    pub fn level(&self, raw: &[u8]) -> (f32, f32) {
        match &self.level {
            Some(l) => l.get(),
            None => crate::dsp::agc::measure(raw),
        }
    }
}

impl Drop for RtlGuard {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            // cancel_async is a no-op if read_async has not started yet, so repeat it
            // until the USB thread has actually returned.
            for _ in 0..100 {
                unsafe { ffi::rtlsdr_cancel_async(self.dev.0) };
                if h.is_finished() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = h.join();
        }
    }
}

impl RtlSdr {
    /// Starts streaming. `buf_len` must be a multiple of 512 bytes; `queue` is the
    /// number of blocks buffered between the USB thread and the consumer.
    pub fn start_stream(
        &mut self,
        buf_num: u32,
        buf_len: u32,
        queue: usize,
    ) -> Result<IqStream, String> {
        self.reset_buffer()?;
        let (tx, rx) = mpsc::sync_channel(queue);
        let dropped = Arc::new(AtomicU64::new(0));
        let ctx = Box::new(AsyncCtx {
            tx,
            dropped: dropped.clone(),
        });
        let dev = DevPtr(self.dev);
        let handle = std::thread::Builder::new()
            .name("rtlsdr-usb".into())
            .spawn(move || {
                let dev = dev;
                let ctx_ptr = Box::into_raw(ctx);
                unsafe {
                    ffi::rtlsdr_read_async(
                        dev.0,
                        Some(on_async_block),
                        ctx_ptr.cast(),
                        buf_num,
                        buf_len,
                    );
                    // Returns after cancel_async or a USB error; dropping ctx closes the
                    // channel so the consumer sees Disconnected.
                    drop(Box::from_raw(ctx_ptr));
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(IqStream {
            rx,
            dropped,
            level: None,
            _guard: Box::new(RtlGuard {
                dev,
                handle: Some(handle),
            }),
        })
    }
}

impl Drop for RtlSdr {
    fn drop(&mut self) {
        unsafe { ffi::rtlsdr_close(self.dev) };
    }
}

/// A receiver that can be "unplugged", for testing the engine.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct State {
        /// Blocks delivered per connection before it breaks.
        pub blocks: usize,
        /// Opening fails this many times.
        pub refuse: usize,
        pub opened: usize,
        pub center: u32,
        pub gain: i32,
        /// Every block; silence if empty.
        pub signal: Vec<u8>,
    }

    #[derive(Clone, Default)]
    pub struct Fake(pub Arc<Mutex<State>>);

    impl Fake {
        pub fn open(&self) -> Result<Radio, String> {
            let mut s = self.0.lock().unwrap();
            if s.refuse > 0 {
                s.refuse -= 1;
                return Err("not there".into());
            }
            s.opened += 1;
            s.center = 0;
            Ok(Radio::Fake(self.clone()))
        }

        pub fn tune(&self, hz: u32) -> Result<(), String> {
            self.0.lock().unwrap().center = hz;
            Ok(())
        }

        pub fn tuned(&self) -> u32 {
            self.0.lock().unwrap().center
        }

        pub fn start_stream(&self, buf_len: u32) -> Result<IqStream, String> {
            let (tx, rx) = mpsc::sync_channel(4);
            let (blocks, mut signal) = {
                let s = self.0.lock().unwrap();
                (s.blocks, s.signal.clone())
            };
            signal.resize(buf_len as usize, 127);
            std::thread::spawn(move || {
                for _ in 0..blocks {
                    if tx
                        .send(Block {
                            iq: signal.clone(),
                            wide: Vec::new(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            Ok(IqStream {
                rx,
                dropped: Default::default(),
                level: None,
                _guard: Box::new(()),
            })
        }
    }
}
