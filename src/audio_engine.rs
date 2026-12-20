//! Playback engine. One thread per track decodes and writes PCM to a `Sink`.
//!
//! No logging and no counters. Control is two flags behind one mutex; while paused the
//! thread sleeps on a condvar, so a paused or idle engine costs no CPU.
//!
//! Signal path: decoder (interleaved f64, exact for signed 32-bit PCM) -> equalizer
//! (untouched when off or flat) -> volume factor (untouched at unity) -> audio output.
//! Professional remains f64 through the ring and sinc resampler; only a device format change,
//! active DSP, or the Gaming shared-float output changes the samples.
//! A flat Gaming float stream can take the decoder's f32 chunk directly.
//!
//! Descriptor ownership: `Engine::play` takes the `File` by value. From that moment the
//! playback thread (or, if the thread cannot start, the failed `spawn`) owns it, and it is
//! closed exactly once, before the final state becomes visible to anyone.

use std::fs::File;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::decoder::{Decoder, StreamInfo, TrackTags};
use crate::equalizer::{EqControl, Equalizer};
use crate::error::{Error, ErrorKind};

/// Frames decoded and written per round. Larger means fewer wake-ups; to be tuned by
/// measurement in Stage 7.
pub const CHUNK_FRAMES: usize = 4096;

/// Lite uses approximately 100 ms per decode batch, capped for high-rate sources.
/// ULTRA keeps its existing 4096-frame processing cadence and output pipeline.
fn chunk_frames(mode: SoundMode, rate: u32) -> usize {
    match mode {
        SoundMode::Gaming => ((rate as usize) / 10).clamp(1024, 16_384),
        SoundMode::Professional => CHUNK_FRAMES,
    }
}
/// Output re-opens allowed per track (device switch, disconnect).
const MAX_REOPEN: u32 = 3;
/// Consecutive zero-progress writes before the output is re-opened.
const MAX_IDLE_WRITES: u32 = 50;
const IDLE_SLEEP: Duration = Duration::from_millis(10);

/// Audio output. Created, used and dropped on the playback thread only.
pub trait Sink {
    /// Opens the output for `info`. May be called again after `close` (re-open).
    fn open(&mut self, info: StreamInfo) -> Result<(), Error>;
    fn start(&mut self) -> Result<(), Error>;
    fn pause(&mut self) -> Result<(), Error>;
    /// Blocking write of interleaved samples (f64, nominal range -1.0..=1.0).
    /// Returns the number of FRAMES accepted, which may be fewer than offered.
    fn write(&mut self, samples: &[f64]) -> Result<usize, Error>;
    /// Start a new immutable decoded chunk (including chunks of identical length).
    fn begin_chunk(&mut self) {}
    /// Write the remaining samples. Offset zero can repeat when the device is busy.
    /// The default leaves the existing sink contract unchanged.
    fn write_chunk(&mut self, samples: &[f64], offset: usize) -> Result<usize, Error> {
        self.write(&samples[offset..])
    }
    /// Opt in only if the sink can also finish a float chunk after a route change.
    fn accepts_f32(&self) -> bool { false }
    fn write_f32_chunk(&mut self, _samples: &[f32], _offset: usize) -> Result<usize, Error> {
        Err(Error::new(ErrorKind::OutputWrite))
    }
    /// Frames (of the input stream) already written to this sink that have not been played yet.
    /// Only a sink that reads ahead (a ring buffer) needs to say; the position shown and saved
    /// is the written position minus this.
    fn queued_frames(&self) -> u64 {
        0
    }
    /// A blocking sink may query device counters once on pause, off the hot path.
    fn paused_queued_frames(&self) -> u64 { self.queued_frames() }
    /// Lets buffered audio play out, then stops. Gives up early if `should_abort()` is true.
    fn drain(&mut self, should_abort: &dyn Fn() -> bool) -> Result<(), Error>;
    /// Stops at once and releases the output. Safe to call repeatedly.
    fn close(&mut self);
}

