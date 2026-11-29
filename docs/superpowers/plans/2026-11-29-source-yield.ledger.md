# Ledger: source yield (plan 2026-11-29-source-yield.md)

Branch: feature/core. Base: b1d0dd6.

## Progress
- Block A: complete (closed at 0d40edaf48e3ef20286792f136905300d01bb0bb)
- Task 1: Deezer hifi tier read from `account()` via `OnceCell` + `hifi_from_account`, fallback to MP3 128 on error — b1bce7a
- Task 2: Tidal `pick_level` gated on the declared `hifi` tier, HiFi Plus prompt at login, downgrade note kept — 0497e9e, 0d40eda
- Block B: complete (closed at d2899c3ba6801f5bc8d364ecf96783f9eeae838a)
- Task 3: `login_soulseek_with` prompts and saves Soulseek credentials, rejects empty fields; cli hint line updated — d2899c3
- Task 4: `query_variants` + per-variant `ytsearch10:` retry in YouTube `search`, dedup by video id — acf0966
- Final check: `RUST_TEST_THREADS=1 cargo test --offline` → exit 0, 626 passed (69 suites, 126.99s) at HEAD bd22717f (the stale `stage1_wiring::auth_login_stays_a_stub_for_the_stage_one_sources` assertion was fixed in that commit: only YouTube is still a stub); `RUST_TEST_THREADS=1 cargo test --offline --test stage1_wiring` → exit 0, 7 passed; `cargo build --offline --all-targets` → exit 0 (earlier pass, no source change since); `RUST_TEST_THREADS=1 cargo test --offline --test deezer_crypto` → exit 0, 5 passed (no re-run needed).

## Deviations
- (a) The gcc wrapper store path in Global Constraints was GC'd; replaced `/nix/store/ii6p6kc1brz3vycqg88q4zb4xd2dmqwp-gcc-wrapper-16.2.0` with `/nix/store/ya3rp8ff3rx79sfasf52p8b1irpg08ai-gcc-wrapper-16.2.0`.
- (b) `login_soulseek_with` takes an explicit `dir: &Path` (wired from `LoginOptions.dir`) because `LoginOptions` carries no store dir and `save_credentials` always writes under `config_dir()`; the test needs an isolated directory.
- (c) `query_variants` as implemented: the stripped variant is pushed whenever `strip_format_words` yields a non-empty string (no explicit equality check), the `{artist} {title}` variant is pushed whenever the text contains `" - "` and `split_artist_title` succeeds; duplicates and the original text collapse via a `HashSet` pass, empties are filtered, then the list is truncated to 3. A format-only query (`"flac 320"`) therefore keeps only the original text.
