# BLACK WOOF — Sound: Gaming and Professional modes, equalizer, hi-res FLAC

## Scope

The original sound milestone changed only the Rust sound path and text screens. Later platform changes (Quick Settings) are separate from the PCM path. The new screens use the existing line protocol of `ui.rs`
(`K|library` already means "any screen that is not the player", so the Android Back key
works on them without a Java change).

New dependencies, both pure Rust, both pinned exactly:

- `rtrb =0.4.1`: lock-free single-producer/single-consumer ring (no dependencies of its own).
- `rubato =5.1.0`, `default-features = false`: only the sinc resampler. The FFT resamplers
  (`realfft`, `rustfft`) are not compiled in. `rust-version` is raised from 1.85 to 1.87
  because rubato needs it (CI uses 1.90.0).

Still true: no `INTERNET`, no logging, no diagnostic counters, only the last playback and explicit preferences are persisted locally.
Sound mode, EQ, language, colour, shuffle and repeat are restored at init.

## Screens

`[ SOUND ]` on the player opens **Sound**:

- a two-row list: `Gaming - Symphonia lite` and `Professional - ULTRA HD` (the chosen one has `>`);
  Gaming is the default; Symphonia lite is a UI label for the existing low-power path,
  not a separate Symphonia fork or codec;
- two lines about the chosen mode;
- `[ EQUALIZER ]` and `[ BACK ]`.

Choosing a mode while a track is playing restarts that track at the same position so the
new path is heard at once; a paused track is restarted and paused again.

**Equalizer**: an on/off line, a compact `[ PRESETS ]` picker, ten bands (31 Hz to 16 kHz,
octaves) in a scrollable list, and `[ -3 ] [ -1 ] [ +1 ] [ +3 ]` for the chosen band (tap a
row to choose it), `[ RESET ]`, `[ BACK ]`. Range is +-12 dB in 1 dB steps. Touching a band
switches the equalizer on. `RESET` sets every band to 0 dB and leaves the switch alone.

Built-in profiles: Flat, Bass boost, Pop, Rock, Electronic, Classical, Jazz, Vocal, Acoustic
Podcast, Lo-Fi, Punk, Deep / Wave and Night Drive 2.0 (14 presets). Night Drive 2.0 is a listening preference for bass-heavy atmospheric house, inspired by the owner's Tvoya Mechta listening setup with JBL Tune 780NC; it is not a measured headphone calibration. Gains (31.5 Hz through 16 kHz): `+1, -3, -1, -1, 0, +1, +2, +3, 0, 0 dB`. The track is not bundled. Profiles use restrained gains (within -6..+5 dB),
and the existing calculated headroom preamp compensates the estimated peak frequency response.
It does not guarantee clipping immunity for arbitrary transient or intersample peaks. Selecting a
profile updates the same live DSP controls used by manual band edits; no restart is needed.
A later manual edit changes its label to Custom. Flat disables processing and preserves the
bit-exact bypass. Profiles are restored via their EQ settings; the separate 20-byte settings file is written only on a change.

## Signal path

```
Gaming:        file -> Symphonia -> f32 directly when DSP is bypassed and float is granted
                    or Symphonia -> f64 -> [equalizer] -> [ducking] -> f32 or I16
                    -> AAudio shared, POWER_SAVING, file's rate
Professional:  file -> Symphonia (+ MD5 check) -> f64 -> [equalizer] -> [ducking]
                    -> [rubato, only if the device's rate differs]
                    -> ring (about 0.5 s) -> data callback -> AAudio exclusive, granted PCM format
```

Gaming reuses the converted chunk across partial AAudio writes. The worker tries a
nonblocking pre-start write of real PCM and bounds each submission to 100 ms of audio.
EQ transitions and gain ramps finish in f64 before switching back to direct float output.
See [the audio audit](AUDIO_AUDIT.md) for host timing and the remaining device tests.

### Bit exactness

Symphonia reports source precision in `StreamInfo`. The decoder converts integer PCM to
interleaved f64. Symphonia's S32-to-f64 conversion normalizes by 2^31; binary64 has enough
significand precision to represent every signed 32-bit source value exactly. The Professional
path keeps f64 through the equalizer (which is a true bypass when Flat/off), optional sinc
resampler and lock-free ring, then writes I32/I24/I16 or F32 as actually granted. Full 32-bit
preservation therefore requires an exclusive same-rate I32 output and no active DSP.

