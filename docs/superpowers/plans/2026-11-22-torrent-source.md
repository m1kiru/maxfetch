# Torrent Source (Prowlarr + librqbit) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Добавить в maxfetch источник `torrent`: поиск релизов через Prowlarr API, скачивание одного аудиофайла из торрента in-process через librqbit.

**Architecture:** `SourceId::Torrent` + `TorrentSource` с инъекцируемым `Arc<dyn TorrentEngine>` (продакшн — `RqbitEngine` поверх ленивой `librqbit::Session`, тесты — `FakeEngine`). Поиск: `GET {url}/api/v1/search?query&type=music` с `X-Api-Key`, маппинг в `Release`+`Candidate` (Locator::Prowlarr). Download: фаза 0 (.torrent-байты с Prowlarr downloadUrl или magnet из infoHash) → фаза 1 `list_only=true` (метаданные + torrent_bytes) → выбор аудиофайла → фаза 2 `only_files=[idx]` с поллингом `stats().file_progress[idx]` → атомарная запись в dest → `session.delete`.

**Tech Stack:** Rust edition 2024; librqbit 9.1.0 (default-features=false, features=["rust-tls"]); reqwest 0.13.5 (rustls); tiny_http 0.12 (dev-моки).

**Spec:** `docs/superpowers/specs/2026-11-21-torrent-source-design.md`

## Global Constraints
- Единственная новая зависимость: `librqbit = { version = "9.1.0", default-features = false, features = ["rust-tls"] }` — добавляется ТОЛЬКО в Task 4; коммитить Cargo.toml + Cargo.lock вместе.
- cargo всегда через `nix-shell -p cargo --run '...'`; после правки Cargo.toml один онлайн-прогон `cargo fetch`, все тесты/сборки — с `--offline`.
- Русские пользовательские строки; код и коммиты на английском.
- Коммиты только явных путей; author/committer `m1kiru <m1kiru@github.com>`; push `origin feature/core` (fallback: `GIT_TERMINAL_PROMPT=0 git -c credential.helper='!/run/current-system/sw/bin/gh auth git-credential' push origin feature/core`).
- clippy baseline ~30 предупреждений (0 новых в изменённых файлах); scoped rustfmt (edition 2024) на изменённых файлах = 0; `cargo fmt --all --check` красный на baseline — вне scope.
- Реализация стартует ТОЛЬКО после коммита и пуша параллельного фикса DIK-57 (он правит src/sources/soundcloud.rs, src/youtube.rs, tests/*; с этим планом файлы не пересекаются, но дерево должно быть чистым от его правок).
- Офлайн-тесты не ходят в сеть; реальная торрент-загрузка — live-проверка после ревью (не тест).

## Review Focus
1. `seeders: null` от Prowlarr — кандидат НЕ отбрасывается (только `Some(0)` отбрасывается) — Task 2.
2. Prowlarr 401 (неверный api_key) — русская ошибка про ключ, не паника и не пустой результат — Task 2.
3. Торрент без аудиофайлов — ошибка «в торренте нет аудиофайла» — Task 3.
4. Остаточный `dest.part` от прошлой попытки — перезаписывается, а не EEXIST — Task 3.
5. Prowlarr недоступен (connection refused) — быстрая русская ошибка поиска, не зависание — Task 2.

---

### Task 1: SourceId::Torrent + Locator::Prowlarr + ProwlarrCredentials + auth-армы

**Files:**
- Modify: `src/model.rs` (SourceId 4-46, Locator 130-166)
- Modify: `src/auth.rs` (ALL 167-178, capabilities 181-236, auth_state 285-296)
- Modify: `src/config.rs` (Credentials 231-249; образец секции — BeatportCredentials 219-229, load/save 298-328)
- Test: `tests/torrent_source.rs` (новый файл)

**Interfaces:**
- Produces:
  - `SourceId::Torrent`: `as_str() == "torrent"`, `from_str("torrent")` → `Some`.
  - `Locator::Prowlarr { info_hash: String, seeders: Option<u32>, indexer: String, download_url: Option<String> }` — serde-атрибуты по образцу соседних вариантов Locator.
  - `ProwlarrCredentials { url: String, api_key: String }` — serde-поля `url`, `api_key`, TOML-секция `[prowlarr]`; `Credentials` получает поле `prowlarr: Option<ProwlarrCredentials>` (проверить load_from/save на предмет явных упоминаний полей и дописать).
  - auth.rs: `ALL` → 10 источников; capabilities для Torrent = `{ audio: true, lossless: true, needs_auth: true }`; `auth_state(Torrent, &Credentials)`: оба поля непустые → `Ok`, иначе `Missing`.

- [x] **Step 1: RED.** Тесты в `tests/torrent_source.rs`: `source_id_torrent_roundtrip` (from_str/as_str); `auth_state_torrent_missing` (без секции → Missing) и `auth_state_torrent_ok` (url+api_key → Ok); `prowlarr_credentials_parse` (TOML с секцией [prowlarr] → оба поля). Run: `nix-shell -p cargo --run 'cargo test --offline --test torrent_source'` → FAIL (не компилируется).
- [x] **Step 2: GREEN.** Добавить вариант SourceId::Torrent и Locator::Prowlarr в model.rs; дописать армы во всех exhaustive-матчах, на которые укажет компилятор (as_str/from_str и любые display/serde-матчи). ProwlarrCredentials + поле в Credentials в config.rs. Армы в auth.rs. Run тот же → PASS.
- [x] **Step 3.** Focused: `nix-shell -p cargo --run 'cargo test --offline --test torrent_source --test auth'` → PASS (если тест-файл auth называется иначе — подобрать существующий).
- [x] **Step 4: Commit.** `git add src/model.rs src/auth.rs src/config.rs tests/torrent_source.rs && git commit -m "feat(torrent): add Torrent source id, Prowlarr locator and credentials"`

### Task 2: TorrentSource — поиск через Prowlarr

**Files:**
- Create: `src/sources/torrent.rs`
- Modify: `src/sources/mod.rs` (только `pub mod torrent;` у объявлений модулей; registry НЕ трогать до Task 4)
- Test: `tests/torrent_source.rs`

**Interfaces:**
- Consumes: типы Task 1; `ProgressSink` (src/fetch.rs:21-34); `http_client` (src/fetch.rs:107-114).
- Produces:
```rust
pub struct TorrentSource { /* creds, engine, timeout_sec */ }
impl TorrentSource { pub fn new(creds: Option<&ProwlarrCredentials>, engine: Arc<dyn TorrentEngine>, timeout_sec: u64) -> Self }

