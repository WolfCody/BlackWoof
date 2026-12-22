# BLACK WOOF — приёмка перед Stable

Только внешние проверки: не добавлять логи, счётчики, разрешения или диагностические файлы в приложение. Не менять звуковой тракт ради измерений.

## Подтверждено на данный момент

- [CI #86](https://github.com/WolfCody/BlackWoof/actions/runs/49162458248): 126/126 host tests, APK 1 209 037 байт, проверки APK и повторяемость native/DEX пройдены для df5e5cb.
- Сообщение владельца от 14 декабря 2026 (UTC+5): режим стримера и фоновое воспроизведение работают на его HyperOS. Это smoke test, не измерение энергопотребления и не проверка каждого режима/выхода.

- [CI #90](https://github.com/WolfCody/BlackWoof/actions/runs/49164532750): 129/129 host tests, APK 1 209 037 байт, проверки APK пройдены для 36043f7 (PR #13). Новый кандидат требует своей проверки.

## Короткий тест на телефоне

| Сценарий | Ожидаемый результат | Результат |
|---|---|---|
| Gaming — Symphonia lite, игра + музыка 30 мин | Нет обрывов, музыка играет в фоне | Не измерено |
| Экран выключен, пауза/возобновление | Нет зависания, трек продолжается с позиции | Не проверено |
| Перемотка во время паузы | Остаётся на паузе, позиция меняется | Не проверено |
| Плитка, холодный запуск | Последний доступный трек запускается по нажатию | Не проверено |
| Системная запись с режимом стримера 0/1 | Внутренний звук плеера исключён при 1; остальной звук зависит от рекордера | Частично: подтверждение владельца |
| Professional, EQ off, доступный DAC | Нет сбоев; точность проверяется отдельно от слуха | Не проверено |
| Потеря аудиофокуса и возврат | Корректная пауза/возобновление | Не проверено |
| Первый запуск после чистой установки | Системный запрос доступа, после выдачи нет автоматического воспроизведения или сканирования до МУЗЫКА | Не проверено |
| Отказ, возврат из диалога, поворот, повторный запуск | Без повторного автоматического диалога в процессе; МУЗЫКА позволяет запросить доступ | Не проверено |
| Отзыв разрешения, удалённый файл | Нет падения; понятное сообщение | Не проверено |

## Замеры (по три повтора, одинаковые условия)

Использовать `bash scripts/measure_device.sh gaming` и аналогичные снимки idle/paused/Professional через ADB. CPU snapshot и PSS не являются средней энергией; заряд относится ко всему телефону. Для сравнения использовать одинаковое устройство, громкость, трек, выход, игру, экран, температуру, время и состояние батареи. Не сбрасывать системную статистику.

| Сборка/commit | Сценарий | Длительность | CPU (снимки/среднее, указать метод) | PSS KiB | Заряд начало/конец | Обрывы |
|---|---|---|---|---|---|---|
| baseline | game only | | | | | |
| baseline | game + Gaming | | | | | |
| candidate | game only | | | | | |
| candidate | game + Symphonia lite | | | | | |

Финальная приёмка: зелёный CI итогового commit, отсутствие регрессий по проверенным сценариям, измерения без заявлений о неподтверждённой экономии и решение владельца о выпуске.

Additional mode isolation acceptance: change Professional -> Gaming while opening, playing and paused; then return to Professional. Try deleting/revoking the current URI before a switch: the old output must not remain active. Check actual supported DAC rate/precision and Flat/off EQ; the 384 kHz/32-bit host fixture is not a claim that the phone supports that output. For the idle Gaming path confirm no Professional callback/ring using external profiling if available; no runtime diagnostics added.

ULTRA HD rumble report: release blocker until the owner can compare the affected track and time in Gaming and Professional at the same modest volume, Flat/off EQ, with the original output route (speaker/wired/Bluetooth/USB) and a second route if possible. Record whether it occurs at start/resume, periodically or at the same musical position. Try the 200 ms priming candidate; no requirement to reproduce at high volume. If still present, investigate actual granted format/rate, hardware underruns, source and route before adding any DSP. No diagnosis or physical validation claimed.

Bluetooth clarification: compare a known clean FLAC and the affected recording, identical section/volume, EQ off, same Bluetooth route in both modes; also try speaker or wired/USB if available. Note negotiated Bluetooth codec if Android exposes it, and whether the artifact repeats at a fixed track time. Optionally disable headphone EQ/spatial/ANC effects one at a time to isolate the route. Do not infer DAC resolution from AAudio PCM format. Avoid high-volume test tones. PR #16 initial commit 98d86f6 passed [CI #96](https://github.com/WolfCody/BlackWoof/actions/runs/49165870516) with 138 tests; added low-frequency/silence/float tests require fresh CI. Report remains open until device verification.

Rapid switching click: compare next/previous, repeated track changes, seek and sound-mode switching over Bluetooth at modest volume; test clean FLAC with EQ off and speaker/wired output if available. The 5 ms edge-ramp candidate changes only transition samples on physical Professional output and may add bounded switch delay. Check no clipped track start, stuck output or new click, and record whether it is heard in Gaming too. Device verification pending.

Owner report (14 Dec 2026, UTC+5): quick settings tile works, rapid switching works well, and 20 minutes of listening were without reported issues. Installed SHA, exact output route/mode during that 20-minute test and battery measurements are not independently confirmed. CI #100: 143 tests, 1,213,133-byte APK, native/DEX repeatability passed. New settings candidate: test clean install defaults, language/color, EQ/sound mode/shuffle/repeat after process kill, no autoplay or scan, damaged config fallback, streamer remains off at restart. Verify author footer on small screens.

Owner report: one track showed Unknown format while two others played; Music screen reportedly crashes. Exact installed APK, codec and crash stack not available; earlier screenshot has no author footer. RC1 PR #18 CI #103 passed 145 tests and 1,217,229-byte APK, but does not prove device compatibility. Candidate adds AAC-LC/ISO MP4/ADTS, real ffmpeg fixtures, bounded MediaStore text, framework cursor and bounded row layout. No PCM output/DSP changes. Check Music with empty and large libraries, long/Unicode titles, search, MP3/FLAC/AAC and previously failing file. Confirm actual installed build and get Android crash stack if it still closes. Do not mark fixed until verified. Opus/HE-AAC not claimed.

Format expansion candidate: enable all stable Symphonia 0.6.0 codec/container features, keeping default SIMD and experimental video/subtitle features disabled. Four new 0.6.1 Symphonia components pinned using registry checksums; existing versions unchanged. CI generates ALAC/M4A, PCM/AIFF, PCM/CAF, IMA/MS ADPCM, MP2, FLAC/Matroska and Vorbis/WebM fixtures; verifies both decode modes and lossless sample equality against a WAV reference. MP1 is enabled but not covered by an independent MP1 encoder fixture. Check resulting APK size and real-device playback before release. No Opus, HE-AAC or unsupported codec claims. No change to output paths or background work.

Metadata report: owner saw a numeric filename and missing artist on RC1. The existing app displayed MediaStore title/artist only (external URI: filename); this candidate reads embedded TrackTitle/Artist from existing Symphonia metadata revisions once at decoder open, bounded to 512 chars, updates only matching current URI and queue row; retains existing fields when tags are missing. No additional file probe, network, background scan or audio processing changes. CI fixtures tagged MP3/FLAC/M4A with Unicode title; test absent tags and mismatched URI. Real affected file unavailable; verify selected track, next/previous, notification and restored last track on phone. Untagged downloaded files may legitimately have numeric names.

Rapid Next/Prev metadata follow-up: parsed metadata was previously delivered only through playback-state events, which may be suppressed on replacement. Deliver once from decoder opening independently of state notification, even if cancellation already requested after probe; keep late tags in their matching queue row without touching a different current track. Recovered fields survive explicit MediaStore refresh for retained URIs and are dropped for removed entries. No extra file reads, scans, timers or persisted library cache. Tests cover cancelled/silenced worker with embedded tags, late old-URI delivery and refresh. If a file is skipped before its tags are parsed or has no embedded tags, its original MediaStore name remains until a successful open. Real phone validation pending.

Final merged-main audit (14 Dec 2026 UTC+5): PR #22 (152 host tests; APK 1,692,365 bytes, CI #117) and #23 (149 host tests, disposable signer rejected, CI #119) individually green, merged in main 6a4fd0d. Combined CI #121 required. Reviewed controller/engine locking, AAudio/ULTRA bounded waits, decoder error handling, metadata queue, persistence, JNI guards, service and release signer. Candidate serializes replacement commands separately from observer locks, checks URI/state on engine events and queued auto-advance, closes old output when replacement fails, handles transient focus loss in Opening and preserves pending pause on seek/streamer restart. Bounds last-state read to 64 KiB. Three new regression tests and oversized-state case. No DSP/filter/format/dependency/permission changes. Remaining: real device focus/route/repeated-switch stress, energy/PSS measurements, official signer test and upgrade. Static review cannot exclude all races or HAL errors; official workflow not launched. Do not publish until candidate CI and signed-device acceptance.

Follow-up final polish: a STOP during the EOF buffer drain must publish Stopped, not Ended (which could auto-advance). Guard delayed service-stop callbacks against a newly active session and discard tasks for a destroyed service instance. Saturate position arithmetic for a malformed saved position. Two additional host regression tests; Android service ordering still needs a device test. Combined main CI #121 passed 152 tests, APK 1,692,365 bytes and disposable signer rejection. New candidate CI required; no official release published.

### RC3 — track actions, FLAC, Lite energy

- Verify sharing opens the system chooser with an actual audio attachment, not text. Cancel without changing playback.
- Delete a disposable copy: one/two taps, timeout (5 s), navigation, rotation and track change must not delete. Three taps -> Android confirmation where required; Cancel preserves the file. Confirm -> original file is gone in a file manager, does not reappear in filtered list or resume after process restart. Try while playing/paused and advance to another track before approving; only the original may be deleted. Android 9 legacy permission / Android 10 recoverable permission / Android 11+ system request / SAF read-only providers.
- Test unclassified FLAC, uppercase .FLAC and name different from tags. Search `flac`, filename/title/artist. MediaStore files not indexed by Android still require Open File.
- Gaming only: rate-scaled decode batches (1024–16384 frames) and a 150 ms shared-buffer capacity hint with default fallback. At 192 kHz, target frames/round increase from 4096 to 16384 (4x); this is not a measured energy or CPU saving. ULTRA data callback, ring, verification, precision and chunk size remain unchanged. Mode change joins previous decoder/output before creating the next; no concurrent ULTRA worker when Lite plays. Test 44.1/48/96/192 kHz with EQ on/off, mixed music and a game, Bluetooth and speaker; compare 30 min against RC2 using the measurement protocol above. No device result claimed.

### 1.0.1 — Sound header and hidden library

- Repeat the RC3 file tests in Sound. Check RU/EN, both themes, narrow screens and large fonts. Only Sound has the two actions at top right, with no instructions. Verify disabled state without a track and stable button bounds through 1/3 and 2/3. Changing mode or sharing must reset the counter. Verify mode selection, EQ, Back and player controls.
- Leave a filename or title search active, play a queue with corrected tags, then reopen Music. Confirm up-to-date results without a MediaStore rescan. Compare CPU time and battery against RC3 on the same playlist, screen off, in Lite. No measured savings claimed.

### M4A library and live search
- Refresh with AAC-LC and ALAC M4A files, including one with IS_MUSIC=0, uppercase extension, different tag/filename and one without a title. Check playback and seek; test explicit Open With from a file manager.
- Search several words spanning title/artist/filename, folder path, Cyrillic case and ё/е. With Folders enabled, verify global track rows and reset back to the folder list.
- Type rapidly while scanning, change the text before a prior search finishes, clear search and tap a result. Verify the IME/cursor remain intact, no stale row plays the wrong track, no extra scan, no background search after leaving the screen. HE-AAC remains unsupported.