/// 32-bit float to 16-bit integer: nearest step, clamped. Kept for the Gaming output tests.
pub fn f32_to_i16(sample: f32) -> i16 {
    (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// Binary64 to signed 16-bit PCM. Scaling is exact for 16-bit source values.
pub fn f64_to_i16(sample: f64) -> i16 {
    (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// Which output path a track uses. Chosen on the Sound screen; read when a track starts.
/// * `Gaming`: the simple path. Symphonia -> AAudio in shared mode, 32-bit float. The cheapest
///   on battery and CPU, made for music in the background of a game. The default.
/// * `Professional`: ULTRA HD (see `ultra`). The highest-precision PCM format and exclusive
///   stream the device grants, the source rate when available (our own f64 sinc resampler only
///   when necessary), a read-ahead ring, and optional FLAC checksum verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SoundMode {
    Gaming = 0,
    Professional = 1,
}

/// Creates the sink for a track in the given mode. Called on the playback thread, once per
/// track.
pub type SinkFactory = Arc<dyn Fn(SoundMode) -> Box<dyn Sink> + Send + Sync>;

/// Told about every state change after `Opening` (Playing, Paused and the final states).
/// Runs on the playback thread, after the state is visible and with no lock held. It must be
/// quick and must not touch the audio output. A panic inside it is contained.
pub type Observer = Arc<dyn Fn(State, Option<ErrorKind>) + Send + Sync>;
/// Metadata belongs to a file URI, not to a playback state transition.
pub type MetadataObserver = Arc<dyn Fn(&str, TrackTags) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    Idle = 0,
    Opening = 1,
    Playing = 2,
    Paused = 3,
    Ended = 4,
    Stopped = 5,
    Failed = 6,
}

impl State {
    pub fn is_final(self) -> bool {
        matches!(self, State::Ended | State::Stopped | State::Failed)
    }

    /// A track is opening, playing or paused: a foreground service has a reason to run.
    pub fn is_active(self) -> bool {
        matches!(self, State::Opening | State::Playing | State::Paused)
    }
}

/// The form Java sees: low 8 bits the state, bits 8..15 the error kind (0 = none).
pub fn pack_state(state: State, error: Option<ErrorKind>) -> i32 {
    (state as i32) | (error.map_or(0, |kind| kind as i32) << 8)
}

struct Control {
    pause: bool,
    stop: bool,
    state: State,
    error: Option<ErrorKind>,
}

struct Shared {
    ctl: Mutex<Control>,
    cv: Condvar,
    observer: Option<Observer>,
    /// Set when this track is being replaced: its last state must not reach the observer.
    silenced: AtomicBool,
    /// Volume factor as f32 bits (shared by all tracks of the engine; 1.0 = unchanged).
    gain: Arc<AtomicU32>,
    /// Equalizer settings (shared by all tracks of the engine).
    eq: Arc<EqControl>,
    /// Publish a single coherent position, never a new total with an old ring depth.
    played: AtomicU64,
    rate: AtomicU32,
    /// Output path of this track, fixed when it started.
    mode: SoundMode,
    /// Where in the track this playback started (restoring a saved position).
    base_ms: u64,
    /// URI of this specific session; never apply metadata to a different selected track.
    track_uri: Option<String>,
    metadata_observer: Option<MetadataObserver>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(
        observer: Option<Observer>,
        gain: Arc<AtomicU32>,
        eq: Arc<EqControl>,
        mode: SoundMode,
        base_ms: u64,
    ) -> Shared {
        Shared {
            ctl: Mutex::new(Control {
                pause: false,
                stop: false,
                state: State::Opening,
                error: None,
            }),
            cv: Condvar::new(),
            observer,
            silenced: AtomicBool::new(false),
            gain,
            eq,
            played: AtomicU64::new(0),
            rate: AtomicU32::new(0),
            mode,
            base_ms,
            track_uri: None,
            metadata_observer: None,
        }
    }

    /// `(stop, pause)`.
    fn flags(&self) -> (bool, bool) {
        let c = lock(&self.ctl);
        (c.stop, c.pause)
    }

    fn set_pause(&self, value: bool) {
        let mut c = lock(&self.ctl);
        c.pause = value;
        self.cv.notify_all();
    }

    fn set_stop(&self) {
        let mut c = lock(&self.ctl);
        c.stop = true;
        self.cv.notify_all();
    }

    fn set_state(&self, state: State) {
        let changed = {
            let mut c = lock(&self.ctl);
            let changed = !c.state.is_final() && c.state != state;
            if !c.state.is_final() {
                c.state = state;
            }
            self.cv.notify_all();
            changed
        };
        if changed {
            self.notify(state, None);
        }
    }

    fn finish(&self, state: State, error: Option<ErrorKind>) {
        let (state, error) = {
            let mut c = lock(&self.ctl);
            // STOP may arrive between drain and publication of EOF (or a read error).
            c.state = if c.stop { State::Stopped } else { state };
            c.error = if c.stop { None } else { error };
            self.cv.notify_all();
            (c.state, c.error)
        };
        self.notify(state, error);
    }

    /// The state is already visible to `Engine::state` when the observer runs, so a service
    /// that starts late can still read it. A panicking observer must not disturb playback.
    fn notify(&self, state: State, error: Option<ErrorKind>) {
        if self.silenced.load(Ordering::SeqCst) {
            return;
        }
        if let Some(observer) = &self.observer {
            let _ = catch_unwind(AssertUnwindSafe(|| (**observer)(state, error)));
        }
    }

    fn silence(&self) {
        self.silenced.store(true, Ordering::SeqCst);
    }

    fn set_rate(&self, rate: u32) {
        self.rate.store(rate, Ordering::Relaxed);
    }

    fn publish_position(&self, written: u64, queued: u64) {
        self.played.store(written.saturating_sub(queued), Ordering::Relaxed);
    }

    /// Position in the track: where playback started plus what was handed to the output, less
    /// what the output still holds unplayed. What is left is the output's own small buffer
    /// (a fraction of a second).
    fn position_ms(&self) -> u64 {
        let rate = u64::from(self.rate.load(Ordering::Relaxed));
        if rate == 0 {
            return self.base_ms;
        }
        let played = self.played.load(Ordering::Relaxed);
        self.base_ms.saturating_add(played.saturating_mul(1000) / rate)
    }

    /// Sleeps until playback is resumed or stopped. No polling.
    fn wait_while_paused(&self) {
        let mut c = lock(&self.ctl);
        while c.pause && !c.stop {
            c = self.cv.wait(c).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Session {
    shared: Arc<Shared>,
    handle: JoinHandle<()>,
}

impl Session {
    fn stop_and_join(self) {
        self.shared.set_stop();
        let _ = self.handle.join();
    }
}

pub struct Engine {
    factory: SinkFactory,
    /// Serialises `play` and `shutdown` (they join threads).
    serial: Mutex<()>,
    session: Mutex<Option<Session>>,
    observer: Mutex<Option<Observer>>,
    metadata_observer: Mutex<Option<MetadataObserver>>,
    gain: Arc<AtomicU32>,
    eq: Arc<EqControl>,
    mode: AtomicU8,
}

impl Engine {
    pub fn new(factory: SinkFactory) -> Engine {
        Engine {
            factory,
            serial: Mutex::new(()),
            session: Mutex::new(None),
            observer: Mutex::new(None),
            metadata_observer: Mutex::new(None),
            gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            eq: Arc::new(EqControl::new()),
            mode: AtomicU8::new(SoundMode::Gaming as u8),
        }
    }

    /// Output path for tracks started after this call (a track keeps the mode it began with).
    pub fn set_mode(&self, mode: SoundMode) {
        self.mode.store(mode as u8, Ordering::Relaxed);
    }

    pub fn mode(&self) -> SoundMode {
        if self.mode.load(Ordering::Relaxed) == SoundMode::Professional as u8 {
            SoundMode::Professional
        } else {
            SoundMode::Gaming
        }
    }

    /// Registers the observer used by tracks started after this call.
    pub fn set_observer(&self, observer: Observer) {
        *lock(&self.observer) = Some(observer);
    }

    pub fn set_metadata_observer(&self, observer: MetadataObserver) {
        *lock(&self.metadata_observer) = Some(observer);
    }

    /// Volume factor for everything played from now on (1.0 = unchanged). Used for ducking.
    pub fn set_gain(&self, gain: f32) {
        let gain = if gain.is_finite() { gain.clamp(0.0, 1.0) } else { 1.0 };
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// The equalizer settings. Changes are picked up by the playing track between two chunks.
    pub fn eq(&self) -> &EqControl {
        &self.eq
    }

    /// Position in the current track in milliseconds (0 if nothing was played yet).
    pub fn position_ms(&self) -> u64 {
        match lock(&self.session).as_ref() {
            Some(s) => s.shared.position_ms(),
            None => 0,
        }
    }

    /// Starts playing `file`, replacing whatever is playing. Takes ownership of the file:
    /// it is closed on every path (success, error, replaced, stopped, panic).
    pub fn play(&self, file: File) -> Result<(), Error> {
        self.play_at(file, 0)
    }

    /// Like `play`, but starts `start_ms` milliseconds into the track (restoring a position).
    pub fn play_at(&self, file: File, start_ms: u64) -> Result<(), Error> {
        self.play_at_with_pause(file, start_ms, false)
    }

    pub fn play_at_with_pause(&self, file: File, start_ms: u64, paused: bool) -> Result<(), Error> {
        self.play_at_with_uri(file, start_ms, paused, None)
    }

    pub fn play_at_with_uri(&self, file: File, start_ms: u64, paused: bool, uri: Option<String>) -> Result<(), Error> {
        let _serial = lock(&self.serial);
        let previous = lock(&self.session).take();
        if let Some(previous) = previous {
            // The replaced track's last state must not reach the observer: it would end the
            // service or advance the queue while the new track is starting.
            previous.shared.silence();
            previous.stop_and_join();
        }
        let observer = lock(&self.observer).clone();
        let mut shared = Shared::new(
            observer,
            Arc::clone(&self.gain),
            Arc::clone(&self.eq),
            self.mode(),
            start_ms,
        );
        shared.track_uri = uri;
        shared.metadata_observer = lock(&self.metadata_observer).clone();
        let shared = Arc::new(shared);
        if paused { shared.set_pause(true); }
        let thread_shared = Arc::clone(&shared);
        let factory = Arc::clone(&self.factory);
        // Publish the session before any observer can read it, even for a tiny or invalid file.
        // The worker can run immediately, but state()/position_ms() wait for this short lock.
        let mut session = lock(&self.session);
        let handle = thread::Builder::new()
            .name("bw-audio".to_string())
            .spawn(move || thread_main(thread_shared, file, factory, start_ms))
            .map_err(|_| Error::new(ErrorKind::Internal))?;
        *session = Some(Session { shared, handle });
        Ok(())
    }

    /// State events must match the selected URI and the currently published session.
    pub fn session_matches(&self, uri: &str, state: State) -> bool {
        let session = lock(&self.session);
        session.as_ref().is_some_and(|s| {
            let control = lock(&s.shared.ctl);
            s.shared.track_uri.as_deref() == Some(uri) && control.state == state
                && !(state == State::Ended && control.stop)
        })
    }

    /// A pause requested while the decoder is still opening must survive a reconfiguration.
    pub fn pause_requested(&self) -> bool {
        lock(&self.session).as_ref().is_some_and(|s| s.shared.flags().1)
    }

    pub fn pause(&self) {
        if let Some(s) = lock(&self.session).as_ref() {
            s.shared.set_pause(true);
        }
    }

    pub fn resume(&self) {
        if let Some(s) = lock(&self.session).as_ref() {
            s.shared.set_pause(false);
        }
    }

    /// Requests a stop and returns at once; the state becomes `Stopped` when the thread
    /// has released the output and the file.
    pub fn stop(&self) {
        if let Some(s) = lock(&self.session).as_ref() {
            s.shared.set_stop();
        }
    }

    /// Current state and, after `Failed`, the reason. Overwritten by the next `play`;
    /// it is a state, not a history.
    pub fn state(&self) -> (State, Option<ErrorKind>) {
        match lock(&self.session).as_ref() {
            Some(s) => {
                let c = lock(&s.shared.ctl);
                (c.state, c.error)
            }
            None => (State::Idle, None),
        }
    }

    /// Close the old output before applying a new stream policy. Silence its observer
    /// exactly as when replacing a track; this is not a natural end or a user stop.
    pub fn close_for_reconfigure(&self) {
        let _serial = lock(&self.serial);
        let previous = lock(&self.session).take();
        if let Some(previous) = previous {
            previous.shared.silence();
            previous.stop_and_join();
        }
    }

    /// Stops playback and waits for the thread. For process teardown.
    pub fn shutdown(&self) {
        let _serial = lock(&self.serial);
        let previous = lock(&self.session).take();
        if let Some(previous) = previous {
            previous.stop_and_join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Dropping JoinHandle alone detaches a paused worker forever. Signal it even
        // on unwinding. Do not join here: the last owner may be an observer.
        if let Some(session) = lock(&self.session).take() {
            session.shared.silence();
            session.shared.set_stop();
        }
    }
}

fn thread_main(shared: Arc<Shared>, file: File, factory: SinkFactory, start_ms: u64) {
    let outcome = catch_unwind(AssertUnwindSafe(|| run(&shared, file, &*factory, start_ms)));
    if outcome.is_err() {
        // The unwind has already dropped the decoder (file) and the sink.
        shared.finish(State::Failed, Some(ErrorKind::Internal));
    }
}

fn run(
    shared: &Shared,
    file: File,
    factory: &(dyn Fn(SoundMode) -> Box<dyn Sink> + Send + Sync),
    start_ms: u64,
) {
    // `play_track` owns the file and the sink; both are gone when it returns,
    // so the final state is published only after the descriptor is closed.
    let (state, error) = match play_track(shared, file, factory, start_ms) {
        Ok(state) => (state, None),
        Err(e) => (State::Failed, Some(e.kind)),
    };
    shared.finish(state, error);
}

struct Playback {
    /// The output has been started and not paused.
    started: bool,
    /// Pause is in effect (the thread is, or is about to be, asleep).
    paused: bool,
    /// A broken device must not keep running while the worker sleeps.
    closed_on_pause: bool,
    written: u64,
    reopen_left: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Go,
    Stop,
}

fn play_track(
    shared: &Shared,
    file: File,
    factory: &(dyn Fn(SoundMode) -> Box<dyn Sink> + Send + Sync),
    start_ms: u64,
) -> Result<State, Error> {
    let mut dec = Decoder::open_with(file, shared.mode == SoundMode::Professional)?;
    // Publish parsed metadata before cancellation/output setup, even if the user has
    // already selected another URI. Unlike playback state, this is useful for the queue.
    if let (Some(uri), Some(observer)) = (&shared.track_uri, &shared.metadata_observer) {
        let tags = dec.track_tags();
        if tags.title.is_some() || tags.artist.is_some() {
            let _ = catch_unwind(AssertUnwindSafe(|| observer(uri, tags)));
        }
    }
    if shared.flags().0 {
        return Ok(State::Stopped);
    }
    let info = dec.info();
    shared.set_rate(info.sample_rate);
    // A seek while paused or awaiting focus should neither decode hours of audio
    // nor reserve an exclusive device. The first packet provided the tags above.
    if shared.flags().1 {
        shared.set_state(State::Paused);
        shared.wait_while_paused();
        if shared.flags().0 { return Ok(State::Stopped); }
    }
    if start_ms > 0 {
        // Never hide decoder errors during a seek: playback from a wrong position
        // would also make the saved progress inaccurate.
        let frames = start_ms.saturating_mul(u64::from(info.sample_rate)) / 1000;
        let should_stop = || {
            // Pause can arrive halfway through a long verified seek.
            if shared.flags().1 {
                shared.set_state(State::Paused);
                shared.wait_while_paused();
            }
            shared.flags().0
        };
        let restored = dec.skip_frames_until(frames, &should_stop);
        if shared.flags().0 || !restored? {
            return Ok(State::Stopped);
        }
    }
    if shared.flags().0 {
        return Ok(State::Stopped);
    }
    let mut sink = factory(shared.mode);
    sink.open(info)?;
    let mut eq = Equalizer::new(Arc::clone(&shared.eq), info.sample_rate, info.channels as usize);
    let mut pb = Playback {
        started: false, paused: false, closed_on_pause: false, written: 0, reopen_left: MAX_REOPEN,
    };
    let result = pump(shared, &mut dec, &mut *sink, &mut eq, info, &mut pb);
    let drain_result = if matches!(result, Ok(State::Ended)) {
        // Pause is still meaningful while the last half-second is in the ring.
        // Remember a brief interruption even when Resume races the return from drain.
        loop {
            let interrupted = std::cell::Cell::new(false);
            let tail = sink.drain(&|| {
                let (stop, pause) = shared.flags();
                if stop || pause { interrupted.set(true); }
                stop || pause
            });
            if tail.is_err() || !interrupted.get() { break tail; }
            match gate(shared, &mut *sink, info, &mut pb) {
                Ok(Flow::Go) => continue,
                Ok(Flow::Stop) => break Ok(()),
                Err(e) => break Err(e),
            }
        }
    } else {
        Ok(())
    };
    sink.close();
    // STOP during EOF drain is not a natural end. Never auto-advance in response.
    if matches!(result, Ok(State::Ended)) && shared.flags().0 {
        return Ok(State::Stopped);
    }
    drain_result?;
    match result {
        // Played to the very end, and the file's own checksum says the audio is not what was
        // encoded: say so after the music, not instead of it.
        Ok(State::Ended) if dec.checksum_failed() => Err(Error::new(ErrorKind::Corrupt)),
        other => other,
    }
}

/// Smooth live system ducking, with an exact unity bypass and one gain per frame.
struct GainRamp {
    current: f64,
    target: f64,
    step: f64,
    remaining: usize,
    frames: usize,
}

impl GainRamp {
    fn new(gain: f32, rate: u32) -> Self {
        let gain = f64::from(gain);
        Self { current: gain, target: gain, step: 0.0, remaining: 0,
            frames: (rate as usize / 100).max(1) }
    }

    fn process(&mut self, samples: &mut [f64], channels: usize, target: f32) {
        let target = f64::from(target);
        if target != self.target {
            self.target = target;
            self.remaining = self.frames;
            self.step = (target - self.current) / self.frames as f64;
        }
        let frames = (samples.len() / channels).min(self.remaining);
        let (ramp, steady) = samples.split_at_mut(frames * channels);
        for frame in ramp.chunks_exact_mut(channels) {
            self.current += self.step;
            self.remaining -= 1;
            if self.remaining == 0 { self.current = self.target; }
            for sample in frame { *sample *= self.current; }
        }
        if self.current != 1.0 {
            for sample in steady { *sample *= self.current; }
        }
    }
}

enum Chunk<'a> {
    Float(&'a [f32]),
    Wide(&'a [f64]),
}

impl Chunk<'_> {
    fn len(&self) -> usize {
        match self { Self::Float(s) => s.len(), Self::Wide(s) => s.len() }
    }
}

fn pump(
    shared: &Shared,
    dec: &mut Decoder,
    sink: &mut dyn Sink,
    eq: &mut Equalizer,
    info: StreamInfo,
    pb: &mut Playback,
) -> Result<State, Error> {
    // A seek of a paused track must not announce Playing or write audio before resume.
    if gate(shared, sink, info, pb)? == Flow::Stop { return Ok(State::Stopped); }
    let mut volume = GainRamp::new(f32::from_bits(shared.gain.load(Ordering::Relaxed)), info.sample_rate);
    // Allocate only the path actually used, retaining capacity across live changes.
    let mut wide = Vec::new();
    let mut float = Vec::new();
    let frames = chunk_frames(shared.mode, info.sample_rate);
    let capacity = (frames + 2048) * info.channels as usize;
    shared.set_state(State::Playing);
    loop {
        // Neither mode should decode or run DSP after a pause request.
        if gate(shared, sink, info, pb)? == Flow::Stop { return Ok(State::Stopped); }
        let gain = f32::from_bits(shared.gain.load(Ordering::Relaxed));
        let direct = shared.mode == SoundMode::Gaming && sink.accepts_f32()
            && gain == 1.0 && volume.current == 1.0 && volume.remaining == 0 && eq.bypassed();
        let (read, chunk) = if direct {
            float.clear();
            float.reserve(capacity);
            let read = dec.read_f32(&mut float, frames);
            (read, Chunk::Float(&float))
        } else {
            wide.clear();
            wide.reserve(capacity);
            let read = dec.read(&mut wide, frames);
            eq.process(&mut wide);
            volume.process(&mut wide, info.channels as usize, gain);
            (read, Chunk::Wide(&wide))
        };
        // Play what was decoded even if the read then ended or failed.
        if chunk.len() != 0 && write_all(shared, sink, chunk, info, pb)? == Flow::Stop {
            return Ok(State::Stopped);
        }
        match read {
            Ok(true) => {}
            Ok(false) => return Ok(State::Ended),
            Err(e) => return Err(e),
        }
    }
}

/// Handles stop and pause between writes. Blocks (asleep) while paused.
fn gate(
    shared: &Shared,
    sink: &mut dyn Sink,
    info: StreamInfo,
    pb: &mut Playback,
) -> Result<Flow, Error> {
    loop {
        let (stop, pause) = shared.flags();
        if stop {
            return Ok(Flow::Stop);
        }
        if !pause {
            if pb.paused {
                pb.paused = false;
                if pb.closed_on_pause {
                    sink.open(info)?;
                    pb.closed_on_pause = false;
                } else if pb.started && sink.start().is_err() {
                    reopen(sink, info, pb, ErrorKind::OutputControl)?;
                }
                shared.set_state(State::Playing);
            }
            return Ok(Flow::Go);
        }
        if !pb.paused {
            pb.paused = true;
            if pb.started {
                shared.publish_position(pb.written, sink.queued_frames());
                if sink.pause().is_err() {
                    sink.close();
                    pb.started = false;
                    pb.closed_on_pause = true;
                } else {
                    shared.publish_position(pb.written, sink.paused_queued_frames());
                }
            }
            shared.set_state(State::Paused);
        }
        shared.wait_while_paused();
    }
}

fn write_all(
    shared: &Shared,
    sink: &mut dyn Sink,
    samples: Chunk<'_>,
    info: StreamInfo,
    pb: &mut Playback,
) -> Result<Flow, Error> {
    let channels = info.channels as usize;
    let mut offset = 0usize;
    let mut idle = 0u32;
    sink.begin_chunk();
    while offset < samples.len() {
        if gate(shared, sink, info, pb)? == Flow::Stop {
            return Ok(Flow::Stop);
        }
        if !pb.started {
            if sink.start().is_err() {
                reopen(sink, info, pb, ErrorKind::OutputControl)?;
                continue;
            }
            pb.started = true;
        }
        let written = match samples {
            Chunk::Float(s) => sink.write_f32_chunk(s, offset),
            Chunk::Wide(s) => sink.write_chunk(s, offset),
        };
        match written {
            Ok(0) => {
                idle += 1;
                if idle >= MAX_IDLE_WRITES {
                    idle = 0;
                    reopen(sink, info, pb, ErrorKind::OutputWrite)?;
                } else {
                    thread::sleep(IDLE_SLEEP);
                    shared.publish_position(pb.written, sink.queued_frames());
                }
            }
            Ok(frames) if frames <= (samples.len() - offset) / channels => {
                offset += frames * channels;
                idle = 0;
                pb.written = pb.written.saturating_add(frames as u64);
                shared.publish_position(pb.written, sink.queued_frames());
            }
            Ok(_) | Err(_) => reopen(sink, info, pb, ErrorKind::OutputWrite)?,
        }
    }
    Ok(Flow::Go)
}

/// Closes and re-opens the output (device switch, disconnect). Bounded per track.
/// The caller starts it again on its next round (`started` is reset).
fn reopen(
    sink: &mut dyn Sink,
    info: StreamInfo,
    pb: &mut Playback,
    kind: ErrorKind,
) -> Result<(), Error> {
    if pb.reopen_left == 0 {
        return Err(Error::new(kind));
    }
    pb.reopen_left -= 1;
    sink.close();
    sink.open(info)?;
    pb.started = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fd::is_open;
    use crate::testutil::{lock_fd, open_temp, wav_bytes};
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    #[test]
    fn gaming_batch_scales_with_rate_without_changing_ultra() {
        for (rate, want) in [(8_000, 1024), (44_100, 4410), (48_000, 4800),
                            (96_000, 9600), (192_000, 16_384), (384_000, 16_384)] {
            assert_eq!(chunk_frames(SoundMode::Gaming, rate), want);
            assert_eq!(chunk_frames(SoundMode::Professional, rate), CHUNK_FRAMES);
        }
    }

    #[derive(Default)]
    struct Rec {
        opens: Vec<StreamInfo>,
        starts: u32,
        pauses: u32,
        closes: u32,
        frames: usize,
        float_frames: usize,
        drained: bool,
        /// Everything written, when `Cfg::record` is set.
        samples: Vec<f64>,
    }

    #[derive(Clone, Copy, Default)]
    struct Cfg {
        accept_float: bool,
        delay_ms: u64,
        hold_drain: bool,
        fail_drain: bool,
        fail_open: bool,
        fail_pause: bool,
        panic_open: bool,
        fail_all_writes: bool,
        /// 1-based index of one write call that fails (0 = none).
        fail_write_call: u32,
        /// Keep every sample that was written.
        record: bool,
    }

    struct FakeSink {
        rec: Arc<Mutex<Rec>>,
        cfg: Cfg,
        channels: usize,
        calls: u32,
    }

    impl Sink for FakeSink {
        fn open(&mut self, info: StreamInfo) -> Result<(), Error> {
            if self.cfg.panic_open {
                panic!("deliberate test panic in Sink::open");
            }
            if self.cfg.fail_open {
                return Err(Error::new(ErrorKind::OutputOpen));
            }
            self.channels = info.channels as usize;
            lock(&self.rec).opens.push(info);
            Ok(())
        }

        fn start(&mut self) -> Result<(), Error> {
            lock(&self.rec).starts += 1;
            Ok(())
        }

        fn pause(&mut self) -> Result<(), Error> {
            lock(&self.rec).pauses += 1;
            if self.cfg.fail_pause { return Err(Error::new(ErrorKind::OutputControl)); }
            Ok(())
        }

        fn write(&mut self, samples: &[f64]) -> Result<usize, Error> {
            self.calls += 1;
            if self.cfg.fail_all_writes || self.cfg.fail_write_call == self.calls {
                return Err(Error::new(ErrorKind::OutputWrite));
            }
            if self.cfg.delay_ms > 0 {
                thread::sleep(Duration::from_millis(self.cfg.delay_ms));
            }
            let frames = samples.len() / self.channels;
            let mut rec = lock(&self.rec);
            rec.frames += frames;
            if self.cfg.record {
                rec.samples.extend_from_slice(samples);
            }
            Ok(frames)
        }

        fn accepts_f32(&self) -> bool { self.cfg.accept_float }

        fn write_f32_chunk(&mut self, samples: &[f32], offset: usize) -> Result<usize, Error> {
            // Deliberately short writes, including a zero-progress retry.
            if self.calls == 0 {
                self.calls += 1;
                return Ok(0);
            }
            let end = samples.len().min(offset + self.channels * 317);
            let part: Vec<_> = samples[offset..end].iter().copied().map(f64::from).collect();
            let frames = self.write(&part)?;
            lock(&self.rec).float_frames += frames;
            Ok(frames)
        }

        fn drain(&mut self, should_abort: &dyn Fn() -> bool) -> Result<(), Error> {
            lock(&self.rec).drained = true;
            if self.cfg.hold_drain {
                let deadline = Instant::now() + Duration::from_secs(3);
                while !should_abort() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            if self.cfg.fail_drain {
                return Err(Error::new(ErrorKind::OutputWrite));
            }
            Ok(())
        }

        fn close(&mut self) {
            lock(&self.rec).closes += 1;
        }
    }

    fn engine(rec: &Arc<Mutex<Rec>>, cfg: Cfg) -> Engine {
        let rec = Arc::clone(rec);
        Engine::new(Arc::new(move |_mode| -> Box<dyn Sink> {
            Box::new(FakeSink { rec: Arc::clone(&rec), cfg, channels: 1, calls: 0 })
        }))
    }

    /// Waits for a final state; fails the test instead of hanging.
    fn wait_final(e: &Engine, secs: u64) -> (State, Option<ErrorKind>) {
        let shared = match lock(&e.session).as_ref() {
            Some(s) => Arc::clone(&s.shared),
            None => return (State::Idle, None),
        };
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut c = lock(&shared.ctl);
        while !c.state.is_final() {
            let now = Instant::now();
            assert!(now < deadline, "engine did not finish in time (state {:?})", c.state);
            c = shared.cv.wait_timeout(c, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        (c.state, c.error)
    }

    fn wait_until<F: Fn() -> bool>(secs: u64, f: F) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "condition not reached in time");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn parsed_tags_survive_a_cancelled_and_silenced_session() {
        let Some(dir) = std::env::var_os("BW_FIXTURES") else { return; };
        let _g = lock_fd();
        let received = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::clone(&received);
        let mut shared = Shared::new(None, Arc::new(AtomicU32::new(1.0f32.to_bits())),
            Arc::new(EqControl::new()), SoundMode::Gaming, 0);
        shared.track_uri = Some("content://old-track".into());
        shared.metadata_observer = Some(Arc::new(move |uri, tags| {
            lock(&events).push((uri.to_owned(), tags));
        }));
        shared.silence();
        shared.set_stop();
        let file = File::open(std::path::PathBuf::from(dir).join("stereo_id3.mp3")).unwrap();
        assert_eq!(play_track(&shared, file, &|_| panic!("cancelled session opened output"), 0).unwrap(), State::Stopped);
        let got = lock(&received);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "content://old-track");
        assert_eq!(got[0].1.title.as_deref(), Some("Тестовая композиция"));
        assert_eq!(got[0].1.artist.as_deref(), Some("DzekiWolf test"));
    }

    #[test]
    fn a_failed_output_tail_is_not_a_natural_end() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { fail_drain: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 1, 2000))).unwrap();
        assert_eq!(wait_final(&e, 5), (State::Failed, Some(ErrorKind::OutputWrite)));
        assert_eq!(lock(&rec).closes, 1);
        e.shutdown();
    }

    #[test]
    fn pause_during_tail_waits_for_resume_or_stop() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { hold_drain: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 1, 2000))).unwrap();
        wait_until(2, || lock(&rec).drained);
        e.pause();
        wait_until(2, || e.state().0 == State::Paused);
        assert_eq!(lock(&rec).pauses, 1);
        e.stop();
        assert_eq!(wait_final(&e, 5), (State::Stopped, None));
    }

    #[test]
    fn stop_during_eof_drain_is_not_a_natural_end() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { hold_drain: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 1, 2000))).unwrap();
        wait_until(2, || lock(&rec).drained);
        e.stop();
        assert_eq!(wait_final(&e, 5), (State::Stopped, None));
        assert_eq!(lock(&rec).closes, 1);
        e.shutdown();
    }

    #[test]
    fn corrupted_large_restore_position_does_not_overflow() {
        let shared = Shared::new(None, Arc::new(AtomicU32::new(1.0f32.to_bits())),
            Arc::new(EqControl::new()), SoundMode::Gaming, u64::MAX);
        shared.set_rate(44_100);
        shared.publish_position(44_100, 0);
        assert_eq!(shared.position_ms(), u64::MAX);
    }

    #[test]
    fn plays_to_the_end_drains_and_closes_the_fd() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        let file = open_temp(&wav_bytes(44_100, 2, 44_100));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        {
            let r = lock(&rec);
            assert_eq!(r.frames, 44_100);
            assert_eq!(
                r.opens,
                vec![StreamInfo {
                    sample_rate: 44_100,
                    channels: 2,
                    bits_per_sample: Some(16),
                }]
            );
            assert_eq!(r.starts, 1);
            assert!(r.drained);
            assert!(r.closes >= 1);
        }
        assert!(!is_open(raw), "descriptor must be closed after playback");
        e.shutdown();
    }

    #[test]
    fn undecodable_file_never_opens_the_output() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        let file = open_temp(&b"This is not an audio file.\n".repeat(2000));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        let (state, error) = wait_final(&e, 20);
        assert_eq!(state, State::Failed);
        assert!(error.is_some());
        assert!(lock(&rec).opens.is_empty(), "output must stay closed for a bad file");
        assert!(!is_open(raw));
        e.shutdown();
    }

    #[test]
    fn stop_interrupts_playback_and_closes_the_fd() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { delay_ms: 20, ..Cfg::default() });
        let file = open_temp(&wav_bytes(44_100, 2, 441_000));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        wait_until(5, || lock(&rec).frames > 0);
        e.stop();
        assert_eq!(wait_final(&e, 10), (State::Stopped, None));
        assert!(lock(&rec).frames < 441_000);
        assert!(!lock(&rec).drained, "a stop must not wait for the buffer to drain");
        assert!(!is_open(raw));
        e.shutdown();
    }

    #[test]
    fn pause_stops_writes_and_resume_continues() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { delay_ms: 20, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 2, 88_200))).expect("play");
        wait_until(5, || lock(&rec).frames > 0);
        e.pause();
        wait_until(5, || e.state().0 == State::Paused);
        let frozen = lock(&rec).frames;
        thread::sleep(Duration::from_millis(150));
        assert_eq!(lock(&rec).frames, frozen, "no writes while paused");
        assert_eq!(lock(&rec).pauses, 1);
        e.resume();
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        assert_eq!(lock(&rec).frames, 88_200);
        e.shutdown();
    }

    #[test]
    fn replacing_a_track_closes_the_previous_fd() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { delay_ms: 20, ..Cfg::default() });
        let first = open_temp(&wav_bytes(44_100, 2, 441_000));
        let first_fd = first.as_raw_fd();
        e.play(first).expect("play first");
        wait_until(5, || lock(&rec).frames > 0);
        e.play(open_temp(&wav_bytes(44_100, 2, 4_410))).expect("play second");
        assert!(!is_open(first_fd), "the replaced track's descriptor must be closed");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
    }

    #[test]
    fn write_error_reopens_the_output_and_continues() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { fail_write_call: 3, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 2, 44_100))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        let r = lock(&rec);
        assert_eq!(r.frames, 44_100, "the failed write must be retried, not skipped");
        assert_eq!(r.opens.len(), 2);
        assert_eq!(r.starts, 2);
        drop(r);
        e.shutdown();
    }

    #[test]
    fn persistent_write_errors_fail_after_bounded_reopens() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { fail_all_writes: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 2, 44_100))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Failed, Some(ErrorKind::OutputWrite)));
        assert_eq!(lock(&rec).opens.len() as u32, 1 + MAX_REOPEN);
        e.shutdown();
    }

    #[test]
    fn output_open_failure_is_reported_and_releases_the_fd() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { fail_open: true, ..Cfg::default() });
        let file = open_temp(&wav_bytes(44_100, 2, 4_410));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Failed, Some(ErrorKind::OutputOpen)));
        assert!(!is_open(raw));
        e.shutdown();
    }

    #[test]
    fn a_panic_in_the_playback_thread_is_contained() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { panic_open: true, ..Cfg::default() });
        let file = open_temp(&wav_bytes(44_100, 2, 4_410));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Failed, Some(ErrorKind::Internal)));
        assert!(!is_open(raw), "unwinding must close the descriptor");
        // The engine is still usable afterwards.
        let healthy = engine(&rec, Cfg::default());
        healthy.play(open_temp(&wav_bytes(44_100, 2, 4_410))).expect("play again");
        assert_eq!(wait_final(&healthy, 20), (State::Ended, None));
        healthy.shutdown();
        e.shutdown();
    }

    type Events = Arc<Mutex<Vec<(State, Option<ErrorKind>)>>>;

    fn observe(e: &Engine) -> Events {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        e.set_observer(Arc::new(move |state, error| lock(&sink).push((state, error))));
        events
    }

    #[test]
    fn observer_sees_playing_then_ended_exactly_once() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        let events = observe(&e);
        e.play(open_temp(&wav_bytes(44_100, 2, 44_100))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown(); // joins the playback thread: the observer has finished by now
        assert_eq!(*lock(&events), vec![(State::Playing, None), (State::Ended, None)]);
    }

    #[test]
    fn observer_sees_pause_resume_and_stop() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { delay_ms: 20, ..Cfg::default() });
        let events = observe(&e);
        e.play(open_temp(&wav_bytes(44_100, 2, 441_000))).expect("play");
        wait_until(5, || lock(&rec).frames > 0);
        e.pause();
        wait_until(5, || e.state().0 == State::Paused);
        e.resume();
        wait_until(5, || e.state().0 == State::Playing);
        e.stop();
        assert_eq!(wait_final(&e, 10), (State::Stopped, None));
        e.shutdown();
        assert_eq!(
            *lock(&events),
            vec![
                (State::Playing, None),
                (State::Paused, None),
                (State::Playing, None),
                (State::Stopped, None),
            ]
        );
    }

    #[test]
    fn observer_sees_a_failure_once_and_never_playing() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        let events = observe(&e);
        e.play(open_temp(&b"This is not an audio file.\n".repeat(2000))).expect("play");
        let (state, error) = wait_final(&e, 20);
        assert_eq!(state, State::Failed);
        e.shutdown();
        let seen = lock(&events);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], (State::Failed, error));
    }

    #[test]
    fn observer_can_read_the_current_session_even_on_immediate_failure() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = Arc::new(engine(&rec, Cfg::default()));
        let weak = Arc::downgrade(&e);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        e.set_observer(Arc::new(move |state, _| {
            if let Some(engine) = weak.upgrade() {
                lock(&recorded).push((state, engine.state().0));
            }
        }));
        e.play(open_temp(&b"invalid audio\n".repeat(100))).unwrap();
        assert_eq!(wait_final(&e, 20).0, State::Failed);
        // Wait for the observer itself, not only the state written before it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while lock(&seen).is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(*lock(&seen), vec![(State::Failed, State::Failed)]);
        e.shutdown();
    }

    #[test]
    fn starting_paused_does_not_start_or_write_output_until_resume() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        e.play_at_with_pause(open_temp(&wav_bytes(44_100, 2, 44_100)), 100, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while e.state().0 != State::Paused {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(e.position_ms(), 100);
        assert!(lock(&rec).opens.is_empty(), "paused track must not reserve a device");
        assert_eq!(lock(&rec).starts, 0);
        assert_eq!(lock(&rec).frames, 0);
        e.resume();
        assert_eq!(wait_final(&e, 10).0, State::Ended);
        assert!(lock(&rec).frames > 0);
        e.shutdown();
    }

    #[test]
    fn failed_pause_closes_the_stream_before_sleep_and_reopens_on_resume() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { delay_ms: 5, fail_pause: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 2, 100_000))).unwrap();
        wait_until(5, || lock(&rec).frames > 0);
        e.pause();
        wait_until(5, || e.state().0 == State::Paused);
        assert_eq!(lock(&rec).closes, 1);
        e.resume();
        assert_eq!(wait_final(&e, 5).0, State::Ended);
        assert_eq!(lock(&rec).opens.len(), 2);
        assert_eq!(lock(&rec).frames, 100_000);
    }

    #[test]
    fn dropping_a_paused_engine_releases_its_file() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        let file = open_temp(&wav_bytes(44_100, 1, 100_000));
        let fd = file.as_raw_fd();
        e.play_at_with_pause(file, 0, true).unwrap();
        wait_until(5, || e.state().0 == State::Paused);
        drop(e);
        wait_until(5, || !is_open(fd));
        assert!(lock(&rec).opens.is_empty());
    }

    #[test]
    fn a_panicking_observer_does_not_disturb_playback() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        e.set_observer(Arc::new(|_, _| panic!("deliberate test panic in the observer")));
        let file = open_temp(&wav_bytes(44_100, 2, 4_410));
        let raw = file.as_raw_fd();
        e.play(file).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        assert!(!is_open(raw));
    }

    #[test]
    fn only_a_live_track_counts_as_active() {
        assert!(State::Opening.is_active() && State::Playing.is_active() && State::Paused.is_active());
        for state in [State::Idle, State::Ended, State::Stopped, State::Failed] {
            assert!(!state.is_active(), "{state:?}");
        }
    }

    #[test]
    fn packed_state_matches_the_java_contract() {
        assert_eq!(pack_state(State::Idle, None), 0);
        assert_eq!(pack_state(State::Playing, None), 2);
        assert_eq!(pack_state(State::Failed, Some(ErrorKind::Corrupt)), 6 | (6 << 8));
    }

    /// The 16-bit test ramp as the engine must deliver it.
    fn ramp(frames: u32, channels: u16) -> Vec<f64> {
        use crate::testutil::wav_sample;
        (0..frames)
            .flat_map(|f| (0..channels).map(move |c| f64::from(wav_sample(f, c)) / 32_768.0))
            .collect()
    }

    #[test]
    fn lite_float_handles_partial_writes_reopen_and_seek_without_dropping_frames() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg {
            accept_float: true, record: true, fail_write_call: 3, ..Cfg::default()
        });
        e.play_at(open_temp(&wav_bytes(44_100, 2, 20_000)), 100).unwrap();
        assert_eq!(wait_final(&e, 5), (State::Ended, None));
        let r = lock(&rec);
        assert_eq!(r.opens.len(), 2);
        assert_eq!(r.float_frames, 20_000 - 4410);
        assert_eq!(r.samples, ramp(20_000, 2)[4410 * 2..]);
    }

    #[test]
    fn professional_ducking_and_eq_stay_wide_even_on_a_float_sink() {
        let _g = lock_fd();
        for scenario in 0..3 {
            let rec = Arc::new(Mutex::new(Rec::default()));
            let e = engine(&rec, Cfg { accept_float: true, ..Cfg::default() });
            match scenario {
                0 => e.set_mode(SoundMode::Professional),
                1 => e.set_gain(0.3),
                _ => e.eq().adjust(5, 3),
            }
            e.play(open_temp(&wav_bytes(44_100, 2, 20_000))).unwrap();
            assert_eq!(wait_final(&e, 5).0, State::Ended);
            assert_eq!(lock(&rec).frames, 20_000);
            assert_eq!(lock(&rec).float_frames, 0);
        }
    }

    #[test]
    fn samples_reach_the_output_bit_for_bit() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.play(open_temp(&wav_bytes(44_100, 2, 20_000))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        assert_eq!(lock(&rec).samples, ramp(20_000, 2));
    }

    #[test]
    fn a_24_bit_flac_reaches_the_output_bit_for_bit() {
        use crate::testutil::{flac_verbatim_bytes, pcm_value};
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.play(open_temp(&flac_verbatim_bytes(96_000, 2, 24, 20_000))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        let r = lock(&rec);
        assert_eq!(r.opens, vec![StreamInfo { sample_rate: 96_000, channels: 2, bits_per_sample: Some(24) }]);
        assert_eq!(r.samples.len(), 20_000 * 2);
        for (i, s) in r.samples.iter().enumerate() {
            let want = pcm_value(24, (i / 2) as u32, (i % 2) as u16);
            assert_eq!((*s) * 8_388_608.0, f64::from(want), "sample {i}");
        }
    }

    #[test]
    fn a_32_bit_flac_reaches_the_output_sink_with_every_bit() {
        use crate::testutil::{flac_verbatim_bytes, pcm_value};
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.set_mode(SoundMode::Professional);
        e.play(open_temp(&flac_verbatim_bytes(96_000, 2, 32, 20_000))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        let r = lock(&rec);
        assert_eq!(r.opens[0].bits_per_sample, Some(32));
        assert_eq!(r.samples.len(), 20_000 * 2);
        for (i, sample) in r.samples.iter().enumerate() {
            let want = pcm_value(32, (i / 2) as u32, (i % 2) as u16);
            assert_eq!(*sample * 2_147_483_648.0, f64::from(want), "sample {i}: lost source bit");
        }
    }

    #[test]
    fn a_flat_equalizer_changes_nothing() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.eq().adjust(5, 3);
        e.eq().adjust(5, -3); // on, every band at 0 dB
        assert!(e.eq().get().enabled);
        e.play(open_temp(&wav_bytes(44_100, 2, 20_000))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        assert_eq!(lock(&rec).samples, ramp(20_000, 2));
    }

    #[test]
    fn an_active_equalizer_changes_what_is_played_and_never_clips() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.eq().adjust(3, 12); // 250 Hz, +12 dB; the test ramp repeats every 200 frames (220 Hz)
        e.play(open_temp(&wav_bytes(44_100, 2, 20_000))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        let r = lock(&rec);
        assert_eq!(r.samples.len(), 20_000 * 2);
        assert_ne!(r.samples, ramp(20_000, 2), "the equalizer must change the sound");
        assert!(r.samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn professional_mode_verifies_the_checksum_after_playing_everything() {
        use crate::testutil::{flac_md5, flac_verbatim_with_md5};
        let _g = lock_fd();
        let mut bad = flac_md5(2, 24, 20_000);
        bad[7] ^= 0x10;
        let bytes = flac_verbatim_with_md5(96_000, 2, 24, 20_000, bad);

        // Gaming: the checksum is not looked at, the track simply ends.
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        e.play(open_temp(&bytes)).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();

        // Professional: the whole track is played first, then it is reported as damaged.
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        e.set_mode(SoundMode::Professional);
        e.play(open_temp(&bytes)).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Failed, Some(ErrorKind::Corrupt)));
        e.shutdown();
        let r = lock(&rec);
        assert_eq!(r.frames, 20_000, "everything was played before the verdict");
        assert!(r.drained, "the tail was allowed to play out");

        // Professional with a correct checksum ends normally.
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg::default());
        e.set_mode(SoundMode::Professional);
        e.play(open_temp(&flac_verbatim_with_md5(96_000, 2, 24, 20_000, flac_md5(2, 24, 20_000))))
            .expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
    }

    #[test]
    fn the_sink_is_asked_for_the_mode_of_the_track() {
        let _g = lock_fd();
        let modes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&modes);
        let rec = Arc::new(Mutex::new(Rec::default()));
        let rec2 = Arc::clone(&rec);
        let e = Engine::new(Arc::new(move |mode| -> Box<dyn Sink> {
            lock(&seen).push(mode);
            Box::new(FakeSink { rec: Arc::clone(&rec2), cfg: Cfg::default(), channels: 1, calls: 0 })
        }));
        e.play(open_temp(&wav_bytes(44_100, 2, 2_000))).expect("play");
        assert_eq!(wait_final(&e, 20).0, State::Ended);
        e.set_mode(SoundMode::Professional);
        assert_eq!(e.mode(), SoundMode::Professional);
        e.play(open_temp(&wav_bytes(44_100, 2, 2_000))).expect("play");
        assert_eq!(wait_final(&e, 20).0, State::Ended);
        e.shutdown();
        assert_eq!(*lock(&modes), vec![SoundMode::Gaming, SoundMode::Professional]);
    }

    #[test]
    fn ducking_ramps_across_chunks_and_restores_exact_unity() {
        let mut gain = GainRamp::new(1.0, 48_000);
        let mut first = vec![0.5; 2 * 100];
        gain.process(&mut first, 2, 0.5);
        assert!(first[0] < 0.5 && first[0] > 0.49);
        assert!(first.chunks_exact(2).all(|f| f[0] == f[1]));
        let mut rest = vec![0.5; 2 * 400];
        gain.process(&mut rest, 2, 0.5);
        assert_eq!(&rest[760..], &[0.25; 40]);
        let mut up = vec![0.5; 2 * 500];
        gain.process(&mut up, 2, 1.0);
        assert_eq!(&up[960..], &[0.5; 40]);
        let original = vec![0.123456789012345; 32];
        let mut bypass = original.clone();
        gain.process(&mut bypass, 2, 1.0);
        assert_eq!(bypass, original);
    }

    #[test]
    fn ducking_scales_the_samples() {
        let _g = lock_fd();
        let rec = Arc::new(Mutex::new(Rec::default()));
        let e = engine(&rec, Cfg { record: true, ..Cfg::default() });
        e.set_gain(0.5);
        e.play(open_temp(&wav_bytes(44_100, 2, 4_410))).expect("play");
        assert_eq!(wait_final(&e, 20), (State::Ended, None));
        e.shutdown();
        let half: Vec<f64> = ramp(4_410, 2).iter().map(|s| s * 0.5).collect();
        assert_eq!(lock(&rec).samples, half);
    }

    #[test]
    fn sixteen_bit_conversion_is_exact_for_sixteen_bit_audio() {
        for n in i16::MIN..=i16::MAX {
            assert_eq!(f32_to_i16(f32::from(n) / 32_768.0), n);
        }
        assert_eq!(f32_to_i16(1.0), i16::MAX);
        assert_eq!(f32_to_i16(-1.0), i16::MIN);
        assert_eq!(f32_to_i16(7.5), i16::MAX);
        assert_eq!(f32_to_i16(-7.5), i16::MIN);
        assert_eq!(f32_to_i16(f32::NAN), 0);
    }

    /// Runs only when `BW_FIXTURES` points at real MP3/FLAC/OGG/WAV files (see decoder tests).
    /// Truncated and damaged copies must always end in a final state, never hang or crash.
    #[test]
    fn damaged_fixtures_never_take_the_engine_down() {
        let dir = match std::env::var_os("BW_FIXTURES") {
            Some(d) => std::path::PathBuf::from(d),
            None => return,
        };
        let _g = lock_fd();
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .expect("fixtures directory")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        paths.sort();
        assert!(!paths.is_empty());
        for path in paths {
            let bytes = std::fs::read(&path).expect("read fixture");
            let mut cut = bytes.clone();
            cut.truncate(bytes.len() * 6 / 10);
            let mut damaged = bytes.clone();
            let (from, to) = (bytes.len() * 3 / 10, bytes.len() * 5 / 10);
            for i in (from..to).step_by(7) {
                damaged[i] ^= 0xFF;
            }
            for data in [cut, damaged] {
                let rec = Arc::new(Mutex::new(Rec::default()));
                let e = engine(&rec, Cfg::default());
                e.play(open_temp(&data)).expect("play");
                let (state, _) = wait_final(&e, 60);
                assert!(state.is_final());
                e.shutdown();
            }
        }
    }
}
