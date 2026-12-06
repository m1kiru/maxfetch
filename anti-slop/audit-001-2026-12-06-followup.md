# Follow-up по аудиту antislop 001

Дата: 2026-12-06
Аудит: `anti-slop/audit-001-2026-12-06.md` (10 находок: 3 HIGH, 4 MEDIUM, 3 LOW).
Режим: AFTER. Владелец одобрил все десять пунктов, поэтому закрыты все.
Ветка: `fix/antislop-audit-001`, база `11ff6781` (релиз v0.4.0).

Итог: 10 из 10 находок закрыты. Четыре из них потребовали правки за пределами
текста: прокрутка экрана источников, снятие поля из структуры секретов,
формулировка `detail()` и переверстка абзацев README. Одна правка сделана сверх
аудита и помечена отдельным разделом.

## 1. HIGH, R-02: em dash в README

Было: `Jamendo — CC-каталог с FLAC по ...` в строке таблицы этапов и
`Jamendo — треки под лицензией Creative Commons` в правовой оговорке.

Стало: `Jamendo: CC-каталог с тем же правилом` и
`Jamendo публикует треки, если автор разрешил загрузку`.

Проверка: `grep -o '—' README.md` не находит ни одного символа.

## 2. HIGH, R-02 с конфликтом по R-37: em dash в плане и ledger

Решение владельца ("всё") закрывает и этот пункт: конфликт R-02 против R-37
разрешен в пользу R-02.

- План: 14 em dash, стало 0 (Goal, Spec, Global Constraints, Review Focus, шаги).
- Ledger: 8 em dash, стало 0.
- Старые документы репозитория не тронуты: `2026-11-10-maxfetch-core.md` и
  спека сохраняют свою конвенцию, как и было решено.

## 3. MEDIUM: «легальны» как свойство площадки

Было: `Archive и Jamendo легальны` в правовой оговорке README,
`**Легальные источники.**` в CHANGELOG, `Add two legal sources` в Goal плана
и `The legal sources go last` в комментарии `src/sources/mod.rs`.

Стало: оговорка говорит `Internet Archive публикует материалы под разными
лицензиями, включая общественное достояние и CC; Jamendo публикует треки, если
автор разрешил загрузку`; в CHANGELOG `**Новые источники по умолчанию
выключены.**`; в плане `Add two openly published sources` и `добавить источники
с открытыми лицензиями`; в коде `The openly published sources go last`.

## 4. MEDIUM: lossless подан как гарантия

Было: `FLAC-оригиналы без учётной записи` (README и CHANGELOG), `CC-каталог с
FLAC` (README), `Каталог Creative Commons с FLAC` (CHANGELOG), `FLAC-оригиналы`
в Goal плана.

Стало: `lossless там, где платформа его держит, иначе lossy` во всех этих
местах. Код не менялся: `lossless` и раньше ставился только по фактическому
контейнеру файла.

## 5. LOW: вёрстка README

Абзац про реестр источников и абзац про `credentials.toml` перепаханы на ширину
80 колонок. Висячие `search` и `fetch` больше не стоят отдельной строкой,
одинокое `YouTube` ушло в общую фразу про YouTube и Torrent.

## 6. LOW: Signature Echo

Убраны пересказы имён: `metadata_url`, `download_url`, `extension_container`,
`format_container` в `archive.rs`; `search_url`, `track_url`, `album_url`,
`release_from_track` в `jamendo.rs`.

По тому же признаку убраны пять doc-комментариев того же класса, которых аудит
не перечислил: `item_releases` и `item_metadata` в `archive.rs`,
`client_id`, `item_releases` и `item_url` в `jamendo.rs`. Комментарии,
объясняющие правила платформы, остались как есть.

## 7. LOW: Over-Explained Comment

Блоки комментариев от 4 строк: `archive.rs` 20 стало 7, `jamendo.rs` 6 стало
1. Все оставшиеся блоки это строка вывода, разделитель и две строки правила,
то есть одно правило на блок.

## 8. HIGH (UI): строки источников уходили за нижний край

Экран источников теперь прокручивается.

- `App::sources_selected` и `App::scroll_sources` (`src/tui/mod.rs`), шаг
  страницы `source_page_step`.
- Клавиши на экране источников: `Up`, `Down`, `PageUp`, `PageDown`,
  `Home`, `End`.
- `src/tui/views/sources.rs`: `ListState` вместо списка без состояния,
  маркер `›` у выбранной строки, скроллбар у правого края.
- Подсказка в футере (`↑↓ выбор · c проверить ...`) и строка в справке.
- Закрывающий тест `the_sources_screen_scrolls_to_the_last_source` в
  `tests/tui.rs`: до прокрутки `jamendo` не помещается в окно 80x24, после
  `End` он виден.

## 9. MEDIUM (UI): вход в Jamendo спрашивал client_secret

- `JamendoCredentials` больше не содержит поля `client_secret`
  (`src/config.rs`).
- `maxfetch auth login jamendo` спрашивает только `client_id`
  (`src/auth.rs`).
- README: `спрашивает client_id и пишет секцию [jamendo]`.
- Комментарий над подсказкой входа: `the developer id`, а не `the developer
  pair`.

## 10. MEDIUM (UI): подробность Archive ничего не говорила о качестве

`detail()` источника Archive теперь отвечает
`без учётной записи: lossless, когда файл есть в оригинале`.

## Сверх аудита: разбор URL в `identifier_from_url`

Аудит вынес это за рамки, но дефект реальный: хост искался подстрокой, поэтому
ссылка `https://web.archive.org/details/x` давала чужой идентификатор. Теперь
проверяется сам хост `archive.org`, а не любое его вхождение. Тест добавлен в
`tests/source_archive.rs`.

## Проверка

- `cargo fmt --check`: чисто.
- `cargo build --locked --all-targets`: без новых предупреждений.
- `RUST_TEST_THREADS=1 cargo test --locked --no-fail-fast`: 706 тестов прошло,
  1 упал: `tests/dedup.rs::scan_library_reports_an_unreadable_root`. Тест ждёт
  отказа в чтении каталога с правами 000, а песочница работает под root, поэтому
  права не мешают. Тот же бинарник, запущенный от непривилегированного
  пользователя, тест проходит, а в CI тест идёт от обычного пользователя.
- `cargo clippy --locked --all-targets`: новых предупреждений нет, базовые
  предупреждения репозитория остались как были.
- CI (run 83, ветка `fix/antislop-audit-001`): успешно. Финальный гейт это
  сборка в GitHub Actions, а не локальный запуск.