pub struct TorrentFetch {
    pub info_hash: String,               // hex от Prowlarr
    pub download_url: Option<String>,    // прокси Prowlarr (.torrent)
    pub api_key: String,
    pub title: String,                   // release.title для выбора файла
    pub dest: PathBuf,                   // итоговый файл (атомарно)
    pub timeout_sec: u64,                // общий лимит фазы скачивания
}
pub trait TorrentEngine: Send + Sync {
    async fn download_audio(&self, fetch: &TorrentFetch, sink: &dyn ProgressSink) -> anyhow::Result<u64>; // пишет атомарно в fetch.dest, возвращает размер
}
```
(async-стиль — как у trait Source в src/sources/mod.rs:115-179; engine в Task 2 только объявлен.)
- Поиск: `GET {url}/api/v1/search?query={text}&type=music` + заголовок `X-Api-Key`. Ответ — JSON-массив, поля: `title, size, indexer, infoHash, seeders, protocol, downloadUrl, magnetUrl` (serde-структура `ProwlarrSearchItem`, неизвестные поля игнорировать).
- Маппинг записи → `Release { artist, title (сплит `" - "`; без сплита: весь title в title, artist из Query.text), source: Torrent, source_item_id: infoHash }` + один `Candidate { quality, size_bytes: Some(size), locator: Prowlarr{...} }`.
- Quality по строке title (поля Quality — как у существующих источников, см. src/sources/qobuz.rs): `24bit` или `96kHz` → lossless 24/96000; `192kHz` → lossless 24/192000; `FLAC` или `Lossless` → lossless 16/44100; `320` → lossy 320 kbps; иначе lossy без чисел (None).
- Фильтры записей: `protocol == "torrent"`, непустой `infoHash`, `seeders == Some(0)` → отбросить (`None` → оставить).
- `candidates(release)`: тот же search по `"{artist} {title}"`; если `release.source == Torrent` — из результатов взять только совпадение `info_hash == release.source_item_id` (нет → пустой Vec, НЕ ошибка); для любого другого source — вернуть все кандидаты (кросс-источниковый фолбэк, как Soulseek).
- `auth_state`: creds с обоими полями → Ok, иначе Missing; `detail` (рус.): «укажите [prowlarr] url и api_key в credentials.toml».
- `search`/`resolve` → один и тот же поиск по тексту; `search_observed` — default.
- `download` временно: `Err(anyhow!("торрент-движок ещё не подключён"))` (заменит Task 3).

- [x] **Step 1: RED.** tiny_http-мок (паттерн tests/qobuz_source.rs:276-298) эндпоинта `/api/v1/search`. Fixture из 3 записей: FLAC seeders=1, MP3 320 seeders=null, FLAC seeders=0. Тесты: `search_maps_prowlarr_results` (вернулось 2 релиза — seeders=0 отфильтрован; quality первой — lossless 16/44100, второй — lossy 320; locator.info_hash/seeders/indexer; source_item_id); `search_401_russian_error` (мок 401 → ошибка с «ключ»/«авториза»); `search_connection_refused` (url `http://127.0.0.1:9/` → быстрая ошибка); `candidates_cross_source` (release source=soundcloud → все кандидаты); `candidates_torrent_release_info_hash_match` (матч только по info_hash). Run → FAIL.
- [x] **Step 2: GREEN.** Реализовать. Run → PASS.
- [x] **Step 3: Commit.** `git add src/sources/torrent.rs src/sources/mod.rs tests/torrent_source.rs && git commit -m "feat(torrent): Prowlarr search with quality mapping and filters"`

