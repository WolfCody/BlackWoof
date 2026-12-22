# BLACK WOOF — архитектура

Android ARM64, minSdk 28, targetSdk 35, package com.dzekiwolf.blackwoof. Rust 1.90.0, NDK 29.0.14206865, JDK 17, build-tools 35.0.0. Никакого Gradle.

## Владение и потоки

| Модуль | Ответственность |
|---|---|
| decoder.rs / fd.rs | Принимают файл от JNI, декодируют Symphonia в f64 или прямо в f32 для Gaming без DSP, пропускают обложки |
| audio_engine.rs | Поток на трек, состояния, pause/stop, замена с join, ограниченное переоткрытие |
| aaudio.rs | Shared POWER_SAVING Gaming с float/I16; Android FFI; отдельное callback-устройство Professional |
| ultra.rs / equalizer.rs | f64 DSP, SPSC ring, sinc при несовпадении частот, точный bypass |
| playback_controller.rs | Очередь, состояние экрана, команды, аудиофокус, сохранение и запуск |
| playlist.rs / storage.rs | RAM-очередь; два небольших файла состояния |
| ui.rs / media_session.rs | Текстовый протокол и снимки системных кнопок |
| android_bridge.rs | JNI API v9, 16 экспортов, JNI_OnLoad, передача FD в File, закрытие Cursor и защита от unwind |
| Java MainActivity / Platform | Отрисовка, ContentResolver, разрешения, выдача FD |
| Java PlayerService / PlaybackTile | Foreground media service, системная MediaSession, аудиофокус и QS; плитка только по действию |

Команды открытия URI, смены трека, поиска и перемотки проходят через один поток `bw-control`. При ожидании предыдущего потока контроллер освобождает блокировку основного состояния. Обработчик событий проверяет URI и состояние сессии. MediaStore читает отдельный поток по запросу пользователя. В одном вызове JNI передаётся до 65 536 единиц UTF-16 плюс остаток последней строки. Обработчик AAudio в Professional читает кольцевой буфер без выделения памяти, блокировок и JNI. Интерфейс и плитка реагируют на события. Прогресс обновляется раз в секунду только при видимом экране воспроизведения.

## Фоновый режим и остановка (JNI v9)

При блокировке экрана музыка продолжает играть. На паузе поток ждёт Condvar. После 30 секунд ручной паузы в фоне сервис запрашивает `CMD_RELEASE_PAUSED`. Контроллер повторно проверяет состояние и сохраняет позицию, закрывает аудиовыход и файл, отдаёт фокус. Уведомление с кнопкой продолжения остаётся доступным. Временная потеря фокуса с автоматическим возвратом исключена из этого сценария. При удалении задачи из недавних сервис запрашивает Stop. При неожиданном уничтожении сервиса очередь управления вызывает `nativeShutdown`. Подробности и ограничения приведены в [аудите](AUDIO_AUDIT.md).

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

Rust controls session-only capture policy, recreates active output and rejects streams that do not grant ALLOW_CAPTURE_BY_NONE when enabled. AAudio API 29 setter/getter are resolved once through libdl; API 28 still loads normally. Both output builders share this policy check; no PCM/DSP or callback changes. The Java SeekBar draws monospace characters only, retaining native input/accessibility. Inline EditText submits debounced searches only while visible; the editor remains attached, and filtering stays in RAM (no per-keystroke MediaStore scan or background polling). Device capture and OEM behavior require verification.

Search matches folded words across title, artist, display filename and folder path and returns track rows even in folders mode, without extra MediaStore queries. The text progress control aligns the touch range with the visible glyphs.

## First-launch audio permission

Activity requests the existing audio permission only on a normal launcher entry, once per process unless an explicit library action requests it. Android retains the grant; no preferences or new persisted state. When Android indicates a previous denial needs a rationale, automatic prompting is skipped. Rust only starts MediaStore work if the library is open when a grant arrives; no audio is opened by the permission callback. The Gaming drain loop also counts every wait attempt, including spurious success. Professional output is untouched.
