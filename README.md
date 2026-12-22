# maxfetch

Скачивает трек в максимально возможном качестве из нескольких источников в одну
библиотеку. Каждый найденный кандидат проходит ранжирование по качеству, файл
проверяется пробой после загрузки, дубли помечаются по ISRC и длительности, теги
проставляются автоматически. Интерфейсы: подкоманды CLI для скриптов и TUI-шелл
для ручной работы.

## Установка

Готовый бинарник для Linux x86_64 лежит в архиве очередного выпуска на
странице [Releases](https://github.com/m1kiru/maxfetch/releases):

```sh
tar -xzf maxfetch-v0.4.1-x86_64-unknown-linux-gnu.tar.gz
install -m 755 maxfetch-v0.4.1-x86_64-unknown-linux-gnu/maxfetch ~/.local/bin/
```

Рядом с архивом публикуется контрольная сумма `.sha256`. Сборка из исходников:

```sh
cargo install --path .
```

Нужен toolchain с поддержкой Rust edition 2024. Дополнительно:

- `yt-dlp` в `PATH` (или путь в `youtube.yt_dlp_path`) для источников YouTube.
- `ffmpeg` в `PATH` (или путь в `media.ffmpeg_path`) для переноса потока из
  `.webm` в `.opus` без пережатия: используется `-c copy`, транскодинга нет.
- Сборка из исходников компилирует нативную часть TLS-стека (`aws-lc-rs` и
  `aws-lc-sys`, которые тянет librqbit через rustls), поэтому может понадобиться
  C-тулчейн и CMake.
- Входящий BitTorrent-порт maxfetch не открывает: используются только исходящие
  соединения с пирами.

## Конфигурация

Все пути уважают XDG-переменные.

- `$XDG_CONFIG_HOME/maxfetch/config.toml` - настройки, не секреты. Ключи:
  `library.path`, `sources.enabled`, `matching.duration_tolerance_sec`,
  `download.quality_policy`,
  `matching.require_isrc`, `download.max_concurrency`, `download.retry_attempts`,
  `download.timeout_sec`, `download.stall_timeout_sec`, `youtube.yt_dlp_path`,
  `media.ffmpeg_path`, `telegram.channels`, `telegram.max_search_results`,
  `archive.max_results`, `jamendo.max_results`.
- `$XDG_CONFIG_HOME/maxfetch/credentials.toml` - секреты. Файл создаётся с
  режимом `0600`; если существующий файл доступен более широко, права сужаются
  при старте с предупреждением. Секции: `soulseek`, `bandcamp`, `spotify`,
  `soundcloud`, `qobuz`, `tidal`, `deezer`, `beatport`, `prowlarr`, `telegram`,
  `jamendo`. Для Jamendo нужен `client_id` из devportal.jamendo.com:
  `maxfetch auth login jamendo` спрашивает `client_id` и пишет секцию
  `[jamendo]`. Для Telegram нужны `api_id` и `api_hash`; используйте
  `maxfetch auth login telegram`, чтобы создать пользовательскую MTProto-сессию
  в `telegram.session` (права 0600). YouTube и Torrent учётной записи не
  требуют: для Torrent нужны только `url` и `api_key` Prowlarr в секции
  `[prowlarr]`.
- `$XDG_DATA_HOME/maxfetch/state.db` - база SQLite в режиме WAL: треки, релизы,
  журнал загрузок, пометки дублей.

## Выбор качества

```toml
[download]
quality_policy = "best"
```

`maxfetch` ждёт ответов включённых источников. На поиск и на подбор вариантов
каждому источнику отводится `download.timeout_sec` секунд на запрос. Если один
из них не ответил вовремя, остальные результаты сохраняются.

- `best` (по умолчанию): сначала пробует все lossless по убыванию качества.
  Если ни один не прошёл проверку или их нет, пробует lossy с лучшего битрейта.
- `lossless_only`: пропускает трек, если не удалось получить lossless.
- `ask`: перед первой попыткой lossy запрашивает разрешение для этого трека.
  `y` или `д` разрешает переход, `Enter` отклоняет его. В TUI можно отказаться
  через `Esc`. Без терминала, с `--json` или `--ndjson-progress` CLI пропускает
  lossy без запроса. На следующие треки ответ не распространяется.

После сохранения lossy причина выбора записывается в `downloads.reason` в
`state.db`, выводится в журнале TUI, в `tracks[].lossy_reason` для `--json`
и в событии `lossy` для `--ndjson-progress`. Если первая попытка не удалась,
но следующая дала файл, CLI учитывает трек как скачанный.

## Раскладка библиотеки

```
<library>/<Artist>/<Album>/<NN> <Title>.<ext>
```

`<Album>` по умолчанию `Singles`, если релиз не назвал альбом. `NN` - двузначный
номер трека. Файлы никогда не переименовываются и не удаляются неявно: удаление
дублей требует явных флагов и подтверждения.

## Команды CLI

```
maxfetch                 # без подкоманды - интерактивный шелл
maxfetch search <query>
maxfetch fetch [<query>] [--playlist URL] [--spotify-track URL]
               [--spotify-playlist URL] [--page URL] [--soundcloud URL]
               [--input FILE.csv]
maxfetch library scan
maxfetch library dedupe [--apply --delete] [--yes]
maxfetch library list
maxfetch auth login <source>
maxfetch auth status
maxfetch sources check
maxfetch config set library <path>
```

Глобальные флаги: `--library`, `--source`, `--dry-run`, `--json`,
`--ndjson-progress`, `--no-tui`.

Реестр источников собирает 13 источников: Soulseek, YouTube, Spotify, Bandcamp,
SoundCloud, Qobuz, Tidal, Deezer, Beatport, Torrent, Telegram, Archive и Jamendo.
`search` и `fetch` работают, а интерактивный `auth login` есть для источников,
которым нужен вход. Soulseek и YouTube по-прежнему требуют собственной настройки:
учётной записи Soulseek и `yt-dlp` вместе с `ffmpeg` соответственно. Torrent
зарегистрирован всегда, но НЕ входит в `sources.enabled` по умолчанию: включите
его в `config.toml` или укажите разово `--source torrent`. Archive и Jamendo
зарегистрированы так же и по умолчанию выключены: `--source archive` или
`--source jamendo`. Запуск без подкоманды открывает интерактивный шелл
(`maxfetch::tui`). `--no-tui` отключает шелл: с подкомандой команда работает как
обычно, а без подкоманды завершается ошибкой с подсказкой указать подкоманду или
убрать флаг.

## Клавиши TUI

Раздел описывает реализованный шелл (`maxfetch::tui`).

- `Tab` / `Shift+Tab` - следующий и предыдущий экран.
- `/` - правка запроса, `Enter` - поиск или раскрытие релиза.
- `Space` - отметить релиз, `d` - скачать отмеченное.
- `a` - скачать лучшее, `c` - проверить источники.
- `e` - правка пути библиотеки, `s` - настройки.
- `↑` / `↓`, `PageUp` / `PageDown`, `Home` / `End` - навигация по спискам и
  прокрутка (результаты, кандидаты, загрузки, источники).
- `Esc` - отмена ввода и возврат из раскрытого релиза.
- `Backspace` - удаление последнего символа при вводе запроса.
- `Space` в настройках - переключение выбранного источника.
- `p` в настройках - смена режима качества. При выходе через `Tab` режим
  сохраняется и применяется к новым загрузкам.
- `?` - справка по клавишам, `q` - выход.

## Торрент

Источник `torrent` ищет раздачи через Prowlarr (`GET /api/v1/search`) и качает
выбранный аудиофайл в процессе через librqbit, без внешнего торрент-клиента.
Зарегистрирован он всегда, но в `sources.enabled` по умолчанию не входит:
включите его в `config.toml` или укажите разово - `maxfetch --source torrent`.

Для работы нужна секция `[prowlarr]` с непустыми `url` и `api_key` в
`credentials.toml`. Интерактивного входа нет: `maxfetch auth login torrent`
завершается подсказкой про эту секцию. Проверка - `maxfetch auth status`:
он пингует `{url}/api/v1/indexer` и печатает, доступен ли Prowlarr и верен ли
ключ (если секции нет или она пуста, вывод пустой).

Метаданные раздачи берутся в течение 60 с, затем качается один аудиофайл в
`~/.cache/maxfetch/torrents/<info_hash>`, откуда копируется в `<dest>.part` и
атомарно переименовывается на место; раздача и её файлы после этого удаляются.

Оговорки: нужен работающий Prowlarr, из раздачи берётся только один аудиофайл,
а поведение magnet-only раздач и приватных индексаторов офлайн-тестами не
покрыто.

## Источники и этапы

| Этап | Источники | Что даёт | Что нужно от пользователя |
|---|---|---|---|
| 1 | Soulseek, YouTube, Spotify (каталог) | Аудио: Soulseek (lossless, если найден), YouTube (lossy opus). Метаданные и ISRC из Spotify-каталога | Учётная запись Soulseek; YouTube и Spotify-каталог без учёток |
| 1б | Bandcamp (каталог и бесплатные промо), SoundCloud (каталог и lossless-оригиналы) | Поиск по артистам и альбомам, бесплатные промо в исходном качестве, ISRC от издателя у SoundCloud | Ничего (SoundCloud без логина только lossy) |
| 2 | Qobuz, Spotify (user-auth), Bandcamp (купленное) | Qobuz FLAC 16/44.1 без подписки, пользовательские плейлисты Spotify, lossless с купленных на Bandcamp альбомов | Аккаунт Qobuz, аккаунт Spotify, cookie `identity` от Bandcamp |
| 3 | Tidal, Deezer, Beatport | Tidal и Deezer без подписки дают lossy и ISRC; Beatport - каталог, ISRC и скачивание купленного | Аккаунты Tidal и Deezer; аккаунт Beatport и владение треками |
| 4 | Torrent (Prowlarr + librqbit) | Поиск релизов через Prowlarr, скачивание одного аудиофайла из раздачи in-process | Работающий Prowlarr, секция `[prowlarr]` с `url` и `api_key`; включается вручную |
| 5 | Archive (Internet Archive), Jamendo (CC) | Открытые архивы: живые записи, public domain и CC-аудио; lossless там, где платформа его держит, иначе lossy; Jamendo: CC-каталог с тем же правилом | Ничего для Archive; `client_id` Jamendo из devportal.jamendo.com; оба включаются вручную |

## Telegram

Источник Telegram использует пользовательскую MTProto-сессию, а не Bot API.
Настройте `api_id` и `api_hash` приложения на https://my.telegram.org, затем выполните
`maxfetch auth login telegram`: потребуется номер телефона, код подтверждения и пароль
2FA при его наличии. Сессия хранится в каталоге конфигурации maxfetch (`telegram.session`)
с правами `0600`; не публикуйте и не передавайте этот файл.

`telegram.channels` принимает usernames публичных каналов (`@name`, `name` или
`https://t.me/name`). Пустой список включает глобальный поиск по публичным сообщениям.
`telegram.max_search_results` ограничивает число проверяемых сообщений (по умолчанию 30,
максимум 100). Поддерживаются публичные ссылки `https://t.me/channel/message_id` и
`https://t.me/s/channel/message_id`. Приватные каналы доступны только аккаунту, который
уже имеет к ним доступ; приватные invite-ссылки пока не являются поддерживаемым locator.
Документы скачиваются исходными байтами без перекодирования, а фактический формат
определяется локальной пробой после загрузки.

Включение: добавьте `telegram` в `sources.enabled` или передайте `--source telegram`.

## Правовая оговорка

> Скачивание с Qobuz, Tidal и Deezer нарушает их условия использования. Bandcamp и Beatport легальны для уже купленного контента. Soulseek находится в серой зоне. Скачивание через торренты может нарушать правила трекеров и авторское право: ответственность за использование несёт пользователь. Internet Archive публикует материалы под разными лицензиями, включая общественное достояние и CC; Jamendo публикует треки, если автор разрешил загрузку. Соблюдение лицензий (например, указание автора в метаданных) остаётся на пользователе.