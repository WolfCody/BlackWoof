# BLACK WOOF

Максимально лёгкий офлайн-плеер для Android, написанный преимущественно на Rust.

**RUST FIRST. AUDIO FIRST. OFFLINE FIRST. ZERO-FRILLS. НИКАКИХ ЛОГОВ.**

## Текущее состояние

[Аудит аудиодвижка и фонового воспроизведения](docs/AUDIO_AUDIT.md) содержит результаты тестов на Linux, ограничения измерений и сценарии проверки на Android.

В коде реализованы MediaStore, очередь, Previous/Next, Shuffle/Repeat, сохранение последнего трека и позиции, Foreground Service, MediaSession, аудиофокус, системная плитка последнего трека, Gaming — Symphonia lite и Professional — ULTRA HD, эквалайзер и пресеты, папки, поиск, текстовая перемотка и режим стримера. Наличие функций в исходниках не означает, что все сценарии проверены на телефоне.

Базовая сборка до оптимизации: [CI #49](https://github.com/WolfCody/BlackWoof/actions/runs/48951775263), commit `0ef2f9c`: 102 host tests passed, APK 1,151,616 bytes, native library 1,046,432 bytes, DEX 21,256 bytes. CI проверяет arm64-v8a, minSdk 28, targetSdk 35, четыре разрешения для локальной библиотеки и сервиса (без INTERNET), 16 KB alignment, подпись, 13 JNI exports и JNI_OnLoad, отсутствие Android logging API и политику зависимостей. Repeatability относится только к .so и DEX внутри одного запуска.

Последняя подтверждённая полная сборка до плитки: [CI #54](https://github.com/WolfCody/BlackWoof/actions/runs/49152845478), 107 тестов, APK 1 159 808 байт. После объединения плитки 108 Rust-тестов прошли в [CI #57](https://github.com/WolfCody/BlackWoof/actions/runs/49153021239), но сборка Java тогда упала. Исправленная сборка плитки: [CI #59](https://github.com/WolfCody/BlackWoof/actions/runs/49153463465), commit d8c74ec: **108 passed, 0 failed**, APK 1 159 885 байт, .so 1 051 008 байт, DEX 24 496 байт, все проверки APK пройдены. Кандидат с режимом стримера и текстовым интерфейсом: [CI #86](https://github.com/WolfCody/BlackWoof/actions/runs/49162458248), commit df5e5cb: **126 passed, 0 failed**, APK 1 209 037 байт, .so 1 086 312 байт, DEX 33 556 байт; все проверки APK и повторной сборки native/DEX пройдены. Владелец подтвердил работу режима стримера и фона на HyperOS. Для итоговой версии нужны собственный CI и физические замеры.

Документация: [дорожная карта и статус](docs/ROADMAP.md), [архитектура](docs/ARCHITECTURE.md), [инструкция пользователя](docs/USER_GUIDE.md), [Stage 7–8](docs/STAGE7-8.md), [плитка](docs/QUICK_SETTINGS.md), [звук](docs/SOUND.md).

[CI #90](https://github.com/WolfCody/BlackWoof/actions/runs/49164532750): 129/129 тестов, APK 1 209 037 байт, native 1 086 680 байт, DEX 33 556 байт; проверки APK прошли для PR #13. Запрос разрешения при первом запуске и финальные изменения требуют своего CI.

## Сборка и проверки

Сборка выполняется GitHub Actions без Gradle: Rust → `aapt2` (ресурсы и R.java) → `javac` → `d8` → `zip` → `zipalign` → `apksigner`.

Для локального запуска нужны Rust toolchain, Android SDK/NDK и JDK 17+:

```bash
cargo test --lib --locked
ANDROID_HOME=... ANDROID_NDK_HOME=... bash scripts/build_apk.sh
ANDROID_HOME=... ANDROID_NDK_HOME=... bash scripts/verify_apk.sh build/BlackWoof-stage2.apk
```

## Cargo.lock

`Cargo.lock` **закоммичен в `main`** отдельным коммитом [`5305959`](https://github.com/WolfCody/BlackWoof/commit/5305959). Он фиксирует разрешённые версии зависимостей. Не удаляйте и не пересоздавайте его без отдельного обоснованного изменения зависимостей.

## Звук: Gaming и Professional, эквалайзер

Экран **ЗВУК** (кнопка на главном экране) переключает два режима:

- **Gaming — Symphonia lite** (по умолчанию): Symphonia → общий вывод Android, float32 (резерв I16). Название режима, не отдельная библиотека. Приоритет — меньшая нагрузка во время игр; фактический выигрыш ещё нужно измерить.
- **Professional** (MAX FLAC 100 / ULTRA HD): эксклюзивный вывод, если устройство позволяет, целочисленные отсчёты, частота файла или родная частота устройства (свой ресемплер rubato только если они различаются), проверка MD5 у FLAC.

Professional сохраняет 16/24/32-bit integer PCM внутри f64-тракта; bit-perfect на границе AAudio зависит от формата, частоты, эксклюзивности и отключённого DSP. Gaming использует float32. Есть 10-полосный эквалайзер: выключен или на нулях он не трогает ни одного сэмпла. Режим, EQ, язык и красный цвет сохраняются в локальном файле настроек.

Новые зависимости (чистый Rust, закреплены точно): `rtrb =0.4.1`, `rubato =5.1.0` (только sinc-ресемплер, без FFT). `rust-version` поднята до 1.87. Подробности, причины решений и что ещё **не проверено на устройстве** — в [docs/SOUND.md](docs/SOUND.md).

## Подпись

В CI временный ключ создаётся в `RUNNER_TEMP` вне репозитория, пароль передаётся через окружение и не печатается. Ключ удаляется `EXIT` trap при успехе и при ошибке; signing key не включается в артефакты.

## Текущие ограничения

Папки и поиск по названию/исполнителю работают по загруженной библиотеке; полоса времени и перемотка доступны при известной длительности. Прогресс обновляется только на видимом экране. Режим, EQ, язык, цвет и Shuffle/Repeat сохраняются в settings.cfg (20 байт); режим стримера, очередь и поисковые запросы остаются сеансовыми. Физическая проверка текущего полного функционала, измерения CPU/RAM/энергии и выпуск остаются открытыми. Исторические отчёты: [Stage 2](docs/STAGE2.md), [Stage 3.1](docs/STAGE3.1.md).

## Автор

BLACK WOOF создан **DzekiWolf** — [YouTube @dzekiwolf](https://youtube.com/@dzekiwolf).

## Подготовка RC1

[CI #100](https://github.com/WolfCody/BlackWoof/actions/runs/49166564287): 143 теста, APK 1 213 133 байта. Владелец подтвердил работу плитки, переключение треков и 20 минут прослушивания без замечаний; точный установленный commit не подтверждён. Измерения энергии и итоговая проверка остаются. [Настройка подписи](docs/RELEASE_SIGNING.md).

## Расширенная совместимость аудио (RC1-кандидат)

Подключены все стабильные аудиокодеки и контейнеры, доступные в Symphonia 0.6.0: MP1/MP2/MP3, FLAC, ALAC, AAC-LC, PCM, ADPCM, Vorbis; WAV, AIFF, CAF, ISO/MP4, Matroska/WebM, Ogg и ADTS. Расширение файла не гарантирует поддержку его внутреннего кодека. Opus, HE-AAC, WMA, Monkey’s Audio (APE codec), WavPack, DSD и игровые BNK остаются вне этой реализации. APE-теги поддерживаются, но не APE-аудио. Только mono/stereo и поддерживаемые частоты. Не добавлены FFmpeg в APK, сеть, разрешения или изменения звуковых трактов. Новый набор требует зелёного CI и теста на телефоне.
