# Ledger: archive and jamendo sources (plan 2026-12-06-archive-jamendo-sources.md)

Branch: feature/sources-archive-jamendo. Base: ec5dcec (v0.3.1, master).

## Progress

- Task 1: Internet Archive — `src/sources/archive.rs`: поиск через
  `advancedsearch`, карточка элемента через `/metadata/{id}`, файл через
  `/download/{id}/{name}`. Качество заявляется только по контейнеру файла;
  производный MP3 не выдаётся за оригинал, оригинальный FLAC выигрывает у
  производного. `tests/source_archive.rs`: 13 тестов, все зелёные.
- Task 2: Jamendo — `src/sources/jamendo.rs`: каталог через
  `/v3.0/tracks/`, формат файла берётся из query-параметра `format=`, треки
  без `audiodownload_allowed` в кандидаты не попадают, ISRC не выдумывается.
  `tests/source_jamendo.rs`: 15 тестов, все зелёные.
- Task 3: Интеграция — `SourceId::Archive` и `SourceId::Jamendo`,
  `SourceId::ALL` расширен до 13, два новых варианта `Locator`,
  `ArchiveConfig` и `JamendoConfig` в конфиге, `JamendoCredentials` в
  секретах, ветка входа `maxfetch auth login jamendo`, подсказка про секцию
  `[jamendo]`, README, CHANGELOG и этот план.

## Verification

- `cargo fmt --check` — чисто.
- `cargo build --locked` — успешно (без новых предупреждений).
- `RUST_TEST_THREADS=1 cargo test --locked --no-fail-fast` — 705 тестов
  прошло, 1 упал: `tests/dedup.rs::scan_library_reports_an_unreadable_root`.
  Тест ждёт отказа в чтении каталога с правами 000, а песочница работает под
  root, поэтому права не мешают. Тот же бинарник, запущенный от
  непривилегированного пользователя, тест проходит — к правке это отношения не
  имеет, в CI тест идёт от обычного пользователя.
- `cargo clippy --locked --all-targets` — новых предупреждений от
  `archive.rs` и `jamendo.rs` нет; базовые предупреждения репозитория
  остались как были.

Живые ответы платформ не проверялись в этой среде: archive.org отдаёт 429 на
запросы из песочницы, а Jamendo требует `client_id`, которого здесь нет.
Форма ответа сверена с документацией платформ и разбирается чистыми
функциями, которые покрыты тестами.

## Deviations

- (a) План предполагал три коммита (по одному на источник и один на
  интеграцию). Отправка идёт одним коммитом: коммит с одним модулем без
  `mod.rs` не компилировал бы этот модуль вовсе, и CI прогонялся бы
  трижды ради одной и той же проверки.
- (b) `ArchiveSource::new` возвращает сам источник, а не `Result`: реестр
  собирает источники без ошибки, как это делают Beatport и Tidal, а клиент
  при неудаче падает на `reqwest::Client::new()` с предупреждением в лог.
- (c) Ветка `feature/core` в репозитории устарела (release 0.2.1, без
  Telegram) и не является предком `master`; работа велась от `master`
  (`ec5dcec`, v0.3.1), как и все последние PR проекта.
