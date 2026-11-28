# Source Yield Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Get more out of the existing sources: honest Deezer/Tidal quality tiers, Soulseek login from the CLI, and YouTube searches that survive noisy queries.

**Architecture:** Each task stays inside one source plus its auth/test surface. Tier logic goes into pure functions that the tests exercise directly; network calls stay behind the existing clients. No new crates.

**Tech Stack:** Rust, tokio, deezer-client 0.1.4, yt-dlp, tiny_http for test mocks.

**Spec:** user decisions on 2026-11-29: keep torrent untouched; no Yandex, Zvuk or Amazon; do "все пункты подряд": Deezer has_hifi, Tidal pick_level, Soulseek login, YouTube search variants.

## Global Constraints

- Build/test: `PATH=/nix/store/ii6p6kc1brz3vycqg88q4zb4xd2dmqwp-gcc-wrapper-16.2.0/bin:$PATH`, `RUST_TEST_THREADS=1 cargo test --offline`, `cargo build --offline --all-targets`.
- No new dependencies (offline build, crates cache only).
- Do not modify `src/sources/torrent.rs` or torrent tests.
- User-facing messages stay in Russian like the existing ones.
- Commits authored `m1kiru <m1kiru@github.com>`, pushed to `origin feature/core`.
- Soulseek allows one login: no parallel live runs.

## Review Focus

- Deezer `account()` fails (network, expired ARL): source must fall back to MP3 128 and keep working, not error out. Test in Task 1.
- Deezer account with `web_hq` but not `web_lossless`: must not claim FLAC. Test in Task 1.
- Old `credentials.toml` without the new Tidal `hifi` field must still parse (default false). Test in Task 2.
- Soulseek login with an empty username or password: must fail with a Russian message and not save anything. Test in Task 3.
- YouTube query made only of format words (`flac 320`): must not spawn an empty `ytsearch10:` call; the original text stays the only variant. Test in Task 4.

---

## Session block A — Tasks 1–2 (tier gating: Deezer, Tidal)

### Task 1: Deezer tier from the account

**Files:**
- Modify: `src/sources/deezer.rs:50-121,240,306-315`
- Test: `tests/source_deezer_quality.rs`, `tests/source_deezer.rs`

**Interfaces:**
- Produces: `pub fn hifi_from_account(web_lossless: bool) -> bool` in `src/sources/deezer.rs`; `DeezerSource` resolves the tier once, lazily, on the first `candidates()`/`fetch_plaintext()` call.

- [ ] **Step 1: failing tests** in `tests/source_deezer_quality.rs`:
  - `lossless_account_gets_flac`: `assert!(hifi_from_account(true))`.
  - `hq_only_account_stays_mp3`: `assert!(!hifi_from_account(false))` (web_hq does not matter, the function does not take it).
- [ ] **Step 2:** run `cargo test --offline --test source_deezer_quality`, expect a compile failure (no `hifi_from_account`).
- [ ] **Step 3: implement.** Replace the `has_hifi: bool` field (`deezer.rs:78`) with `tokio::sync::OnceCell<bool>`; add `async fn has_hifi(&self) -> bool` that calls `deezer-client` `account()` (crate `src/deezer/auth.rs:98-116`; it is sync, so wrap in `spawn_blocking` if the client is not `Send`-friendly) and maps through `hifi_from_account(account.web_lossless)`. Any error from `account()` → `false` plus one `tracing::warn!`. Use `self.has_hifi().await` at `:240` and `:306-315`.
- [ ] **Step 4:** run `cargo test --offline --test source_deezer_quality --test source_deezer`, expect PASS. `present_arl_starts_ok` keeps asserting `!capabilities().lossless` (capabilities are static and come before the tier is known).
- [ ] **Step 5: commit** `feat(deezer): read hifi tier from the account`.

### Task 2: Tidal hi-res gated by tier

**Files:**
- Modify: `src/sources/tidal.rs:60-63,121,157`, `src/config.rs:212-218`, `src/auth.rs:397-409`
- Test: `tests/source_tidal.rs`, `tests/auth.rs` (or the existing tidal auth test file if there is one)

**Interfaces:**
- Produces: `TidalCredentials { client_id, client_secret, #[serde(default)] hifi: bool }`; `pick_level(available: &[u8], has_hifi: bool) -> Option<u8>` now caps at `QUALITY_LOSSLESS` when `!has_hifi`.
- Decision: the client-credentials token does not carry the subscription tier (`tidal.rs:157` doc comment), so the tier is user-declared in credentials.

- [ ] **Step 1: failing tests** in `tests/source_tidal.rs`:
  - change `pick_level_takes_the_best_available_tier` to `assert_eq!(pick_level(&[0,1,2,3], true), Some(3))`.
  - `pick_level_without_hifi_stops_at_lossless`: `assert_eq!(pick_level(&[0,1,2,3], false), Some(2))`; `assert_eq!(pick_level(&[0,1], false), Some(1))`; `assert_eq!(pick_level(&[], false), None)`.
  - `old_tidal_credentials_parse_without_hifi`: toml `[tidal]\nclient_id = "a"\nclient_secret = "b"` parses and `hifi == false`.
