//! End-to-end tests for the headless CLI facade (`src/cli.rs`).
//!
//! Every test isolates the process environment (`XDG_CONFIG_HOME`,
//! `XDG_DATA_HOME`, `XDG_STATE_HOME`) into a `tempfile` directory so that no
//! test ever touches the real `~/.config/maxfetch` or
//! `~/.local/share/maxfetch`; the `ENV_LOCK` mutex serialises the global
//! environment mutation across tests in this binary (the same pattern as
//! `tests/config.rs`).
//!
//! The environment guard is deliberately held across the `run_with().await`
//! point: releasing it earlier would let a concurrent test repoint the XDG
//! roots while this one is running. The tests are single-threaded
//! (`#[tokio::test]` without a multi-thread runtime), so no other test can make
//! progress on the same thread meanwhile.
#![allow(clippy::await_holding_lock)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Mutex, MutexGuard};

use clap::Parser;

use maxfetch::cli::{
    Cli, FailedSource, read_input_csv, run_with, search_json_payload, warn_if_credentials_too_open,
};
use maxfetch::config::{Config, Credentials};
use maxfetch::matching::{GroupKind, ReleaseGroup};
use maxfetch::model::{Release, SourceId};

/// Serialises all environment mutation: the process environment is global,
/// so tests that set/remove XDG variables must never run concurrently.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Points all three XDG roots into `dir` and returns the lock held for the
/// whole test.
fn isolate_xdg(dir: &tempfile::TempDir) -> MutexGuard<'static, ()> {
    let guard = ENV_LOCK.lock().unwrap();
    let fake = dir.path().join("xdg");
    fs::create_dir_all(&fake).unwrap();
    // The returned guard is held by the caller for the whole test, so no
    // other test can mutate the environment (or read it via `dirs`) meanwhile.
    unsafe {
        std::env::set_var("XDG_DATA_HOME", &fake);
        std::env::set_var("XDG_CONFIG_HOME", &fake);
        std::env::set_var("XDG_STATE_HOME", &fake);
    }
    guard
}

/// Isolated default config + credentials; the returned guard keeps the env
/// pinned for the duration of the test.
fn isolated(dir: &tempfile::TempDir) -> (MutexGuard<'static, ()>, Config, Credentials) {
    let env = isolate_xdg(dir);
    let cfg = Config::load_from(dir.path()).unwrap();
    let creds = Credentials::load_from(dir.path()).unwrap();
    (env, cfg, creds)
}

/// Parses `args` (argv without the program name) into a [`Cli`].
fn parse(args: &[&str]) -> Cli {
    let mut argv = vec!["maxfetch"];
    argv.extend_from_slice(args);
    Cli::try_parse_from(argv).expect("clap parse failed")
}

/// Runs the real binary with all three XDG roots pointed into `dir` and returns
/// its captured `(stdout, stderr)`.
///
/// The child gets the isolated environment through `Command::env`, so the
/// process-global environment (and therefore the `ENV_LOCK` protocol) is
/// untouched and this test can run in parallel with the others.
fn run_binary(args: &[&str], dir: &tempfile::TempDir) -> (String, String) {
    let fake = dir.path().join("xdg");
    fs::create_dir_all(&fake).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_maxfetch"))
        .args(args)
        .env("XDG_CONFIG_HOME", &fake)
        .env("XDG_DATA_HOME", &fake)
        .env("XDG_STATE_HOME", &fake)
        .output()
        .expect("running the maxfetch binary failed");
    assert!(
        output.status.success(),
        "binary exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// Ruling 8: progress events belong on stderr, so stdout stays a pure payload.
///
/// `run_with` keeps both channels in `out` (the mandatory
/// `ndjson_progress_writes_one_json_object_per_line` test relies on that), but
/// the binary spawned through `run` must split them.
#[test]
fn run_sends_ndjson_events_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let (stdout, stderr) = run_binary(
        &[
            "fetch",
            "--dry-run",
            "--ndjson-progress",
            "daft punk get lucky",
        ],
        &dir,
    );

    assert!(
        stdout.trim().is_empty(),
        "ndjson events must not land on stdout: {stdout}"
    );

    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(
        !lines.is_empty(),
        "the event stream on stderr must not be empty"
    );
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("stderr line is not JSON: {line:?}: {err}"));
        assert!(
            value.get("event").is_some(),
            "stderr line lacks the `event` key: {line}"
        );
    }
    let last: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["event"], "summary");
}

