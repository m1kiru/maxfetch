# maxfetch Archive and Jamendo Sources Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add two openly published sources to the maxfetch core: Internet Archive (`archive.org`: открытые аудио-архивы, живые записи, public domain и CC-контент, lossless там, где платформа его держит, без учётной записи) and Jamendo (`api.jamendo.com`: CC-каталог по `client_id` из `credentials.toml`). Оба источника реализуют существующий trait `Source`, честно сообщают качество, деградируют до «источник недоступен» вместо поломки прогона и никогда не выдумывают числовые характеристики, которых платформа не сообщает.

**Architecture:** Новых понятий в конвейере не появляется. Каждый источник живёт одним файлом в `src/sources/`, собирается реестром `sources::registry` из `Config` + `Credentials` и возвращает те же `Release`/`Candidate`/`Locator`. Оба говорят по HTTP через `reqwest` и качают через общий `fetch::download_to_file`, поэтому `.part`-файл и атомарное переименование живут в одном месте. Метаданные разбираются чистыми функциями, которые тесты проверяют напрямую; сеть скрыта за клиентом.

**Tech Stack:** Rust 2024, только уже собранные крейты (`tokio`, `reqwest` с `rustls`, `serde`/`serde_json`, `anyhow`, `tracing`, `async-trait`). Новых зависимостей нет, поэтому `Cargo.lock` не меняется и `cargo build --locked` продолжает работать.

**Spec:** `docs/superpowers/specs/2026-11-10-maxfetch-design.md` (§7: trait `Source`, правила качества и раскладка библиотеки) и решение владельца от 2026-12-06: добавить источники с открытыми лицензиями, потому что все десять текущих аудио-источников серые или нарушают ToS.

## Global Constraints

- Rust-код, идентификаторы, комментарии и сообщения коммитов: на английском. Пользовательские строки (детали статуса источника, подсказки входа): на русском.
- Новых крейтов нет. `Cargo.lock` не меняется.
- Никогда не заявлять качество, которого нет в ответе платформы: `bit_depth` и `sample_rate` у Internet Archive неизвестны, поэтому остаются `None`. `lossless` ставится только по фактическому контейнеру файла.
- Производные файлы не выдаются за оригиналы: у Internet Archive MP3 обычно является производным от FLAC, и lossless-кандидатом считается только оригинальный FLAC/WAV.
- Лосслесс всегда выигрывает у лосси; внутри лосслесса сначала битность, потом частота дискретизации; неизвестные значения не считаются лучше известных.
- Ошибка одного источника не прерывает прогон: источник возвращает пустой результат или ошибку, конвейер её логирует и идёт дальше.
- Секреты живут в `$XDG_CONFIG_HOME/maxfetch/credentials.toml` с правами 0600. Отсутствующая секция означает «источник не авторизован»: источник отключается, остальные работают.
- `maxfetch` никогда не удаляет файлы неявно.
- Все коммиты: от `m1kiru <m1kiru@github.com>`.

## Review Focus

1. **Internet Archive отвечает HTTP 429 или 503.** Ожидание: источник не паникует, прогон продолжается, в статусе: понятная причина. Закрывающий тест: `rate_limited_answer_is_an_error_not_a_panic` в Task 1.
2. **В файлах элемента нет ни одного аудиофайла.** Ожидание: `candidates()` возвращает пустой список, а не кандидат с выдуманным качеством. Закрывающий тест: `item_without_audio_has_no_candidates` в Task 1.
3. **В ответе Internet Archive `creator` и `date` приходят массивами.** Ожидание: исполнитель берётся первым элементом, год парсится из первого корректного значения, без паники. Закрывающий тест: `array_fields_take_the_first_usable_value` в Task 1.
4. **Трек Jamendo с `audiodownload_allowed: false`.** Ожидание: трек не попадает в выдачу, кандидата нет. Закрывающий тест: `tracks_without_download_permission_are_skipped` в Task 2.
5. **У Jamendo доступен только MP3, а не FLAC.** Ожидание: кандидат лоссовый (`lossless: false`), даже когда платформа умеет FLAC в принципе. Закрывающий тест: `mp3_only_track_is_lossy` в Task 2.

