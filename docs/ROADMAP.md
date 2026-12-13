# BLACK WOOF — план завершения

Принципы: RUST FIRST / AUDIO FIRST / OFFLINE FIRST / ZERO-FRILLS. Плеер остаётся маленьким. Никаких сетевых функций, логов, сохранённых настроек или новой зависимости без отдельной причины.

## Этапы и проверяемый статус

Нумерация Stage 1–3 и Stage 7–8 восстановлена из исторического контекста. Точные названия Stage 4–6 в доступном архиве отсутствуют; ниже перечислены соответствующие функциональные блоки, а не выдуманные названия исходного ТЗ.

| Этап / блок | Реализация | Приёмка |
|---|---|---|
| Stage 1 — исследование | Rust, Symphonia, AAudio, Android ARM64, API 28–35 | Выбор стека сделан |
| Stage 2 — движок и декодер | MP3/FLAC/WAV/OGG Vorbis, FD ownership, пауза, ошибки | Исторически MP3/FLAC на телефоне; CI текущего кода отдельно |
| Stage 3 — интеграция | MediaStore, очередь, foreground service, JNI, ACTION_VIEW | Код и host tests; устройство не подтверждено |
| Функциональные блоки Stage 4–6 (точная нумерация не подтверждена) | Текстовый экран RU/EN, цвет, Shuffle/Repeat, восстановление, MediaSession, аудиофокус, иконка | Сценарии на телефоне открыты |
| Расширения | Gaming, Professional, EQ, пресеты, FLAC 32-bit, Quick Settings | Host tests есть; новый APK и устройство требуют проверки |
| Stage 7 — оптимизация | PCM cache для Gaming, асинхронный MediaStore, прерываемое восстановление, внешние измерения | Замеры CPU/PSS/энергии ещё не проведены |
| Stage 8 — испытания | CI, регрессии, строгий lock, документированная приёмка | Новый зелёный CI и физический Android обязательны |

## Контрольные точки

- [CI #49](https://github.com/WolfCody/BlackWoof/actions/runs/48951775263): 102 теста, APK 1 151 616 байт.
- [CI #54](https://github.com/WolfCody/BlackWoof/actions/runs/49152845478): 107 тестов, APK 1 159 808 байт, проверка APK пройдена.
- [CI #57](https://github.com/WolfCody/BlackWoof/actions/runs/49153021239): 108 тестов, но javac не завершился. Исправлено в PR #5.
- [CI #59](https://github.com/WolfCody/BlackWoof/actions/runs/49153463465), commit d8c74ec: 108 тестов, APK 1 159 885 байт, native 1 051 008 байт, DEX 24 496 байт; все проверки пройдены. Это проверенный кандидат с плиткой, не доказательство устройства и не результат последующих изменений.

## Что остаётся

- [ ] Новый CI на объединённом коде, повторяемость native/DEX и проверка APK.
- [ ] На телефоне пройти [Stage 7–8](STAGE7-8.md) и [Quick Settings](QUICK_SETTINGS.md); результаты записать в документ или GitHub issue, не в приложение.
- [ ] Сравнить Gaming до/после на одинаковом устройстве, музыке и нагрузке. Не заявлять снижение CPU/батареи без измерений.
- [ ] Проверить Professional на доступном оборудовании, включая поведение при смене выхода, сохраняя f64 и контроль FLAC.
- [ ] Владелец принимает результаты и решает о выпуске.

Пользовательской перемотки и поиска пока нет. Они не добавляются автоматически: архив не подтверждает их как обязательные пункты исходного плана. Отдельный f32 декодер Gaming — только эксперимент после базовых измерений, не за счёт Professional.

Folder view, title search and user seek are implemented in the current candidate; device acceptance and long-track seek latency remain open. Indexed seek is not implemented yet. Test folder grouping, search, paused seek, stale gestures, unknown duration and background timer cancellation.