- [ ] **Step 2:** run `cargo test --offline --test source_tidal`, expect FAIL.
- [ ] **Step 3: implement.** Drop `let _ = has_hifi;`; filter `available` to `<= QUALITY_LOSSLESS` when `!has_hifi`, then `max()`. Set the `has_hifi` field (`:121`) from `credentials.hifi` at `:157`, update the doc comment. In `auth.rs` tidal login add a third `next_line` prompt `"Подписка HiFi Plus? [y/N]: "`, `y`/`д` (case-insensitive) → `true`; update tidal login tests that feed `Vec<String>` input so they pass the extra line.
- [ ] **Step 4:** run `cargo test --offline --test source_tidal --test auth`, expect PASS.
- [ ] **Step 5: commit** `feat(tidal): gate hi-res on the declared tier`.

## Session block B — Tasks 3–4 (Soulseek login, YouTube search)

### Task 3: Soulseek login from the CLI

**Files:**
- Modify: `src/auth.rs:321-335,359-441`, `src/cli.rs:1129`
- Test: `tests/auth.rs`

**Interfaces:**
- Consumes: `fn next_line(input: &mut Vec<String>, prompt: &str) -> Result<String>` (`auth.rs:476-488`), `SoulseekCredentials { username, password }`.
- Produces: `async fn login_soulseek_with(credentials: &mut Credentials, input: &mut Vec<String>) -> Result<()>` called from the `"soulseek"` arm of `login_with`.

- [ ] **Step 1: failing tests** in `tests/auth.rs`:
  - `soulseek_login_saves_credentials`: input `["user", "pass"]` → `credentials.soulseek == Some(SoulseekCredentials { username: "user", password: "pass" })`.
  - `soulseek_login_rejects_empty_fields`: input `["", "pass"]` → `Err` whose message contains `"пуст"`, `credentials.soulseek` stays `None`; same for `["user", ""]`.
  - change `login_is_not_implemented_in_the_core_build` (`:58`) to use `youtube`.
- [ ] **Step 2:** run `cargo test --offline --test auth`, expect FAIL.
- [ ] **Step 3: implement** following `login_qobuz_with` (`auth.rs:447-472`): prompts `"Soulseek логин: "`, `"Soulseek пароль: "`, trim, reject empty with `anyhow::bail!("логин и пароль Soulseek не могут быть пустыми")`. No live connection check (one login at a time; a check would kick a running session). `stage1b_login_hint("soulseek")` returns a hint that the password is typed visibly. `cli.rs:1129`: drop soulseek from the "next stage" line, keep youtube ("вход не требуется").
- [ ] **Step 4:** run `cargo test --offline --test auth`, expect PASS.
- [ ] **Step 5: commit** `feat(auth): soulseek login`.

### Task 4: YouTube search variants

**Files:**
- Modify: `src/sources/youtube.rs:109-131`
- Test: create `tests/youtube_query.rs`

**Interfaces:**
- Consumes: `crate::sources::soulseek::strip_format_words(q: &str) -> String` (`soulseek.rs:437`).
- Produces: `pub fn query_variants(text: &str) -> Vec<String>` in `src/sources/youtube.rs`. Order: original text; `strip_format_words(text)` if non-empty and different; `"{artist} {title}"` from `split_artist_title` if the text has a ` - ` separator and that differs. Deduplicated, at most 3, no empty strings.

- [ ] **Step 1: failing tests** in `tests/youtube_query.rs`:
  - `plain_query_has_one_variant`: `query_variants("daft punk get lucky") == vec!["daft punk get lucky"]`.
  - `format_words_add_a_stripped_variant`: `query_variants("daft punk get lucky flac 320")` contains `"daft punk get lucky"` as the 2nd entry.
  - `dash_query_adds_artist_title_variant`: `query_variants("Daft Punk - Get Lucky")` has 2 entries, the 2nd without ` - `.
  - `format_only_query_keeps_original`: `query_variants("flac 320") == vec!["flac 320"]`.
- [ ] **Step 2:** run `cargo test --offline --test youtube_query`, expect FAIL.
- [ ] **Step 3: implement** `query_variants`, then in `search` run `ytsearch10:{variant}` per variant sequentially, stop at the first variant with at least one entry, dedup releases by video id. The timeout applies per call, as now.
- [ ] **Step 4:** run `cargo test --offline --test youtube_query` and the existing youtube tests (`cargo test --offline youtube`), expect PASS.
- [ ] **Step 5: commit** `feat(youtube): retry search with cleaned query variants`.

## Final check (after Block B)

`RUST_TEST_THREADS=1 cargo test --offline` (expect ≥ 611 + new tests passed, exit 0), `cargo build --offline --all-targets` exit 0; re-run `tests/deezer_crypto` once more (known flaky).