---

### Task 1: Internet Archive

**Files:**
- Create: `src/sources/archive.rs`
- Test: `tests/source_archive.rs`

**Interfaces:**
- Consumes: `crate::sources::{Source, Capabilities, AuthState, Query, Release, Candidate}`, `crate::model::{SourceId, Locator, Quality, Container}`, `crate::fetch::{http_client, download_to_file}`, `crate::config::ArchiveConfig`.
- Produces:
  - `maxfetch::sources::archive::ArchiveSource` with `ArchiveSource::new(config: &ArchiveConfig) -> anyhow::Result<Self>`.
  - `pub fn parse_search_response(body: &str) -> anyhow::Result<Vec<Release>>`.
  - `pub fn pick_best_file(files: &[ArchiveFile]) -> Option<ArchiveFile>`.
  - `pub fn quality_for_file(file: &ArchiveFile) -> Quality`.
  - `pub fn release_from_item(metadata: &serde_json::Value, identifier: &str) -> Release`.
  - `pub struct ArchiveFile { name, format, size, length, source }`.

**Steps:**
- [ ] Step 1: failing tests in `tests/source_archive.rs` for the pure functions above.
- [ ] Step 2: `cargo test --locked --test source_archive`: expect a compile failure (no module).
- [ ] Step 3: implement `src/sources/archive.rs`.
- [ ] Step 4: `cargo test --locked --test source_archive`: expect PASS.
- [ ] Step 5: commit `feat(archive): add the Internet Archive source`.

### Task 2: Jamendo

**Files:**
- Create: `src/sources/jamendo.rs`
- Test: `tests/source_jamendo.rs`

**Interfaces:**
- Consumes: the same crate modules as Task 1 plus `crate::config::{JamendoConfig, JamendoCredentials}`.
- Produces:
  - `maxfetch::sources::jamendo::JamendoSource` with `JamendoSource::new(credentials: Option<JamendoCredentials>, config: &JamendoConfig) -> anyhow::Result<Self>`.
  - `pub fn parse_tracks(body: &str) -> anyhow::Result<Vec<JamendoTrack>>`.
  - `pub fn release_from_track(track: &JamendoTrack) -> Release`.
  - `pub fn candidate_from_track(track: &JamendoTrack) -> Option<Candidate>`.
  - `pub struct JamendoTrack { id, name, artist_name, album_name, duration, releasedate, audiodownload_allowed, audiodownload }`.

**Steps:**
- [ ] Step 1: failing tests in `tests/source_jamendo.rs` for the pure functions above.
- [ ] Step 2: `cargo test --locked --test source_jamendo`: expect a compile failure.
- [ ] Step 3: implement `src/sources/jamendo.rs`.
- [ ] Step 4: `cargo test --locked --test source_jamendo`: expect PASS.
- [ ] Step 5: commit `feat(jamendo): add the Jamendo source`.

### Task 3: Integration

**Files:**
- Modify: `src/model.rs`, `src/sources/mod.rs`, `src/config.rs`, `src/auth.rs`, `README.md`
- Test: `tests/sources_registry.rs`

**Steps:**
- [ ] Step 1: add `SourceId::Archive` and `SourceId::Jamendo`, extend `SourceId::ALL` to 13, add the two `Locator` variants.
- [ ] Step 2: add `ArchiveConfig`, `JamendoConfig` and `JamendoCredentials`, wire them into `Config` and `Credentials`.
- [ ] Step 3: register both sources in `sources::registry` and extend `auth::capabilities`/`auth::auth_state`.
- [ ] Step 4: add the `jamendo` branch to `auth::login_with` and a Russian hint.
- [ ] Step 5: update `tests/sources_registry.rs` (11 → 13) and the README.
- [ ] Step 6: `cargo test --locked`: expect PASS; commit `feat(sources): register archive and jamendo`.

## Final check

`cargo fmt --check`, `cargo build --locked`, `RUST_TEST_THREADS=1 cargo test --locked`, `cargo clippy --locked --all-targets`. Проверка живых сетевых ответов не входит в CI: фикстуры записываются с реальных ответов платформ.
