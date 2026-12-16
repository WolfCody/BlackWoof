//! Ten-band graphic equalizer. Live settings are shared; the controller persists preferences.
//!
//! Two halves:
//! * `EqControl` is the settings, shared between the screen (controller) and the playback
//!   thread. Every change bumps a version number.
//! * `Equalizer` is the filter, owned by one playback thread. Between two chunks it looks at
//!   the version and, only if it changed, rebuilds its coefficients. No locks while filtering.
//!
//! Quality rules:
//! * Off, or on with every band at 0 dB: steady samples are untouched (bit-exact).
//! * The filter maths and Professional audio path run in f64; Flat/off remains an exact bypass.
//! * Preamp compensates the estimated peak frequency response. This protects steady tones,
//!   not arbitrary transient or intersample peaks. No hidden limiter is applied.
//! * A band whose centre lies too close to the Nyquist frequency is skipped (low sample
//!   rates), never folded.
//! * No dither, no limiter, no resampling: nothing that could colour the sound.

use std::f64::consts::{PI, SQRT_2};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const BANDS: usize = 10;
/// Octave-spaced centres, the ISO nominal values 31.5 Hz ... 16 kHz.
pub const FREQS_HZ: [f64; BANDS] =
    [31.5, 63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0];
pub const MAX_GAIN_DB: i8 = 12;
pub const MIN_GAIN_DB: i8 = -12;

/// One octave wide at the -3 dB points of a +-6 dB boost: the usual graphic-EQ choice.
const Q: f64 = SQRT_2;
/// A band is used only if its centre is below this fraction of the sample rate.
const MAX_FREQ_RATIO: f64 = 0.45;
/// Response is searched for its peak on this many log-spaced points.
const PEAK_POINTS: usize = 192;
/// Filter state smaller than this is flushed to zero (denormals are slow on ARM).
const TINY: f64 = 1e-30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EqSettings {
    pub enabled: bool,
    /// Gain of every band in whole dB, `MIN_GAIN_DB..=MAX_GAIN_DB`.
    pub gains: [i8; BANDS],
}

impl EqSettings {
    pub const FLAT: EqSettings = EqSettings { enabled: false, gains: [0; BANDS] };
}

/// Conservative, octave-spaced profiles for common listening preferences.
/// Flat is deliberately disabled so the untouched path remains bit-exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EqPreset {
    Flat,
    BassBoost,
    Pop,
    Rock,
    Electronic,
    Classical,
    Jazz,
    Vocal,
    Acoustic,
    Podcast,
    LoFi,
    Punk,
    DeepWave,
    NightDrive,
}

impl EqPreset {
    pub const ALL: [EqPreset; 14] = [
        Self::Flat,
        Self::BassBoost,
        Self::Pop,
        Self::Rock,
        Self::Electronic,
        Self::Classical,
        Self::Jazz,
        Self::Vocal,
        Self::Acoustic,
        Self::Podcast,
        Self::LoFi,
        Self::Punk,
        Self::DeepWave,
        Self::NightDrive,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub const fn gains(self) -> [i8; BANDS] {
        match self {
            Self::Flat => [0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            Self::BassBoost => [5, 4, 3, 1, 0, 0, 0, 1, 1, 1],
            Self::Pop => [-1, 0, 2, 3, 1, -1, 1, 2, 2, 1],
            Self::Rock => [4, 3, 1, -1, -1, 1, 3, 4, 3, 2],
            Self::Electronic => [4, 3, 1, 0, -2, 0, 1, 2, 3, 3],
            Self::Classical => [0, 0, 0, 0, 0, 0, -1, 1, 2, 2],
            Self::Jazz => [2, 2, 1, 1, -1, -1, 0, 1, 2, 2],
            Self::Vocal => [-3, -2, 0, 2, 4, 4, 2, 1, 0, -1],
            Self::Acoustic => [2, 2, 1, 0, 1, 2, 2, 1, 1, 2],
            Self::Podcast => [-4, -3, -1, 2, 4, 4, 2, 1, -2, -4],
            // Warm bass and softly rolled-off treble; no added noise or distortion.
            Self::LoFi => [1, 3, 2, 1, 0, -1, -2, -3, -5, -6],
            // Guitar/vocal presence, punchy upper bass, controlled fizz.
            Self::Punk => [-2, 1, 2, 1, 0, 2, 4, 3, 1, -1],
            // Wave / Hardwave: sub-bass emphasis, clear low mids, soft treble.
            Self::DeepWave => [5, 4, 1, -2, -1, 0, 1, 0, -2, -3],
            // Atmospheric house: tame dominant bass, retain sub-bass, lift melodic presence.
            Self::NightDrive => [1, -3, -1, -1, 0, 1, 2, 3, 0, 0],
        }
    }

    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Flat)
    }