The callback supports float, signed 32-bit, packed signed 24-bit and signed 16-bit output.
The actual representation is checked against source precision: f32 has 24 significant bits,
I32 has 32, I24 has 24 and I16 has 16. A narrower device fallback remains playable but is not
classified as bit-perfect. I32 output preserves source integers exactly when the upstream f64
path is unmodified; I24/I16 are explicit reductions in precision. The accepted sample-rate
ceiling is raised from 192 kHz to 384 kHz.

What is checked automatically (`cargo test --lib`):

- 16-, 24- and 32-bit FLAC and 24-bit WAV decode to exactly the original integers (a FLAC
  writer in the tests produces files of known content with correct CRCs);
- through the engine, 24-bit/96 kHz and full 32-bit FLAC reach the output sink bit for bit
  with the EQ bypassed and unity gain;
- through the Professional ring and I32 callback, 32-bit samples including the least significant
  bits are written unchanged when the exclusive source-rate format is granted;
- in CI, real ffmpeg-encoded FLAC (16/24/32-bit reference fixtures at the rates configured in CI; full-scale noise and
  predictable tones) decodes to the same samples, bit for bit, as ffmpeg's own decoder;
- equalizer off or flat leaves samples untouched (bit-exact); with a boost, a full-scale tone
  stays inside +-1.0 (the preamp is the measured peak of the combined response).

### Professional: how the stream is chosen

1. The file's own sample rate, exclusive mode, formats in the order 32-bit integer
   (Android 12+), float, packed 24-bit integer, and whatever the device prefers. The granted
   stream's actual format, rate and sharing mode are read back from AAudio. If it is too
   narrow for the source, the remaining format requests are tried before reopening the best
   observed fallback in that tier. Unknown precision seeks I32, without claiming bit-perfect. The transport is
   classified as bit-perfect only when source precision is known, the granted output format can
   carry every source bit, and the stream is exclusive at the source rate. A 24-bit source
   requires I24 or I32; a 32-bit source requires I32. F32 carries at most 24 significant bits,
   so it cannot preserve a 32-bit source bit for bit.
2. Otherwise the device's own rate: an exclusive stream if there is one, else shared. If its
   rate differs from the file's, rubato resamples in f64 with a BlackmanHarris2 window
   and 256–2048 taps scaled for downsampling. A rational ratio uses the exact sinc phase
   grid when it fits 256 phases and 196,608 coefficients. Nearest selects a sinc kernel.
   Larger phase grids use cubic interpolation. The resampler is not created when
   the rates match. Measured in the tests: distortion and noise below -110 dB on a 1 kHz tone,
   20 kHz tone level within 0.05 dB, a 30 kHz tone is removed rather than folded.
3. Android answers "exclusive" with a shared stream when it cannot do better, so exclusivity
   is judged on what was granted, not on what was asked.

The producer waits for up to half the queued duration, clamped to 1–40 ms and bounded
by the write deadline. An underrun resets the short fade-in for the next real samples.
The callback (`ultra::Feeder::fill_or_silence`) moves samples from the ring into AAudio's
buffer and writes silence when the ring is empty. It does not allocate, lock, call into
Java or log; a panic inside it is caught and costs one buffer of silence. A broken stream
(device unplugged) raises a flag from AAudio's error callback; the engine sees it on its next
write and reopens the output, which runs the negotiation again.

The transport classification covers only the sample format, source rate, sharing mode and
precision at the AAudio callback boundary. It does not certify Android's audio HAL, firmware,
DAC, amplifier or analog output, and it does not inspect current EQ/gain settings. True end-to-end
bit-perfect playback additionally requires EQ bypass, unity software gain, no resampling, and
hardware that does not post-process audio. The app cannot verify the final analog chain from
AAudio alone.

At the end of a FLAC track, the decoder compares the audio with the MD5 stored in the file.
A mismatch is reported after the track has played to its end (`ErrorKind::Corrupt`); files
without a stored MD5 are not checked.

## Deliberate choices and their reasons

- **Oboe is not used.** It is C++, it writes to logcat (the CI forbids logging APIs and the
  project forbids Oboe), and everything asked of it (exclusive mode, 32-bit integer output,
  fallbacks) is available in AAudio, which the project already calls directly.
- **`libflac-rs` is not used.** It is a pure-Rust port, but `decode(&[u8])` works on a whole
  file in memory and returns the whole song as one `Vec<i32>`: a 10-minute 24-bit/96 kHz
  track is about 460 MB. Symphonia streams one packet at a time and has the same MD5 check.