/// The `--json` payload stays on stdout while the event stream owns stderr.
#[test]
fn run_keeps_the_json_payload_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let (stdout, stderr) = run_binary(&["library", "list", "--json"], &dir);

    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout must be one JSON array");
    assert!(value.is_array(), "whole stdout must be one JSON array");
    assert!(
        stderr.trim().is_empty(),
        "no events are produced by `library list`: {stderr}"
    );
}

/// With separate channels the two flags compose: one JSON payload on stdout and
/// the event stream on stderr, each independently parseable.
#[test]
fn run_composes_json_payload_with_ndjson_events() {
    let dir = tempfile::tempdir().unwrap();
    let (stdout, stderr) = run_binary(
        &[
            "fetch",
            "--dry-run",
            "--json",
            "--ndjson-progress",
            "daft punk get lucky",
        ],
        &dir,
    );

    let payload: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout must be one JSON object");
    assert!(payload.is_object(), "expected a JSON object: {stdout}");
    assert!(payload.get("planned").is_some(), "missing summary fields");

    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(!lines.is_empty(), "the event stream must not be empty");
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("stderr line is not JSON: {line:?}: {err}"));
        assert!(value.get("event").is_some(), "line lacks `event`: {line}");
    }
}

#[test]
fn ask_is_non_interactive_for_machine_output() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let attempted = dir.path().join("attempted");
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/youtube");
    fs::write(
        &binary,
        format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
             '-J --flat-playlist') cat '{fixtures}/playlist.json' ;;\n\
             '-J '*) cat '{fixtures}/video.json' ;;\n\
             *) touch '{}'; exit 1 ;;\n\
             esac\n",
            attempted.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let root = dir.path().join("xdg/maxfetch");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.toml"),
        format!(
            "[download]\nquality_policy = 'ask'\n[youtube]\nyt_dlp_path = '{}'\n",
            binary.display()
        ),
    )
    .unwrap();
    let args = [
        "fetch",
        "--source",
        "youtube",
        "--json",
        "--ndjson-progress",
        "Daft Punk",
    ];
    let (stdout, stderr) = run_binary(&args, &dir);
    let summary: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(summary["acquired"], 0);
    assert_eq!(summary["failed"], 2);
    assert!(!attempted.exists());
    assert!(stderr.contains("ask"), "{stderr}");
}

/// Ruling 5 inside a dry run: a source that cannot list candidates is named on
/// stderr. stdout carries the plan, so the warning must not land there.
///
/// The fake `yt-dlp` answers the search (a group exists) and fails the
/// per-video call, which is what makes `candidates` fail. Without the warning
/// the dry run would look like a source that simply has nothing.
#[test]
fn dry_run_reports_a_failing_source_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/youtube/playlist.json"
    );
    fs::write(
        &binary,
        format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
             '-J https://www.youtube.com/watch'*) echo 'нет потоков' >&2; exit 1 ;;\n\
             esac\n\
             cat '{fixture}'\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let config_dir = dir.path().join("xdg").join("maxfetch");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        format!("[youtube]\nyt_dlp_path = \"{}\"\n", binary.display()),
    )
    .unwrap();

    let (stdout, stderr) = run_binary(
        &[
            "fetch",
            "--dry-run",
            "--source",
            "youtube",
            "daft punk get lucky",
        ],
        &dir,
    );

    assert!(
        stdout.contains("план:"),
        "the plan stays on stdout: {stdout}"
    );
    assert!(
        stderr.contains("предупреждение: источник youtube"),
        "the failing source must be named on stderr: {stderr}"
    );
    assert!(
        stderr.contains("нет потоков"),
        "the cause must reach the user: {stderr}"
    );
}