### Task 3: download() через TorrentEngine + FakeEngine

**Files:**
- Modify: `src/sources/torrent.rs`
- Test: `tests/torrent_source.rs`

**Interfaces:**
- Consumes: `TorrentEngine`/`TorrentFetch` из Task 2; `download_to_file`-паттерн атомарной записи (src/fetch.rs:52-103).
- Produces: полная `Source::download(&self, candidate, dest, sink)`: собрать `TorrentFetch` из `candidate.locator` (Prowlarr) + creds + `dest` + timeout; вызвать `engine.download_audio(&fetch, sink)`; вернуть размер. Ошибки движка пробрасываются как есть (движок сам пишет в dest атомарно и сам чистит торрент-файлы).

- [x] **Step 1: RED.** `FakeEngine` в tests (реализация TorrentEngine, настраивается: байты для записи, список колбэков прогресса, опциональная ошибка). Тесты: `download_copies_and_renames` (dest содержит байты; `dest.part` не остаётся; sink получил ≥2 on_progress и on_finished(len)); `download_engine_timeout_error` (движок возвращает русскую ошибку таймаута → download возвращает Err с тем же текстом); `download_no_audio_error` (ошибка «в торренте нет аудиофайла»); `download_overwrites_stale_part` (перед вызовом создать `dest.part` с мусором → успех, dest корректен). Run → FAIL.
- [x] **Step 2: GREEN.** Реализовать download. Run → PASS.
- [x] **Step 3: Commit.** `git add src/sources/torrent.rs tests/torrent_source.rs && git commit -m "feat(torrent): candidate download through TorrentEngine"`

### Task 4: RqbitEngine (librqbit) + registry

**Files:**
- Modify: `Cargo.toml` (+ librqbit), `Cargo.lock`
- Modify: `src/sources/torrent.rs` (RqbitEngine + choose_file + build_magnet + fetch_torrent_bytes)
- Modify: `src/sources/mod.rs:190-238` (registry: в конец фиксированного списка `TorrentSource::new(credentials.prowlarr.as_ref(), Arc::new(RqbitEngine::new()), config.download.timeout_sec)`)
- Test: `tests/torrent_source.rs`

**Interfaces:**
- Consumes (librqbit 9.1.0, проверено по исходникам): `Session::new(PathBuf)`; `session.add_torrent(AddTorrent, Option<AddTorrentOptions>)`; `AddTorrent::from_bytes(Bytes)` / `from_url`; `AddTorrentOptions { list_only: bool, only_files: Option<Vec<usize>>, output_folder: Option<String>, overwrite: bool }`; `AddTorrentResponse::{Added{..}, AlreadyManaged{..}, ListOnly(ListOnlyResponse)}`; `ListOnlyResponse { info_hash, info (iter_file_details() → filename/len), torrent_bytes: Bytes }`; `session.delete(TorrentIdOrHash, delete_files: bool)`; `ManagedTorrentHandle::stats() -> TorrentStats { file_progress: Vec<u64>, .. }`; `handle.wait_until_completed()`.
- Produces:
  - `fn build_magnet(info_hash: &str) -> String` → `format!("magnet:?xt=urn:btih:{info_hash}")`.
  - `fn choose_file(files: &[(String, u64)], title: &str) -> Option<usize>` — аудио по `Container::from_ext` расширению; приоритет: (1) lossless-расширение + нормализованный матч имени с title (lowercase substring), (2) lossless крупнейший, (3) lossy + матч, (4) lossy крупнейший; нет аудио → None.
  - `async fn fetch_torrent_bytes(url: &str, api_key: &str, timeout_sec: u64) -> anyhow::Result<Bytes>` — GET + `X-Api-Key` через `http_client`.
  - `RqbitEngine` (impl TorrentEngine): ленивая `Arc<Session>` (tokio::sync::OnceCell; `Session::new(~/.cache/maxfetch/torrents)`; DHT default; listen None). `download_audio`: фаза 0 — `fetch.download_url` → `fetch_torrent_bytes` (ошибка → fallback magnet, не abort), иначе magnet; фаза 1 — `add_torrent(.., list_only=true)` под `tokio::time::timeout(60s)` (истёк → русская ошибка «не удалось получить метаданные торрента за 60 с»); из ListOnly: files + `torrent_bytes`; фаза 2 — `choose_file` → idx (None → Err «в торренте нет аудиофайла»); per-hash подкаталог `{cache}/{info_hash}`: если существует — `remove_dir_all` (игнорируя NotFound); при ответе AlreadyManaged — `session.delete(hash, false)` и повторить add; `add_torrent(from_bytes(torrent_bytes), { only_files: vec![idx], output_folder: Some(per-hash dir), overwrite: false })`; поллинг `stats()` каждые 500 мс → `sink.on_progress(file_progress.get(idx).copied().unwrap_or(0), Some(file_len))`; `wait_until_completed` под `fetch.timeout_sec` (истёк → русская ошибка таймаута); `fs::copy` файла из output_folder в `fetch.dest.part` → rename в dest; `session.delete(hash, true)` (cleanup в любом исходе после копии/ошибки, кроме ошибок копирования до её начала); вернуть размер.
  - Офлайн-тесты (без DHT): `fetch_torrent_bytes` (tiny_http: 200 байты + проверка заголовка X-Api-Key; 401 → ошибка), `choose_file` (4 приоритета + None-кейс), `build_magnet`. Двухфазный add_torrent осознанно НЕ тестируется офлайн — код-ревью + live.
  - Тесты registry: `registry_contains_torrent` (в списке registry источник с id Torrent); `torrent_skip_reason_without_creds` (registry без prowlarr-кредов → auth_state Missing → skip_reason непустая русская строка).

