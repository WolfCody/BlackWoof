//! ULTRA HD output (the Professional sound mode): everything about it that can be decided and
//! tested without a phone.
//!
//! `aaudio.rs` only opens streams and forwards the real-time callback. Here is the rest:
//!
//! * `ring`: a lock-free ring of f64 between the engine thread (decoder, equalizer, gain) and
//!   the audio callback. Full signed 32-bit PCM precision survives until the final PCM write.
//! * `Feeder::fill_*`: the whole job of the audio callback. Take samples from the ring, write
//!   them in the format of the stream, write silence when the ring is empty. No allocation, no
//!   lock, no system call, no logging.
//! * `negotiate`: try the source rate and exclusive mode first. Bit-perfect transport also
//!   requires enough output precision; otherwise resampling or a narrower format is playback,
//!   not bit-perfect.
//! * `Resample`: rubato's windowed-sinc resampler (adaptive BlackmanHarris2, f64), used only
//!   when the device's rate differs from the file's.
//! * `UltraSink`: the `Sink` that joins them over a `Device` (the Android stream, or a fake one
//!   in the tests).
//!
//! The engine decodes ahead by `FILL_MS` only: an equalizer or volume change is heard that long
//! after it is made, and the position that is saved on pause accounts for it (`queued_frames`).
//!
//! 16-, 24- and 32-bit integer PCM remains exact in the f64 signal path when DSP is bypassed.
//! I32 output preserves all 32 source bits; I24 and I16 are explicit down-conversions, while
//! F32 carries at most 24 significant bits. The actual output format is checked after opening.

use std::os::raw::c_void;
use std::slice;
use std::sync::{Arc, atomic::{AtomicU8, Ordering}};
use std::thread;
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::audio_engine::{f64_to_i16, Sink};
use crate::decoder::{StreamInfo, MAX_RATE, MIN_RATE};
use crate::error::{Error, ErrorKind};

/// How far ahead of the speaker the engine decodes, in milliseconds.
pub const FILL_MS: usize = 500;
/// Reserve real PCM before starting/resuming a callback stream. Music playback does not
/// need game-like startup latency; the existing 500 ms steady-state limit is unchanged.
const PRIME_MS: usize = 200;
const EDGE_MS: usize = 5;
/// Ring capacity in frames is based on the actual device grant, not the source rate.
fn fill_frames(rate: u32) -> usize { (rate as usize * FILL_MS / 1000).max(1) }
/// The callback converts in pieces of at most this many frames (its scratch buffer).
const SCRATCH_FRAMES: usize = 4096;
/// Input frames per resampler call.
const RESAMPLE_CHUNK: usize = 1024;
// The consumer runs on a real-time thread. Never signal a mutex or syscall from it.
// Sleep on the producer only, bounded by both the queued audio and control latency.
const MAX_REFILL_WAIT: Duration = Duration::from_millis(40);

fn refill_wait(frames: usize, rate: u32) -> Duration {
    Duration::from_micros((frames as u64 * 500_000 / u64::from(rate)).max(1_000))
        .min(MAX_REFILL_WAIT)
}
/// `write` waits this long for room before it reports "no progress" (like a blocking write with
/// a timeout). The engine counts consecutive no-progress writes to detect a stuck output, so
/// "no progress" must mean stuck, not merely busy: a large FLAC packet, once converted, takes
/// longer than a few engine sleeps to drain into the ring.
const WRITE_WAIT: Duration = Duration::from_millis(50);
/// Longest wait for the tail of the buffer to play out at the end of a track.
const DRAIN_MAX_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutFormat {
    F32,
    I32,
    /// Three bytes per sample, little endian, packed.
    I24,
    I16,
}

impl OutFormat {
    /// Number of meaningful PCM bits the output representation can carry.
    pub fn precision_bits(self) -> u32 {
        match self {
            OutFormat::F32 => 24, // binary32 has 24 bits of significand precision
            OutFormat::I32 => 32,
            OutFormat::I24 => 24,
            OutFormat::I16 => 16,
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            OutFormat::F32 | OutFormat::I32 => 4,
            OutFormat::I24 => 3,
            OutFormat::I16 => 2,
        }
    }
}

// ---- conversions: f64 (-1.0..1.0) to the stream's format --------------------------------

/// Left-aligned in 32 bits. Exact for 16- and 24-bit audio; +1.0 saturates to the maximum.
pub fn to_i32(dst: &mut [i32], src: &[f64]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*s * 2_147_483_648.0).round() as i32;
    }
}

/// Packed 24 bits, little endian. `dst` holds three bytes per sample.
pub fn to_i24(dst: &mut [u8], src: &[f64]) {
    for (d, s) in dst.chunks_exact_mut(3).zip(src) {
        let v = ((*s * 8_388_608.0).round() as i32).clamp(-8_388_608, 8_388_607);
        d.copy_from_slice(&v.to_le_bytes()[..3]);
    }
}

pub fn to_i16(dst: &mut [i16], src: &[f64]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = f64_to_i16(*s);
    }
}

// ---- the ring ------------------------------------------------------------------------------

/// The engine's end of the ring.
pub struct Pipe {
    producer: Producer<f64>,
    capacity: usize,
    channels: usize,
}

/// The audio callback's end of the ring. Lives inside the callback while a stream runs.
pub struct Feeder {
    consumer: Consumer<f64>,
    format: OutFormat,
    channels: usize,
    scratch: Vec<f64>,
    edge: Option<Edge>,
}

/// One-way stop signal shared by the playback worker and real-time callback.
/// 0 = playing, 1 = fade requested, 2 = a subsequent callback has seen silence.
pub struct EdgeSignal(AtomicU8);

impl EdgeSignal {
    pub fn request_stop(&self) { self.0.store(1, Ordering::Release); }
    pub fn silent(&self) -> bool { self.0.load(Ordering::Acquire) == 2 }
}

struct Edge {
    signal: Arc<EdgeSignal>,
    frames: usize,
    position: usize,
}

impl Edge {
    fn apply(&mut self, samples: &mut [f64], channels: usize) {
        let stopping = self.signal.0.load(Ordering::Acquire) != 0;
        // Steady playback is untouched: no multiply, rounding or extra DSP.
        if !stopping && self.position == self.frames { return; }
        for frame in samples.chunks_exact_mut(channels) {
            if stopping {
                self.position = self.position.saturating_sub(1);
            }
            let gain = self.position as f64 / self.frames as f64;
            if self.position == 0 {
                frame.fill(0.0);
            } else if self.position != self.frames {
                for sample in frame { *sample *= gain; }
            }
            if !stopping {
                self.position = (self.position + 1).min(self.frames);
            }
        }
    }
}

/// A ring for `capacity_frames` frames of `channels` samples.
pub fn ring(capacity_frames: usize, channels: usize) -> (Pipe, Feeder) {
    let capacity = capacity_frames * channels;
    let (producer, consumer) = RingBuffer::new(capacity);
    (
        Pipe { producer, capacity, channels },
        Feeder { consumer, format: OutFormat::F32, channels: 0, scratch: Vec::new(), edge: None },
    )
}

impl Pipe {
    /// Samples waiting in the ring.
    pub fn level(&self) -> usize {
        self.capacity - self.producer.slots()
    }

    /// Pushes whole frames from `src` while the ring holds less than `limit` samples. Returns
    /// the number of samples taken (a multiple of the channel count, possibly 0).
    pub fn push(&mut self, src: &[f64], limit: usize) -> usize {
        let room = limit.saturating_sub(self.level());
        let n = room.min(src.len());
        let n = n - n % self.channels;
        if n == 0 {
            return 0;
        }
        self.producer.push_partial_slice(&src[..n]).0.len()
    }
}

impl Feeder {
    /// Replace the empty negotiation ring before the stream's first start. The callback
    /// user-data address, format, scratch and edge ramp do not change.
    pub fn prepare_ring(&mut self, frames: usize, channels: usize) -> Pipe {
        let capacity = frames * channels;
        let (producer, consumer) = RingBuffer::new(capacity);
        self.consumer = consumer;
        Pipe { producer, capacity, channels }
    }

    /// Called once the stream's format is known and before it starts (allocates).
    pub fn configure(&mut self, format: OutFormat, channels: usize) {
        self.format = format;
        self.channels = channels;
        self.scratch.clear();
        self.scratch.resize(SCRATCH_FRAMES * channels, 0.0);
        self.edge = None;
    }

    /// Opt-in for the physical Android output: smooth only stream edges, not the music.
    pub fn enable_edges(&mut self, rate: u32) -> Arc<EdgeSignal> {
        let signal = Arc::new(EdgeSignal(AtomicU8::new(0)));
        self.edge = Some(Edge { signal: Arc::clone(&signal), frames: (rate as usize * EDGE_MS / 1000).max(1), position: 0 });
        signal
    }

    /// Moves up to `n` samples from the ring to `scratch[..n]`; the rest is silence. The ring
    /// only ever holds whole frames and `n` is a whole number of frames, so a frame is never
    /// split between two callbacks.
    fn pull(&mut self, n: usize) {
        let got = self.consumer.pop_partial_slice(&mut self.scratch[..n]).0.len();
        self.scratch[got..n].fill(0.0);
        if let Some(edge) = &mut self.edge {
            edge.apply(&mut self.scratch[..got], self.channels);
            // Recover from a real underrun as from startup. Padding with zeroes
            // must never consume the fade before the next real PCM frame.
            if got < n { edge.position = 0; }
        }
    }

    /// Calls `emit(offset, samples)` for consecutive pieces covering `total` samples.
    fn pieces(&mut self, total: usize, mut emit: impl FnMut(usize, &[f64])) {
        // A later callback proves the previous fade buffer has returned to AAudio.
        if let Some(edge) = &self.edge {
            if edge.position == 0 && edge.signal.0.load(Ordering::Acquire) == 1 {
                edge.signal.0.store(2, Ordering::Release);
            }
        }
        let mut done = 0;
        while done < total {
            let n = (total - done).min(self.scratch.len());
            self.pull(n);
            emit(done, &self.scratch[..n]);
            done += n;
        }
    }

    pub fn fill_f32(&mut self, out: &mut [f32]) {
        if self.scratch.is_empty() {
            out.fill(0.0);
            return;
        }
        self.pieces(out.len(), |at, src| {
            for (dst, &sample) in out[at..at + src.len()].iter_mut().zip(src) {
                *dst = sample as f32;
            }
        });
    }

    pub fn fill_i32(&mut self, out: &mut [i32]) {
        if self.scratch.is_empty() {
            out.fill(0);
            return;
        }
        self.pieces(out.len(), |at, src| to_i32(&mut out[at..at + src.len()], src));
    }

    pub fn fill_i16(&mut self, out: &mut [i16]) {
        if self.scratch.is_empty() {
            out.fill(0);
            return;
        }
        self.pieces(out.len(), |at, src| to_i16(&mut out[at..at + src.len()], src));
    }