#[tokio::test]
async fn dry_run_downloads_nothing_and_reports_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, mut cfg, creds) = isolated(&dir);
    let library = dir.path().join("library");
    cfg.library.path = library.clone();
    // The plan must not be tied to search results: with an empty registry the
    // query itself is still reported.
    let cli = parse(&[
        "fetch",
        "--dry-run",
        "--library",
        library.to_str().unwrap(),
        "daft punk get lucky",
    ]);
    let mut out = Vec::new();
    run_with(cli, cfg, creds, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.to_lowercase().contains("get lucky"),
        "plan not printed: {text}"
    );
    if library.exists() {
        let entries = fs::read_dir(&library).unwrap().count();
        assert_eq!(entries, 0, "dry run must not create library files");
    }
    assert!(
        !library.join(".tmp").exists(),
        "dry run must not create .tmp"
    );
}

#[tokio::test]
async fn library_dedupe_without_flags_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, cfg, creds) = isolated(&dir);
    let cli = parse(&["library", "dedupe"]);
    let mut out = Vec::new();
    run_with(cli, cfg, creds, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("нечего удалять"),
        "expected a dry-run plan, got: {text}"
    );
}

#[tokio::test]
async fn library_list_json_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, cfg, creds) = isolated(&dir);
    let cli = parse(&["library", "list", "--json"]);
    let mut out = Vec::new();
    run_with(cli, cfg, creds, &mut out).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(value.is_array(), "whole stdout must be one JSON array");
}

#[test]
fn a_bare_command_line_parses_without_a_subcommand() {
    let cli = parse(&[]);
    assert!(cli.command.is_none(), "no subcommand means the shell");
    assert!(!cli.no_tui);

    let cli = parse(&["--no-tui"]);
    assert!(cli.command.is_none());
    assert!(cli.no_tui);
}

#[tokio::test]
async fn no_tui_without_a_subcommand_prints_a_hint_and_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, cfg, creds) = isolated(&dir);
    let mut out = Vec::new();
    let err = run_with(parse(&["--no-tui"]), cfg, creds, &mut out)
        .await
        .expect_err("a bare --no-tui must not start anything");
    let text = format!("{err:#}");
    assert!(
        text.contains("укажите подкоманду") && text.contains("--no-tui"),
        "the hint must name both ways out, got: {text}"
    );
    assert!(
        out.is_empty(),
        "the failing path writes no payload: {}",
        String::from_utf8_lossy(&out)
    );
}

#[tokio::test]
async fn no_tui_does_not_change_a_headless_subcommand() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, cfg, creds) = isolated(&dir);
    let mut plain = Vec::new();
    run_with(
        parse(&["library", "list", "--json"]),
        cfg.clone(),
        creds.clone(),
        &mut plain,
    )
    .await
    .unwrap();
    let mut flagged = Vec::new();
    run_with(
        parse(&["library", "list", "--json", "--no-tui"]),
        cfg,
        creds,
        &mut flagged,
    )
    .await
    .unwrap();
    assert_eq!(flagged, plain, "--no-tui must not touch a headless run");
    assert!(!plain.is_empty());
}

#[tokio::test]
async fn ndjson_progress_writes_one_json_object_per_line() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, cfg, creds) = isolated(&dir);
    let cli = parse(&[
        "fetch",
        "--dry-run",
        "--ndjson-progress",
        "daft punk get lucky",
    ]);
    let mut out = Vec::new();
    run_with(cli, cfg, creds, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.is_empty(), "the event stream must never be empty");
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "the event stream must never be empty");
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("line is not JSON: {line:?}: {err}"));
        assert!(
            value.get("event").is_some(),
            "line lacks the `event` key: {line}"
        );
    }
    // The stream is closed by a summary event even when nothing was found.
    let last: serde_json::Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["event"], "summary");
}