- **The ring holds about 0.5 s, not 1.5 s.** The engine decodes ahead by `ultra::FILL_MS`;
  an equalizer or volume change is heard that long after it is made. One constant to change.
  The saved position accounts for what the ring still holds (`Sink::queued_frames`).
- **No JNI query of `AudioManager`.** The device's native rate and format are found by
  opening a stream without asking for one and reading what AAudio reports; no Java glue.
- **Professional costs more battery** than Gaming (exclusive low-latency streams wake the CPU
  every few milliseconds, and a resampler runs if the rates differ). Gaming stays the default.

## Validation boundary

CI can check that the code compiles, the host tests pass and the APK has the expected
contents. It cannot show what a particular phone does with an exclusive stream. **No physical-device acceptance results for the current sound milestone are recorded here.** Earlier Stage 2 MP3/FLAC playback was reported working by the owner. The negotiation and the whole sink are tested on the host against a
fake device that behaves like the Android cases (a USB DAC, a phone locked at 48 kHz, a
shared-only device, a device that takes nothing).

The owner should test on Android 15 / ARM64: both modes, a 16-bit/44.1 kHz and a
24-bit/96 kHz FLAC on the phone speaker or wired headphones and, if available, a USB DAC;
pause/resume and switching the mode in the middle of a track; unplugging the DAC; the
equalizer (a change is heard after about half a second in Professional); and whether other
apps' sounds are muted while Professional mode plays in exclusive mode.

## ULTRA HD precision selection and startup candidate

The Rust stream selector now checks actual granted bit depth in each existing rate/sharing tier. It keeps the original priority (source-rate exclusive, native-rate exclusive, native-rate shared) and tries other format requests if a grant is narrower than the source. A lower-precision fallback is explicitly not bit-perfect. Streams outside the supported output rate ceiling are rejected. Initial stream startup waits until real PCM is queued, including very short resampled files that only produce output during drain. No artificial upsampling, dither, extra DSP or changes to Gaming, the f64 ring, EQ, resampler filter, JNI or Java. Host regression tests model downgraded grants, fallback choice and startup; audible results and actual hardware format negotiation still require device testing.

## Final quality and mode isolation audit

Gaming creates only AAudioSink; ULTRA HD's ring, Feeder, resampler and callback are allocated only for a Professional session. Engine replacement joins the old worker, and UltraSink closes the device before freeing callback data and ring. Mode switching now also replaces an Opening session and preserves a pending pause. If reopening the URI fails, the old output is still closed. Native code remains mapped in both modes; there is no second running engine. Tests cover paused/opening switches, failed reopen, 384 kHz/32-bit exact output in a simulated DAC, callback teardown, and resampling independent of packet boundaries. Filter parameters, EQ, precision and negotiation preference remain unchanged. Existing numerical tests assert residual below -110 dB for selected 1 kHz signals, below -100 dB near 20 kHz, and alias peak below -80 dB for the selected downsampling case; these are software fixture thresholds, not DAC measurements. For source-exact playback use Flat/off EQ, unity gain and actual matching rate/precision; downstream Android and hardware can still process sound. No synthetic upsampling or enhancement to claim higher fidelity.

## Reported low-frequency rumble — stabilization candidate

The owner reported a quiet, low rumbling/dragging sound during Professional playback. Root cause is not reproduced on hardware. One concrete weakness was startup/resume after just one decoded block: a delayed producer could empty the ring and the callback would insert silence. ULTRA HD now primes 200 ms of actual PCM (within the existing 500 ms fill limit) before starting/resuming; EOF may start a shorter buffer and cancellation must not start it at all. No EQ, bass cut, limiter, dither, output-format preference, resampler coefficients or Gaming changes. This may add startup/resume latency, not extra steady-state buffer capacity. Tests simulate delayed production, short native/resampled files and cancellation. A sustained producer stall, device HAL/driver issue, clipping from EQ/resampling, or noise already in the source may still cause audible artifacts. Compare the same section at modest volume with Flat/off EQ, Gaming, and a different output if available. Do not declare the report fixed until verified on the affected device.

### Bluetooth follow-up

