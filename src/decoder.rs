//! Symphonia-based decoder. It takes ownership of the open file (so the descriptor is
//! closed when the decoder is dropped, whatever the path) and produces interleaved PCM.
//!
//! Why f64: binary64 has 53 bits of significand precision, enough to represent every signed
//! 32-bit integer PCM value exactly after normalization by a power of two. The decoder does not
//! dither, resample or apply gain.
//!
//! Failures are `Result` values. Damaged packets are skipped; only
//! `MAX_CONSECUTIVE_ERRORS` bad packets in a row end the track with `Corrupt`.

use std::fs::File;
use std::io::ErrorKind as IoKind;

use symphonia::core::audio::{conv::ConvertibleSample, sample::Sample, Audio, AudioBuffer, GenericAudioBufferRef};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::common::Limit;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::{MetadataOptions, StandardTag, Tag};
use symphonia::default::{get_codecs, get_probe};

use crate::error::{Error, ErrorKind};

/// About 6 seconds of MP3 frames; enough to cross a damaged region, finite on garbage.
const MAX_CONSECUTIVE_ERRORS: u32 = 256;
pub(crate) const MIN_RATE: u32 = 8_000;
/// 384 kHz covers every hi-res FLAC in the wild (88.2/96/176.4/192 and the rare 352.8/384).
pub const MAX_RATE: u32 = 384_000;
/// Stage 2 supports mono and stereo; anything else is reported as `Unsupported`.
const MAX_CHANNELS: u32 = 2;

/// Format of the decoded stream, taken from the first decoded packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    pub sample_rate: u32,
    pub channels: u32,
    /// Source precision reported by the decoder/container; None means it is unknown.
    pub bits_per_sample: Option<u32>,
}

/// Only the two text fields the player needs. No pictures or additional disk reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackTags {
    pub title: Option<String>,
    pub artist: Option<String>,
}

fn tag_text(value: &str) -> Option<String> {
    let text: String = value.trim().chars().take(512)
        .map(|c| if c.is_control() || c == '|' { ' ' } else { c }).collect();
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("<unknown>") { None }
    else { Some(text.to_owned()) }
}

impl TrackTags {
    fn merge_tags(&mut self, tags: &[Tag]) {
        let mut title = None;
        let mut artist = None;
        for tag in tags {
            match &tag.std {
                Some(StandardTag::TrackTitle(value)) if title.is_none() => title = tag_text(value.as_str()),
                Some(StandardTag::Artist(value)) if artist.is_none() => artist = tag_text(value.as_str()),
                _ => {}
            }
        }
        if title.is_some() { self.title = title; }
        if artist.is_some() { self.artist = artist; }
    }
}

enum Step {
    /// One packet was delivered or discarded.
    Samples,
    /// The stream is over.
    End,
}

trait Pcm: ConvertibleSample {
    fn clean_float(self) -> Self;
}

impl Pcm for f32 {
    fn clean_float(self) -> Self { if self.is_finite() { self } else { 0.0 } }
}

impl Pcm for f64 {
    fn clean_float(self) -> Self {
        // Exclude invalid float files before a single NaN poisons a filter's history.
        if self.abs() <= f32::MAX as f64 { self } else { 0.0 }
    }
}

// The layout was checked before dispatch. Fuse conversion, optional float cleanup
// and interleaving. Vec::extend initializes the output once, without a zeroing pass.
fn append_planes<S: Sample, T>(buf: &AudioBuffer<S>, out: &mut Vec<T>, convert: impl Fn(S) -> T) {
    let Some(left) = buf.plane(0) else { return; };
    if let Some(right) = buf.plane(1) {
        out.extend(left.iter().zip(right).flat_map(|(&l, &r)| [convert(l), convert(r)]));
    } else {
        out.extend(left.iter().copied().map(convert));
    }
}

fn append_pcm<T: Pcm>(buf: GenericAudioBufferRef<'_>, out: &mut Vec<T>) {
    use GenericAudioBufferRef::*;
    match buf {
        F32(b) => append_planes(b, out, |s| T::from_sample(s).clean_float()),
        F64(b) => append_planes(b, out, |s| T::from_sample(s).clean_float()),
        S16(b) => append_planes(b, out, T::from_sample),
        S32(b) => append_planes(b, out, T::from_sample),
        _ => {
            let start = out.len();
            out.resize(start + buf.samples_interleaved(), T::MID);
            buf.copy_to_slice_interleaved(&mut out[start..]);
        }
    }
}

pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    info: StreamInfo,
    /// Probe and partial seek packets only. Steady playback goes directly to the output chunk.
    scratch: Vec<f64>,
    /// `scratch` holds a packet nobody has taken yet (the one decoded by `open`).
    scratch_ready: bool,
    ended: bool,
    /// The decoder was asked to check the stream against the checksum stored in the file.
    verify: bool,
    /// Result of that check, asked for once the stream is over.
    verdict: Option<bool>,
}

