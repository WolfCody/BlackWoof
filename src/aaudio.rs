//! Minimal AAudio binding (NDK, API 28+) and the `Sink` built on it.
//!
//! AAudio streams are not thread-safe, so a stream is created, used and closed on the
//! playback thread only. Output is blocking writes, so the thread sleeps while the system
//! drains the buffer. No logging: failures come back as `Error` values.
//!
//! Quality: the stream is opened as 32-bit float at the file's own sample rate and channel
//! count. Float is what Android's mixer works in and holds every 16/24-bit sample exactly, so
//! this code truncates and resamples nothing; whatever the device can do beyond that is the
//! system's decision. 16-bit PCM is only a fallback for a device that refuses float.
//!
//! Two users of this file:
//! * `AAudioSink`: the Gaming mode. Blocking writes into a shared stream.
//! * `AAudioDevice`: the Professional mode. An exclusive (or, if the system insists, shared)
//!   stream with a data callback, which only pulls from the ring that `ultra` fills.

use std::os::raw::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::os::raw::{c_char, c_int};

use crate::audio_engine::{f32_to_i16, f64_to_i16, Sink};
use crate::decoder::StreamInfo;
use crate::error::{Error, ErrorKind};
use crate::ultra::{Device, EdgeSignal, Feeder, Granted, OutFormat, Pipe, Request};
use std::time::{Duration, Instant};

#[repr(C)]
struct AAudioStreamBuilder {
    _private: [u8; 0],
}

#[repr(C)]
struct AAudioStream {
    _private: [u8; 0],
}

// Values from <aaudio/AAudio.h>.
const OK: i32 = 0;
const DIRECTION_OUTPUT: i32 = 0;
const SHARING_EXCLUSIVE: i32 = 0;
const SHARING_SHARED: i32 = 1;
const FORMAT_UNSPECIFIED: i32 = 0;
const FORMAT_PCM_I16: i32 = 1;
const FORMAT_PCM_FLOAT: i32 = 2;
/// API 31 and later; older systems refuse these two and the negotiation moves on.
const FORMAT_PCM_I24_PACKED: i32 = 3;
const FORMAT_PCM_I32: i32 = 4;
const PERFORMANCE_NONE: i32 = 10;
const PERFORMANCE_POWER_SAVING: i32 = 11;
const PERFORMANCE_LOW_LATENCY: i32 = 12;
const CALLBACK_CONTINUE: i32 = 0;
const USAGE_MEDIA: i32 = 1;
const CONTENT_TYPE_MUSIC: i32 = 2;
const STATE_PAUSING: i32 = 5;
const STATE_PAUSED: i32 = 6;
const STATE_STOPPING: i32 = 9;
const STATE_STOPPED: i32 = 10;

/// Upper bound for one blocking write. The legacy (AudioTrack) path ignores it and blocks
/// until there is room; the MMAP path honours it. Either way `write_all` copes.
const WRITE_TIMEOUT_NS: i64 = 200_000_000;
const PAUSE_WAIT_NS: i64 = 100_000_000;
const DRAIN_SLICE_NS: i64 = 100_000_000;
/// 30 slices of 100 ms: the longest wait for the tail of the buffer to play out.
const DRAIN_MAX_SLICES: u32 = 30;

type DataCallback = unsafe extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, i32) -> i32;
type ErrorCallback = unsafe extern "C" fn(*mut AAudioStream, *mut c_void, i32);

