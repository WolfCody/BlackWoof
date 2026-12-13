# BLACK WOOF — Stage 7 / Stage 8 validation

The pre-optimization baseline is [CI #49](https://github.com/WolfCody/BlackWoof/actions/runs/48951775263), commit 0ef2f9c: 102 host tests passed, APK 1,151,616 bytes, native library 1,046,432 bytes, DEX 21,256 bytes. These are baseline measurements, not results for the new changes.

The latest verified complete build before the tile is [CI #54](https://github.com/WolfCody/BlackWoof/actions/runs/49152845478), commit 7b443a9: 107 host tests passed, APK 1,159,808 bytes, native library 1,050,832 bytes, DEX 21,256 bytes. Combined tile + Gaming CI #57 passed 108 Rust tests but failed javac; not an APK result. [CI #59](https://github.com/WolfCody/BlackWoof/actions/runs/49153463465) (d8c74ec) passed all 108 tests and APK checks after both build fixes: APK 1,159,885 bytes, native 1,051,008 bytes, DEX 24,496 bytes. See [ROADMAP.md](ROADMAP.md) for the remaining gates.

## Stage 7: external performance measurements

Gaming retains shared AAudio, POWER_SAVING, the source sample rate and existing float/I16 conversion. The engine now passes an immutable chunk and offset, allowing the Gaming sink to reuse converted PCM on partial writes. Professional's default sink path and f64 DSP, ring, resampler, I32 and FLAC verification are unchanged. Expected CPU savings depend on actual partial writes; no improvement is claimed until measured.

On a physical Android 15 ARM64 device, use the same local file, output, volume, screen state, battery state and game workload for baseline and candidate. Run each at least three times. Run `bash scripts/measure_device.sh gaming` while playing and repeat for idle, paused and Professional. The script makes read-only adb queries and writes no state to the app. The snapshots are not average CPU or energy measurements; use repeated samples and a controlled battery discharge test (or external power meter) for energy. Do not clear system battery statistics or add application logging.

Record CPU, total PSS, APK size, time to first sound, time to pause/resume, playback interruptions with a game running and energy consumption over equal intervals. Device routing and Android mixer may differ. Accept Gaming changes only if there is no regression in audible output or stability. Keep Professional bit-exact reference tests green and compare on real hardware where possible.

## Stage 8: release acceptance

- [ ] New CI passes with locked dependencies, APK verification and full 32-bit FLAC reference tests.
- [ ] Android 15 ARM64: permission denial/grant, large MediaStore library, repeated refresh and back navigation.
- [ ] Local MP3, FLAC, WAV, OGG, mono and stereo; unsupported/corrupt files do not crash.
- [ ] Next/Previous, shuffle, repeat off/all/one, natural end, missing file and restored position.
- [ ] Background playback, lock screen, headset controls, notification, audio focus and calls.
- [ ] Quick Settings tile: cold start, pause/resume, no-track and revoked URI, screen off and HyperOS battery restrictions.
- [ ] Gaming while a game is running; pause/resume and output changes.
- [ ] Professional 16/24/32-bit PCM, EQ bypass, presets, USB DAC if available, shared fallback, unplug/reconnect.
- [ ] Stage 7 before/after measurements recorded; no new runtime logs, permissions, saved settings or dependencies.

Status: Gaming PCM reuse was merged and passed CI #54; combined tile APK passed CI #59; subsequent hardening changes need their own green CI. Device measurements and physical-device acceptance remain pending. The app does not have a user-facing seek control yet; restoring a position decodes forward. No release acceptance is claimed.

### Additional Rust-first candidate

Sequential playback no longer allocates an identity permutation (on ARM64, 8 bytes per track of index payload removed, excluding allocator overhead); direct track selection is O(1) when Shuffle is off. Shuffle retains its existing random order. The UI uses Rust's count and screen key, coalesces redundant renders and avoids rebuilding identical view trees. These are structural changes, not measured CPU, PSS or battery results. Check same-size library refresh, EQ row edits, switching screens, repeated events and long lists on Android. The PCM path, EQ precision and Professional resampler/ring are unchanged.

### Gaming energy audit — library and seek candidate

- MediaStore: one initial user-requested scan, explicit refresh; no search-triggered scan or periodic indexing. Folder groups/filtered indices only rebuilt on input or scan completion.
- Player: one foreground UI progress callback per second during playback, canceled on pause/hidden screen or drag; no timer in the service or Rust engine.
- Gaming: AAudio blocking POWER_SAVING writes and full buffer remain. New gate prevents an extra decode/EQ chunk after pause; immutable-chunk conversion cache now survives zero-progress retries. Flat EQ already bypasses sample processing. No spin in paused playback (Condvar), bounded retries and sleeps on output stalls.
- Seek uses existing cancellable decode-forward; cost depends on distance. Fast indexed seek in Gaming is a future separate experiment. No change to ULTRA HD filter, ring, PCM precision or callback. Hardware measurement required for power claims.