#[tokio::test]
async fn fetch_input_reads_a_csv_and_queues_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let (_env, mut cfg, creds) = isolated(&dir);
    cfg.library.path = dir.path().join("library");
    let csv_path = dir.path().join("input.csv");
    // `album` of the first row contains a comma inside quotes: the CSV parser
    // must keep the field intact and split on unquoted commas only.
    fs::write(
        &csv_path,
        "artist,title,album,isrc\n\
         Daft Punk,Get Lucky,\"Random Access Memories, Deluxe\",FR123400001\n\
         Daft Punk,One More Time,,\n",
    )
    .unwrap();

    let (rows, errors) = read_input_csv(&csv_path).unwrap();
    assert!(errors.is_empty(), "no row errors expected: {errors:?}");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].title, "Get Lucky");
    assert_eq!(
        rows[0].album.as_deref(),
        Some("Random Access Memories, Deluxe")
    );
    assert_eq!(rows[0].isrc.as_deref(), Some("FR123400001"));
    assert!(rows[1].album.is_none());
    assert!(rows[1].isrc.is_none());

    let cli = parse(&["fetch", "--dry-run", "--input", csv_path.to_str().unwrap()]);
    let mut out = Vec::new();
    run_with(cli, cfg, creds, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("Get Lucky"),
        "row 1 missing from plan: {text}"
    );
    assert!(
        text.contains("One More Time"),
        "row 2 missing from plan: {text}"
    );
}

#[test]
fn wide_credentials_mode_prints_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.toml");
    fs::write(&path, "[soulseek]\nusername = \"u\"\npassword = \"p\"\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let mut out = Vec::new();
    warn_if_credentials_too_open(&path, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("0600"), "warning must mention 0600: {text}");
    assert!(
        text.contains(path.to_str().unwrap()),
        "warning must mention the path"
    );
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the guard must tighten the mode to 0600");
}

#[test]
fn a_missing_credentials_file_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.toml");
    let mut out = Vec::new();
    warn_if_credentials_too_open(&path, &mut out).unwrap();
    assert!(out.is_empty(), "no warning expected, got: {:?}", out);
}

#[tokio::test]
async fn dedupe_apply_requires_both_flags() {
    for flags in [&["--apply"][..], &["--delete"][..]] {
        let dir = tempfile::tempdir().unwrap();
        let (_env, cfg, creds) = isolated(&dir);
        let mut args = vec!["library", "dedupe"];
        args.extend_from_slice(flags);
        let cli = parse(&args);
        let mut out = Vec::new();
        run_with(cli, cfg, creds, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("нечего удалять"),
            "flags {flags:?} must stay a dry-run, got: {text}"
        );
    }
}

#[test]
fn csv_without_header_uses_the_positional_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, "Radiohead,Karma Police,OK Computer,GBB971200101\n").unwrap();
    let (rows, errors) = read_input_csv(&path).unwrap();
    assert!(errors.is_empty(), "no row errors expected: {errors:?}");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].artist, "Radiohead");
    assert_eq!(rows[0].title, "Karma Police");
    assert_eq!(rows[0].album.as_deref(), Some("OK Computer"));
    assert_eq!(rows[0].isrc.as_deref(), Some("GBB971200101"));
}

/// A minimal group for the `--json` schema tests.
fn search_group(title: &str, source: SourceId) -> ReleaseGroup {
    let release = Release {
        title: title.to_string(),
        artist: "Daft Punk".to_string(),
        album: None,
        track_no: None,
        duration_sec: None,
        isrc: None,
        year: None,
        source,
        source_item_id: format!("{title}-1"),
    };
    ReleaseGroup {
        primary: release.clone(),
        members: vec![release],
        sources: vec![source],
        kind: GroupKind::Release,
    }
}