Owner clarified the reported sound was heard over Bluetooth and could be in the source recording. Android A2DP negotiates a codec with the receiving device and encodes audio after the application output (https://source.android.com/docs/core/connect/bluetooth/services). AAudio stream format is not the wireless codec or proof of end-to-end lossless playback. Do not force a codec, sample rate or disable bass to conceal an unconfirmed problem. The priming candidate 98d86f6 passed CI #95/#96; #96 reports 138 tests and a 1,209,037-byte verified APK. Additional host tests check 20/40/80 Hz at 44.1/96 -> 48 kHz (amplitude error <0.0005, residual below -100 dB relative to full scale), exact digital silence through sinc, and every quiet signed 24-bit PCM sample in the F32 callback including zeros. These test changes do not modify production DSP or Bluetooth policy. New CI is required for the added tests. Hardware A/B remains a release gate.

### Short click on rapid track switching

Owner reports a brief click during rapid switching. The old callback stream was previously cut with pause/close, potentially at nonzero amplitude. Android Professional output now opts into a 5 ms sample-frame gain ramp on a new stream and a 5 ms ramp to zero before interrupted close, with the same gain for both channels. Only those edges change PCM; steady-state samples are untouched. The fade-out is best effort: wait up to 80 ms for a subsequent silent callback, then requestStop and wait up to 100 ms for buffered data; a failed/disconnected route closes normally. No callback sleeps, allocations or locks, no crossfade, no change to Gaming, normal pause or the resampler. Natural EOF skips the interrupted-close ramp. This deliberately trades exact first/last transition samples and possibly a short extra switching delay for less audible discontinuity. No Bluetooth hardware guarantee. Tests cover split callback ramps, exact unity section and interrupt during fade-in. Android stop semantics: https://developer.android.com/ndk/reference/group/audio#aaudiostream_requeststop.

### Live DSP transitions

Live EQ response changes crossfade two independent preallocated f64 filter banks over 40 ms; rapid changes coalesce until the current transition finishes. System ducking transitions over 10 ms and uses the same gain for all channels in a frame. Initial settings apply immediately; after a transition to Flat/off or unity gain, the respective stage is again an exact bypass. No limiter, dither, resampler retuning or callback allocation. Existing buffering still delays when the user hears a change. Numerical tone tests do not establish clipping immunity for arbitrary music; hardware listening tests remain necessary.

### Genre EQ additions

Band gains in dB (31.5, 63, 125, 250, 500 Hz, 1, 2, 4, 8, 16 kHz):

| Profile | 31.5 | 63 | 125 | 250 | 500 | 1k | 2k | 4k | 8k | 16k |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Lo-Fi | 1 | 3 | 2 | 1 | 0 | -1 | -2 | -3 | -5 | -6 |
| Punk | -2 | 1 | 2 | 1 | 0 | 2 | 4 | 3 | 1 | -1 |
| Deep / Wave | 5 | 4 | 1 | -2 | -1 | 0 | 1 | 0 | -2 | -3 |

Deep / Wave is a suggested voicing inspired by the owner's description of Forsch — Before, not a measured track-specific correction. Lo-Fi adds warmth without artificial crackle; Punk emphasizes guitars and vocals; Deep / Wave emphasizes sub-bass relative to low mids and treble. No stereo widening, reverb, new filters or dependencies; perceived space comes from the source recording. Existing preset indices and the 20-byte settings format are unchanged.

### Granted-rate ring allocation

Professional negotiation uses a one-frame placeholder ring until the actual device rate is known. Before the first callback start, it installs a ring holding 500 ms of interleaved f64 PCM at the granted rate; the callback object and edge ramp remain intact. Stereo 48 kHz ring storage is 384,000 bytes versus the old 3,596,288 bytes (384 kHz plus 32,768 frames). This is a buffer allocation comparison, not a measured process RSS or battery saving. The 200 ms prime target, 500 ms steady fill, precision, negotiation preferences, callback behavior and resampling are unchanged. A failed candidate's disconnect flag is reset only before another open attempt, after its stream has closed. Host and physical-device validation remain distinct.

### Exact position restore without discarded PCM copies

Both Gaming and Professional decode every skipped packet in sequence, preserving codec state and full-stream verification. Whole discarded packets no longer need conversion/interleaving to f64; only the packet containing the requested position is trimmed and retained. The skipped-sample counter stays u64. No index seeking or sample-rate/precision changes. Tests compare the restored tail against uninterrupted PCM across packet boundaries (including beyond EOF and u64::MAX) and assert correct good/bad FLAC MD5 verdicts even after skipping audio. Seek CPU/time improvement is not yet measured; decoding itself is still necessary.

### Android focus gate

New playback and explicit resume are initially gated until the foreground service reports an audio focus grant. A denial or manual pause clears the pending resume; a later grant must not override a manual pause. Service readiness does not request focus for a manually paused track. Abandoned Java focus listener generations are ignored. This is a playback-control change, not a DSP change. Host tests cover grant, denial, and late grant after pause; Android foreground-service, calls and Bluetooth behavior need physical-device testing.