impl Decoder {
    /// Probes `file`, picks the first audio track and decodes its first packet so that
    /// the real stream format is known before the audio output is opened.
    /// `file` is dropped (descriptor closed) on every error path.
    pub fn open(file: File) -> Result<Decoder, Error> {
        Decoder::open_with(file, false)
    }

    /// Like `open`. With `verify` the decoder also checks the whole stream against the checksum
    /// stored in the file (FLAC: the MD5 of the audio), see `checksum_failed`. Costs a little
    /// CPU; files that carry no checksum are simply not checked.
    pub fn open_with(file: File, verify: bool) -> Result<Decoder, Error> {
        let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
        // Cover art is never wanted. The metadata log lives as long as the format reader, so
        // without a limit a picture would stay in memory for the whole track. A limit of one
        // byte makes the readers skip every picture instead of loading it.
        let meta_opts = MetadataOptions::default()
            .limit_visual_bytes(Limit::Maximum(1))
            .limit_tag_bytes(Limit::Maximum(64 * 1024));
        let format = get_probe()
            .probe(&Hint::new(), mss, FormatOptions::default(), meta_opts)
            .map_err(|e| match e {
                SymError::IoError(_) => Error::new(ErrorKind::Io),
                SymError::Unsupported(_) => Error::new(ErrorKind::UnknownFormat),
                _ => Error::new(ErrorKind::Corrupt),
            })?;

        let (track_id, decoder, bits_per_sample) = {
            let track = format
                .tracks()
                .iter()
                .find(|t| t.codec_params.as_ref().is_some_and(CodecParameters::is_audio))
                .ok_or(Error::new(ErrorKind::NoAudio))?;
            let params = track
                .codec_params
                .as_ref()
                .and_then(CodecParameters::audio)
                .ok_or(Error::new(ErrorKind::NoAudio))?;
            let bits_per_sample = params.bits_per_sample;
            let mut options = AudioDecoderOptions::default();
            options.verify = verify;
            let decoder = get_codecs()
                .make_audio_decoder(params, &options)
                .map_err(|e| match e {
                    SymError::Unsupported(_) => Error::new(ErrorKind::Unsupported),
                    _ => Error::new(ErrorKind::Corrupt),
                })?;
            (track.id, decoder, bits_per_sample)
        };

        let mut dec = Decoder {
            format,
            decoder,
            track_id,
            info: StreamInfo { sample_rate: 0, channels: 0, bits_per_sample },
            scratch: Vec::new(),
            scratch_ready: false,
            ended: false,
            verify,
            verdict: None,
        };
        match dec.step()? {
            Step::Samples => {
                dec.scratch_ready = true;
                Ok(dec)
            }
            Step::End => Err(Error::new(ErrorKind::NoAudio)),
        }
    }

    /// Read metadata already parsed by the probe/first packet, once per playback.
    pub fn track_tags(&mut self) -> TrackTags {
        let mut result = TrackTags::default();
        let mut meta = self.format.metadata();
        while let Some(revision) = meta.current() {
            result.merge_tags(&revision.media.tags);
            for track in &revision.per_track {
                if track.track_id == u64::from(self.track_id) {
                    result.merge_tags(&track.metadata.tags);
                }
            }
            if meta.pop().is_none() { break; }
        }
        result
    }

    /// Stream format. Valid after `open`.
    pub fn info(&self) -> StreamInfo {
        self.info
    }

    /// True only when verification was requested, the stream was read to its end, the file
    /// carries a checksum and the decoded audio does not match it. Cannot be true for a track
    /// that was stopped half way, for a file without a checksum or for a codec that has none.
    pub fn checksum_failed(&mut self) -> bool {
        if !self.verify || !self.ended {
            return false;
        }
        if self.verdict.is_none() {
            // `Some(Some(ok))`: the decoder gave a verdict; `Some(None)`: it could not.
            self.verdict = Some(self.decoder.finalize().verify_ok.unwrap_or(true));
        }
        self.verdict == Some(false)
    }

    /// Appends about `target_frames` frames of interleaved samples to `out`.
    ///
    /// `Ok(true)`: more data may follow. `Ok(false)`: end of stream (`out` may still have
    /// received samples in this call). `Err`: fatal error (`out` keeps what was decoded
    /// before it, and the caller should play that first).
    pub fn read(&mut self, out: &mut Vec<f64>, target_frames: usize) -> Result<bool, Error> {
        self.read_pcm(out, target_frames)
    }

    /// Gaming only, when no DSP is required and the stream already accepts float.
    pub(crate) fn read_f32(&mut self, out: &mut Vec<f32>, target_frames: usize) -> Result<bool, Error> {
        self.read_pcm(out, target_frames)
    }