/// The `--json` contract of `maxfetch search`: an array while every source
/// answered, an object with `results`/`failed` once one did not.
#[test]
fn search_json_changes_schema_only_when_a_source_failed() {
    let groups = vec![
        search_group("Get Lucky", SourceId::Soulseek),
        search_group("Aerodynamic", SourceId::Qobuz),
    ];

    let clean = search_json_payload(&groups, &[]);
    assert!(clean.is_array(), "a clean search stays an array: {clean}");
    assert_eq!(clean.as_array().unwrap().len(), 2);
    assert_eq!(clean[0]["title"], "Get Lucky");
    assert_eq!(clean[0]["sources"], serde_json::json!(["soulseek"]));

    let failed = [FailedSource {
        source: SourceId::Beatport,
        error: "fake search failure".to_string(),
    }];
    let broken = search_json_payload(&groups, &failed);
    assert!(
        broken.is_object(),
        "a failing search reports an object: {broken}"
    );
    assert_eq!(broken["results"].as_array().unwrap().len(), 2);
    assert_eq!(broken["results"][1]["title"], "Aerodynamic");
    assert_eq!(broken["failed"].as_array().unwrap().len(), 1);
    assert_eq!(broken["failed"][0]["source"], "beatport");
    assert_eq!(broken["failed"][0]["error"], "fake search failure");
}

/// The reason shown for a track that produced no file: the pipeline's own
/// reason when it has one, otherwise the sources' failures with their chain.
#[test]
fn a_rejected_download_names_the_failing_source() {
    use maxfetch::pipeline::CandidateReport;

    let mut report = CandidateReport::default();
    report.errors.push((
        SourceId::SoundCloud,
        "soundcloud candidates: у трека soundcloud-1 нет доступных потоков".to_string(),
    ));

    let reason = maxfetch::cli::download_failure_reason(None, &report);
    assert!(reason.contains("нет доступных потоков"), "{reason}");
    assert!(reason.contains("soundcloud"), "{reason}");
    assert!(
        !reason.eq("нет подходящего кандидата"),
        "the generic line alone hides the cause: {reason}"
    );

    let own = maxfetch::cli::download_failure_reason(Some("probe failed: no audio"), &report);
    assert_eq!(own, "probe failed: no audio");
}

/// The collector the CLI passes to `Pipeline::search_observed` keeps every
/// failure in arrival order and ignores the partial snapshots.
#[test]
fn the_cli_collector_records_source_failures() {
    use maxfetch::sources::SearchObserver;

    let failures = maxfetch::cli::SourceFailures::default();
    failures.on_partial(&[search_group("Get Lucky", SourceId::Soulseek)]);
    failures.on_source_error(SourceId::Beatport, "boom");
    failures.on_source_error(SourceId::Qobuz, "also boom");

    let failed: Vec<(String, String)> = failures
        .failed()
        .into_iter()
        .map(|failure| (failure.source.as_str().to_string(), failure.error))
        .collect();
    assert_eq!(
        failed,
        vec![
            ("beatport".to_string(), "boom".to_string()),
            ("qobuz".to_string(), "also boom".to_string()),
        ]
    );
}

#[test]
fn search_and_fetch_route_video_links_without_text_search() {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/youtube/video.json"
    );
    let calls = dir.path().join("calls");
    fs::write(
        &binary,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncat '{fixture}'\n",
            calls.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let root = dir.path().join("xdg/maxfetch");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.toml"),
        format!("[youtube]\nyt_dlp_path = '{}'\n", binary.display()),
    )
    .unwrap();
    let link = "https://youtu.be/abc123";
    let args = ["search", "--source", "youtube", "--json", link];
    let (json, _) = run_binary(&args, &dir);
    let rows: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(rows[0]["title"], "Get Lucky");
    run_binary(&["fetch", "--source", "youtube", "--dry-run", link], &dir);
    let calls = fs::read_to_string(calls).unwrap();
    assert_eq!(calls.matches("-J https://youtu.be/abc123").count(), 2);
    assert!(!calls.contains("ytsearch"));
}

fn search_tool(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("yt-dlp");
    fs::write(&binary, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let root = dir.path().join("xdg/maxfetch");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.toml"),
        format!("[youtube]\nyt_dlp_path = '{}'\n", binary.display()),
    )
    .unwrap();
    dir
}

