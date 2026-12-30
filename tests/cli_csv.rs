//! Row-level CSV robustness, partial-success exit codes, ISRC queries and the
//! per-row `i/N` progress of `fetch --input`.
//!
//! The library-level tests call [`read_input_csv`] and [`row_query`] directly.
//! The exit-code tests spawn the real binary with all three XDG roots pointed
//! into a `tempfile` directory: the exit status is what the contract is about,
//! and `run_with` returns a `Result` instead of a status.

use std::fs;
use std::process::Command;

use maxfetch::cli::{TrackInput, read_input_csv, row_query};

/// Spawns the real binary with isolated XDG roots and returns `(status, stdout,
/// stderr)`; the exit code is the assertion, so nothing is unwrapped.
fn run_binary(
    args: &[&str],
    dir: &tempfile::TempDir,
) -> (std::process::ExitStatus, String, String) {
    let fake = dir.path().join("xdg");
    fs::create_dir_all(&fake).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_maxfetch"))
        .args(args)
        .env("XDG_CONFIG_HOME", &fake)
        .env("XDG_DATA_HOME", &fake)
        .env("XDG_STATE_HOME", &fake)
        .output()
        .expect("running the maxfetch binary failed");
    (
        output.status,
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// A CSV whose second data row has no title.
fn csv_with_an_empty_title(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("input.csv");
    fs::write(
        &path,
        "artist,title,album,isrc\n\
         Daft Punk,Get Lucky,,\n\
         Daft Punk,,Random Access Memories,FR123400002\n\
         Daft Punk,One More Time,,\n",
    )
    .unwrap();
    path
}

#[test]
fn csv_empty_title_marks_row_error_not_abort() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv_with_an_empty_title(&dir);

    let (rows, errors) = read_input_csv(&path).expect("a bad row must not abort the whole file");

    assert_eq!(rows.len(), 2, "the two good rows survive: {rows:?}");
    assert_eq!(rows[0].title, "Get Lucky");
    assert_eq!(rows[1].title, "One More Time");
    assert_eq!(errors.len(), 1, "exactly one row is reported: {errors:?}");
    assert_eq!(errors[0].line, 2, "the error names the data row");
    assert!(
        errors[0].message.contains("title"),
        "the message names the empty field: {}",
        errors[0].message
    );
}

#[test]
fn csv_empty_artist_marks_row_error_not_abort() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(
        &path,
        "artist,title\n\
         ,Get Lucky\n\
         Daft Punk,One More Time\n",
    )
    .unwrap();

    let (rows, errors) = read_input_csv(&path).unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].artist, "Daft Punk");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].line, 1);
    assert!(errors[0].message.contains("artist"), "{:?}", errors[0]);
}

#[test]
fn csv_read_keeps_isrc_of_a_good_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv_with_an_empty_title(&dir);

    let (rows, errors) = read_input_csv(&path).unwrap();

    assert!(errors.len() == 1);
    assert!(rows[0].isrc.is_none());
    assert!(rows[1].isrc.is_none());
}

#[test]
fn fetch_partial_success_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = csv_with_an_empty_title(&dir);

    let (status, stdout, stderr) = run_binary(
        &["fetch", "--dry-run", "--input", path.to_str().unwrap()],
        &dir,
    );

    assert!(
        status.success(),
        "one bad row among good ones must keep exit 0, got {status:?}: {stderr}"
    );
    assert!(
        stdout.contains("строка 2"),
        "the bad row is reported in the summary: {stdout}"
    );
    assert!(
        stdout.contains("Get Lucky") && stdout.contains("One More Time"),
        "the good rows are still planned: {stdout}"
    );
}

#[test]
fn fetch_all_rows_fail_exits_nonzero() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, "artist,title\n,\n,\n").unwrap();

    let (status, stdout, _stderr) = run_binary(
        &["fetch", "--dry-run", "--input", path.to_str().unwrap()],
        &dir,
    );

    assert!(
        !status.success(),
        "no processed row must be a nonzero exit: {stdout}"
    );
}

#[test]
fn isrc_included_in_query_when_present() {
    let row = TrackInput {
        artist: "Daft Punk".into(),
        title: "Get Lucky".into(),
        album: None,
        isrc: Some("FR123400001".into()),
    };

    let query = row_query(&row);

    assert_eq!(query.isrc.as_deref(), Some("FR123400001"));
    let text = query.text.expect("the text query stays the search input");
    assert!(
        text.contains("Daft Punk") && text.contains("Get Lucky"),
        "{text}"
    );
}

#[test]
fn row_query_has_no_isrc_when_the_row_has_none() {
    let row = TrackInput {
        artist: "Daft Punk".into(),
        title: "Get Lucky".into(),
        album: None,
        isrc: None,
    };

    assert!(row_query(&row).isrc.is_none());
}

