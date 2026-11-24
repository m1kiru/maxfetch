# Torrent Source (Prowlarr + librqbit) — Design

## Intent
Добавить в maxfetch торрент-источник: поиск музыки через Prowlarr API (единый шлюз к индексерам: публичные и приватные с аккаунтами пользователя), загрузка magnet in-process через librqbit. Цель — lossless-релизы, недоступные на стриминговых источниках, с единым качественным арбитражем, живым прогрессом, БД и тегами как у остальных источников.

## Goals
- `SourceId::Torrent` и полная реализация trait `Source`, интеграция в registry/pipeline.
- Поиск: `GET {url}/api/v1/search?type=music` с заголовком `X-Api-Key`; маппинг результатов в `Release`/`Candidate`.
- Download: magnet → `librqbit::Session` → выбор аудиофайла в торренте → `only_files` → прогресс → атомарная запись в `dest`.
- Offline TDD: tiny_http-мок Prowlarr; абстракция `TorrentEngine` с фейком для тестов загрузки.

## Non-goals
- Управление Prowlarr/индексерами из maxfetch: пользователь поднимает Prowlarr сам (rootless Podman), maxfetch только ходит в API.
- Определение hi-res из метаданных торрента (только эвристики по названию релиза).
- Сидирование после загрузки: торрент удаляется из сессии после копирования файла.
- Трек-гранулярный поиск в приватных трекерах: Prowlarr отдаёт релизы (альбомы/сборники), выбор файла внутри торрента делает download.

## Constraints
- Новая зависимость `librqbit = "9.1.0"` c `default-features = false, features = ["rust-tls"]` (без OpenSSL; одобрено пользователем).
- Offline-тесты без сети; русский UI-текст; TDD (RED→GREEN).
- Коммиты только явных путей, author/committer `m1kiru <m1kiru@github.com>`, push `origin feature/core`.
- rustc 1.99.1, edition 2024 (librqbit edition 2024, требует >=1.85 — ок).

## Approaches (рассмотрены, выбор согласован)
1. **In-process librqbit + Prowlarr search API — ВЫБРАНО**: минимальный код, общий ProgressSink/очередь/БД/TUI; trade-off — тяжёлая зависимость и неограниченная резолюция магнита (обязателен timeout).
2. rqbit HTTP-демон + REST API — меньше связности с процессом, но второй сервис, дублирование lifecycle и прогресса.
3. Lidarr + Prowlarr + download client — три сервиса, заточено под альбомы, нет трек-гранулярности, избыточно.

## Design

### Модель (`src/model.rs`)
- `SourceId::Torrent`, as_str `"torrent"`, новый arm в `from_str`.
- `Locator::Prowlarr { info_hash: String, seeders: Option<u32>, indexer: String, download_url: Option<String>, magnet_url: Option<String> }` — данные торрента на уровне Candidate. `download_url` — прокси Prowlarr на `.torrent`, `magnet_url` — magnet индексатора (может нести приватный passkey). `file_index` не хранится: выбирается в download после резолюции метаданных.

### Конфиг и креды (`src/config.rs`)
- `ProwlarrCredentials { url, api_key }` в `credentials.toml` секции `[prowlarr]` (0600, паттерн Beatport/Qobuz). Отсутствие → `AuthState::Missing` → `skip_reason` в стиле остальных источников.
- `"torrent"` НЕ добавлять в default `sources.enabled` — пользователь включает сам.

### Источник (`src/sources/torrent.rs`, новый файл)
- `TorrentSource { creds, engine }`: engine инъектируется (продакшн-обёртка librqbit, в тестах — фейк).
- `search(q)`: `GET /api/v1/search?query=<text>&type=music`, заголовок `X-Api-Key`. Фильтр: `protocol == "torrent"`, непустой `infoHash`, `seeders == 0` → отбросить (None → оставить). Каждая запись → `Release` (сплит `" - "`: artist/title; без сплита весь title в title, artist из запроса) + один `Candidate`: quality из строки (`FLAC|Lossless` без чисел → lossless 16 bit/44100 Hz; `24bit` или `96kHz` → 24/96000; `192kHz` → 24/192000; `320` → lossy 320 kbps; иначе lossy с bitrate None), `size_bytes = Some(size)`, `locator = Prowlarr{...}`; `source_item_id = infoHash`. Дальше группировка/ранжирование — обычный pipeline.
- `search_observed`: default (Prowlarr отвечает одним списком, стриминга нет).
- `resolve(q)`: текстовый запрос → тот же search.
- `candidates(release)`: текстовый поиск через Prowlarr (`artist title`) для ЛЮБОГО release (кросс-источниковый fallback, как Soulseek); для `release.source == Torrent` — повторный search и матч по `info_hash == release.source_item_id`; нет совпадений → пустой Vec без ошибки (не warn на чужой source_item_id).
- `auth_state`: оба поля creds заданы → Ok, иначе Missing.