- [x] **Step 1.** `Cargo.toml`: `librqbit = { version = "9.1.0", default-features = false, features = ["rust-tls"] }`. Run: `nix-shell -p cargo --run 'cargo fetch'` (один раз онлайн) → exit 0.
- [x] **Step 2: RED.** Тесты choose_file (5 кейсов), build_magnet, fetch_torrent_bytes (200/401 + заголовок), registry-тесты. Run: `nix-shell -p cargo --run 'cargo test --offline --test torrent_source'` → FAIL.
- [x] **Step 3: GREEN.** Реализовать RqbitEngine + registry. Run → PASS.
- [x] **Step 4.** `nix-shell -p cargo --run 'cargo build --offline --all-targets'` → exit 0; `nix-shell -p cargo clippy --run 'cargo clippy --offline --all-targets'` → 0 новых в изменённых; scoped rustfmt на изменённых → 0.
- [x] **Step 5: Commit.** `git add Cargo.toml Cargo.lock src/sources/torrent.rs src/sources/mod.rs tests/torrent_source.rs && git commit -m "feat(torrent): RqbitEngine with librqbit and registry integration"`

### Task 5: CLI auth hint + Prowlarr ping

**Files:**
- Modify: `src/cli.rs` (stage1b_login_hint ~311-321; auth status/dispatch ~1051)
- Test: `tests/torrent_source.rs`

**Interfaces:**
- Produces: `fn prowlarr_ping(url: &str, api_key: &str) -> String` — GET `{url}/api/v1/indexer` + `X-Api-Key`: 200 → «Prowlarr доступен», 401 → «неверный API-ключ», сетевая ошибка → «Prowlarr недоступен» (рус.); строка выводится в auth status для torrent (если creds заданы). `stage1b_login_hint` для torrent: «для torrent укажите [prowlarr] url и api_key в credentials.toml» (интерактивного логина нет).

- [x] **Step 1: RED.** tiny_http: `/api/v1/indexer` 200 → строка содержит «доступен»; 401 → «ключ»; connection refused → «недоступен». Run → FAIL.
- [x] **Step 2: GREEN.** Реализовать + подключить в CLI. Run → PASS.
- [x] **Step 3: Commit.** `git add src/cli.rs tests/torrent_source.rs && git commit -m "feat(torrent): CLI auth status ping and login hint"`

### Task 6: финальные ворота

- [x] **Step 1.** Последовательный полный suite: `nix-shell -p cargo --run 'cargo test --offline'` → все зелёные (известные флейки deezer_crypto/youtube_source — одиночный перезапуск теста, если упал параллельный прогон). Exit 0.
- [x] **Step 2.** `nix-shell -p cargo --run 'cargo build --offline --all-targets'` → exit 0. `nix-shell -p cargo clippy --run 'cargo clippy --offline --all-targets'` → 0 новых в изменённых (baseline ~30). Scoped rustfmt на всех изменённых файлах → 0 диффов.
- [x] **Step 3.** `git log --oneline c33160e..HEAD` — только коммиты этого плана и параллельного фикса DIK-57; рабочее дерево чистое. Push `origin feature/core`.
- [x] **Step 4.** Отчёт `.superpowers/torrent-source-report.md` (gitignored): RED/GREEN команды с exit-кодами по задачам, итоговые ворота, список коммитов, concerns (что проверяется только live).