    /// `out` holds three bytes per sample.
    pub fn fill_i24(&mut self, out: &mut [u8]) {
        if self.scratch.is_empty() {
            out.fill(0);
            return;
        }
        let samples = out.len() / 3;
        self.pieces(samples, |at, src| to_i24(&mut out[at * 3..(at + src.len()) * 3], src));
    }

    /// # Safety
    /// Same buffer contract as `fill_raw`. Never leave stale PCM after a callback panic.
    pub unsafe fn fill_or_silence(&mut self, out: *mut c_void, frames: usize) {
        let bytes = frames * self.channels * self.format.bytes();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.fill_raw(out, frames);
        })).is_err() {
            std::ptr::write_bytes(out.cast::<u8>(), 0, bytes);
        }
    }

    /// The audio callback body.
    ///
    /// # Safety
    /// `out` must point at `frames * channels` samples of the configured format, valid for
    /// writes for the whole call and aligned for that sample type (AAudio guarantees both).
    pub unsafe fn fill_raw(&mut self, out: *mut c_void, frames: usize) {
        let samples = frames * self.channels;
        match self.format {
            OutFormat::F32 => self.fill_f32(slice::from_raw_parts_mut(out as *mut f32, samples)),
            OutFormat::I32 => self.fill_i32(slice::from_raw_parts_mut(out as *mut i32, samples)),
            OutFormat::I16 => self.fill_i16(slice::from_raw_parts_mut(out as *mut i16, samples)),
            OutFormat::I24 => {
                self.fill_i24(slice::from_raw_parts_mut(out as *mut u8, samples * 3))
            }
        }
    }
}

// ---- the device and the choice of stream -----------------------------------------------------

/// What `negotiate` asks the device for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// `None`: whatever rate the device itself runs at.
    pub rate: Option<u32>,
    /// `None`: whatever format the device itself prefers.
    pub format: Option<OutFormat>,
    pub exclusive: bool,
    pub channels: usize,
}

/// What the system really gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Granted {
    pub rate: u32,
    pub format: OutFormat,
    pub exclusive: bool,
}

/// True only when source values can reach AAudio unchanged at the callback input.
/// This does not promise that downstream Android/DAC hardware adds no processing.
/// Physical stream-edge ramps, EQ and ducking are excluded from this transport capability.
/// The Professional decoder and processing chain use f64, so all signed 32-bit PCM fits.
pub fn transport_is_bit_perfect(input: StreamInfo, output: Granted) -> bool {
    let Some(source_bits) = input.bits_per_sample else {
        return false;
    };
    source_bits > 0
        && source_bits <= 32
        && source_bits <= output.format.precision_bits()
        && output.exclusive
        && output.rate == input.sample_rate
}

/// An output stream with a data callback fed from a ring. The Android implementation is in
/// `aaudio.rs`; the tests use a fake.
pub trait Device {
    /// Hands over the callback's end of the ring. Before any `try_open`.
    fn attach(&mut self, feeder: Feeder);
    /// One attempt to open a stream. On success the stream is open but not started, and the
    /// feeder has been configured for what was granted.
    fn try_open(&mut self, request: &Request) -> Option<Granted>;
    /// Install the final ring after negotiation, strictly before the first start.
    fn prepare_ring(&mut self, frames: usize, channels: usize) -> Option<Pipe>;
    /// Closes the stream of the last successful `try_open`; the feeder stays for the next try.
    fn discard(&mut self);
    fn start(&mut self) -> bool;
    fn pause(&mut self) -> bool;
    /// Optional bounded fade before discarding a playing stream (not a normal EOF).
    fn smooth_stop(&mut self) {}
    /// Frames the stream itself holds beyond the ring (its own buffer).
    fn buffered_frames(&self) -> u64;
    /// True once the system has reported the stream as broken (device unplugged).
    fn failed(&self) -> bool;
    /// Closes everything. When it returns no callback is running or will run.
    fn close(&mut self);
}

/// Formats to ask for, in order: 32-bit integer, float, packed 24-bit integer, and finally
/// "whatever the device prefers" (the feeder also handles a 16-bit fallback).
const FORMATS: [Option<OutFormat>; 4] = [
    Some(OutFormat::I32),
    Some(OutFormat::F32),
    Some(OutFormat::I24),
    None,
];

/// Opens the best available stream. Preserve the source rate in exclusive mode first,
/// then prefer native-rate exclusive over native-rate shared. Within each tier, judge the
/// actual granted precision, not the requested format. A device can grant a narrower format
/// than requested; do not settle for it while another request may preserve the source bits.
pub fn negotiate<D: Device + ?Sized>(input: StreamInfo, device: &mut D) -> Option<Granted> {
    let wanted = input.bits_per_sample.filter(|&n| (1..=32).contains(&n)).unwrap_or(32);
    let channels = input.channels as usize;
    for (rate, exclusive) in [(Some(input.sample_rate), true), (None, true), (None, false)] {
        let valid = |g: Granted| {
            (MIN_RATE..=MAX_RATE).contains(&g.rate)
                && (!exclusive || g.exclusive)
                && rate.is_none_or(|r| r == g.rate)
        };
        let mut best: Option<(Request, Granted)> = None;
        for format in FORMATS {
            let request = Request { rate, format, exclusive, channels };
            if let Some(granted) = device.try_open(&request) {
                if valid(granted) {
                    if granted.format.precision_bits() >= wanted {
                        return Some(granted);
                    }
                    if best.is_none_or(|(_, previous)| {
                        granted.format.precision_bits() > previous.format.precision_bits()
                    }) {
                        best = Some((request, granted));
                    }
                }
                device.discard();
            }
        }
        // A lower-precision stream in this tier is still preferable to losing the source
        // rate or exclusivity. Reopen the best observed request and validate the new grant.
        if let Some((request, _)) = best {
            if let Some(granted) = device.try_open(&request) {
                if valid(granted) {
                    return Some(granted);
                }
                device.discard();
            }
        }
    }
    None
}

// ---- resampling --------------------------------------------------------------------------

/// Preserve transition width in Hz as the decimation ratio increases. The automatic
/// cutoff must use the filter length expressed at the *lower* rate. Rubato applies
/// the rate ratio itself. Keep the kernel and phase table bounded for unusual rates.
fn sinc_parameters(rate_in: u32, rate_out: u32) -> SincInterpolationParameters {
    let (mut a, mut b) = (rate_in, rate_out);
    while b != 0 { (a, b) = (b, a % b); }
    let phases = (rate_out / a) as usize;
    let ratio = (rate_in as f64 / rate_out as f64).max(1.0);
    // 44.1 kHz needs a narrower transition between 20 kHz and Nyquist than 48 kHz.
    let base = if rate_out >= 48_000 { 160.0 } else { 240.0 };
    let taps = ((base * ratio).ceil() as usize).next_multiple_of(8).clamp(256, 2048);
    let effective = (taps as f64 / ratio).floor() as usize;
    let window = WindowFunction::BlackmanHarris2;
    let cutoff = rubato::calculate_cutoff::<f32>(effective, window);
    let params = SincInterpolationParameters::new(taps, window).f_cutoff(cutoff);
    // For a fixed rational rate, every output position falls exactly on one of
    // these polyphase sinc kernels (e.g. 160 phases at 44.1 -> 48, one at 192 -> 48).
    // Nearest selects the kernel, never a nearest PCM sample.
    if phases <= 256 && taps * phases <= 196_608 {
        params.oversampling_factor(phases).interpolation(SincInterpolationType::Nearest)
    } else {
        let factor = (196_608 / taps).min(256);
        params.oversampling_factor(factor).interpolation(SincInterpolationType::Cubic)
    }
}

/// Sample-rate conversion in f64. Streaming: feed chunks of any size with
/// `process`, finish with `flush`. The filter's delay is removed, so the output starts and ends
/// where the input does.
pub struct Resample {
    inner: Async<f64>,
    channels: usize,
    rate_in: u64,
    rate_out: u64,
    /// Interleaved input not yet processed.
    pending: Vec<f64>,
    /// rubato's interleaved output for one call.
    out64: Vec<f64>,
    /// Output frames of filter delay still to drop.
    skip: usize,
    total_in: u64,
    total_out: u64,
}

fn internal() -> Error {
    Error::new(ErrorKind::Internal)
}

impl Resample {
    pub fn new(rate_in: u32, rate_out: u32, channels: usize) -> Result<Resample, Error> {
        if !(MIN_RATE..=MAX_RATE).contains(&rate_in) || !(MIN_RATE..=MAX_RATE).contains(&rate_out)
            || !(1..=2).contains(&channels) {
            return Err(Error::new(ErrorKind::Unsupported));
        }
        let ratio = f64::from(rate_out) / f64::from(rate_in);
        let parameters = sinc_parameters(rate_in, rate_out);
        let inner = Async::<f64>::new_sinc(
            ratio,
            1.0,
            &parameters,
            RESAMPLE_CHUNK,
            channels,
            FixedAsync::Input,
        )
        .map_err(|_| internal())?;
        let skip = inner.output_delay();
        let out64 = vec![0.0; inner.output_frames_max() * channels];
        Ok(Resample {
            inner,
            channels,
            rate_in: u64::from(rate_in),
            rate_out: u64::from(rate_out),
            pending: Vec::with_capacity(RESAMPLE_CHUNK * channels),
            out64,
            skip,
            total_in: 0,
            total_out: 0,
        })
    }

    /// Converts `input` (interleaved, whole frames) and appends the result to `out`.
    pub fn process(&mut self, input: &[f64], out: &mut Vec<f64>) -> Result<(), Error> {
        if !input.len().is_multiple_of(self.channels) {
            return Err(internal());
        }
        self.total_in += (input.len() / self.channels) as u64;
        // Stage at most one fixed-input block at a time. Appending an entire
        // decoder packet and draining the front repeatedly moved its remaining
        // samples on every resampler call.
        let mut remaining = input;
        while !remaining.is_empty() {
            let need = RESAMPLE_CHUNK * self.channels;
            let take = (need - self.pending.len()).min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.pending.len() == need {
                self.run_chunk(out, None)?;
            }
        }
        Ok(())
    }

    /// Appends the rest: the unprocessed input and the filter's tail, up to exactly the number
    /// of frames the whole input is worth.
    pub fn flush(&mut self, out: &mut Vec<f64>) -> Result<(), Error> {
        // Whole frames the input is worth, rounded up: exact integer arithmetic.
        let expected = self.total_in.checked_mul(self.rate_out).ok_or_else(internal)?
            .div_ceil(self.rate_in);
        let mut rounds = 0;
        while self.total_out < expected && rounds < 64 {
            let need = RESAMPLE_CHUNK * self.channels;
            if self.pending.len() < need {
                self.pending.resize(need, 0.0); // silence completes the chunk
            }
            self.run_chunk(out, Some(expected))?;
            rounds += 1;
        }
        if self.total_out != expected {
            return Err(internal());
        }
        self.pending.clear();
        Ok(())
    }