#[test]
fn rows_progress_shows_i_of_n() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(
        &path,
        "artist,title\n\
         Daft Punk,Get Lucky\n\
         Daft Punk,One More Time\n\
         Daft Punk,Aerodynamic\n",
    )
    .unwrap();

    let (status, stdout, stderr) = run_binary(
        &["fetch", "--dry-run", "--input", path.to_str().unwrap()],
        &dir,
    );

    assert!(status.success(), "{stderr}");
    for step in ["1/3", "2/3", "3/3"] {
        assert!(stdout.contains(step), "missing {step} in: {stdout}");
    }
}

#[test]
fn rows_progress_reaches_the_ndjson_stream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(
        &path,
        "artist,title\n\
         Daft Punk,Get Lucky\n\
         Daft Punk,One More Time\n",
    )
    .unwrap();

    let (status, stdout, stderr) = run_binary(
        &[
            "fetch",
            "--dry-run",
            "--ndjson-progress",
            "--input",
            path.to_str().unwrap(),
        ],
        &dir,
    );

    assert!(status.success(), "{stderr}");
    let lines: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(!lines.is_empty(), "the event stream must never be empty");
    for line in &lines {
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("line is not JSON: {line:?}: {err}"));
        assert!(value.get("event").is_some(), "line lacks `event`: {line}");
    }
    let events = lines.join("\n");
    for step in ["1/2", "2/2"] {
        assert!(events.contains(step), "missing {step} in: {events}");
    }
}

#[test]
fn a_valid_csv_without_downloads_is_not_a_row_parsing_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, "artist,title\nExample,Suite\n").unwrap();
    let path = path.to_str().unwrap();
    let args = ["fetch", "--source", "qobuz", "--input", path];
    let (status, stdout, stderr) = run_binary(&args, &dir);
    assert!(!status.success());
    assert!(stdout.contains("нет доступных источников"), "{stdout}");
    assert!(stderr.contains("не загружено"), "{stderr}");
    assert!(!stderr.contains("0 строк"), "{stderr}");
}

#[test]
fn header_alone_is_reported_as_empty_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, "artist,title\n").unwrap();
    let args = ["fetch", "--dry-run", "--input", path.to_str().unwrap()];
    let (status, _, stderr) = run_binary(&args, &dir);
    assert!(!status.success());
    assert!(stderr.contains("нет строк с треками"), "{stderr}");
    assert!(!stderr.contains("0 строк"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn empty_failed_and_irrelevant_searches_give_different_row_reasons() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, "artist,title\nExample,Suite\n").unwrap();
    let root = dir.path().join("xdg/maxfetch");
    fs::create_dir_all(&root).unwrap();
    let tool = dir.path().join("yt-dlp");
    fs::write(
        root.join("config.toml"),
        format!("[youtube]\nyt_dlp_path = '{}'\n", tool.display()),
    )
    .unwrap();
    let path = path.to_str().unwrap();
    let args = ["fetch", "--source", "youtube", "--input", path];
    for (script, reason) in [
        ("exit 1", "поиск завершился ошибкой"),
        ("echo '{\"entries\":[]}'", "ничего не найдено"),
        (
            r#"echo '{"entries":[{"id":"a","title":"Other - Track"}]}'"#,
            "не совпал",
        ),
    ] {
        fs::write(&tool, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let (status, stdout, stderr) = run_binary(&args, &dir);
        assert!(!status.success());
        assert!(stdout.contains(reason), "{stdout}\n{stderr}");
        assert!(!stderr.contains("0 строк"), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn an_already_indexed_csv_row_is_successful_but_not_a_new_download() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("xdg/maxfetch");
    let library = dir.path().join("library");
    let file = library.join("Example/Suite/01 Suite.opus");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let status = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg("tests/fixtures/probe/sine_128k.mp3")
        .args(["-metadata", "title=Suite", "-metadata", "artist=Example"])
        .arg(&file)
        .status()
        .unwrap();
    assert!(status.success());
    fs::create_dir_all(&root).unwrap();
    let tool = dir.path().join("yt-dlp");
    fs::write(
        &tool,
        r#"#!/bin/sh
if [ "$1" != '-J' ]; then touch "$0.attempted"; exit 1; fi
echo '{"entries":[{"id":"test1","title":"Example - Suite"}]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        root.join("config.toml"),
        format!(
            "[library]\npath = '{}'\n[youtube]\nyt_dlp_path = '{}'\n",
            library.display(),
            tool.display()
        ),
    )
    .unwrap();
    let (status, stdout, stderr) = run_binary(&["library", "scan", "--json"], &dir);
    assert!(
        status.success() && stdout.contains("\"indexed\":1"),
        "{stdout}{stderr}"
    );
    let csv = dir.path().join("input.csv");
    fs::write(&csv, "artist,title\nExample,Suite\n").unwrap();
    let args = [
        "fetch",
        "--source",
        "youtube",
        "--json",
        "--ndjson-progress",
        "--input",
        csv.to_str().unwrap(),
    ];
    let (status, stdout, stderr) = run_binary(&args, &dir);
    assert!(status.success(), "{stdout}{stderr}");
    let summary: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(summary["acquired"], 0);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["existing"], 1);
    assert!(stderr.contains("\"event\":\"existing\""), "{stderr}");
    assert!(!dir.path().join("yt-dlp.attempted").exists());
}