### Download: абстракция engine
- `trait TorrentEngine` (в `src/sources/torrent.rs`): асинхронная операция «скачать один выбранный аудиофайл из торрента»: принимает magnet/opts (timeout, критерий выбора файла), коллбек прогресса `(transferred: u64, total: Option<u64>)`, возвращает путь скачанного файла; реализация сама делает только_files, поллинг stats, удаление торрента из сессии.
- Продакшн-реализация (RqbitEngine):
  - Лениво создаваемый `Arc<librqbit::Session>` (между загрузками; DHT bootstrap дорогой). `SessionOptions`: default DHT (пишет кэш `$CACHE/com.rqbit.../dht.json`), listen None (без входящего BT-порта; анонс fallback).
  - Фаза 0 (получение .torrent): если у кандидата есть downloadUrl (прокси Prowlarr) — скачать байты `GET downloadUrl` с заголовком `X-Api-Key` → `AddTorrent::from_bytes`; иначе fallback — magnet `magnet:?xt=urn:btih:{info_hash}` (приватные трекеры DHT-недоступны, поэтому downloadUrl — основной путь).
  - Фаза 1: `add_torrent` с `list_only = true` (bool, не Option), timeout ~60 c на резолюцию метаданных. Возврат `AddTorrentResponse::ListOnly(ListOnlyResponse)` — торрент в сессию НЕ попадает; поля: `info_hash`, `info` (имена/размеры файлов через `info.iter_file_details()`), `torrent_bytes: Bytes` — готовые байты для второй фазы.
  - Выбор файла: аудио-расширение (`Container::from_ext`), матч нормализованного имени с `release.title`, затем крупнейший аудиофайл.
  - Фаза 2: `add_torrent(AddTorrent::from_bytes(torrent_bytes), AddTorrentOptions { only_files: vec![idx], output_folder: Some(врем. каталог), overwrite: false })` → полл `handle.stats()` ~500 мс (file_progress[idx] / total по файлу) → `wait_until_completed` под общим `config.download.timeout_sec` → `fs::copy` в `dest.part` → атомарный rename → `session.delete(hash, true)` (удаляет файлы и пустые каталоги).
  - Повторный `add_torrent` того же infohash → `AlreadyManaged`, поэтому между попытками одного трека делаем `session.delete` перед повтором (если фаза 2 упала).
  - Ошибки: timeout, отсутствие аудиофайла в торренте, ошибка сессии.
- Фейк-engine в тестах: мгновенно создаёт файл с известными байтами, эмитит 2–3 события прогресса; варианты для timeout/нет-аудио.
- `TorrentSource::download(candidate, dest, sink)`: сначала GET `download_url` с заголовком `X-Api-Key` — так получаются байты `.torrent`; при отсутствии `download_url` или ошибке запроса движок берёт magnet из `magnet_url` Prowlarr, если тот валиден (начинается с `magnet:`), иначе `magnet:?xt=urn:btih:{info_hash}` с публичными трекерами → engine → атомарная запись в dest; прогресс в sink (`on_attempt` уже вызывает pipeline).

### `src/auth.rs`, `src/cli.rs`
- `ALL` + capabilities `{audio: true, lossless: true, needs_auth: true}`; `auth_state` по creds.
- `auth_state()` — чистая по creds (без сети, как требует trait Source); сетевой ping `GET {url}/api/v1/indexer` с X-Api-Key (200 → доступен, 401 → неверный ключ, сетевая ошибка → недоступен) — только в CLI-команде auth как доп. статусная строка, НЕ в `Source::status`.
- `stage1b_login_hint`/login dispatch: подсказка заполнить `credentials.toml [prowlarr] url/api_key` (интерактивного логина нет).

### Тесты (offline)
- `tests/torrent_source.rs`: tiny_http-мок Prowlarr `(/api/v1/search)`: fixture из двух torrent-релизов (FLAC и MP3 320, seeders 1/0/None) → search возвращает релизы, `seeders == 0` отфильтрован, quality-маппинг; `auth_state` Missing/Ok; `auth_status` 200/401.
- FakeEngine: download пишет файл, эмитит прогресс (assert через Counter-like sink), rename в dest, on_finished; timeout-путь; «нет аудиофайла» → ошибка.
- Интеграционное: registry содержит Torrent, `skip_reason` без кредов, candidates→download через фейк в tests/pipeline-стиле.

## My calls (могу скорректировать по замечаниям)
- `seeders == 0` → отбросить кандидата; `seeders == None` → оставить.
- Quality эвристики по названию, не по метаданным.
- Временный output_folder librqbit: `~/.cache/maxfetch/torrents` (XDG cache).
- `auth_status` через `GET /api/v1/indexer`.
- Торрент удаляется из сессии вместе с файлами после копирования в dest.
- `"torrent"` не входит в default enabled.
- TUI: без новых экранов; источник виден в списке источников и Search, как остальные.

## Open questions (для пользователя)
- Открыть входящий BT-порт в firewall для скорости пиринга — сейчас не нужно (исходящие соединения работают), при желании отдельной задачей позже (как было с 2234 для Soulseek).

## Risks
- librqbit добавляет ~40 транзитивных крейтов — время сборки; зависимость одобрена.
- Первая загрузка: DHT bootstrap + резолюция магнита могут занять 30–90 с.
- Без входящего порта скорость зависит от доступности исходящих пиров.
- Prowlarr перезаписывает magnetUrl в прокси — magnet строим из infoHash сами.
- Title-парсинг релизов грубый; точность группировки ниже, чем у стриминговых API.
- Приватные релизы требуют downloadUrl-прокси Prowlarr (DHT их не видит); без Prowlarr-аккаунтов приватные индексеры недоступны.
