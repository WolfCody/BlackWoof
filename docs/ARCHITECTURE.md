# BLACK WOOF — архитектура

Android ARM64, minSdk 28, targetSdk 35, package com.dzekiwolf.blackwoof. Rust 1.90.0, NDK 29.0.14206865, JDK 17, build-tools 35.0.0. Никакого Gradle.

## Владение и потоки

| Модуль | Ответственность |
|---|---|
| decoder.rs / fd.rs | Владеют дескриптором, потоковое декодирование Symphonia в f64, без обложек |
| audio_engine.rs | Поток на трек, состояния, pause/stop, замена с join, ограниченное переоткрытие |
| aaudio.rs | Shared POWER_SAVING Gaming с float/I16; Android FFI; отдельное callback-устройство Professional |
| ultra.rs / equalizer.rs | f64 DSP, SPSC ring, sinc при несовпадении частот, точный bypass |
| playback_controller.rs | Очередь, состояние экрана, команды, аудиофокус, сохранение и запуск |
| playlist.rs / storage.rs | RAM-очередь; два небольших файла состояния |
| ui.rs / media_session.rs | Текстовый протокол и снимки системных кнопок |
| android_bridge.rs | JNI API v8, 16 экспортов, JNI_OnLoad; защита от unwind |
| Java MainActivity / Platform | Отрисовка, ContentResolver, разрешения, выдача FD |
| Java PlayerService / PlaybackTile | Foreground media service, системная MediaSession, аудиофокус и QS; плитка только по действию |

Контроллер не держит core lock при Engine::play_at, поскольку замена ждёт старый поток. Новый playback session публикуется под session lock до чтения наблюдателем. MediaStore опрашивается одним краткоживущим worker по запросу пользователя. Audio callback Professional не выделяет память, не ждёт блокировок и не вызывает JNI. В паузе playback thread ждёт Condvar. UI и плитка обновляются событиями, не таймером.

## Данные и разрешения

URI, позиция, название и исполнитель в last_playback.txt; настройки режима, EQ, языка, цвета, shuffle/repeat в отдельном versioned settings.cfg (20 байт), атомарная запись при изменении. История, очередь, поиск и стример не сохраняются. Ровно четыре uses-permission: FOREGROUND_SERVICE, FOREGROUND_SERVICE_MEDIA_PLAYBACK, READ_MEDIA_AUDIO и READ_EXTERNAL_STORAGE до API 32. BIND_QUICK_SETTINGS_TILE — защита входа в экспортируемый сервис, не новое запрашиваемое разрешение. INTERNET отсутствует.

## Сборка и проверки

Cargo --locked → AAPT2 base resources + R.java → javac → d8 → zip → zipalign 16 KB → apksigner. JNI и динамические зависимости проверяются verify_apk.sh, политика log — xtask. GitHub Actions проверяет host fixtures и повторяемость .so/DEX внутри запуска; это не воспроизводимость APK. Временный ключ вне репозитория, не попадает в артефакты. Не добавлять логирование в приложение ради отладки: использовать внешние ADB-измерения.

Подробности звука: [SOUND.md](SOUND.md), ограничения и приёмка: [ROADMAP.md](ROADMAP.md).

## Rust-first UI and queue optimization

Rust supplies the exact screen identity (`V|...`) and row count (`LIST|n`) in a single snapshot. The Java renderer uses that count without further JNI count calls, coalesces pending UI events, retains unchanged view trees, and restores scrolling only within the same screen. Rows are still requested on demand, not copied into a second library. That milestone retained 13 JNI exports (v7 subsequently adds three); `nativeItemCount` remains available for compatibility. Sequential queue order is implicit; only Shuffle allocates a permutation. Android framework objects (Activity, Service, TileService, Notification, MediaSession, ContentResolver) stay in thin Java adapters; moving their calls to JNI would not remove the framework or automatically improve performance. No new dependency.

## Library filters and progress (JNI v7)

Rust owns filtering, folder groups, duration/seek target, time formatting and queue mapping. Android supplies relative_path (API 29+) or parent of _data (API 28) and duration via MediaStore; the Activity renders native controls and runs a single visible-only one-second progress callback. Three additional JNI exports; no background UI polling. Seek restarts the decoder at the chosen position; no change to ULTRA HD DSP. Gaming skips decoding a new chunk while paused and reuses converted PCM even after a zero-progress retry. Verify device CPU/battery before claiming savings.

## Streamer capture policy and text renderer (v8)

Rust controls session-only capture policy, recreates active output and rejects streams that do not grant ALLOW_CAPTURE_BY_NONE when enabled. AAudio API 29 setter/getter are resolved once through libdl; API 28 still loads normally. Both output builders share this policy check; no PCM/DSP or callback changes. The Java SeekBar draws monospace characters only, retaining native input/accessibility. Inline EditText submits explicit searches; no per-keystroke scan or background work. Device capture and OEM behavior require verification.

Search also matches artist names in the same in-memory filter, without extra MediaStore queries. The text progress control aligns the touch range with the visible glyphs.

## First-launch audio permission

Activity requests the existing audio permission only on a normal launcher entry, once per process unless an explicit library action requests it. Android retains the grant; no preferences or new persisted state. When Android indicates a previous denial needs a rationale, automatic prompting is skipped. Rust only starts MediaStore work if the library is open when a grant arrives; no audio is opened by the permission callback. The Gaming drain loop also counts every wait attempt, including spurious success. Professional output is untouched.