#[link(name = "aaudio")]
extern "C" {
    fn AAudioStreamBuilder_setDataCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<DataCallback>,
        user_data: *mut c_void,
    );
    fn AAudioStreamBuilder_setErrorCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<ErrorCallback>,
        user_data: *mut c_void,
    );
    fn AAudioStream_getSharingMode(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getBufferSizeInFrames(stream: *mut AAudioStream) -> i32;

    fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
    fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
    fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, mode: i32);
    fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, rate: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: *mut AAudioStreamBuilder, count: i32);
    fn AAudioStreamBuilder_setBufferCapacityInFrames(builder: *mut AAudioStreamBuilder, frames: i32);
    fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
    fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
    // API 28:
    fn AAudioStreamBuilder_setUsage(builder: *mut AAudioStreamBuilder, usage: i32);
    fn AAudioStreamBuilder_setContentType(builder: *mut AAudioStreamBuilder, content: i32);
    fn AAudioStreamBuilder_openStream(
        builder: *mut AAudioStreamBuilder,
        stream: *mut *mut AAudioStream,
    ) -> i32;
    fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> i32;

    fn AAudioStream_close(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_requestStart(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_requestPause(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_requestStop(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getState(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesWritten(stream: *mut AAudioStream) -> i64;
    fn AAudioStream_getFramesRead(stream: *mut AAudioStream) -> i64;
    fn AAudioStream_waitForStateChange(
        stream: *mut AAudioStream,
        input_state: i32,
        next_state: *mut i32,
        timeout_ns: i64,
    ) -> i32;
    fn AAudioStream_write(
        stream: *mut AAudioStream,
        buffer: *const c_void,
        num_frames: i32,
        timeout_ns: i64,
    ) -> i32;
    fn AAudioStream_getSampleRate(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getChannelCount(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFormat(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getBufferCapacityInFrames(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_setBufferSizeInFrames(stream: *mut AAudioStream, frames: i32) -> i32;
}

// Capture policy was introduced in API 29. Resolve it lazily rather than importing
// API-29 symbols into the API-28-compatible shared object. No work in the audio callback.
const ALLOW_CAPTURE_BY_NONE: i32 = 3;
type SetCapture = unsafe extern "C" fn(*mut AAudioStreamBuilder, i32);
type GetCapture = unsafe extern "C" fn(*mut AAudioStream) -> i32;

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
}

static CAPTURE_API: OnceLock<Option<(SetCapture, GetCapture)>> = OnceLock::new();
static STREAMER: AtomicBool = AtomicBool::new(false);

fn capture_api() -> Option<(SetCapture, GetCapture)> {
    *CAPTURE_API.get_or_init(|| unsafe {
        // RTLD_NOW = 2. Keep the successful library reference for process lifetime,
        // so the cached function pointers cannot become dangling.
        let handle = dlopen(c"libaaudio.so".as_ptr(), 2);
        if handle.is_null() { return None; }
        let set = dlsym(handle, c"AAudioStreamBuilder_setAllowedCapturePolicy".as_ptr());
        let get = dlsym(handle, c"AAudioStream_getAllowedCapturePolicy".as_ptr());
        if set.is_null() || get.is_null() {
            dlclose(handle);
            return None;
        }
        Some((std::mem::transmute::<*mut c_void, SetCapture>(set),
              std::mem::transmute::<*mut c_void, GetCapture>(get)))
    })
}

pub fn set_streamer(enabled: bool) -> bool {
    if enabled && capture_api().is_none() { return false; }
    STREAMER.store(enabled, Ordering::Release);
    true
}

/// Apply and later verify the same policy snapshot for a newly opened stream.
unsafe fn capture_request(builder: *mut AAudioStreamBuilder) -> Result<Option<GetCapture>, ()> {
    if !STREAMER.load(Ordering::Acquire) { return Ok(None); }
    let (set, get) = capture_api().ok_or(())?;
    set(builder, ALLOW_CAPTURE_BY_NONE);
    Ok(Some(get))
}

unsafe fn capture_granted(stream: *mut AAudioStream, get: Option<GetCapture>) -> bool {
    get.is_none_or(|read| read(stream) == ALLOW_CAPTURE_BY_NONE)
}

pub struct AAudioSink {
    stream: *mut AAudioStream,
    channels: usize,
    max_write_frames: usize,
    /// `requestStart` succeeded and the stream has not been stopped since.
    started: bool,
    /// The stream takes 16-bit integers (the fallback); `write` converts into `pcm`.
    int16: bool,
    pcm: Vec<i16>,
    /// Gaming's shared float stream is an intentional f64 -> f32 format conversion.
    float_pcm: Vec<f32>,
    /// Number of converted samples in the current chunk; zero after reopening.
    prepared: usize,
}

impl AAudioSink {
    pub fn new() -> AAudioSink {
        AAudioSink {
            stream: ptr::null_mut(),
            channels: 0,
            max_write_frames: 0,
            started: false,
            int16: false,
            pcm: Vec::new(),
            float_pcm: Vec::new(),
            prepared: 0,
        }
    }

    /// `data` must cover the requested whole frames in this stream's format.
    unsafe fn submit(&mut self, data: *const c_void, frames: usize) -> Result<usize, Error> {
        let frames = frames.min(self.max_write_frames) as i32;
        if frames == 0 { return Ok(0); }
        if !self.started {
            // AAudio requires timeout 0 for pre-start writes. Queue real audio
            // before the device runs. Routes that refuse priming use normal writes.
            let primed = AAudioStream_write(self.stream, data, frames, 0);
            if AAudioStream_requestStart(self.stream) != OK {
                return Err(Error::new(ErrorKind::OutputControl));
            }
            self.started = true;
            if primed > 0 { return Ok(primed as usize); }
        }
        let written = AAudioStream_write(self.stream, data, frames, WRITE_TIMEOUT_NS);
        if written < 0 {
            Err(Error::new(ErrorKind::OutputWrite))
        } else {
            Ok(written as usize)
        }
    }
}

/// Opens an output stream for `info` and returns it, or null on any failure (nothing leaks).
/// `format` is the format asked for. The stream must match the data in rate and channel
/// count and come back as float or 16-bit: a different rate would play at the wrong speed.
///
/// # Safety
/// Plain NDK calls. The builder is deleted before returning; a stream that does not match
/// is closed here, so the only stream that leaves this function is one the caller owns.
unsafe fn open_stream(info: StreamInfo, format: i32, buffered: bool) -> *mut AAudioStream {
    let mut builder: *mut AAudioStreamBuilder = ptr::null_mut();
    if AAudio_createStreamBuilder(&mut builder) != OK || builder.is_null() {
        return ptr::null_mut();
    }
    AAudioStreamBuilder_setDirection(builder, DIRECTION_OUTPUT);
    AAudioStreamBuilder_setSharingMode(builder, SHARING_SHARED);
    // Music, not games: battery over latency (the system picks the buffer sizes).
    AAudioStreamBuilder_setPerformanceMode(builder, PERFORMANCE_POWER_SAVING);
    // A modest 150 ms capacity hint permits larger blocking writes and fewer
    // wakeups when the shared route supports it. A rejected hint is retried with
    // Android's default. Professional's separate builder is untouched.
    if buffered {
        let frames = (u64::from(info.sample_rate) * 150 / 1000).clamp(1024, 32_768);
        AAudioStreamBuilder_setBufferCapacityInFrames(builder, frames as i32);
    }
    AAudioStreamBuilder_setUsage(builder, USAGE_MEDIA);
    AAudioStreamBuilder_setContentType(builder, CONTENT_TYPE_MUSIC);
    AAudioStreamBuilder_setFormat(builder, format);
    AAudioStreamBuilder_setSampleRate(builder, info.sample_rate as i32);
    AAudioStreamBuilder_setChannelCount(builder, info.channels as i32);
    let capture = match capture_request(builder) {
        Ok(capture) => capture,
        Err(()) => { AAudioStreamBuilder_delete(builder); return ptr::null_mut(); }
    };

    let mut stream: *mut AAudioStream = ptr::null_mut();
    let result = AAudioStreamBuilder_openStream(builder, &mut stream);
    AAudioStreamBuilder_delete(builder);
    if result != OK || stream.is_null() {
        return ptr::null_mut();
    }

    let actual = AAudioStream_getFormat(stream);
    let same = capture_granted(stream, capture)
        && AAudioStream_getSampleRate(stream) == info.sample_rate as i32
        && AAudioStream_getChannelCount(stream) == info.channels as i32
        && (actual == FORMAT_PCM_FLOAT || actual == FORMAT_PCM_I16);
    if !same {
        AAudioStream_close(stream);
        return ptr::null_mut();
    }

    // Use the whole buffer: fewer wake-ups, more tolerance to a busy CPU.
    let capacity = AAudioStream_getBufferCapacityInFrames(stream);
    if capacity > 0 {
        AAudioStream_setBufferSizeInFrames(stream, capacity);
    }
    stream
}

impl Sink for AAudioSink {
    fn open(&mut self, info: StreamInfo) -> Result<(), Error> {
        self.close();
        // SAFETY: `open_stream` returns null or a live stream that this sink then owns. The
        // stream pointer is stored only after the format is known.
        let (stream, actual) = unsafe {
            let mut stream = open_stream(info, FORMAT_PCM_FLOAT, true);
            if stream.is_null() { stream = open_stream(info, FORMAT_PCM_FLOAT, false); }
            if stream.is_null() { stream = open_stream(info, FORMAT_PCM_I16, true); }
            if stream.is_null() { stream = open_stream(info, FORMAT_PCM_I16, false); }

            if stream.is_null() {
                return Err(Error::new(ErrorKind::OutputOpen));
            }
            (stream, AAudioStream_getFormat(stream))
        };
        self.stream = stream;
        self.int16 = actual == FORMAT_PCM_I16;
        self.channels = info.channels as usize;
        // Bound a legacy blocking write even for 8 kHz input or giant FLAC blocks.
        self.max_write_frames = (info.sample_rate as usize / 10).max(1);
        self.started = false;
        Ok(())
    }

    fn start(&mut self) -> Result<(), Error> {
        let failed = Error::new(ErrorKind::OutputControl);
        if self.stream.is_null() {
            return Err(failed);
        }
        // SAFETY: `stream` is a live stream owned by this sink.
        // Only resume here. A newly opened stream is primed by submit().
        if self.started && unsafe { AAudioStream_requestStart(self.stream) } != OK {
            return Err(failed);
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<(), Error> {
        let failed = Error::new(ErrorKind::OutputControl);
        if self.stream.is_null() {
            return Err(failed);
        }
        // SAFETY: `stream` is a live stream owned by this sink.
        if !self.started || unsafe { pause_stream(self.stream) } { Ok(()) } else { Err(failed) }
    }

    fn paused_queued_frames(&self) -> u64 {
        if self.stream.is_null() || !self.started { return 0; }
        // Sample once when frozen. Do not query AAudio counters on every write.
        unsafe {
            let written = AAudioStream_getFramesWritten(self.stream);
            let read = AAudioStream_getFramesRead(self.stream);
            if read < 0 || written < read { return 0; }
            (written - read) as u64
        }
    }

    fn write(&mut self, samples: &[f64]) -> Result<usize, Error> {
        self.begin_chunk();
        self.write_chunk(samples, 0)
    }

    fn begin_chunk(&mut self) { self.prepared = 0; }

    fn accepts_f32(&self) -> bool { !self.int16 }

    fn write_f32_chunk(&mut self, samples: &[f32], offset: usize) -> Result<usize, Error> {
        if self.stream.is_null() || self.channels == 0 || offset > samples.len()
            || !offset.is_multiple_of(self.channels) {
            return Err(Error::new(ErrorKind::OutputWrite));
        }
        let frames = (samples.len() - offset) / self.channels;
        let data = if self.int16 {
            // A route may reopen in I16 halfway through a prepared float chunk.
            if self.prepared != samples.len() {
                self.pcm.clear();
                self.pcm.extend(samples.iter().copied().map(f32_to_i16));
                self.prepared = samples.len();
            }
            self.pcm[offset..].as_ptr().cast()
        } else {
            samples[offset..].as_ptr().cast()
        };
        // SAFETY: only the selected buffer is read and it lives through submit.
        unsafe { self.submit(data, frames) }
    }

    fn write_chunk(&mut self, samples: &[f64], offset: usize) -> Result<usize, Error> {
        if self.stream.is_null() || self.channels == 0 || offset > samples.len()
            || !offset.is_multiple_of(self.channels)
        {
            return Err(Error::new(ErrorKind::OutputWrite));
        }
        let frames = (samples.len() - offset) / self.channels;
        if frames == 0 {
            return Ok(0);
        }
        let used = samples.len() - samples.len() % self.channels;
        // AAudio can accept only part of a write. Convert once for that chunk, then
        // reuse the already converted suffix. Reopening may change the granted format.
        if self.prepared != used {
            if self.int16 {
                self.pcm.clear();
                self.pcm.extend(samples[..used].iter().map(|&s| f64_to_i16(s)));
            } else {
                self.float_pcm.clear();
                self.float_pcm.extend(samples[..used].iter().map(|&s| s as f32));
            }
            self.prepared = used;
        }
        let data: *const c_void = if self.int16 {
            self.pcm[offset..].as_ptr() as *const c_void
        } else {
            self.float_pcm[offset..].as_ptr() as *const c_void
        };
        // SAFETY: `data` points at `frames * channels` values in the format the stream was
        // opened with (f32 from `float_pcm`, or i16 from `pcm`); both outlive the call.
        unsafe { self.submit(data, frames) }
    }

    fn drain(&mut self, should_abort: &dyn Fn() -> bool) -> Result<(), Error> {
        if should_abort() || !self.started { return Ok(()); }
        let failed = Error::new(ErrorKind::OutputWrite);
        if self.stream.is_null() { return Err(failed); }
        // SAFETY: `stream` is a live stream owned by this sink. For an output stream,
        // requestStop lets the data already in the buffer play out before stopping.
        unsafe {
            if AAudioStream_requestStop(self.stream) != OK {
                return Err(failed);
            }
            self.started = false;
            let mut state = AAudioStream_getState(self.stream);
            let mut slices = 0u32;
            while state == STATE_STOPPING && slices < DRAIN_MAX_SLICES && !should_abort() {
                // Count every call, even a spurious successful return with unchanged state.
                // A buggy driver must not keep the Gaming worker in this loop forever.
                slices += 1;
                let mut next: i32 = state;
                if AAudioStream_waitForStateChange(self.stream, state, &mut next, DRAIN_SLICE_NS)
                    == OK
                {
                    state = next;
                } else {
                    state = AAudioStream_getState(self.stream);
                }
            }
            if should_abort() || state == STATE_STOPPED {
                Ok(())
            } else {
                Err(failed)
            }
        }
    }

    fn close(&mut self) {
        self.prepared = 0;
        if self.stream.is_null() {
            return;
        }
        // SAFETY: `stream` is a live stream owned by this sink and is not used after close.
        unsafe {
            if self.started && AAudioStream_requestPause(self.stream) == OK {
                // Let the pause ramp finish so the cut is not abrupt (bounded wait).
                let state = AAudioStream_getState(self.stream);
                if state == STATE_PAUSING {
                    let mut next: i32 = state;
                    let _ = AAudioStream_waitForStateChange(
                        self.stream,
                        state,
                        &mut next,
                        PAUSE_WAIT_NS,
                    );
                }
            }
            let _ = AAudioStream_close(self.stream);
        }
        self.stream = ptr::null_mut();
        self.started = false;
    }
}

impl Drop for AAudioSink {
    fn drop(&mut self) {
        self.close();
    }
}

// ---- Professional mode: a stream with a data callback ---------------------------------------

/// Shared between the error callback (another thread) and the engine thread.
struct Flags {
    failed: AtomicBool,
}

/// The data callback. Runs on AAudio's real-time thread: it only moves samples from the ring
/// into the buffer AAudio hands over (`ultra::Feeder::fill_raw`). No allocation, no lock, no
/// system call, no JNI, no logging. A panic is caught and costs one buffer of silence instead
/// of the whole process.
unsafe extern "C" fn data_callback(
    _stream: *mut AAudioStream,
    user: *mut c_void,
    audio: *mut c_void,
    frames: i32,
) -> i32 {
    // SAFETY: `user` is the `Box<Feeder>` made in `attach`. It is freed only after
    // `AAudioStream_close` has returned, after which no callback runs, and AAudio never runs
    // two data callbacks of one stream at the same time.
    if user.is_null() || audio.is_null() || frames <= 0 { return CALLBACK_CONTINUE; }
    let feeder = &mut *(user as *mut Feeder);
    feeder.fill_or_silence(audio, frames as usize);
    CALLBACK_CONTINUE
}

/// Called by AAudio on its own thread when the stream breaks (a device was unplugged). It only
/// raises a flag; the engine thread sees it on its next write and reopens the output.
unsafe extern "C" fn error_callback(_stream: *mut AAudioStream, user: *mut c_void, _error: i32) {
    // SAFETY: `user` is the `Arc<Flags>` raw pointer made in `attach`, released only after the
    // stream is closed.
    let flags = &*(user as *const Flags);
    flags.failed.store(true, Ordering::SeqCst);
}

fn to_aaudio(format: OutFormat) -> i32 {
    match format {
        OutFormat::F32 => FORMAT_PCM_FLOAT,
        OutFormat::I32 => FORMAT_PCM_I32,
        OutFormat::I24 => FORMAT_PCM_I24_PACKED,
        OutFormat::I16 => FORMAT_PCM_I16,
    }
}

fn from_aaudio(format: i32) -> Option<OutFormat> {
    match format {
        FORMAT_PCM_FLOAT => Some(OutFormat::F32),
        FORMAT_PCM_I32 => Some(OutFormat::I32),
        FORMAT_PCM_I24_PACKED => Some(OutFormat::I24),
        FORMAT_PCM_I16 => Some(OutFormat::I16),
        _ => None,
    }
}

/// The Android stream behind `ultra::UltraSink`.
pub struct AAudioDevice {
    stream: *mut AAudioStream,
    /// The callback's end of the ring, boxed so that its address (the callback's user data)
    /// does not move. Freed in `close`, after the stream.
    feeder: *mut Feeder,
    flags: Option<Arc<Flags>>,
    /// One more strong reference to `flags`, owned by the error callback's user data.
    flags_raw: *const Flags,
    started: bool,
    buffer_frames: u64,
    edges: Option<Arc<EdgeSignal>>,
}

impl AAudioDevice {
    pub fn new() -> AAudioDevice {
        AAudioDevice {
            stream: ptr::null_mut(),
            feeder: ptr::null_mut(),
            flags: None,
            flags_raw: ptr::null(),
            started: false,
            buffer_frames: 0,
            edges: None,
        }
    }

}

/// A pause request is asynchronous. A timeout or disconnect must not leave a
/// worker asleep while its output is still active. Called only by the stream owner.
unsafe fn pause_stream(stream: *mut AAudioStream) -> bool {
    if AAudioStream_requestPause(stream) != OK { return false; }
    let mut state = AAudioStream_getState(stream);
    if state == STATE_PAUSING {
        let _ = AAudioStream_waitForStateChange(stream, STATE_PAUSING, &mut state, PAUSE_WAIT_NS);
    }
    state == STATE_PAUSED
}

impl Device for AAudioDevice {
    fn attach(&mut self, feeder: Feeder) {
        self.close();
        self.feeder = Box::into_raw(Box::new(feeder));
        let flags = Arc::new(Flags { failed: AtomicBool::new(false) });
        self.flags_raw = Arc::into_raw(Arc::clone(&flags));
        self.flags = Some(flags);
    }

    fn try_open(&mut self, request: &Request) -> Option<Granted> {
        if self.feeder.is_null() {
            return None;
        }
        if !self.stream.is_null() {
            self.discard();
        }
        // A rejected candidate may have reported a disconnect. Its callbacks have stopped
        // after close; do not carry the failure into the next negotiation attempt.
        if let Some(flags) = &self.flags { flags.failed.store(false, Ordering::Release); }
        // SAFETY: plain NDK calls. The builder is deleted on every path. The user data pointers
        // (`feeder`, `flags_raw`) stay valid until `close`, which runs after the stream is
        // closed. A stream is stored in `self` only after it passed every check below.
        unsafe {
            let mut builder: *mut AAudioStreamBuilder = ptr::null_mut();
            if AAudio_createStreamBuilder(&mut builder) != OK || builder.is_null() {
                return None;
            }
            AAudioStreamBuilder_setDirection(builder, DIRECTION_OUTPUT);
            if request.exclusive {
                AAudioStreamBuilder_setSharingMode(builder, SHARING_EXCLUSIVE);
                AAudioStreamBuilder_setPerformanceMode(builder, PERFORMANCE_LOW_LATENCY);
            } else {
                AAudioStreamBuilder_setSharingMode(builder, SHARING_SHARED);
                AAudioStreamBuilder_setPerformanceMode(builder, PERFORMANCE_NONE);
            }
            AAudioStreamBuilder_setUsage(builder, USAGE_MEDIA);
            AAudioStreamBuilder_setContentType(builder, CONTENT_TYPE_MUSIC);
            AAudioStreamBuilder_setFormat(
                builder,
                request.format.map_or(FORMAT_UNSPECIFIED, to_aaudio),
            );
            AAudioStreamBuilder_setSampleRate(builder, request.rate.map_or(0, |r| r as i32));
            AAudioStreamBuilder_setChannelCount(builder, request.channels as i32);
            AAudioStreamBuilder_setDataCallback(
                builder,
                Some(data_callback),
                self.feeder as *mut c_void,
            );
            AAudioStreamBuilder_setErrorCallback(
                builder,
                Some(error_callback),
                self.flags_raw as *mut c_void,
            );

            let capture = match capture_request(builder) {
                Ok(capture) => capture,
                Err(()) => { AAudioStreamBuilder_delete(builder); return None; }
            };
            let mut stream: *mut AAudioStream = ptr::null_mut();
            let result = AAudioStreamBuilder_openStream(builder, &mut stream);
            AAudioStreamBuilder_delete(builder);
            if result != OK || stream.is_null() {
                return None;
            }

            if !capture_granted(stream, capture) {
                AAudioStream_close(stream);
                return None;
            }
            let rate = AAudioStream_getSampleRate(stream);
            let channels = AAudioStream_getChannelCount(stream);
            let format = from_aaudio(AAudioStream_getFormat(stream));
            let exclusive = AAudioStream_getSharingMode(stream) == SHARING_EXCLUSIVE;
            let Some(format) = format else {
                AAudioStream_close(stream);
                return None;
            };
            if rate <= 0 || channels != request.channels as i32 {
                AAudioStream_close(stream);
                return None;
            }

            // The stream is open but not started, so no callback can be running yet.
            (*self.feeder).configure(format, request.channels);
            self.edges = Some((*self.feeder).enable_edges(rate as u32));
            let capacity = AAudioStream_getBufferCapacityInFrames(stream);
            if capacity > 0 {
                AAudioStream_setBufferSizeInFrames(stream, capacity);
            }
            self.buffer_frames = AAudioStream_getBufferSizeInFrames(stream).max(0) as u64;
            self.stream = stream;
            self.started = false;
            Some(Granted { rate: rate as u32, format, exclusive })
        }
    }

    fn prepare_ring(&mut self, frames: usize, channels: usize) -> Option<Pipe> {
        if self.stream.is_null() || self.feeder.is_null() || self.started || self.failed() {
            return None;
        }
        // SAFETY: negotiation has finished and the stream has never started, so its
        // data callback cannot be running. Keep the boxed feeder's address unchanged.
        Some(unsafe { (*self.feeder).prepare_ring(frames, channels) })
    }

    fn discard(&mut self) {
        if self.stream.is_null() {
            return;
        }
        // SAFETY: `stream` is live and owned here. When close returns no callback runs.
        unsafe {
            let _ = AAudioStream_close(self.stream);
        }
        self.stream = ptr::null_mut();
        self.started = false;
        self.edges = None;
    }

    fn start(&mut self) -> bool {
        if self.stream.is_null() {
            return false;
        }
        // SAFETY: `stream` is live and owned here.
        if unsafe { AAudioStream_requestStart(self.stream) } != OK {
            return false;
        }
        self.started = true;
        true
    }

    fn pause(&mut self) -> bool {
        if self.stream.is_null() {
            return false;
        }
        // SAFETY: `stream` is live and owned here.
        unsafe { pause_stream(self.stream) }
    }

    fn smooth_stop(&mut self) {
        if self.stream.is_null() || !self.started || self.failed() { return; }
        let Some(edges) = self.edges.as_ref() else { return; };
        edges.request_stop();
        // The callback never waits. The owner thread waits only on interrupted tracks,
        // not on EOF, with bounded fallback for a disconnected/stalled Bluetooth route.
        let deadline = Instant::now() + Duration::from_millis(80);
        while !edges.silent() && !self.failed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if !edges.silent() || self.failed() { return; }
        unsafe {
            // Unlike pause, stop lets already submitted PCM play out (AAudio API 26).
            if AAudioStream_requestStop(self.stream) != OK { return; }
            self.started = false;
            let deadline = Instant::now() + Duration::from_millis(100);
            while AAudioStream_getState(self.stream) == STATE_STOPPING {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || self.failed() { break; }
                let mut next = STATE_STOPPING;
                let _ = AAudioStream_waitForStateChange(
                    self.stream, STATE_STOPPING, &mut next,
                    left.as_nanos().min(20_000_000) as i64);
                if next == STATE_STOPPING {
                    // Some drivers return immediately without a transition.
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    fn buffered_frames(&self) -> u64 {
        self.buffer_frames
    }

    fn failed(&self) -> bool {
        self.flags.as_ref().is_some_and(|f| f.failed.load(Ordering::Relaxed))
    }

    fn close(&mut self) {
        if !self.stream.is_null() {
            // SAFETY: `stream` is live and owned here.
            unsafe {
                if self.started {
                    let _ = pause_stream(self.stream);
                }
            }
            self.discard();
        }
        // The stream is closed, so nothing runs the callbacks any more: their data can go.
        if !self.feeder.is_null() {
            // SAFETY: made by `Box::into_raw` in `attach`, freed exactly once here.
            unsafe { drop(Box::from_raw(self.feeder)) };
            self.feeder = ptr::null_mut();
        }
        if !self.flags_raw.is_null() {
            // SAFETY: made by `Arc::into_raw` in `attach`, released exactly once here.
            unsafe { drop(Arc::from_raw(self.flags_raw)) };
            self.flags_raw = ptr::null();
        }
        self.flags = None;
    }
}

impl Drop for AAudioDevice {
    fn drop(&mut self) {
        self.close();
    }
}