    fn read_pcm<T: Pcm>(&mut self, out: &mut Vec<T>, target_frames: usize) -> Result<bool, Error> {
        let target = target_frames.saturating_mul(self.info.channels as usize);
        let start = out.len();
        if self.scratch_ready {
            out.extend(self.scratch.iter().copied().map(T::from_sample));
            self.scratch_ready = false;
        }
        if self.ended {
            return Ok(false);
        }
        while out.len() - start < target {
            match self.step_into(&mut 0, Some(out))? {
                Step::Samples => {}
                Step::End => {
                    self.ended = true;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Discards about `frames` frames from the current position (restoring a saved position
    /// by decoding forward: no seek API is involved, so a damaged index cannot break it).
    #[cfg(test)]
    pub fn skip_frames(&mut self, frames: u64) -> Result<(), Error> {
        self.skip_frames_until(frames, &|| false).map(|_| ())
    }

    /// Returns false when stopped. Every skipped packet still goes through the codec,
    /// including FLAC verification, but whole discarded packets need no f64 copy.
    /// Count remaining samples in u64 rather than truncating on a 32-bit target.
    pub fn skip_frames_until(&mut self, frames: u64, should_stop: &dyn Fn() -> bool) -> Result<bool, Error> {
        if should_stop() {
            return Ok(false);
        }
        let mut left = frames.saturating_mul(u64::from(self.info.channels));
        if self.scratch_ready {
            if self.scratch.len() as u64 <= left {
                left -= self.scratch.len() as u64;
                self.scratch_ready = false;
            } else {
                self.scratch.drain(..left as usize);
                left = 0;
            }
        }
        while left > 0 && !self.ended {
            if should_stop() {
                return Ok(false);
            }
            match self.step_discarding(&mut left)? {
                Step::Samples => {
                    if self.scratch.len() as u64 <= left {
                        left -= self.scratch.len() as u64;
                    } else {
                        self.scratch.drain(..left as usize);
                        self.scratch_ready = true;
                        left = 0;
                    }
                }
                Step::End => self.ended = true,
            }
        }
        Ok(!should_stop())
    }

    /// Decodes the next packet of the chosen track into `scratch`.
    fn step(&mut self) -> Result<Step, Error> {
        self.step_discarding(&mut 0)
    }

    // Whole discarded packets still go through the codec and format checks.
    // On a partial packet, leave conversion and trimming to the original code.
    fn step_discarding(&mut self, discard: &mut u64) -> Result<Step, Error> {
        self.scratch.clear();
        self.step_into::<f64>(discard, None)
    }

    fn step_into<T: Pcm>(&mut self, discard: &mut u64, out: Option<&mut Vec<T>>) -> Result<Step, Error> {
        let mut failures: u32 = 0;
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(Step::End),
                Err(SymError::IoError(e)) => {
                    // A truncated file ends the track; any other read error is fatal.
                    return if e.kind() == IoKind::UnexpectedEof {
                        Ok(Step::End)
                    } else {
                        Err(Error::new(ErrorKind::Io))
                    };
                }
                // A chained stream with new parameters: end the track.
                Err(SymError::ResetRequired) => return Ok(Step::End),
                Err(SymError::DecodeError(_)) => {
                    failures += 1;
                    if failures > MAX_CONSECUTIVE_ERRORS {
                        return Err(Error::new(ErrorKind::Corrupt));
                    }
                    continue;
                }
                Err(SymError::Unsupported(_)) => return Err(Error::new(ErrorKind::Unsupported)),
                Err(_) => return Err(Error::new(ErrorKind::Corrupt)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    if buf.frames() == 0 {
                        failures += 1;
                        if failures > MAX_CONSECUTIVE_ERRORS {
                            return Err(Error::new(ErrorKind::Corrupt));
                        }
                        continue;
                    }
                    let spec = buf.spec();
                    let rate = spec.rate();
                    let channels = spec.channels().count() as u32;
                    if buf.num_planes() != channels as usize {
                        return Err(Error::new(ErrorKind::Corrupt));
                    }
                    if self.info.sample_rate == 0 {
                        let rate_ok = (MIN_RATE..=MAX_RATE).contains(&rate);
                        if !rate_ok || channels == 0 || channels > MAX_CHANNELS {
                            return Err(Error::new(ErrorKind::Unsupported));
                        }
                        self.info = StreamInfo {
                            sample_rate: rate,
                            channels,
                            bits_per_sample: self.info.bits_per_sample,
                        };
                    } else if rate != self.info.sample_rate || channels != self.info.channels {
                        // The format changed in the middle of the stream: end the track.
                        return Ok(Step::End);
                    }
                    if *discard != 0 {
                        let samples = (buf.frames() as u64).saturating_mul(u64::from(channels));
                        if samples <= *discard {
                            *discard -= samples;
                            return Ok(Step::Samples);
                        }
                    }
                    match out {
                        Some(dest) => append_pcm(buf, dest),
                        None => append_pcm(buf, &mut self.scratch),
                    }
                    return Ok(Step::Samples);
                }
                Err(SymError::DecodeError(_)) | Err(SymError::ResetRequired) => {
                    failures += 1;
                    if failures > MAX_CONSECUTIVE_ERRORS {
                        return Err(Error::new(ErrorKind::Corrupt));
                    }
                }
                Err(SymError::IoError(_)) => return Err(Error::new(ErrorKind::Io)),
                Err(SymError::Unsupported(_)) => return Err(Error::new(ErrorKind::Unsupported)),
                Err(_) => return Err(Error::new(ErrorKind::Corrupt)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{
        flac_md5, flac_verbatim_bytes, flac_verbatim_with_md5, lock_fd, open_temp, pcm_value,
        wav24_bytes, wav_bytes, wav_sample,
    };

    /// Reads a decoder to the end. Fails the test if it never terminates.
    fn drain(dec: &mut Decoder) -> (Vec<f64>, Option<Error>) {
        let mut all = Vec::new();
        let mut buf = Vec::new();
        for _ in 0..100_000 {
            buf.clear();
            let r = dec.read(&mut buf, 4096);
            all.extend_from_slice(&buf);
            match r {
                Ok(true) => {}
                Ok(false) => return (all, None),
                Err(e) => return (all, Some(e)),
            }
        }
        panic!("decoder did not terminate");
    }

    /// 16-bit ramp: every sample must come back exactly, not "within one step".
    fn check_ramp(samples: &[f64], channels: usize) {
        for (i, s) in samples.iter().enumerate() {
            let want = f64::from(wav_sample((i / channels) as u32, (i % channels) as u16)) / 32_768.0;
            assert_eq!(*s, want, "sample {i}");
        }
    }

    /// Every sample equals the known integer divided by 2^(bits-1), with no rounding at all.
    fn check_exact(samples: &[f64], bits: u32, channels: usize) {
        let scale = (1u64 << (bits - 1)) as f64;
        for (i, s) in samples.iter().enumerate() {
            let want = pcm_value(bits, (i / channels) as u32, (i % channels) as u16);
            assert_eq!(*s * scale, f64::from(want), "sample {i}: not bit-exact");
        }
    }

    #[test]
    fn float_bypass_matches_final_cast_even_when_switching_precision_between_packets() {
        let _g = lock_fd();
        for bits in [16, 24, 32] {
            let bytes = flac_verbatim_bytes(96_000, 2, bits, 30_000);
            let mut dec = Decoder::open(open_temp(&bytes)).unwrap();
            let mut reference = Decoder::open(open_temp(&bytes)).unwrap();
            dec.skip_frames(1_237).unwrap();
            reference.skip_frames(1_237).unwrap();
            let mut use_float = true;
            loop {
                let mut expected = Vec::new();
                let more = reference.read(&mut expected, 4_096).unwrap();
                if use_float {
                    let mut out = vec![0.25f32];
                    assert_eq!(dec.read_f32(&mut out, 4_096).unwrap(), more);
                    assert_eq!(out[0], 0.25);
                    assert!(out[1..].iter().copied().eq(expected.iter().map(|&v| v as f32)));
                } else {
                    let mut out = Vec::new();
                    assert_eq!(dec.read(&mut out, 4_096).unwrap(), more);
                    assert_eq!(out, expected);
                }
                if !more { break; }
                use_float = !use_float;
            }
        }
    }

    #[test]
    fn float_wav_nonfinite_samples_cannot_poison_dsp_or_output() {
        let _g = lock_fd();
        // One 32-bit mono frame occupies the same space as a stereo 16-bit frame.
        let mut bytes = wav_bytes(48_000, 2, 8_000);
        bytes[20..22].copy_from_slice(&3u16.to_le_bytes());
        bytes[22..24].copy_from_slice(&1u16.to_le_bytes());
        bytes[34..36].copy_from_slice(&32u16.to_le_bytes());
        for (i, slot) in bytes[44..].chunks_exact_mut(4).enumerate() {
            let v = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.125][i % 4];
            slot.copy_from_slice(&v.to_le_bytes());
        }
        let mut dec = Decoder::open(open_temp(&bytes)).unwrap();
        let (wide, error) = drain(&mut dec);
        assert!(error.is_none());
        let mut dec = Decoder::open(open_temp(&bytes)).unwrap();
        let mut lite = Vec::new();
        while dec.read_f32(&mut lite, 4096).unwrap() {}
        assert_eq!(wide.len(), 8_000);
        assert!(wide.chunks_exact(4).all(|v| v == [0.0, 0.0, 0.0, -0.125]));
        assert!(lite.into_iter().map(f64::from).eq(wide));
    }

    #[test]
    fn stereo_wav_roundtrip() {
        let _g = lock_fd();
        let mut dec = Decoder::open(open_temp(&wav_bytes(44_100, 2, 10_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 44_100);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().bits_per_sample, Some(16));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 10_000 * 2);
        check_ramp(&samples, 2);
    }

    #[test]
    fn mono_22k_wav_roundtrip() {
        let _g = lock_fd();
        let mut dec = Decoder::open(open_temp(&wav_bytes(22_050, 1, 5_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 22_050);
        assert_eq!(dec.info().channels, 1);
        assert_eq!(dec.info().bits_per_sample, Some(16));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 5_000);
        check_ramp(&samples, 1);
    }

    #[test]
    fn wav_24_bit_keeps_every_bit() {
        let _g = lock_fd();
        let mut dec = Decoder::open(open_temp(&wav24_bytes(96_000, 2, 10_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 96_000);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().bits_per_sample, Some(24));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 10_000 * 2);
        check_exact(&samples, 24, 2);
    }

    #[test]
    fn flac_24_bit_keeps_every_bit() {
        // 10_000 frames = two full 4096-frame blocks and a short last one.
        let _g = lock_fd();
        let mut dec =
            Decoder::open(open_temp(&flac_verbatim_bytes(96_000, 2, 24, 10_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 96_000);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().bits_per_sample, Some(24));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 10_000 * 2);
        check_exact(&samples, 24, 2);
    }

    #[test]
    fn flac_16_bit_keeps_every_bit() {
        let _g = lock_fd();
        let mut dec =
            Decoder::open(open_temp(&flac_verbatim_bytes(44_100, 2, 16, 10_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 44_100);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().bits_per_sample, Some(16));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 10_000 * 2);
        check_exact(&samples, 16, 2);
    }

    #[test]
    fn flac_32_bit_keeps_every_bit() {
        let _g = lock_fd();
        let mut dec =
            Decoder::open(open_temp(&flac_verbatim_bytes(96_000, 2, 32, 10_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 96_000);
        assert_eq!(dec.info().channels, 2);
        assert_eq!(dec.info().bits_per_sample, Some(32));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        assert_eq!(samples.len(), 10_000 * 2);
        check_exact(&samples, 32, 2);
    }

    #[test]
    fn flac_192_khz_mono_is_accepted() {
        let _g = lock_fd();
        let mut dec =
            Decoder::open(open_temp(&flac_verbatim_bytes(192_000, 1, 24, 5_000))).expect("open");
        assert_eq!(dec.info().sample_rate, 192_000);
        assert_eq!(dec.info().channels, 1);
        assert_eq!(dec.info().bits_per_sample, Some(24));
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none(), "unexpected error {err:?}");
        check_exact(&samples, 24, 1);
    }

    #[test]
    fn the_rate_limit_is_384_khz() {
        let _g = lock_fd();
        let dec = Decoder::open(open_temp(&wav_bytes(384_000, 2, 2_000))).expect("384 kHz opens");
        assert_eq!(dec.info().sample_rate, 384_000);
        drop(dec);
        let rejected = Decoder::open(open_temp(&wav_bytes(400_000, 2, 2_000)));
        assert!(rejected.is_err(), "400 kHz must be refused");
    }

    #[test]
    fn the_checksum_of_a_good_flac_passes() {
        let _g = lock_fd();
        let md5 = flac_md5(2, 24, 10_000);
        let bytes = flac_verbatim_with_md5(96_000, 2, 24, 10_000, md5);
        let mut dec = Decoder::open_with(open_temp(&bytes), true).expect("open");
        assert!(!dec.checksum_failed(), "not at the end yet");
        let (_, err) = drain(&mut dec);
        assert!(err.is_none());
        assert!(!dec.checksum_failed());
    }

    #[test]
    fn a_wrong_checksum_is_reported_only_after_the_whole_stream() {
        let _g = lock_fd();
        let mut md5 = flac_md5(2, 24, 10_000);
        md5[3] ^= 0x40;
        let bytes = flac_verbatim_with_md5(96_000, 2, 24, 10_000, md5);
        let mut dec = Decoder::open_with(open_temp(&bytes), true).expect("open");
        let mut buf = Vec::new();
        assert_eq!(dec.read(&mut buf, 4_096), Ok(true));
        assert!(!dec.checksum_failed(), "a track that is not over has no verdict");
        let (_, err) = drain(&mut dec);
        assert!(err.is_none(), "the audio itself still plays");
        assert!(dec.checksum_failed());
        assert!(dec.checksum_failed(), "asking again gives the same answer");
    }

    #[test]
    fn nothing_is_checked_unless_asked_or_when_the_file_has_no_checksum() {
        let _g = lock_fd();
        let mut wrong = flac_md5(2, 16, 5_000);
        wrong[0] ^= 1;
        let with_wrong = flac_verbatim_with_md5(44_100, 2, 16, 5_000, wrong);
        let mut dec = Decoder::open_with(open_temp(&with_wrong), false).expect("open");
        drain(&mut dec);
        assert!(!dec.checksum_failed(), "verification was not requested");

        let without = flac_verbatim_bytes(44_100, 2, 16, 5_000); // checksum field all zeros
        let mut dec = Decoder::open_with(open_temp(&without), true).expect("open");
        drain(&mut dec);
        assert!(!dec.checksum_failed(), "an absent checksum cannot fail");

        let mut dec = Decoder::open_with(open_temp(&wav_bytes(44_100, 2, 5_000)), true).expect("open");
        drain(&mut dec);
        assert!(!dec.checksum_failed(), "WAV has no checksum");
    }

    #[test]
    fn skipping_frames_lands_on_the_exact_sample() {
        let _g = lock_fd();
        let mut dec =
            Decoder::open(open_temp(&flac_verbatim_bytes(96_000, 2, 24, 10_000))).expect("open");
        dec.skip_frames(5_000).expect("skip");
        let (samples, err) = drain(&mut dec);
        assert!(err.is_none());
        assert_eq!(samples.len(), 5_000 * 2);
        let scale = f64::from(1u32 << 23);
        for (i, s) in samples.iter().enumerate() {
            let want = pcm_value(24, 5_000 + (i / 2) as u32, (i % 2) as u16);
            assert_eq!((*s) * scale, f64::from(want), "sample {i}");
        }
    }

    #[test]
    fn restore_matches_uninterrupted_pcm_across_packet_boundaries() {
        let _g = lock_fd();
        for bytes in [
            flac_verbatim_bytes(96_000, 2, 24, 20_000),
            wav_bytes(44_100, 1, 20_000),
        ] {
            let mut original = Decoder::open(open_temp(&bytes)).unwrap();
            let channels = original.info().channels as usize;
            let (expected, original_error) = drain(&mut original);
            assert!(original_error.is_none());
            for verify in [false, true] {
                for frames in [0, 1, 4096, 8192, 12345, 20_000, 25_000, u64::MAX] {
                    let mut dec = Decoder::open_with(open_temp(&bytes), verify).unwrap();
                    assert!(dec.skip_frames_until(frames, &|| false).unwrap());
                    let (actual, err) = drain(&mut dec);
                    assert!(err.is_none());
                    let offset = frames.saturating_mul(channels as u64).min(expected.len() as u64) as usize;
                    assert_eq!(actual.as_slice(), &expected[offset..], "seek at {frames}, verify={verify}");
                }
            }
        }
    }

    #[test]
    fn verified_restore_keeps_full_flac_checksum_including_skipped_audio() {
        let _g = lock_fd();
        for wrong in [false, true] {
            let mut md5 = flac_md5(2, 24, 20_000);
            if wrong { md5[3] ^= 0x40; }
            let bytes = flac_verbatim_with_md5(96_000, 2, 24, 20_000, md5);
            for frames in [1, 8192, 12345, 20_000, u64::MAX] {
                let mut dec = Decoder::open_with(open_temp(&bytes), true).unwrap();
                assert!(dec.skip_frames_until(frames, &|| false).unwrap());
                let (_, err) = drain(&mut dec);
                assert!(err.is_none());
                assert_eq!(dec.checksum_failed(), wrong, "seek at {frames}");
            }
        }
    }

    #[test]
    fn restore_discards_full_packets_without_f64_copy() {
        let _g = lock_fd();
        let bytes = flac_verbatim_bytes(96_000, 2, 24, 20_000);
        let mut dec = Decoder::open(open_temp(&bytes)).unwrap();
        let first_samples = dec.scratch.len();
        dec.scratch_ready = false;
        let mut left = 16_000u64 * 2 - first_samples as u64;
        let before = left;
        assert!(matches!(dec.step_discarding(&mut left).unwrap(), Step::Samples));
        assert!(left < before);
        assert!(dec.scratch.is_empty());
    }

    #[test]
    fn restore_can_cancel_and_resume_at_a_packet_boundary() {
        let _g = lock_fd();
        let bytes = flac_verbatim_bytes(96_000, 2, 24, 20_000);
        let mut dec = Decoder::open(open_temp(&bytes)).unwrap();
        let calls = std::cell::Cell::new(0);
        let done = dec.skip_frames_until(18_000, &|| {
            let n = calls.get() + 1;
            calls.set(n);
            n == 3
        }).unwrap();
        assert!(!done);
        assert_eq!(calls.get(), 3);
        assert!(!dec.ended);
        assert!(!dec.scratch_ready);
        assert!(dec.scratch.is_empty());
        let (tail, err) = drain(&mut dec);
        assert!(err.is_none());
        assert!(!tail.is_empty());
        assert!(tail.len() < 40_000);
    }

    #[test]
    fn saved_position_restore_can_stop_between_packets() {
        let _g = lock_fd();
        let mut dec = Decoder::open(open_temp(&flac_verbatim_bytes(96_000, 2, 24, 20_000))).unwrap();
        let calls = std::cell::Cell::new(0);
        let done = dec.skip_frames_until(18_000, &|| {
            let n = calls.get() + 1;
            calls.set(n);
            n == 3
        }).unwrap();
        assert!(!done);
        assert_eq!(calls.get(), 3);
        assert!(!dec.ended);
    }

    #[test]
    fn more_than_two_channels_is_rejected() {
        // Either Symphonia refuses the header or our own channel limit does; both are errors.
        let _g = lock_fd();
        assert!(Decoder::open(open_temp(&wav_bytes(44_100, 6, 2_000))).is_err());
    }

    #[test]
    fn text_is_not_audio() {
        let _g = lock_fd();
        let bytes = b"This is not an audio file.\n".repeat(2000);
        assert!(Decoder::open(open_temp(&bytes)).is_err());
    }

    #[test]
    fn empty_file_is_rejected() {
        let _g = lock_fd();
        assert!(Decoder::open(open_temp(&[])).is_err());
    }

    #[test]
    fn truncated_wav_terminates_without_panic() {
        let _g = lock_fd();
        let mut bytes = wav_bytes(44_100, 2, 50_000);
        bytes.truncate(44 + 20_000 * 4);
        if let Ok(mut dec) = Decoder::open(open_temp(&bytes)) {
            let (samples, _err) = drain(&mut dec);
            assert!(samples.len() <= 20_000 * 2);
        }
    }

    /// Runs only when `BW_FIXTURES` points at a directory with real compressed/PCM audio files
    /// (CI generates them with ffmpeg; ffmpeg is not part of the app).
    #[test]
    fn real_fixtures_when_available() {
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
        assert!(!paths.is_empty(), "no fixtures in {dir:?}");
        for path in paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
            let (rate, channels) = if name.starts_with("mono22k") {
                (22_050u32, 1u32)
            } else if name.starts_with("hires96k") {
                (96_000, 2)
            } else if name.starts_with("hires192k") {
                (192_000, 2)
            } else {
                (44_100, 2)
            };
            let file = File::open(&path).expect("open fixture");
            let mut dec = match Decoder::open(file) {
                Ok(d) => d,
                Err(e) => panic!("{name}: open failed: {e}"),
            };
            assert_eq!(dec.info().sample_rate, rate, "{name}: sample rate");
            assert_eq!(dec.info().channels, channels, "{name}: channels");
            let (samples, err) = drain(&mut dec);
            assert!(err.is_none(), "{name}: decode error {err:?}");
            let mut lite = Decoder::open(File::open(&path).unwrap()).unwrap();
            let mut float = Vec::new();
            while lite.read_f32(&mut float, 4096).unwrap() {}
            assert!(float.into_iter().eq(samples.iter().map(|&v| v as f32)),
                "{name}: direct float output differs from final f64 cast");
            assert!(samples.iter().all(|s| s.is_finite()), "{name}: non-finite PCM");
            assert!(samples.iter().any(|s| s.abs() > 0.001), "{name}: silent decode");
            let frames = samples.len() / channels as usize;
            let want = rate as usize * 3;
            let slack = rate as usize / 5;
            assert!(
                frames + slack >= want && frames <= want + slack,
                "{name}: {frames} frames, expected about {want}"
            );
            // Professional verification must accept the same audio and preserve every sample.
            let mut verified = Decoder::open_with(File::open(&path).unwrap(), true)
                .unwrap_or_else(|e| panic!("{name}: verified open failed: {e}"));
            assert_eq!(verified.info(), dec.info(), "{name}: mode format mismatch");
            let (professional, err) = drain(&mut verified);
            assert!(err.is_none(), "{name}: verified decode error {err:?}");
            assert_eq!(professional, samples, "{name}: mode PCM mismatch");
            assert!(!verified.checksum_failed(), "{name}: checksum failed");
        }
    }

    /// Lossless containers must preserve the reference PCM, not just produce audible samples.
    #[test]
    fn embedded_title_and_artist_are_read_without_extra_file_open() {
        let Some(dir) = std::env::var_os("BW_FIXTURES") else { return; };
        let dir = std::path::PathBuf::from(dir);
        let _g = lock_fd();
        for name in ["stereo_id3.mp3", "stereo.flac", "stereo_aac.m4a"] {
            let mut dec = Decoder::open(File::open(dir.join(name)).unwrap()).unwrap();
            assert_eq!(dec.track_tags(), TrackTags {
                title: Some("Тестовая композиция".into()),
                artist: Some("DzekiWolf test".into()),
            }, "{name}");
            let (samples, error) = drain(&mut dec);
            assert!(error.is_none() && !samples.is_empty(), "{name}");
        }
        let mut dec = Decoder::open(open_temp(&wav_bytes(44_100, 1, 2000))).unwrap();
        assert_eq!(dec.track_tags(), TrackTags::default());
    }

    #[test]
    fn tag_text_rejects_placeholders_and_bounds_malformed_text() {
        assert_eq!(tag_text(" <unknown> "), None);
        assert_eq!(tag_text(" \n\t "), None);
        assert_eq!(tag_text("Музыка\n|тест"), Some("Музыка  тест".into()));
        assert_eq!(tag_text(&"я".repeat(2000)).unwrap().chars().count(), 512);
    }

    #[test]
    fn additional_lossless_formats_are_sample_exact_when_available() {
        let Some(dir) = std::env::var_os("BW_FIXTURES") else { return; };
        let dir = std::path::PathBuf::from(dir);
        let _g = lock_fd();
        let mut reference = Decoder::open(File::open(dir.join("src_stereo.wav")).unwrap()).unwrap();
        let (expected, err) = drain(&mut reference);
        assert!(err.is_none());
        for name in ["stereo_alac.m4a", "stereo_pcm.aiff", "stereo_pcm.caf", "stereo_flac.mka"] {
            let mut dec = Decoder::open_with(File::open(dir.join(name)).unwrap(), true).unwrap();
            assert_eq!(dec.info().sample_rate, reference.info().sample_rate, "{name}");
            assert_eq!(dec.info().channels, reference.info().channels, "{name}");
            let (actual, err) = drain(&mut dec);
            assert!(err.is_none(), "{name}: {err:?}");
            assert_eq!(actual.len(), expected.len(), "{name}: length");
            for (i, (&a, &b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{name}: sample {i}");
            }
            assert!(!dec.checksum_failed(), "{name}");
        }
    }

    /// Runs only when `BW_FLAC_REF` points at a directory of `x.flac` files, each with `x.s32le`
    /// next to it: the same audio decoded by an independent decoder (CI: ffmpeg's) as raw
    /// little-endian 32-bit integers. Real encoder output (prediction, Rice coding, stereo
    /// decorrelation) must come out bit for bit the same.
    #[test]
    fn flac_matches_an_independent_decoder_when_available() {
        let dir = match std::env::var_os("BW_FLAC_REF") {
            Some(d) => std::path::PathBuf::from(d),
            None => return,
        };
        let _g = lock_fd();
        let mut checked = 0;
        let mut checked_32_bit = false;
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .expect("reference directory")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "flac"))
            .collect();
        paths.sort();
        for path in paths {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string();
            let reference = std::fs::read(path.with_extension("s32le")).expect("reference file");
            let mut dec = Decoder::open(File::open(&path).expect("open")).expect("decoder");
            let is_32_bit = name.starts_with("random32_");
            if is_32_bit {
                assert_eq!(dec.info().bits_per_sample, Some(32), "{name}: must be real 32-bit FLAC");
                checked_32_bit = true;
            }
            let (samples, err) = drain(&mut dec);
            assert!(err.is_none(), "{name}: decode error {err:?}");
            assert_eq!(samples.len() * 4, reference.len(), "{name}: length differs");
            let mut lite = Decoder::open(File::open(&path).unwrap()).unwrap();
            let mut float = Vec::new();
            while lite.read_f32(&mut float, 4096).unwrap() {}
            assert_eq!(float.len(), samples.len(), "{name}: float length differs");
            for (i, (s, r)) in samples.iter().zip(reference.chunks_exact(4)).enumerate() {
                let want = i32::from_le_bytes([r[0], r[1], r[2], r[3]]);
                // Exact: a power-of-two scaling of a value that fits in the mantissa.
                let got = (*s) * 2_147_483_648.0;
                assert_eq!(got, f64::from(want), "{name}: sample {i} differs");
                let rounded = (f64::from(want) / 2_147_483_648.0) as f32;
                assert_eq!(float[i], rounded, "{name}: float sample {i} differs");
            }
            checked += 1;
        }
        assert!(checked > 0, "no .flac files in {dir:?}");
        assert!(checked_32_bit, "the independent 32-bit FLAC reference was not checked");
    }
}