#[test]
fn failed_search_is_not_an_empty_result_and_fetch_warns_too() {
    let dir = search_tool("echo 'HTTP Error 429: Too Many Requests' >&2; exit 1");
    let (out, _) = run_binary(&["search", "--source", "youtube", "Intro"], &dir);
    assert!(out.contains("youtube"), "{out}");
    assert!(out.contains("лимит запросов"), "{out}");
    assert!(!out.contains("ничего не найдено"), "{out}");
    let args = ["fetch", "--dry-run", "--source", "youtube", "Intro"];
    let (plan, warnings) = run_binary(&args, &dir);
    assert!(plan.contains("план:"));
    assert!(warnings.contains("youtube") && warnings.contains("лимит запросов"));
}

#[test]
fn search_json_reports_safe_machine_readable_failures() {
    for (status, kind) in [
        (401, "auth"),
        (403, "forbidden"),
        (408, "timeout"),
        (429, "rate_limit"),
        (503, "server"),
        (504, "timeout"),
    ] {
        let dir = search_tool(&format!(
            "echo 'HTTP Error {status}: https://example.invalid/?key=private-value' >&2; exit 1"
        ));
        let args = ["search", "--source", "youtube", "--json", "Intro"];
        let (out, _) = run_binary(&args, &dir);
        let payload: serde_json::Value = serde_json::from_str(&out).unwrap();
        let failure = &payload["failed"][0];
        assert_eq!(failure["source"], "youtube");
        assert_eq!(failure["kind"], kind, "{out}");
        assert!(!out.contains("private-value"), "{out}");
        assert!(payload["results"].as_array().unwrap().is_empty());
    }
}

#[test]
fn empty_and_unavailable_catalogues_are_different_outcomes() {
    let dir = search_tool("echo '{\"entries\":[]}'");
    let (empty, _) = run_binary(&["search", "--source", "youtube", "Intro"], &dir);
    assert!(empty.contains("ничего не найдено"), "{empty}");
    let (missing, _) = run_binary(&["search", "--source", "qobuz", "Intro"], &dir);
    assert!(missing.contains("qobuz") && missing.contains("авторизац"));
    assert!(!missing.contains("ничего не найдено"));
}

#[test]
fn direct_video_links_keep_long_recordings_in_search_and_fetch() {
    for seconds in [1449, 1701] {
        let video = serde_json::json!({
            "id": "abc123", "title": "Suite", "artist": "Test", "duration": seconds
        });
        let dir = search_tool(&format!("echo '{video}'"));
        let link = "https://youtu.be/abc123";
        let args = ["search", "--source", "youtube", "--json", link];
        let (out, _) = run_binary(&args, &dir);
        let rows: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(rows[0]["title"], "Suite", "{out}");
        let args = ["fetch", "--source", "youtube", "--dry-run", link];
        let (plan, _) = run_binary(&args, &dir);
        assert!(plan.contains("Suite"), "{plan}");
    }
}

#[test]
fn youtube_duration_limit_only_filters_known_lengths_in_text_search() {
    let items = serde_json::json!({"entries": [
        {"id":"a", "title":"Test - Unknown"},
        {"id":"b", "title":"Test - Boundary", "duration":900},
        {"id":"c", "title":"Test - Suite", "duration":1701},
        {"id":"d", "title":"Test - Broadcast", "duration":10800}
    ]});
    let dir = search_tool(&format!("echo '{items}'"));
    let config = dir.path().join("xdg/maxfetch/config.toml");
    let default = fs::read_to_string(&config).unwrap();
    let args = ["search", "--source", "youtube", "--json", "Test"];
    for (setting, count) in [("", 2), ("1800", 3), ("0", 4)] {
        if !setting.is_empty() {
            let content = format!("{default}max_search_duration_sec = {setting}\\n");
            fs::write(&config, content).unwrap();
        }
        let (out, _) = run_binary(&args, &dir);
        let rows: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), count, "{out}");
        assert!(out.contains("Boundary") && out.contains("Unknown"));
    }
}