    /// Returns the matching named profile, or None when the user has edited a band manually.
    pub fn from_settings(settings: EqSettings) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| {
            settings.gains == preset.gains() && settings.enabled == preset.enabled()
        })
    }
}

/// The shared settings. All methods are quick; the lock is never held while calling out.
pub struct EqControl {
    version: AtomicU32,
    settings: Mutex<EqSettings>,
}

impl Default for EqControl {
    fn default() -> Self {
        EqControl::new()
    }
}

impl EqControl {
    pub fn new() -> EqControl {
        EqControl { version: AtomicU32::new(0), settings: Mutex::new(EqSettings::FLAT) }
    }

    fn lock(&self) -> MutexGuard<'_, EqSettings> {
        self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn changed(&self) {
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn get(&self) -> EqSettings {
        *self.lock()
    }

    /// Restore validated user settings without creating any filter or audio output.
    pub fn restore(&self, mut next: EqSettings) {
        for gain in &mut next.gains { *gain = (*gain).clamp(MIN_GAIN_DB, MAX_GAIN_DB); }
        let changed = {
            let mut current = self.lock();
            if *current == next { false } else { *current = next; true }
        };
        if changed { self.changed(); }
    }

    pub fn toggle(&self) {
        {
            let mut s = self.lock();
            s.enabled = !s.enabled;
        }
        self.changed();
    }

    /// Moves one band by `delta` dB (clamped). Touching a band switches the equalizer on:
    /// changing something that stays silent would only confuse.
    pub fn adjust(&self, band: usize, delta: i8) {
        {
            let mut s = self.lock();
            let Some(gain) = s.gains.get_mut(band) else {
                return;
            };
            *gain = gain.saturating_add(delta).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            s.enabled = true;
        }
        self.changed();
    }

    /// Applies a named profile atomically. Manual edits after this are shown as Custom.
    pub fn apply_preset(&self, preset: EqPreset) {
        let next = EqSettings { enabled: preset.enabled(), gains: preset.gains() };
        let changed = {
            let mut current = self.lock();
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        };
        if changed {
            self.changed();
        }
    }

    /// Every band back to 0 dB. The on/off switch stays as it is.
    pub fn reset(&self) {
        {
            let mut s = self.lock();
            s.gains = [0; BANDS];
        }
        self.changed();
    }

    fn version(&self) -> u32 {
        self.version.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Coef {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

/// Peaking filter (RBJ "Audio EQ Cookbook"): `gain_db` at `freq`, unity far away.
fn peaking(freq: f64, gain_db: f64, rate: f64) -> Coef {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * freq / rate;
    let alpha = w0.sin() / (2.0 * Q);
    let cos = w0.cos();
    let a0 = 1.0 + alpha / a;
    Coef {
        b0: (1.0 + alpha * a) / a0,
        b1: (-2.0 * cos) / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: (-2.0 * cos) / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

/// Magnitude of one section at `freq`, as a plain factor.
fn magnitude(c: &Coef, freq: f64, rate: f64) -> f64 {
    let w = 2.0 * PI * freq / rate;
    let (c1, s1, c2, s2) = (w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin());
    let num_re = c.b0 + c.b1 * c1 + c.b2 * c2;
    let num_im = -(c.b1 * s1 + c.b2 * s2);
    let den_re = 1.0 + c.a1 * c1 + c.a2 * c2;
    let den_im = -(c.a1 * s1 + c.a2 * s2);
    ((num_re * num_re + num_im * num_im) / (den_re * den_re + den_im * den_im)).sqrt()
}

/// The highest point of the combined response of `coefs`, in dB (20 Hz up to the usable top).
/// A coarse log-spaced search finds the hill, a ternary search then climbs to its exact top,
/// so the preamp is not a hair too small.
fn peak_db(coefs: &[Coef], rate: f64) -> f64 {
    let response = |f: f64| -> f64 {
        20.0 * coefs.iter().map(|c| magnitude(c, f, rate)).product::<f64>().log10()
    };
    let lo = 20.0f64;
    let hi = (MAX_FREQ_RATIO * rate).min(20_000.0).max(lo * 2.0);
    let step = (hi / lo).ln() / (PEAK_POINTS - 1) as f64;
    let at = |i: isize| lo * (step * i as f64).exp();
    let mut best = f64::MIN;
    let mut best_i = 0isize;
    for i in 0..PEAK_POINTS as isize {
        let value = response(at(i));
        if value > best {
            best = value;
            best_i = i;
        }
    }
    let (mut a, mut b) = (at(best_i - 1), at(best_i + 1));
    for _ in 0..40 {
        let m1 = a + (b - a) / 3.0;
        let m2 = b - (b - a) / 3.0;
        if response(m1) < response(m2) {
            a = m1;
        } else {
            b = m2;
        }
    }
    best.max(response((a + b) / 2.0))
}

/// A filter bank with its own history. Two preallocated banks are used only while
/// changing the effective EQ response; steady playback evaluates just one.
struct Filter {
    gains: [i8; BANDS],
    coefs: [Coef; BANDS],
    active: Vec<usize>,
    pre: f64,
    state: Vec<[f64; 2]>,
}

impl Filter {
    fn new(channels: usize) -> Self {
        Self {
            gains: [0; BANDS],
            coefs: [Coef::default(); BANDS],
            active: Vec::with_capacity(BANDS),
            pre: 1.0,
            state: vec![[0.0; 2]; BANDS * channels],
        }
    }

    fn rebuild(&mut self, gains: [i8; BANDS], rate: f64) {
        self.gains = gains;
        self.active.clear();
        self.state.fill([0.0; 2]);
        let mut used = [Coef::default(); BANDS];
        for (band, gain) in gains.into_iter().enumerate() {
            if gain != 0 {
                self.coefs[band] = peaking(FREQS_HZ[band], f64::from(gain), rate);
                used[self.active.len()] = self.coefs[band];
                self.active.push(band);
            }
        }
        self.pre = if self.active.is_empty() { 1.0 } else {
            let peak = peak_db(&used[..self.active.len()], rate).max(0.0);
            10f64.powf(-peak / 20.0)
        };
    }

    #[inline]
    fn sample(&mut self, sample: f64, ch: usize, channels: usize) -> f64 {
        if self.active.is_empty() { return sample; }
        let mut x = sample * self.pre;
        for &band in &self.active {
            let c = &self.coefs[band];
            let z = &mut self.state[band * channels + ch];
            let y = c.b0 * x + z[0];
            z[0] = c.b1 * x - c.a1 * y + z[1];
            z[1] = c.b2 * x - c.a2 * y;
            x = y;
        }
        x
    }

    fn flush_tiny(&mut self) {
        for z in &mut self.state {
            for v in z {
                if v.abs() < TINY { *v = 0.0; }
            }
        }
    }
}

/// The filter for one playback. Transition between responses rather than abruptly
/// reusing filter history with different coefficients.
pub struct Equalizer {
    control: Arc<EqControl>,
    rate: f64,
    channels: usize,
    seen: Option<u32>,
    current: Filter,
    previous: Filter,
    transition_frames: usize,
    remaining: usize,
}

impl Equalizer {
    pub fn new(control: Arc<EqControl>, sample_rate: u32, channels: usize) -> Equalizer {
        let channels = channels.max(1);
        Equalizer {
            control,
            rate: f64::from(sample_rate.max(1)),
            channels,
            seen: None,
            current: Filter::new(channels),
            previous: Filter::new(channels),
            transition_frames: ((u64::from(sample_rate) * 40 / 1000) as usize).max(1),
            remaining: 0,
        }
    }

    /// Use direct float output only when both the current response and any live
    /// crossfade are finished. A change arriving mid-chunk applies to the next one.
    pub(crate) fn bypassed(&mut self) -> bool {
        self.refresh();
        self.remaining == 0 && self.current.active.is_empty()
    }

    /// First settings are applied exactly. Live changes crossfade for 40 ms across
    /// chunk boundaries; rapid edits coalesce until the running fade finishes.
    pub fn process(&mut self, samples: &mut [f64]) {
        self.refresh();
        let channels = self.channels;
        let frames = (samples.len() / channels).min(self.remaining);
        let (transition, steady) = samples.split_at_mut(frames * channels);
        for frame in transition.chunks_exact_mut(channels) {
            let mix = 1.0 - self.remaining as f64 / self.transition_frames as f64;
            for (ch, sample) in frame.iter_mut().enumerate() {
                let old = self.previous.sample(*sample, ch, channels);
                let new = self.current.sample(*sample, ch, channels);
                *sample = if self.remaining == self.transition_frames { old }
                    else { old * (1.0 - mix) + new * mix };
            }
            self.remaining -= 1;
        }
        if frames != 0 && self.remaining != 0 { self.previous.flush_tiny(); }
        if !self.current.active.is_empty() {
            for frame in steady.chunks_exact_mut(channels) {
                for (ch, sample) in frame.iter_mut().enumerate() {
                    *sample = self.current.sample(*sample, ch, channels);
                }
            }
            self.current.flush_tiny();
        }
    }

    fn refresh(&mut self) {
        if self.remaining != 0 { return; }
        let version = self.control.version();
        if self.seen == Some(version) { return; }
        let settings = self.control.get();
        let mut gains = settings.gains;
        for (band, gain) in gains.iter_mut().enumerate() {
            if !settings.enabled || FREQS_HZ[band] > MAX_FREQ_RATIO * self.rate {
                *gain = 0;
            }
        }
        let initial = self.seen.is_none();
        self.seen = Some(version);
        if gains == self.current.gains { return; }
        if initial {
            self.current.rebuild(gains, self.rate);
        } else {
            std::mem::swap(&mut self.current, &mut self.previous);
            self.current.rebuild(gains, self.rate);
            self.remaining = self.transition_frames;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(enabled: bool, gains: [i8; BANDS]) -> Arc<EqControl> {
        let c = Arc::new(EqControl::new());
        for (band, g) in gains.iter().enumerate() {
            if *g != 0 {
                c.adjust(band, *g);
            }
        }
        if !enabled {
            // adjust() switches the equalizer on; a test that wants it off switches it back.
            if c.get().enabled {
                c.toggle();
            }
        }
        c
    }

    fn sine(freq: f64, rate: f64, frames: usize, amp: f64) -> Vec<f64> {
        (0..frames).map(|n| amp * (2.0 * PI * freq * n as f64 / rate).sin()).collect()
    }

    /// Peak amplitude after the first `skip` samples (lets the filter settle).
    fn peak_after(samples: &[f64], skip: usize) -> f64 {
        samples[skip..].iter().fold(0.0f64, |m, s| m.max(s.abs()))
    }

    fn db(ratio: f64) -> f64 {
        20.0 * ratio.log10()
    }

    #[test]
    fn centre_gain_is_exactly_the_requested_gain() {
        for rate in [44_100.0, 96_000.0, 192_000.0] {
            for (band, freq) in FREQS_HZ.iter().enumerate() {
                for gain in [-12.0, -5.0, 3.0, 12.0] {
                    let c = peaking(*freq, gain, rate);
                    let got = db(magnitude(&c, *freq, rate));
                    assert!((got - gain).abs() < 0.01, "band {band} rate {rate}: {got} vs {gain}");
                }
            }
        }
    }

    #[test]
    fn far_away_frequencies_are_left_alone() {
        let c = peaking(1_000.0, 12.0, 44_100.0);
        assert!(db(magnitude(&c, 30.0, 44_100.0)).abs() < 0.3);
        assert!(db(magnitude(&c, 18_000.0, 44_100.0)).abs() < 0.3);
    }

    #[test]
    fn off_and_flat_do_not_touch_the_samples() {
        let original = sine(440.0, 44_100.0, 4_096, 0.7);
        for (enabled, gains) in [(false, [0i8; BANDS]), (false, [6; BANDS]), (true, [0; BANDS])] {
            let mut eq = Equalizer::new(control(enabled, gains), 44_100, 1);
            let mut data = original.clone();
            eq.process(&mut data);
            assert_eq!(data, original, "enabled {enabled}, gains {gains:?}");
        }
    }

    #[test]
    fn a_boost_never_clips_a_full_scale_tone() {
        let mut gains = [0i8; BANDS];
        gains[5] = 12;
        let mut eq = Equalizer::new(control(true, gains), 44_100, 1);
        let mut data = sine(1_000.0, 44_100.0, 44_100, 1.0);
        eq.process(&mut data);
        let peak = peak_after(&data, 8_000);
        assert!(peak <= 1.00001, "peak {peak}");
        assert!(peak > 0.99, "the boosted band should still reach full scale, peak {peak}");
    }

    #[test]
    fn the_rest_of_the_spectrum_is_lowered_by_the_preamp() {
        let mut gains = [0i8; BANDS];
        gains[5] = 6;
        let mut eq = Equalizer::new(control(true, gains), 44_100, 1);
        let mut data = sine(80.0, 44_100.0, 44_100, 0.5);
        eq.process(&mut data);
        let got = db(f64::from(peak_after(&data, 20_000)) / 0.5);
        assert!((got + 6.0).abs() < 1.0, "80 Hz should be about -6 dB, got {got}");
    }

    #[test]
    fn cuts_alone_need_no_preamp() {
        let mut gains = [0i8; BANDS];
        gains[3] = -6;
        let mut eq = Equalizer::new(control(true, gains), 44_100, 1);
        let mut data = sine(5_000.0, 44_100.0, 44_100, 0.5);
        eq.process(&mut data);
        let got = db(f64::from(peak_after(&data, 8_000)) / 0.5);
        assert!(got.abs() < 0.3, "5 kHz far from the cut should stay put, got {got}");
        let mut at_band = sine(250.0, 44_100.0, 44_100, 0.5);
        Equalizer::new(control(true, gains), 44_100, 1).process(&mut at_band);
        let got = db(f64::from(peak_after(&at_band, 20_000)) / 0.5);
        assert!((got + 6.0).abs() < 0.3, "250 Hz should be -6 dB, got {got}");
    }

    #[test]
    fn bands_near_the_nyquist_frequency_are_skipped() {
        // 22.05 kHz audio: 16 kHz is above 0.45 * rate (9.9 kHz) and must do nothing.
        let mut gains = [0i8; BANDS];
        gains[9] = 12;
        let mut eq = Equalizer::new(control(true, gains), 22_050, 1);
        let original = sine(5_000.0, 22_050.0, 4_096, 0.5);
        let mut data = original.clone();
        eq.process(&mut data);
        assert_eq!(data, original);
    }

    #[test]
    fn stays_finite_and_bounded_at_every_rate_with_everything_maxed() {
        for rate in [8_000u32, 22_050, 44_100, 48_000, 96_000, 192_000, 384_000] {
            for gains in [[12i8; BANDS], [-12; BANDS], [12, -12, 12, -12, 12, -12, 12, -12, 12, -12]] {
                let mut eq = Equalizer::new(control(true, gains), rate, 2);
                // A deterministic pseudo-random signal in [-0.5, 0.5].
                let mut x: u32 = 12345;
                let mut data: Vec<f64> = (0..rate as usize / 2 * 2)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (x >> 8) as f64 / (1u32 << 24) as f64 - 0.5
                    })
                    .collect();
                eq.process(&mut data);
                assert!(data.iter().all(|s| s.is_finite()), "rate {rate}: non-finite output");
                assert!(data.iter().all(|s| s.abs() < 8.0), "rate {rate}: runaway output");
            }
        }
    }

    #[test]
    fn channels_are_filtered_independently() {
        let mut gains = [0i8; BANDS];
        gains[5] = 12;
        let mut eq = Equalizer::new(control(true, gains), 44_100, 2);
        let tone = sine(1_000.0, 44_100.0, 8_192, 0.4);
        // Left carries the tone, right is silent.
        let mut data: Vec<f64> = tone.iter().flat_map(|s| [*s, 0.0]).collect();
        eq.process(&mut data);
        assert!(data.iter().skip(1).step_by(2).all(|s| *s == 0.0), "right channel must stay silent");
        assert!(data.iter().step_by(2).any(|s| s.abs() > 0.1));
    }

    #[test]
    fn changes_are_picked_up_between_chunks_and_switching_off_is_exact_again() {
        let ctl = Arc::new(EqControl::new());
        let mut eq = Equalizer::new(Arc::clone(&ctl), 44_100, 1);
        let original = sine(1_000.0, 44_100.0, 4_096, 0.3);

        let mut data = original.clone();
        eq.process(&mut data);
        assert_eq!(data, original, "starts flat and off");

        ctl.adjust(5, 6);
        let mut data = original.clone();
        eq.process(&mut data);
        assert_ne!(data, original, "a band was moved: the sound must change");

        ctl.toggle(); // off
        let mut data = original.clone();
        eq.process(&mut data);
        assert_eq!(&data[1764..], &original[1764..], "off after 40 ms: untouched");

        ctl.toggle(); // on again: starts from silence, no leftover state
        let mut first = original.clone();
        eq.process(&mut first);
        let mut fresh_eq = Equalizer::new(Arc::clone(&ctl), 44_100, 1);
        let mut second = original.clone();
        fresh_eq.process(&mut second);
        assert_eq!(&first[1764..], &second[1764..], "new filter settles to the fresh response");
    }

    #[test]
    fn live_eq_transition_is_frame_aligned_and_survives_short_chunks() {
        let ctl = Arc::new(EqControl::new());
        let mut eq = Equalizer::new(Arc::clone(&ctl), 48_000, 2);
        let mut initial = vec![0.25; 16];
        eq.process(&mut initial);
        ctl.adjust(5, 12);
        let mut first = vec![0.25; 2];
        eq.process(&mut first);
        assert_eq!(first, vec![0.25; 2], "first frame continues old response");
        ctl.toggle(); // latest request must not reset an in-flight fade
        let mut middle = vec![0.25; 2 * 1919];
        eq.process(&mut middle);
        assert_eq!(eq.remaining, 0);
        assert!(middle.chunks_exact(2).all(|f| f[0] == f[1] && f[0].is_finite()));
        let mut off = vec![0.25; 2 * 1930];
        eq.process(&mut off);
        assert_eq!(&off[3840..], &[0.25; 20]);
        let mut next = vec![0.25; 32];
        eq.process(&mut next);
        assert_eq!(next, vec![0.25; 32]);
    }

    #[test]
    fn controls_clamp_and_ignore_bad_bands() {
        let c = EqControl::new();
        for _ in 0..10 {
            c.adjust(0, 3);
        }
        assert_eq!(c.get().gains[0], MAX_GAIN_DB);
        for _ in 0..20 {
            c.adjust(0, -3);
        }
        assert_eq!(c.get().gains[0], MIN_GAIN_DB);
        let before = c.get();
        c.adjust(BANDS, 1); // no such band
        c.adjust(usize::MAX, -1);
        assert_eq!(c.get(), before);
        c.reset();
        assert_eq!(c.get().gains, [0; BANDS]);
        assert!(c.get().enabled, "reset keeps the switch");
    }

    #[test]
    fn all_named_presets_stay_within_the_supported_gain_range() {
        assert_eq!(EqPreset::ALL.len(), 14);
        assert_eq!(EqPreset::NightDrive.gains(), [1, -3, -1, -1, 0, 1, 2, 3, 0, 0]);
        for (index, preset) in EqPreset::ALL.into_iter().enumerate() {
            assert_eq!(preset as usize, index);
            assert_eq!(EqPreset::from_index(index), Some(preset));
            assert_eq!(EqPreset::from_settings(EqSettings { enabled: preset.enabled(), gains: preset.gains() }), Some(preset));
            for gain in preset.gains() {
                assert!((MIN_GAIN_DB..=MAX_GAIN_DB).contains(&gain), "{preset:?}: {gain}");
            }
        }
        assert!(!EqPreset::Flat.enabled());
        assert!(EqPreset::Rock.enabled());
    }

    #[test]
    fn new_genre_presets_have_the_intended_relative_response() {
        // Compare steady tones at equal input level, so automatic preamp cancels out.
        let response = |preset: EqPreset, freq: f64, rate: u32| {
            let mut eq = Equalizer::new(control(true, preset.gains()), rate, 1);
            let mut data = sine(freq, f64::from(rate), rate as usize, 0.25);
            eq.process(&mut data);
            assert!(data.iter().all(|s| s.is_finite()));
            peak_after(&data, rate as usize / 2)
        };
        for rate in [44_100, 48_000, 96_000] {
            assert!(response(EqPreset::LoFi, 63.0, rate) > response(EqPreset::LoFi, 8_000.0, rate));
            assert!(response(EqPreset::Punk, 2_000.0, rate) > response(EqPreset::Punk, 31.5, rate));
            assert!(response(EqPreset::DeepWave, 31.5, rate) > response(EqPreset::DeepWave, 250.0, rate));
            assert!(response(EqPreset::DeepWave, 63.0, rate) > response(EqPreset::DeepWave, 8_000.0, rate));
            assert!(response(EqPreset::NightDrive, 31.5, rate) > response(EqPreset::NightDrive, 63.0, rate));
            assert!(response(EqPreset::NightDrive, 4_000.0, rate) > response(EqPreset::NightDrive, 63.0, rate));
        }
    }

    #[test]
    fn applying_a_preset_is_atomic_and_manual_edits_become_custom() {
        let control = EqControl::new();
        control.apply_preset(EqPreset::Rock);
        assert_eq!(control.get(), EqSettings { enabled: true, gains: EqPreset::Rock.gains() });
        assert_eq!(EqPreset::from_settings(control.get()), Some(EqPreset::Rock));

        control.adjust(5, 1);
        assert_eq!(EqPreset::from_settings(control.get()), None);

        control.apply_preset(EqPreset::Flat);
        assert_eq!(control.get(), EqSettings::FLAT);
        assert_eq!(EqPreset::from_settings(control.get()), Some(EqPreset::Flat));
    }

    #[test]
    fn touching_a_band_switches_the_equalizer_on() {
        let c = EqControl::new();
        assert!(!c.get().enabled);
        c.adjust(2, 1);
        assert!(c.get().enabled);
        c.toggle();
        assert!(!c.get().enabled);
        c.toggle();
        assert!(c.get().enabled);
    }
}