    fn run_chunk(&mut self, out: &mut Vec<f64>, limit: Option<u64>) -> Result<(), Error> {
        let ch = self.channels;
        let need = self.inner.input_frames_next();
        let frames_max = self.out64.len() / ch;
        let (used, produced) = {
            let input =
                InterleavedSlice::new(&self.pending[..need * ch], ch, need).map_err(|_| internal())?;
            let mut output = InterleavedSlice::new_mut(&mut self.out64[..], ch, frames_max)
                .map_err(|_| internal())?;
            self.inner.process_into_buffer(&input, &mut output, None).map_err(|_| internal())?
        };
        self.pending.drain(..used * ch);

        let dropped = self.skip.min(produced);
        self.skip -= dropped;
        let mut frames = produced - dropped;
        if let Some(limit) = limit {
            frames = frames.min(limit.saturating_sub(self.total_out) as usize);
        }
        out.extend_from_slice(&self.out64[dropped * ch..(dropped + frames) * ch]);
        self.total_out += frames as u64;
        Ok(())
    }
}

// ---- the sink ----------------------------------------------------------------------------

struct Open {
    pipe: Pipe,
    granted: Granted,
    input: StreamInfo,
    resample: Option<Resample>,
    /// Converted audio (at the device's rate) the ring had no room for yet.
    pending: Vec<f64>,
    pending_at: usize,
    /// The engine asked to play; wait until real PCM is queued before starting AAudio.
    start_requested: bool,
    running: bool,
    drained: bool,
}

impl Open {
    fn wait_for_consumer(&self, deadline: Instant) {
        let frames = self.pipe.level() / self.input.channels as usize;
        let wait = refill_wait(frames, self.granted.rate);
        thread::sleep(wait.min(deadline.saturating_duration_since(Instant::now())));
    }

    /// Samples the ring may hold: `FILL_MS` of the device's rate.
    fn target(&self) -> usize {
        fill_frames(self.granted.rate) * self.input.channels as usize
    }

    /// Pushes as much of `pending` as the ring takes.
    fn flush_pending(&mut self) {
        if self.pending_at >= self.pending.len() {
            self.pending.clear();
            self.pending_at = 0;
            return;
        }
        let target = self.target();
        let taken = self.pipe.push(&self.pending[self.pending_at..], target);
        self.pending_at += taken;
        if self.pending_at >= self.pending.len() {
            self.pending.clear();
            self.pending_at = 0;
        }
    }

    fn pending_left(&self) -> usize {
        self.pending.len() - self.pending_at
    }

    /// Prime with real PCM before exposing the stream to the real-time callback.
    /// At EOF, drain may start a shorter buffer; do not pad or discard source samples.
    fn start_buffered<D: Device>(&mut self, dev: &mut D, eof: bool) -> Result<(), Error> {
        let channels = self.input.channels as usize;
        let prime = (self.granted.rate as usize * PRIME_MS / 1000).max(1) * channels;
        let level = self.pipe.level();
        if self.start_requested && !self.running && level > 0
            && (eof || level >= prime.min(self.target())) {
            if !dev.start() {
                return Err(Error::new(ErrorKind::OutputControl));
            }
            self.running = true;
        }
        Ok(())
    }
}

/// The ULTRA HD `Sink`. All of its logic is here; `D` only opens and runs the stream.
pub struct UltraSink<D: Device> {
    dev: D,
    open: Option<Open>,
}

impl<D: Device> UltraSink<D> {
    pub fn new(dev: D) -> UltraSink<D> {
        UltraSink { dev, open: None }
    }

    /// What the stream was granted (None before `open`).
    pub fn granted(&self) -> Option<Granted> {
        self.open.as_ref().map(|o| o.granted)
    }

    /// Whether source precision/rate survive unchanged up to the AAudio callback input.
    /// EQ, volume ducking and post-AAudio hardware processing are separate conditions.
    pub fn transport_is_bit_perfect(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| transport_is_bit_perfect(o.input, o.granted))
    }
}

impl<D: Device> Sink for UltraSink<D> {
    fn open(&mut self, info: StreamInfo) -> Result<(), Error> {
        self.close();
        let channels = info.channels as usize;
        if !(1..=2).contains(&channels) || !(MIN_RATE..=MAX_RATE).contains(&info.sample_rate) {
            return Err(Error::new(ErrorKind::OutputOpen));
        }
        // AAudio needs a stable callback object during negotiation, but no PCM is
        // produced until the granted stream is known. Avoid the maximum-rate allocation.
        let (placeholder, feeder) = ring(1, channels);
        self.dev.attach(feeder);
        drop(placeholder);
        let Some(granted) = negotiate(info, &mut self.dev) else {
            self.dev.close();
            return Err(Error::new(ErrorKind::OutputOpen));
        };
        let Some(pipe) = self.dev.prepare_ring(fill_frames(granted.rate), channels) else {
            self.dev.close();
            return Err(Error::new(ErrorKind::OutputOpen));
        };
        let resample = if granted.rate == info.sample_rate {
            None
        } else {
            match Resample::new(info.sample_rate, granted.rate, channels) {
                Ok(r) => Some(r),
                Err(e) => {
                    self.dev.close();
                    return Err(e);
                }
            }
        };
        self.open = Some(Open {
            pipe,
            granted,
            input: info,
            resample,
            pending: Vec::new(),
            pending_at: 0,
            start_requested: false,
            running: false,
            drained: false,
        });
        Ok(())
    }

    fn start(&mut self) -> Result<(), Error> {
        let Some(o) = self.open.as_mut() else {
            return Err(Error::new(ErrorKind::OutputControl));
        };
        o.start_requested = true;
        o.start_buffered(&mut self.dev, false)
    }

    fn pause(&mut self) -> Result<(), Error> {
        let Some(o) = self.open.as_mut() else {
            return Err(Error::new(ErrorKind::OutputControl));
        };
        o.start_requested = false;
        if !o.running {
            return Ok(());
        }
        o.running = false;
        if self.dev.pause() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::OutputControl))
        }
    }

    fn write(&mut self, samples: &[f64]) -> Result<usize, Error> {
        if self.dev.failed() {
            return Err(Error::new(ErrorKind::OutputWrite));
        }
        let Some(o) = self.open.as_mut() else {
            return Err(Error::new(ErrorKind::OutputWrite));
        };
        let channels = o.input.channels as usize;
        let deadline = Instant::now() + WRITE_WAIT;
        // Converted audio the ring could not take last time goes first.
        loop {
            o.flush_pending();
            o.start_buffered(&mut self.dev, false)?;
            if o.pending_left() == 0 {
                break;
            }
            if Instant::now() >= deadline || self.dev.failed() {
                return Ok(0);
            }
            o.wait_for_consumer(deadline);
        }
        let frames = samples.len() / channels;
        if frames == 0 {
            return Ok(0);
        }
        let samples = &samples[..frames * channels];
        match o.resample.as_mut() {
            None => loop {
                let target = o.target();
                let taken = o.pipe.push(samples, target);
                if taken > 0 {
                    o.start_buffered(&mut self.dev, false)?;
                    return Ok(taken / channels);
                }
                if Instant::now() >= deadline || self.dev.failed() {
                    return Ok(0);
                }
                o.wait_for_consumer(deadline);
            },
            Some(resample) => {
                // The whole chunk is converted at once; what does not fit waits in `pending`
                // and holds back the next write, which keeps the memory bounded.
                resample.process(samples, &mut o.pending)?;
                o.flush_pending();
                o.start_buffered(&mut self.dev, false)?;
                Ok(frames)
            }
        }
    }

    fn queued_frames(&self) -> u64 {
        let Some(o) = self.open.as_ref() else {
            return 0;
        };
        let samples = (o.pipe.level() + o.pending_left()) as u64;
        let device_frames = samples / u64::from(o.input.channels) + self.dev.buffered_frames();
        // In frames of the input stream (the resampler changes the count).
        let in_filter = o.resample.as_ref().map_or(0, |r|
            r.total_in.saturating_sub(r.total_out.saturating_mul(r.rate_in) / r.rate_out));
        device_frames * u64::from(o.input.sample_rate) / u64::from(o.granted.rate) + in_filter
    }

    fn drain(&mut self, should_abort: &dyn Fn() -> bool) -> Result<(), Error> {
        let Some(o) = self.open.as_mut() else {
            return Err(Error::new(ErrorKind::OutputWrite));
        };
        if should_abort() { return Ok(()); }
        let failed = Error::new(ErrorKind::OutputWrite);
        if self.dev.failed() { return Err(failed); }
        if let Some(resample) = o.resample.as_mut() {
            resample.flush(&mut o.pending)?;
        }
        // Short resampled tracks may produce their first samples only during flush.
        o.flush_pending();
        o.start_requested = true;
        o.start_buffered(&mut self.dev, true)?;
        if !o.running {
            // No PCM remains (e.g. a seek exactly to EOF).
            return if o.pipe.level() == 0 && o.pending_left() == 0 {
                Ok(())
            } else { Err(failed) };
        }
        let deadline = Instant::now() + Duration::from_millis(DRAIN_MAX_MS);
        loop {
            if should_abort() { return Ok(()); }
            if self.dev.failed() { return Err(failed); }
            o.flush_pending();
            if o.pending_left() == 0 && o.pipe.level() == 0 { break; }
            if Instant::now() >= deadline { return Err(failed); }
            o.wait_for_consumer(deadline);
        }
        // The device queue is an estimate, not a hardware timestamp.
        let tail_ms = self.dev.buffered_frames() * 1000 / u64::from(o.granted.rate) + 20;
        let tail_deadline = Instant::now() + Duration::from_millis(tail_ms.min(DRAIN_MAX_MS));
        while Instant::now() < tail_deadline {
            if should_abort() { return Ok(()); }
            if self.dev.failed() { return Err(failed); }
            thread::sleep(tail_deadline.saturating_duration_since(Instant::now())
                .min(Duration::from_millis(20)));
        }
        if should_abort() { return Ok(()); }
        if self.dev.failed() { return Err(failed); }
        o.drained = true;
        Ok(())
    }

    fn close(&mut self) {
        if self.open.as_ref().is_some_and(|o| o.running && !o.drained) && !self.dev.failed() {
            self.dev.smooth_stop();
        }
        self.dev.close();
        self.open = None;
    }
}

impl<D: Device> Drop for UltraSink<D> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::Instant;

    /// Deterministic nonzero samples; powers-of-two denominators make target PCM values exact
    /// where the selected output format can represent them.
    fn pattern(n: usize) -> Vec<f64> {
        (0..n).map(|i| ((i % 8000) + 1) as f64 / 8192.0).collect()
    }

    // -- conversions --

    #[test]
    fn conversions_are_exact_for_24_bit_audio() {
        let values: Vec<i32> = vec![0, 1, -1, 8_388_607, -8_388_608, 123_456, -654_321, 4_194_304];
        let f: Vec<f64> = values.iter().map(|&v| v as f64 / 8_388_608.0).collect();

        let mut i32s = vec![0i32; f.len()];
        to_i32(&mut i32s, &f);
        for (got, v) in i32s.iter().zip(&values) {
            assert_eq!(*got, v << 8, "24 bit sits left-aligned in 32");
        }

        let mut bytes = vec![0u8; f.len() * 3];
        to_i24(&mut bytes, &f);
        for (chunk, v) in bytes.chunks_exact(3).zip(&values) {
            let got = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], if chunk[2] & 0x80 != 0 { 0xFF } else { 0 }]);
            assert_eq!(got, *v);
        }
    }

    #[test]
    fn signed_32_bit_pcm_roundtrips_through_i32_without_losing_low_bits() {
        let values = [i32::MIN, i32::MAX, -1, 0, 1, 0x1234_5678, -0x1234_567];
        let normalized: Vec<f64> = values.iter().map(|&v| f64::from(v) / 2_147_483_648.0).collect();
        let mut restored = vec![0i32; values.len()];
        to_i32(&mut restored, &normalized);
        assert_eq!(restored, values);
    }

    #[test]
    fn raw_i32_callback_preserves_every_signed_32_bit_sample() {
        let source = [i32::MIN, i32::MAX, -1, 0, 1, 0x1234_5678, -0x0123_4567, 1];
        let data: Vec<f64> = source.iter().map(|&v| f64::from(v) / 2_147_483_648.0).collect();
        let (mut pipe, mut feeder) = ring(source.len(), 1);
        feeder.configure(OutFormat::I32, 1);
        assert_eq!(pipe.push(&data, data.len()), data.len());
        let mut out = vec![0i32; source.len()];
        feeder.fill_i32(&mut out);
        assert_eq!(out.as_slice(), &source);
    }

    #[test]
    fn full_scale_saturates_instead_of_wrapping() {
        let f = [1.0f64, -1.0, 2.5, -2.5];
        let mut i32s = [0i32; 4];
        to_i32(&mut i32s, &f);
        assert_eq!(i32s, [i32::MAX, i32::MIN, i32::MAX, i32::MIN]);
        let mut bytes = [0u8; 12];
        to_i24(&mut bytes, &f);
        assert_eq!(&bytes[..3], &[0xFF, 0xFF, 0x7F]);
        assert_eq!(&bytes[3..6], &[0x00, 0x00, 0x80]);
        let mut i16s = [0i16; 4];
        to_i16(&mut i16s, &f);
        assert_eq!(i16s, [i16::MAX, i16::MIN, i16::MAX, i16::MIN]);
    }

    // -- the callback side --

    #[test]
    fn the_callback_writes_silence_when_the_ring_runs_dry_and_never_splits_a_frame() {
        let (mut pipe, mut feeder) = ring(100, 2);
        feeder.configure(OutFormat::F32, 2);
        let data = pattern(6); // three stereo frames
        assert_eq!(pipe.push(&data, 200), 6);
        let mut out = [9.0f32; 10]; // five frames asked for
        feeder.fill_f32(&mut out);
        let expected: Vec<f32> = data.iter().map(|&sample| sample as f32).collect();
        assert_eq!(&out[..6], &expected[..]);
        assert_eq!(&out[6..], &[0.0; 4]);
        // an odd number of samples is never pushed: whole frames only
        assert_eq!(pipe.push(&[0.5, 0.5, 0.5], 200), 2);
    }

    #[test]
    fn callback_reenters_the_ramp_after_an_underrun() {
        let (mut pipe, mut feeder) = ring(32, 1);
        feeder.configure(OutFormat::F32, 1);
        feeder.enable_edges(1_000);
        pipe.push(&[0.5; 8], 32);
        let mut out = [0.0; 12];
        feeder.fill_f32(&mut out);
        assert_eq!(out[7], 0.5);
        assert_eq!(&out[8..], &[0.0; 4]);
        feeder.fill_f32(&mut out);
        pipe.push(&[0.5; 12], 32);
        feeder.fill_f32(&mut out);
        assert_eq!(&out[..6], &[0.0, 0.1, 0.2, 0.3, 0.4, 0.5]);
    }

    #[test]
    fn stream_edges_ramp_both_channels_and_leave_steady_pcm_exact() {
        let (mut pipe, mut feeder) = ring(64, 2);
        feeder.configure(OutFormat::I32, 2);
        let signal = feeder.enable_edges(1_000); // five frames, simple deterministic fixture
        let data: Vec<f64> = (0..64).flat_map(|_| [0.5, -0.25]).collect();
        assert_eq!(pipe.push(&data, data.len()), data.len());
        let mut out = [0i32; 16];
        feeder.fill_i32(&mut out[..4]);
        feeder.fill_i32(&mut out[4..]);
        let expected = [0.0, 0.2, 0.4, 0.6, 0.8, 1.0, 1.0, 1.0];
        for (frame, gain) in out.chunks_exact(2).zip(expected) {
            assert_eq!(frame[0], (0.5f64 * gain * 2_147_483_648.0).round() as i32);
            assert_eq!(frame[1], (-0.25f64 * gain * 2_147_483_648.0).round() as i32);
        }
        signal.request_stop();
        feeder.fill_i32(&mut out[..4]);
        feeder.fill_i32(&mut out[4..]);
        assert!(!signal.silent());
        for (frame, gain) in out.chunks_exact(2).zip([0.8, 0.6, 0.4, 0.2, 0.0, 0.0, 0.0, 0.0]) {
            assert_eq!(frame[0], (0.5f64 * gain * 2_147_483_648.0).round() as i32);
            assert_eq!(frame[1], (-0.25f64 * gain * 2_147_483_648.0).round() as i32);
        }
        feeder.fill_i32(&mut out);
        assert!(signal.silent());
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn interrupt_during_startup_ramp_never_jumps_to_full_gain() {
        let (mut pipe, mut feeder) = ring(16, 1);
        feeder.configure(OutFormat::F32, 1);
        let signal = feeder.enable_edges(1_000);
        pipe.push(&[0.5; 16], 16);
        let mut start = [0.0; 3];
        feeder.fill_f32(&mut start);
        signal.request_stop();
        let mut end = [1.0; 5];
        feeder.fill_f32(&mut end);
        assert_eq!(start, [0.0, 0.1, 0.2]);
        assert_eq!(end, [0.2, 0.1, 0.0, 0.0, 0.0]);
        feeder.fill_f32(&mut end);
        assert!(signal.silent());
        assert_eq!(end, [0.0; 5]);
    }

    #[test]
    fn shared_float_callback_preserves_quiet_signed_pcm_and_digital_silence() {
        // 24-bit PCM includes very quiet signed samples and exact zero. Unlike the
        // threaded fake device, this test observes EVERY output sample, including zeros.
        let pattern = [0i32, 0, 1, -1, -3, 7, 0, 0, 8_388_607, -8_388_608];
        let frames = SCRATCH_FRAMES + 31;
        let data: Vec<f64> = (0..frames * 2)
            .map(|i| f64::from(pattern[i % pattern.len()]) / 8_388_608.0)
            .collect();
        let (mut pipe, mut feeder) = ring(frames, 2);
        feeder.configure(OutFormat::F32, 2);
        assert_eq!(pipe.push(&data, data.len()), data.len());
        let mut out = vec![f32::NAN; data.len()];
        // Vary the callback sizes, including a request larger than scratch.
        feeder.fill_f32(&mut out[..20]);
        feeder.fill_f32(&mut out[20..]);
        for (actual, expected) in out.iter().zip(&data) {
            assert_eq!(f64::from(*actual), *expected);
        }
        assert_eq!(pipe.level(), 0);
        let mut silence = [f32::NAN; 16];
        feeder.fill_f32(&mut silence);
        assert_eq!(silence, [0.0; 16]);
    }

    #[test]
    fn the_callback_serves_requests_bigger_than_its_scratch() {
        let frames = SCRATCH_FRAMES * 3 + 17;
        let (mut pipe, mut feeder) = ring(frames, 2);
        feeder.configure(OutFormat::I16, 2);
        let data = pattern(frames * 2);
        assert_eq!(pipe.push(&data, data.len()), data.len());
        let mut out = vec![0i16; frames * 2];
        feeder.fill_i16(&mut out);
        for (got, want) in out.iter().zip(&data) {
            assert_eq!(f64::from(*got), want * 32768.0);
        }
    }

    #[test]
    fn fill_raw_handles_every_format() {
        let n = 32;
        let data = pattern(n * 2);
        for format in [OutFormat::F32, OutFormat::I32, OutFormat::I24, OutFormat::I16] {
            let (mut pipe, mut feeder) = ring(n, 2);
            feeder.configure(format, 2);
            pipe.push(&data, data.len());
            let mut raw = vec![0u8; n * 2 * format.bytes() + 8];
            // SAFETY: the buffer holds n frames of the configured format; alignment: Vec<u8>
            // from the allocator is at least 8-aligned in practice, which covers f32/i32/i16.
            unsafe { feeder.fill_raw(raw.as_mut_ptr() as *mut c_void, n) };
            match format {
                OutFormat::F32 => {
                    let got: Vec<f32> = raw[..n * 8].chunks_exact(4).map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]])).collect();
                    let expected: Vec<f32> = data.iter().map(|&v| v as f32).collect();
                    assert_eq!(got, expected);
                }
                OutFormat::I32 => {
                    let got: Vec<f64> = raw[..n * 8].chunks_exact(4).map(|b| f64::from(i32::from_ne_bytes([b[0], b[1], b[2], b[3]])) / 2_147_483_648.0).collect();
                    assert!(got.iter().zip(&data).all(|(g, d)| *g == f64::from(*d)));
                }
                OutFormat::I24 => {
                    let got: Vec<f64> = raw[..n * 6].chunks_exact(3).map(|b| f64::from(i32::from_le_bytes([b[0], b[1], b[2], if b[2] & 0x80 != 0 { 0xFF } else { 0 }])) / 8_388_608.0).collect();
                    assert!(got.iter().zip(&data).all(|(g, d)| *g == f64::from(*d)));
                }
                OutFormat::I16 => {
                    let got: Vec<f64> = raw[..n * 4].chunks_exact(2).map(|b| f64::from(i16::from_ne_bytes([b[0], b[1]])) / 32_768.0).collect();
                    assert!(got.iter().zip(&data).all(|(g, d)| *g == f64::from(*d)));
                }
            }
        }
    }

    #[test]
    fn an_unconfigured_feeder_only_makes_silence() {
        let (_pipe, mut feeder) = ring(10, 2);
        let mut out = [1.0f32; 8];
        feeder.fill_f32(&mut out);
        assert_eq!(out, [0.0; 8]);
    }

    #[test]
    fn the_ring_is_lossless_across_threads() {
        const TOTAL: usize = 1_000_000; // samples, 2 channels
        let (mut pipe, mut feeder) = ring(4096, 2);
        feeder.configure(OutFormat::F32, 2);
        let producer = thread::spawn(move || {
            let mut next = 1usize;
            let mut chunk = Vec::new();
            while next <= TOTAL {
                chunk.clear();
                let end = (next + 1000).min(TOTAL + 1);
                chunk.extend((next..end).map(|i| ((i % 8000) + 1) as f64));
                let mut at = 0;
                while at < chunk.len() {
                    let taken = pipe.push(&chunk[at..], usize::MAX);
                    at += taken;
                    if taken == 0 {
                        thread::yield_now();
                    }
                }
                next = end;
            }
        });
        let mut seen = 0usize;
        let mut buf = vec![0f32; 480];
        let started = Instant::now();
        while seen < TOTAL {
            assert!(started.elapsed() < Duration::from_secs(20), "stuck at {seen}");
            feeder.fill_f32(&mut buf);
            for v in buf.iter().filter(|v| **v != 0.0) {
                seen += 1;
                assert_eq!(*v, ((seen % 8000) + 1) as f32, "sample {seen} out of order");
            }
        }
        producer.join().unwrap();
    }

    // -- a pretend device --

    #[derive(Default)]
    struct Captured {
        /// Everything the callback delivered from the ring (not the silence it adds), as f64.
        samples: Vec<f64>,
        format: Option<OutFormat>,
    }

    struct Runner {
        stop: Arc<AtomicBool>,
        handle: JoinHandle<()>,
    }

    struct FakeDevice {
        // what the pretend hardware can do
        exclusive_rates: Vec<u32>,
        native_rate: u32,
        native_format: OutFormat,
        int32_ok: bool,
        /// Simulate Android granting I16 even though I32 was requested.
        downgrade_i32_request: bool,
        /// Exclusive streams accept only their native format when one is asked for.
        strict_exclusive: bool,
        /// Refuses exclusive requests outright (instead of falling back to shared).
        refuse_exclusive: bool,
        // state
        feeder: Option<Feeder>,
        attempts: Vec<Request>,
        granted: Option<Granted>,
        channels: usize,
        running: Arc<AtomicBool>,
        runner: Option<Runner>,
        failed: Arc<AtomicBool>,
        buffered: u64,
        captured: Arc<Mutex<Captured>>,
        callbacks: Arc<AtomicU64>,
    }

    impl FakeDevice {
        fn phone() -> FakeDevice {
            // An internal DAC locked at 48 kHz; shared streams are mixed (and resampled) by the
            // system, exclusive ones exist at 48 kHz only and want 16-bit... or whatever.
            FakeDevice::new(vec![48_000], 48_000, OutFormat::I16, false, true, false)
        }

        fn usb_dac() -> FakeDevice {
            FakeDevice::new(
                vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000],
                48_000,
                OutFormat::I32,
                true,
                false,
                false,
            )
        }

        fn new(
            exclusive_rates: Vec<u32>,
            native_rate: u32,
            native_format: OutFormat,
            int32_ok: bool,
            strict_exclusive: bool,
            refuse_exclusive: bool,
        ) -> FakeDevice {
            FakeDevice {
                exclusive_rates,
                native_rate,
                native_format,
                int32_ok,
                downgrade_i32_request: false,
                strict_exclusive,
                refuse_exclusive,
                feeder: None,
                attempts: Vec::new(),
                granted: None,
                channels: 2,
                running: Arc::new(AtomicBool::new(false)),
                runner: None,
                failed: Arc::new(AtomicBool::new(false)),
                buffered: 480,
                captured: Arc::new(Mutex::new(Captured::default())),
                callbacks: Arc::new(AtomicU64::new(0)),
            }
        }
    }

    impl Device for FakeDevice {
        fn attach(&mut self, feeder: Feeder) {
            self.feeder = Some(feeder);
            self.failed.store(false, Ordering::SeqCst);
        }

        fn try_open(&mut self, request: &Request) -> Option<Granted> {
            self.attempts.push(*request);
            let exclusive_ok = request.exclusive
                && !self.refuse_exclusive
                && request.rate.map_or(true, |r| self.exclusive_rates.contains(&r))
                && match request.format {
                    Some(OutFormat::I32) => self.int32_ok,
                    Some(f) => !self.strict_exclusive || f == self.native_format,
                    None => true,
                };
            let granted = if exclusive_ok {
                Granted {
                    rate: request.rate.unwrap_or(self.native_rate),
                    format: if self.downgrade_i32_request && request.format == Some(OutFormat::I32) {
                        OutFormat::I16
                    } else {
                        request.format.unwrap_or(self.native_format)
                    },
                    exclusive: true,
                }
            } else if request.exclusive && self.refuse_exclusive {
                return None;
            } else {
                // shared: the system mixes and resamples, the rate is as asked
                if request.format == Some(OutFormat::I32) && !self.int32_ok {
                    return None;
                }
                Granted {
                    rate: request.rate.unwrap_or(self.native_rate),
                    format: request.format.unwrap_or(OutFormat::F32),
                    exclusive: false,
                }
            };
            self.channels = request.channels;
            self.feeder.as_mut().expect("attached").configure(granted.format, request.channels);
            self.granted = Some(granted);
            Some(granted)
        }

        fn prepare_ring(&mut self, frames: usize, channels: usize) -> Option<Pipe> {
            if self.runner.is_some() || self.granted.is_none() { return None; }
            Some(self.feeder.as_mut()?.prepare_ring(frames, channels))
        }

        fn discard(&mut self) {
            self.granted = None;
        }

        fn start(&mut self) -> bool {
            let Some(granted) = self.granted else {
                return false;
            };
            self.running.store(true, Ordering::SeqCst);
            if self.runner.is_none() {
                let mut feeder = self.feeder.take().expect("feeder");
                let stop = Arc::new(AtomicBool::new(false));
                let stop2 = Arc::clone(&stop);
                let running = Arc::clone(&self.running);
                let captured = Arc::clone(&self.captured);
                let callbacks = Arc::clone(&self.callbacks);
                let channels = self.channels;
                captured.lock().unwrap().format = Some(granted.format);
                let handle = thread::spawn(move || {
                    let frames = 480;
                    let mut f32s = vec![0f32; frames * channels];
                    let mut i32s = vec![0i32; frames * channels];
                    let mut i16s = vec![0i16; frames * channels];
                    let mut bytes = vec![0u8; frames * channels * 3];
                    while !stop2.load(Ordering::SeqCst) {
                        if running.load(Ordering::SeqCst) {
                            // what this callback can really deliver; the rest is silence
                            let real = feeder.consumer.slots().min(frames * channels);
                            let out: Vec<f64> = match granted.format {
                                OutFormat::F32 => {
                                    feeder.fill_f32(&mut f32s);
                                    f32s.iter().map(|&v| f64::from(v)).collect()
                                }
                                OutFormat::I32 => {
                                    feeder.fill_i32(&mut i32s);
                                    i32s.iter().map(|&v| f64::from(v) / 2_147_483_648.0).collect()
                                }
                                OutFormat::I16 => {
                                    feeder.fill_i16(&mut i16s);
                                    i16s.iter().map(|&v| f64::from(v) / 32_768.0).collect()
                                }
                                OutFormat::I24 => {
                                    feeder.fill_i24(&mut bytes);
                                    bytes
                                        .chunks_exact(3)
                                        .map(|b| {
                                            let ext = if b[2] & 0x80 != 0 { 0xFF } else { 0 };
                                            f64::from(i32::from_le_bytes([b[0], b[1], b[2], ext])) / 8_388_608.0
                                        })
                                        .collect()
                                }
                            };
                            callbacks.fetch_add(1, Ordering::SeqCst);
                            let mut c = captured.lock().unwrap();
                            c.samples.extend(out.into_iter().take(real));
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                });
                self.runner = Some(Runner { stop, handle });
            }
            true
        }

        fn pause(&mut self) -> bool {
            self.running.store(false, Ordering::SeqCst);
            true
        }

        fn buffered_frames(&self) -> u64 {
            self.buffered
        }

        fn failed(&self) -> bool {
            self.failed.load(Ordering::SeqCst)
        }

        fn close(&mut self) {
            self.running.store(false, Ordering::SeqCst);
            if let Some(runner) = self.runner.take() {
                runner.stop.store(true, Ordering::SeqCst);
                let _ = runner.handle.join();
            }
            self.feeder = None;
            self.granted = None;
        }
    }

    fn stereo(rate: u32) -> StreamInfo {
        StreamInfo { sample_rate: rate, channels: 2, bits_per_sample: Some(24) }
    }

    // -- negotiation --

    #[test]
    fn a_dac_that_does_the_files_rate_gets_a_bit_perfect_stream() {
        let mut dev = FakeDevice::usb_dac();
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let g = negotiate(stereo(96_000), &mut dev).expect("opens");
        assert_eq!(g, Granted { rate: 96_000, format: OutFormat::I32, exclusive: true });
        assert!(transport_is_bit_perfect(stereo(96_000), g));
        assert_eq!(dev.attempts.len(), 1, "no second guess needed");
        assert_eq!(dev.attempts[0].rate, Some(96_000));
        assert!(dev.attempts[0].exclusive);
    }

    #[test]
    fn a_packed_24_bit_only_dac_is_explicitly_requested() {
        let mut dev = FakeDevice::new(vec![96_000], 96_000, OutFormat::I24, false, true, false);
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let granted = negotiate(stereo(96_000), &mut dev).expect("opens packed 24-bit output");
        assert_eq!(granted.format, OutFormat::I24);
        assert!(granted.exclusive);
        assert!(transport_is_bit_perfect(stereo(96_000), granted));
        assert_eq!(
            dev.attempts.iter().map(|r| r.format).collect::<Vec<_>>(),
            vec![Some(OutFormat::I32), Some(OutFormat::F32), Some(OutFormat::I24)],
        );
    }

    #[test]
    fn a_narrow_grant_does_not_hide_full_32_bit_native_format() {
        let mut dev = FakeDevice::usb_dac();
        dev.downgrade_i32_request = true;
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let input = StreamInfo { bits_per_sample: Some(32), ..stereo(96_000) };
        let g = negotiate(input, &mut dev).unwrap();
        assert_eq!(g.format, OutFormat::I32);
        assert!(transport_is_bit_perfect(input, g));
        assert_eq!(dev.attempts.last().unwrap().format, None);
    }

    #[test]
    fn narrower_fallback_uses_best_observed_precision_at_source_rate() {
        let mut dev = FakeDevice::new(vec![96_000], 96_000, OutFormat::I16, true, false, false);
        dev.downgrade_i32_request = true;
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let input = StreamInfo { bits_per_sample: Some(32), ..stereo(96_000) };
        let g = negotiate(input, &mut dev).unwrap();
        assert_eq!(g, Granted { rate: 96_000, format: OutFormat::F32, exclusive: true });
        assert!(!transport_is_bit_perfect(input, g));
        assert_eq!(dev.granted, Some(g));
    }

    #[test]
    fn bit_perfect_transport_requires_known_supported_source_and_output_precision() {
        let source = stereo(96_000);
        for (format, expected) in [
            (OutFormat::I32, true),
            (OutFormat::F32, true),
            (OutFormat::I24, true),
            (OutFormat::I16, false),
        ] {
            let output = Granted { rate: 96_000, format, exclusive: true };
            assert_eq!(transport_is_bit_perfect(source, output), expected, "{format:?}");
        }

        let sixteen = StreamInfo { bits_per_sample: Some(16), ..source };
        let i16 = Granted { rate: 96_000, format: OutFormat::I16, exclusive: true };
        assert!(transport_is_bit_perfect(sixteen, i16));

        let thirty_two = StreamInfo { bits_per_sample: Some(32), ..source };
        let i32 = Granted { rate: 96_000, format: OutFormat::I32, exclusive: true };
        assert!(transport_is_bit_perfect(thirty_two, i32));
        let f32_output = Granted { format: OutFormat::F32, ..i32 };
        assert!(!transport_is_bit_perfect(thirty_two, f32_output));
        let i24_output = Granted { format: OutFormat::I24, ..i32 };
        assert!(!transport_is_bit_perfect(thirty_two, i24_output));
        let unknown = StreamInfo { bits_per_sample: None, ..source };
        assert!(
            !transport_is_bit_perfect(unknown, i32),
            "unknown source precision is never claimed"
        );

        assert!(!transport_is_bit_perfect(
            source,
            Granted { rate: 48_000, format: OutFormat::I32, exclusive: true },
        ), "resampling changes the sample values");
        assert!(!transport_is_bit_perfect(
            source,
            Granted { rate: 96_000, format: OutFormat::I32, exclusive: false },
        ), "shared mode may mix or resample");
    }

    #[test]
    fn a_phone_locked_at_48k_plays_44k_through_our_resampler_at_its_own_rate() {
        let mut dev = FakeDevice::phone();
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let g = negotiate(stereo(44_100), &mut dev).expect("opens");
        assert_eq!(g.rate, 48_000, "the device's own rate, not the file's");
        assert!(g.exclusive, "exclusive at its native rate is still available");
        assert_eq!(g.format, OutFormat::I16, "the device's own format when I32/F32 are refused");
        // the file's rate was tried exclusively first, found not bit-perfect and dropped
        assert!(dev.attempts.iter().any(|r| r.rate == Some(44_100) && r.exclusive));
        assert!(dev.attempts.iter().any(|r| r.rate.is_none()));
    }

    #[test]
    fn a_shared_only_device_is_asked_again_without_exclusive() {
        let mut dev = FakeDevice::new(vec![], 48_000, OutFormat::F32, false, false, true);
        let (_pipe, feeder) = ring(100, 2);
        dev.attach(feeder);
        let g = negotiate(stereo(44_100), &mut dev).expect("shared works");
        assert_eq!(g, Granted { rate: 48_000, format: OutFormat::F32, exclusive: false });
    }

    #[test]
    fn ring_capacity_tracks_granted_rate_and_channel_count() {
        for (source, rate, channels) in [(44_100, 48_000, 2), (96_000, 96_000, 1), (384_000, 384_000, 2)] {
            let dev = FakeDevice::new(vec![rate], rate, OutFormat::I32, true, false, false);
            let mut sink = UltraSink::new(dev);
            let mut info = stereo(source);
            info.channels = channels;
            sink.open(info).unwrap();
            let o = sink.open.as_ref().unwrap();
            assert_eq!(o.granted.rate, rate);
            assert_eq!(o.pipe.capacity, fill_frames(rate) * channels as usize);
            assert_eq!(o.pipe.capacity, o.target());
            assert_eq!(o.pipe.level(), 0);
            sink.close();
        }
    }

    #[test]
    fn resizing_negotiation_ring_keeps_configured_feeder_and_exact_pcm() {
        let (_placeholder, mut feeder) = ring(1, 2);
        feeder.configure(OutFormat::I32, 2);
        let mut pipe = feeder.prepare_ring(4, 2);
        let pcm = pattern(8);
        assert_eq!(pipe.push(&pcm, 8), 8);
        assert_eq!(feeder.format, OutFormat::I32);
        assert_eq!(feeder.channels, 2);
        assert_eq!(pipe.level(), 8);
        let mut out = [0.0; 8];
        assert_eq!(feeder.consumer.pop_partial_slice(&mut out).0.len(), 8);
        assert_eq!(out.as_slice(), pcm.as_slice());
        assert_eq!(pipe.level(), 0);
    }

    #[test]
    fn a_device_that_takes_nothing_gives_none() {
        struct Dead;
        impl Device for Dead {
            fn attach(&mut self, _: Feeder) {}
            fn try_open(&mut self, _: &Request) -> Option<Granted> {
                None
            }
            fn prepare_ring(&mut self, _: usize, _: usize) -> Option<Pipe> { None }
            fn discard(&mut self) {}
            fn start(&mut self) -> bool {
                false
            }
            fn pause(&mut self) -> bool {
                false
            }
            fn buffered_frames(&self) -> u64 {
                0
            }
            fn failed(&self) -> bool {
                false
            }
            fn close(&mut self) {}
        }
        assert!(negotiate(stereo(44_100), &mut Dead).is_none());
        let mut sink = UltraSink::new(Dead);
        assert_eq!(sink.open(stereo(44_100)).unwrap_err().kind, ErrorKind::OutputOpen);
    }

    // -- resampling --

    fn sine(freq: f64, rate: f64, frames: usize, channels: usize) -> Vec<f64> {
        (0..frames)
            .flat_map(|n| {
                let v = 0.5 * (2.0 * PI * freq * n as f64 / rate).sin();
                std::iter::repeat(v).take(channels)
            })
            .collect()
    }

    /// Least-squares fit of a sine of known frequency (free amplitude and phase) to channel 0,
    /// ignoring `edge` frames at both ends. Returns the fitted amplitude and what is left over
    /// (distortion, noise, aliasing, imaging) in dB relative to full scale. Unlike a sample by
    /// sample comparison it does not care about a sub-sample time shift, which nobody hears.
    fn fit_sine(x: &[f64], channels: usize, freq: f64, rate: f64, edge: usize) -> (f64, f64) {
        let n = x.len() / channels;
        let w = 2.0 * PI * freq / rate;
        let (mut cc, mut ss, mut cs, mut xc, mut xs) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for i in edge..n - edge {
            let (c, s) = ((w * i as f64).cos(), (w * i as f64).sin());
            let v = x[i * channels];
            cc += c * c;
            ss += s * s;
            cs += c * s;
            xc += v * c;
            xs += v * s;
        }
        let det = cc * ss - cs * cs;
        let a = (xc * ss - xs * cs) / det;
        let b = (xs * cc - xc * cs) / det;
        let mut sum = 0.0;
        for i in edge..n - edge {
            let fit = a * (w * i as f64).cos() + b * (w * i as f64).sin();
            let d = x[i * channels] - fit;
            sum += d * d;
        }
        let count = (n - 2 * edge) as f64;
        ((a * a + b * b).sqrt(), 10.0 * (sum / count).max(1e-30).log10())
    }

    #[test]
    fn the_resampler_keeps_a_tone_clean_and_at_the_same_level() {
        for (rin, rout) in [(44_100u32, 48_000u32), (96_000, 48_000), (48_000, 44_100)] {
            let frames_in = rin as usize; // one second
            let input = sine(1_000.0, f64::from(rin), frames_in, 2);
            let mut r = Resample::new(rin, rout, 2).expect("resampler");
            let mut out = Vec::new();
            // feed in odd-sized pieces, like the engine does
            for piece in input.chunks(2 * 3_333) {
                r.process(piece, &mut out).unwrap();
            }
            r.flush(&mut out).unwrap();
            let frames_out = out.len() / 2;
            let expected = (frames_in as u64 * u64::from(rout)).div_ceil(u64::from(rin)) as usize;
            assert_eq!(frames_out, expected, "{rin}->{rout}: length");
            let (amplitude, residual) = fit_sine(&out, 2, 1_000.0, f64::from(rout), 1_500);
            assert!((amplitude - 0.5).abs() < 0.0005, "{rin}->{rout}: amplitude {amplitude}");
            assert!(residual < -110.0, "{rin}->{rout}: distortion and noise {residual:.1} dB");
        }
    }

    #[test]
    fn resampler_output_is_independent_of_input_packet_boundaries() {
        let data = sine(997.0, 96_000.0, 12_345, 2);
        let mut whole = Resample::new(96_000, 44_100, 2).unwrap();
        let mut fragmented = Resample::new(96_000, 44_100, 2).unwrap();
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        whole.process(&data, &mut expected).unwrap();
        whole.flush(&mut expected).unwrap();
        for chunk in data.chunks(2 * 317) {
            fragmented.process(chunk, &mut actual).unwrap();
        }
        fragmented.flush(&mut actual).unwrap();
        assert_eq!(actual.len(), (12_345u64 * 44_100).div_ceil(96_000) as usize * 2);
        assert_eq!(actual, expected);
    }

    #[test]
    fn large_resampler_packets_do_not_grow_the_input_staging_buffer() {
        let mut r = Resample::new(96_000, 48_000, 2).unwrap();
        let capacity = r.pending.capacity();
        let data = sine(997.0, 96_000.0, 32_771, 2);
        let mut out = Vec::new();
        r.process(&data[..6], &mut out).unwrap();
        r.process(&data[6..], &mut out).unwrap();
        assert_eq!(r.pending.capacity(), capacity);
        assert!(r.pending.len() < RESAMPLE_CHUNK * 2);
        r.flush(&mut out).unwrap();
        assert_eq!(out.len(), 32_771u64.div_ceil(2) as usize * 2);
        assert_eq!(r.pending.capacity(), capacity);
    }

    #[test]
    fn resampler_rejects_incomplete_interleaved_frames() {
        let mut r = Resample::new(96_000, 48_000, 2).unwrap();
        let mut out = Vec::new();
        assert!(r.process(&[0.0], &mut out).is_err());
        assert_eq!(r.total_in, 0);
        assert!(r.pending.is_empty());
        assert!(out.is_empty());
    }

    #[test]
    fn low_frequency_tones_remain_clean_when_converted_to_48khz() {
        // Typical source-to-mixer rate conversions, not a model of a Bluetooth codec.
        for rin in [44_100u32, 96_000] {
            for hz in [20.0, 40.0, 80.0] {
                let input = sine(hz, f64::from(rin), rin as usize, 2);
                let mut r = Resample::new(rin, 48_000, 2).unwrap();
                let mut out = Vec::new();
                for piece in input.chunks(2 * 317) {
                    r.process(piece, &mut out).unwrap();
                }
                r.flush(&mut out).unwrap();
                assert_eq!(out.len(), 96_000);
                assert!(out.iter().all(|s| s.is_finite()));
                let (amp, residual) = fit_sine(&out, 2, hz, 48_000.0, 2_000);
                assert!((amp - 0.5).abs() < 0.0005, "{rin} Hz / {hz} Hz: amplitude {amp}");
                assert!(residual < -100.0, "{rin} Hz / {hz} Hz: residual {residual} dB");
                assert!(out.chunks_exact(2).all(|frame| frame[0] == frame[1]));
            }
        }
    }

    #[test]
    fn resampling_digital_silence_never_creates_a_signal() {
        for rin in [44_100u32, 96_000] {
            let mut r = Resample::new(rin, 48_000, 2).unwrap();
            let mut out = Vec::new();
            let input = vec![0.0; 12_345 * 2];
            for piece in input.chunks(2 * 317) {
                r.process(piece, &mut out).unwrap();
            }
            r.flush(&mut out).unwrap();
            assert_eq!(out.len(), (12_345u64 * 48_000).div_ceil(u64::from(rin)) as usize * 2);
            assert!(out.iter().all(|s| *s == 0.0));
        }
    }

    #[test]
    fn a_tone_near_the_top_of_the_band_survives_too() {
        // 20 kHz at 44.1 kHz going to 48 kHz: close to the edge, where a poor filter rolls off
        let input = sine(20_000.0, 44_100.0, 44_100, 2);
        let mut r = Resample::new(44_100, 48_000, 2).unwrap();
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.flush(&mut out).unwrap();
        let (amplitude, residual) = fit_sine(&out, 2, 20_000.0, 48_000.0, 1_500);
        let level_db = 20.0 * (amplitude / 0.5).log10();
        assert!(level_db.abs() < 0.05, "20 kHz level {level_db:.3} dB");
        assert!(residual < -100.0, "{residual:.1} dB");
    }

    #[test]
    fn frequencies_above_the_target_nyquist_are_removed_not_folded() {
        // 30 kHz at 96 kHz going down to 48 kHz must not come back as a 18 kHz alias
        let input = sine(30_000.0, 96_000.0, 96_000, 2);
        let mut r = Resample::new(96_000, 48_000, 2).unwrap();
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.flush(&mut out).unwrap();
        let peak = out[2 * 2_000..out.len() - 2 * 2_000].iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(peak < 0.0001, "alias at {:.1} dB", 20.0 * f64::from(peak).log10());
    }

    #[test]
    fn hi_res_downsampling_preserves_treble_and_rejects_nearby_aliases() {
        for (rin, rout) in [(96_000, 48_000), (192_000, 48_000), (384_000, 48_000),
                            (192_000, 44_100), (384_000, 44_100)] {
            for hz in [20_000.0, 25_000.0] {
                let input = sine(hz, rin as f64, rin as usize / 8, 1);
                let mut r = Resample::new(rin, rout, 1).unwrap();
                let mut out = Vec::new();
                for part in input.chunks(713) { r.process(part, &mut out).unwrap(); }
                r.flush(&mut out).unwrap();
                assert_eq!(out.len(), (rout as usize).div_ceil(8));
                if hz == 20_000.0 {
                    let (amplitude, residual) = fit_sine(&out, 1, hz, rout as f64, 800);
                    let level = 20.0 * (amplitude / 0.5).log10();
                    assert!(level.abs() < 0.05, "{rin}->{rout}: {level} dB at 20 kHz");
                    assert!(residual < -105.0, "{rin}->{rout}: {residual} dB residual");
                } else {
                    // Measure the whole stop-band output, including anything folded in-band.
                    let peak = out[800..out.len()-800].iter().fold(0.0f64, |p, x| p.max(x.abs()));
                    assert!(peak < 0.5e-6, "{rin}->{rout}: alias peak {peak}");
                }
            }
        }
    }

    #[test]
    fn exact_sinc_phases_are_bounded_and_unusual_rates_use_cubic() {
        for (rin, rout, phases) in [(44_100, 48_000, 160), (48_000, 44_100, 147),
                                    (192_000, 48_000, 1)] {
            let params = sinc_parameters(rin, rout);
            assert_eq!(params.interpolation, SincInterpolationType::Nearest);
            assert_eq!(params.oversampling_factor, phases);
        }
        let params = sinc_parameters(44_117, 48_000);
        assert_eq!(params.interpolation, SincInterpolationType::Cubic);
        for (rin, rout) in [(44_117, 48_000), (384_000, 8_000), (384_000, 44_100), (8_000, 384_000)] {
            let params = sinc_parameters(rin, rout);
            assert!(params.sinc_len * params.oversampling_factor <= 196_608);
            let mut r = Resample::new(rin, rout, 1).unwrap();
            let mut out = Vec::new();
            r.process(&[0.0; 53], &mut out).unwrap();
            r.flush(&mut out).unwrap();
            assert_eq!(out.len(), (53 * rout).div_ceil(rin) as usize);
            assert!(out.iter().all(|&x| x == 0.0));
        }
        for (rin, rout, channels) in [(0, 48_000, 2), (48_000, 1, 2), (44_100, 48_000, 0)] {
            assert!(Resample::new(rin, rout, channels).is_err());
        }
    }

    #[test]
    fn queued_frames_include_the_resampler_input_that_has_not_reached_the_ring() {
        let mut dev = FakeDevice::phone();
        dev.buffered = 0;
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(44_100)).unwrap();
        let data = pattern(2 * 317);
        assert_eq!(sink.write(&data).unwrap(), 317);
        assert_eq!(sink.queued_frames(), 317);
    }

    #[test]
    fn the_resampler_does_not_mix_up_channels() {
        let frames = 20_000;
        let mut input = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            input.push(0.5 * (2.0 * PI * 440.0 * n as f64 / 44_100.0).sin());
            input.push(0.0);
        }
        let mut r = Resample::new(44_100, 48_000, 2).unwrap();
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.flush(&mut out).unwrap();
        let right_peak = out.iter().skip(1).step_by(2).fold(0.0f64, |m, v| m.max(v.abs()));
        let left_peak = out.iter().step_by(2).fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(right_peak < 1e-9, "silent channel stays silent: {right_peak}");
        assert!(left_peak > 0.49 && left_peak < 0.51, "{left_peak}");
    }

    #[test]
    fn an_impulse_comes_out_where_it_went_in() {
        // The filter delay is removed. Input frame 4410 of 44.1 kHz is exactly output frame 4800
        // of 48 kHz (both are 0.1 s); the click must come out there, to within a frame.
        let mut input = vec![0f64; 20_000];
        input[4_410] = 1.0;
        let mut r = Resample::new(44_100, 48_000, 1).unwrap();
        let mut out = Vec::new();
        r.process(&input, &mut out).unwrap();
        r.flush(&mut out).unwrap();
        let (at, peak) = out
            .iter()
            .enumerate()
            .fold((0, 0.0f64), |m, (i, v)| if v.abs() > m.1 { (i, v.abs()) } else { m });
        assert!((at as i64 - 4_800).abs() <= 1, "peak at {at}, expected 4800");
        assert!(peak > 0.7, "{peak}");
        // and nothing rings before it: a linear-phase filter would pre-ring a little, but the
        // sound must stay far below the click itself
        assert!(out[..4_000].iter().all(|v| v.abs() < 0.01));
    }

    // -- the sink over the pretend device --

    /// Writes `data` the way the engine does: until all of it is taken, sleeping when the sink
    /// takes nothing.
    fn write_all(sink: &mut dyn Sink, data: &[f64], channels: usize) {
        let mut at = 0;
        let started = Instant::now();
        while at < data.len() {
            assert!(started.elapsed() < Duration::from_secs(20), "write stuck at {at}/{}", data.len());
            let frames = sink.write(&data[at..]).expect("write");
            at += frames * channels;
            if frames == 0 {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn start_waits_for_a_real_pcm_reserve_and_preserves_every_sample() {
        let dev = FakeDevice::usb_dac();
        let running = Arc::clone(&dev.running);
        let callbacks = Arc::clone(&dev.callbacks);
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).unwrap();
        let frames = 48_000 * PRIME_MS / 1000;
        let input = pattern(frames * 2);
        sink.start().unwrap();
        assert!(!running.load(Ordering::SeqCst));
        sink.pause().unwrap(); // no Android pause request for a stream that never started
        assert_eq!(sink.write(&input[..960]).unwrap(), 480);
        assert!(!running.load(Ordering::SeqCst));
        sink.start().unwrap();
        assert!(!running.load(Ordering::SeqCst));
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        // The producer may stall after the first block without causing a callback underrun.
        thread::sleep(Duration::from_millis(30));
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        assert_eq!(sink.write(&input[960..input.len()-2]).unwrap(), frames - 481);
        assert!(!running.load(Ordering::SeqCst));
        assert_eq!(sink.write(&input[input.len()-2..]).unwrap(), 1);
        assert!(running.load(Ordering::SeqCst));
        sink.drain(&|| false).unwrap();
        sink.close();
        assert_eq!(captured.lock().unwrap().samples, input);
    }

    #[test]
    fn short_native_track_drains_without_waiting_for_full_prime() {
        let dev = FakeDevice::usb_dac();
        let running = Arc::clone(&dev.running);
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).unwrap();
        sink.start().unwrap();
        let input = pattern(200);
        assert_eq!(sink.write(&input).unwrap(), 100);
        assert!(!running.load(Ordering::SeqCst));
        sink.drain(&|| false).unwrap();
        sink.close();
        assert_eq!(captured.lock().unwrap().samples, input);
    }

    #[test]
    fn stopping_during_priming_does_not_start_the_callback() {
        let dev = FakeDevice::usb_dac();
        let callbacks = Arc::clone(&dev.callbacks);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).unwrap();
        sink.start().unwrap();
        assert_eq!(sink.write(&pattern(200)).unwrap(), 100);
        sink.drain(&|| true).unwrap();
        sink.close();
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn short_resampled_track_starts_during_drain_and_keeps_every_frame() {
        let dev = FakeDevice::phone();
        let captured = Arc::clone(&dev.captured);
        let running = Arc::clone(&dev.running);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(44_100)).unwrap();
        sink.start().unwrap();
        let input = sine(1_000.0, 44_100.0, 100, 2);
        assert_eq!(sink.write(&input).unwrap(), 100);
        assert!(!running.load(Ordering::SeqCst));
        sink.drain(&|| false).unwrap();
        sink.close();
        assert_eq!(captured.lock().unwrap().samples.len(), (100u64 * 48_000).div_ceil(44_100) as usize * 2);
    }

    #[test]
    fn a_matching_rate_is_delivered_bit_for_bit_in_integer_format() {
        let dev = FakeDevice::usb_dac();
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(96_000)).expect("open");
        assert_eq!(sink.granted().unwrap().rate, 96_000);
        assert!(sink.transport_is_bit_perfect());
        sink.start().expect("start");
        let data = pattern(96_000 * 2); // one second: more than the 0.5 s ring target
        write_all(&mut sink, &data, 2);
        sink.drain(&|| false).unwrap();
        sink.close();
        let c = captured.lock().unwrap();
        assert_eq!(c.format, Some(OutFormat::I32));
        assert_eq!(c.samples.len(), data.len(), "nothing lost, nothing added");
        assert!(c.samples.iter().zip(&data).all(|(g, d)| *g == f64::from(*d)), "not bit-exact");
    }

    #[test]
    fn a_32_bit_source_survives_the_ultra_ring_and_i32_callback() {
        let dev = FakeDevice::usb_dac();
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        let input = StreamInfo {
            sample_rate: 96_000,
            channels: 2,
            bits_per_sample: Some(32),
        };
        sink.open(input).expect("open full-resolution I32 stream");
        assert!(sink.transport_is_bit_perfect());
        assert_eq!(sink.granted().unwrap().format, OutFormat::I32);
        sink.start().expect("start");

        let source = [i32::MIN, i32::MAX, -1, 0, 1, 0x1234_5678, -0x0123_4567, 1];
        let data: Vec<f64> = (0..4_096 * 2)
            .map(|i| f64::from(source[i % source.len()]) / 2_147_483_648.0)
            .collect();
        write_all(&mut sink, &data, 2);
        sink.drain(&|| false).unwrap();
        sink.close();

        let output = captured.lock().unwrap();
        assert_eq!(output.format, Some(OutFormat::I32));
        assert_eq!(output.samples.len(), data.len(), "no frames lost or added");
        assert_eq!(output.samples, data, "all 32 source bits survive the ring and callback");
    }

    #[test]
    fn maximum_supported_rate_preserves_all_32_bits_and_stops_callbacks_on_close() {
        let dev = FakeDevice::new(vec![384_000], 384_000, OutFormat::I32, true, false, false);
        let captured = Arc::clone(&dev.captured);
        let callbacks = Arc::clone(&dev.callbacks);
        let running = Arc::clone(&dev.running);
        let mut sink = UltraSink::new(dev);
        let info = StreamInfo { sample_rate: 384_000, channels: 2, bits_per_sample: Some(32) };
        sink.open(info).unwrap();
        assert_eq!(sink.granted(), Some(Granted { rate: 384_000, format: OutFormat::I32, exclusive: true }));
        assert!(sink.transport_is_bit_perfect());
        assert!(sink.open.as_ref().unwrap().resample.is_none());
        sink.start().unwrap();
        let data: Vec<f64> = (0..8192).map(|i| {
            let value = (i as i32).wrapping_mul(0x1234_5679);
            f64::from(value) / 2_147_483_648.0
        }).collect();
        write_all(&mut sink, &data, 2);
        sink.drain(&|| false).unwrap();
        sink.close();
        assert_eq!(captured.lock().unwrap().samples, data);
        assert!(sink.open.is_none());
        assert!(!running.load(Ordering::SeqCst));
        assert!(sink.dev.runner.is_none());
        let before = callbacks.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(callbacks.load(Ordering::SeqCst), before);
    }

    #[test]
    fn the_engine_never_gets_further_ahead_than_the_fill_target() {
        let dev = FakeDevice::usb_dac(); // never started in this test: nothing is consumed
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).expect("open");
        let data = pattern(48_000 * 2 * 2); // two seconds
        let mut taken = 0usize;
        let mut at = 0;
        for _ in 0..200 {
            let frames = sink.write(&data[at..]).unwrap();
            at += frames * 2;
            taken += frames;
            if frames == 0 {
                break;
            }
        }
        let target_frames = 48_000 * FILL_MS / 1000;
        assert_eq!(taken, target_frames, "exactly the fill target, then it says no");
        let before = Instant::now();
        assert_eq!(sink.write(&data[at..]).unwrap(), 0);
        assert!(before.elapsed() >= Duration::from_millis(40), "a full ring is waited on, not spun on");
        // the unplayed audio is reported, so the saved position does not run ahead
        assert_eq!(sink.queued_frames(), target_frames as u64 + 480);
    }

    #[test]
    fn producer_wait_scales_with_pcm_reserve_and_bounds_control_latency() {
        for rate in [8_000, 44_100, 48_000, 96_000, 384_000] {
            assert_eq!(refill_wait(fill_frames(rate), rate), Duration::from_millis(40));
            assert_eq!(refill_wait(rate as usize / 50, rate), Duration::from_millis(10));
            assert_eq!(refill_wait(0, rate), Duration::from_millis(1));
        }
    }

    #[test]
    fn queued_frames_shrinks_as_the_callback_plays() {
        let dev = FakeDevice::usb_dac();
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).expect("open");
        let data = pattern(48_000 * 2);
        write_all(&mut sink, &data[..24_000 * 2], 2);
        let before = sink.queued_frames();
        sink.start().unwrap();
        let started = Instant::now();
        while sink.queued_frames() == before {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        }
        assert!(sink.queued_frames() < before);
        sink.close();
    }

    #[test]
    fn a_locked_rate_goes_through_the_resampler_and_keeps_the_length() {
        let dev = FakeDevice::phone();
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(44_100)).expect("open");
        assert!(!sink.transport_is_bit_perfect());
        let g = sink.granted().unwrap();
        assert_eq!(g.rate, 48_000);
        sink.start().unwrap();
        let input = sine(1_000.0, 44_100.0, 44_100, 2); // one second
        for piece in input.chunks(2 * 4_096) {
            write_all(&mut sink, piece, 2);
        }
        sink.drain(&|| false).unwrap();
        sink.close();
        let c = captured.lock().unwrap();
        assert_eq!(c.format, Some(OutFormat::I16));
        let got: Vec<f64> = c.samples.clone();
        assert_eq!(got.len(), 48_000 * 2, "one second at 48 kHz, both channels");
        // 16-bit device: quantisation noise sits around -100 dB
        let (amplitude, residual) = fit_sine(&got, 2, 1_000.0, 48_000.0, 1_000);
        assert!((amplitude - 0.5).abs() < 0.001, "{amplitude}");
        assert!(residual < -90.0, "{residual:.1} dB");
    }

    #[test]
    fn pause_keeps_the_audio_and_start_continues_where_it_stopped() {
        let dev = FakeDevice::usb_dac();
        let captured = Arc::clone(&dev.captured);
        let callbacks = Arc::clone(&dev.callbacks);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).expect("open");
        let data = pattern(48_000 * 2 / 2); // half a second
        write_all(&mut sink, &data, 2);
        sink.start().unwrap();
        let started = Instant::now();
        while captured.lock().unwrap().samples.len() < 2_000 {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
        sink.pause().unwrap();
        thread::sleep(Duration::from_millis(30)); // a callback in flight may still finish
        let at_pause = captured.lock().unwrap().samples.len();
        let calls = callbacks.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(captured.lock().unwrap().samples.len(), at_pause, "paused: nothing is played");
        assert_eq!(callbacks.load(Ordering::SeqCst), calls);
        sink.start().unwrap();
        sink.drain(&|| false).unwrap();
        sink.close();
        let c = captured.lock().unwrap();
        assert_eq!(c.samples.len(), data.len(), "everything was played exactly once");
        assert!(c.samples.iter().zip(&data).all(|(g, d)| *g == f64::from(*d)), "order kept across the pause");
    }

    #[test]
    fn a_broken_stream_makes_write_fail_and_a_reopen_starts_clean() {
        let dev = FakeDevice::usb_dac();
        let failed = Arc::clone(&dev.failed);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).expect("open");
        assert!(sink.write(&pattern(960)).is_ok());
        failed.store(true, Ordering::SeqCst);
        assert_eq!(sink.write(&pattern(960)).unwrap_err().kind, ErrorKind::OutputWrite);
        // what the engine does: close, open again
        sink.close();
        sink.open(stereo(48_000)).expect("reopen");
        assert!(sink.write(&pattern(960)).is_ok(), "attach cleared the failure");
        assert_eq!(sink.queued_frames(), 480 + 480, "the new ring started empty");
    }

    #[test]
    fn drain_reports_a_disconnected_device() {
        let dev = FakeDevice::usb_dac();
        let failed = Arc::clone(&dev.failed);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).unwrap();
        failed.store(true, Ordering::SeqCst);
        assert_eq!(sink.drain(&|| false).unwrap_err().kind, ErrorKind::OutputWrite);
        assert!(sink.drain(&|| true).is_ok());
    }

    #[test]
    fn drain_obeys_the_abort_request() {
        let dev = FakeDevice::usb_dac(); // never started: the ring would never empty
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(48_000)).expect("open");
        write_all(&mut sink, &pattern(48_000), 2);
        let started = Instant::now();
        let flag = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::clone(&flag);
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag2.store(true, Ordering::SeqCst);
        });
        sink.drain(&|| flag.load(Ordering::SeqCst)).unwrap();
        t.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "abort was ignored");
    }

    #[test]
    fn a_huge_packet_through_the_resampler_does_not_look_like_a_stuck_output() {
        // One 1.5 s chunk (a very large FLAC block) converted at once leaves far more than the
        // ring can take. Every `write` that makes no progress must have waited, so that the
        // engine's stall detector (50 such writes in a row) cannot trip while audio is playing.
        let dev = FakeDevice::phone();
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(stereo(44_100)).expect("open");
        sink.start().unwrap();
        let big = sine(1_000.0, 44_100.0, 66_150, 2); // 1.5 s in one chunk
        assert_eq!(sink.write(&big).unwrap(), 66_150, "the chunk is taken at once");
        let mut no_progress = 0;
        let started = Instant::now();
        while sink.queued_frames() > 2_000 {
            assert!(started.elapsed() < Duration::from_secs(10));
            let n = sink.write(&[]).unwrap(); // pushes what is pending, nothing new
            if n == 0 {
                no_progress += 1;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(no_progress < 50, "{no_progress} no-progress writes while draining");
        sink.drain(&|| false).unwrap();
        sink.close();
        assert!(captured.lock().unwrap().samples.len() > 2 * 70_000, "all of it was played");
    }

    #[test]
    fn mono_files_work_too() {
        let dev = FakeDevice::usb_dac();
        let captured = Arc::clone(&dev.captured);
        let mut sink = UltraSink::new(dev);
        sink.open(StreamInfo {
            sample_rate: 48_000,
            channels: 1,
            bits_per_sample: Some(24),
        }).expect("open");
        sink.start().unwrap();
        let data = pattern(10_000);
        write_all(&mut sink, &data, 1);
        sink.drain(&|| false).unwrap();
        sink.close();
        assert_eq!(captured.lock().unwrap().samples.len(), data.len());
    }
}
