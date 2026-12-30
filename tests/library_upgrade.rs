use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use maxfetch::model::{Container, Quality, SourceId};
use maxfetch::tags::{TagMeta, read_tags, write_tags};
use serde_json::Value;

struct Collection {
    home: tempfile::TempDir,
    root: PathBuf,
    masters: PathBuf,
    old: PathBuf,
}

fn audio(path: &Path, fixture: &str, title: &str, code: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(Path::new("tests/fixtures/probe").join(fixture), path).unwrap();
    let container = Container::from_ext(path.extension().unwrap().to_str().unwrap()).unwrap();
    let mp3 = container == Container::Mp3;
    let meta = TagMeta {
        title: title.into(),
        artist: "Автор".into(),
        album: Some(if mp3 { "(☆▽☆)" } else { "Reissue" }.into()),
        track_no: Some(if mp3 { 7 } else { 2 }),
        year: Some(2020),
        isrc: Some(code.into()),
        quality: Quality {
            container,
            lossless: container.is_lossless(),
            ..Quality::default()
        },
        source: SourceId::Bandcamp,
        acquired_at: String::new(),
        quality_comment: String::new(),
    };
    write_tags(path, &meta).unwrap();
}

impl Collection {
    fn new() -> Self {
        Self::with_original(|_| {})
    }

    fn with_original(edit: impl FnOnce(&Path)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("music");
        let masters = home.path().join("masters");
        let old = root.join("Мой альбом/07 - звезда.mp3");
        audio(&old, "sine_128k.mp3", "Звезда", "USABC1200001");
        edit(&old);
        audio(
            &masters.join("original.flac"),
            "sine_44100_s16.flac",
            "Звезда",
            "US-ABC-12-00001",
        );
        let c = Self {
            home,
            root,
            masters,
            old,
        };
        assert_eq!(c.json("scan", &[])["indexed"], 1);
        c
    }

    fn run(&self, action: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_maxfetch"));
        cmd.env("XDG_CONFIG_HOME", self.home.path())
            .env("XDG_DATA_HOME", self.home.path())
            .env("XDG_CACHE_HOME", self.home.path())
            .args(["--json", "--library"])
            .arg(&self.root)
            .args(["library", action]);
        if action == "upgrade" {
            cmd.arg("--from").arg(&self.masters);
        }
        cmd.args(args).output().unwrap()
    }

    fn json(&self, action: &str, args: &[&str]) -> Value {
        let out = self.run(action, args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

#[test]
fn upgrade_defaults_to_preview_and_preserves_manual_tags_and_track_id() {
    let c = Collection::new();
    let original = fs::read(&c.old).unwrap();
    let before = c.json("list", &[]);
    for args in [&[][..], &["--dry-run", "--apply"]] {
        let plan = c.json("upgrade", args);
        assert_eq!(plan["available"], 1);
        assert_eq!(plan["applied"], 0);
        assert_eq!(plan["items"][0]["source"], "local");
        assert_eq!(fs::read(&c.old).unwrap(), original);
        assert_eq!(c.json("list", &[]), before);
        assert!(!c.root.join(".backup").exists());
    }
    let result = c.json("upgrade", &["--apply", "--lossless-only"]);
    assert_eq!(result["applied"], 1);
    let backup = c.root.join(".backup/Мой альбом/07 - звезда.mp3");
    assert_eq!(fs::read(backup).unwrap(), original);
    assert!(!c.old.exists());
    let new_path = c.old.with_extension("flac");
    let meta = read_tags(&new_path).unwrap();
    assert_eq!(meta.album.as_deref(), Some("(☆▽☆)"));
    assert_eq!(meta.track_no, Some(7));
    assert!(!meta.quality_comment.contains("source=lossy"));
    assert_eq!(c.json("scan", &[])["indexed"], 0);
    let after = c.json("list", &[]);
    assert_eq!(after.as_array().unwrap().len(), 1);
    assert_eq!(after[0]["id"], before[0]["id"]);
    assert_eq!(after[0]["path"], new_path.to_str().unwrap());
    assert_eq!(after[0]["quality"]["container"], "flac");
    assert_eq!(c.json("upgrade", &["--apply"])["applied"], 0);
}

#[test]
fn upgrade_keep_marks_only_the_original_as_duplicate() {
    let c = Collection::new();
    let report = c.json("upgrade", &["--apply", "--original", "keep"]);
    assert_eq!(report["applied"], 1);
    assert!(c.old.exists());
    let rows = c.json("list", &[]);
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let old = rows
        .iter()
        .find(|r| r["quality"]["lossless"] == false)
        .unwrap();
    let new = rows
        .iter()
        .find(|r| r["quality"]["lossless"] == true)
        .unwrap();
    assert_eq!(old["duplicate_of"], new["id"]);
    assert!(new["duplicate_of"].is_null());
    assert_eq!(c.json("upgrade", &["--lossy-only"])["checked"], 0);
}

#[test]
fn upgrade_delete_requires_both_apply_and_yes() {
    let c = Collection::new();
    let args = ["--original", "delete", "--apply"];
    assert!(!c.run("upgrade", &args).status.success());
    assert!(c.old.exists());
    let args = ["--original", "delete", "--yes"];
    assert_eq!(c.json("upgrade", &args)["applied"], 0);
    assert!(c.old.exists());
    let args = ["--original", "delete", "--apply", "--yes"];
    assert_eq!(c.json("upgrade", &args)["applied"], 1);
    assert!(!c.old.exists());
    assert!(!c.root.join(".backup").exists());
    assert!(c.old.with_extension("flac").exists());
}

#[test]
fn upgrade_rejects_other_versions_conflicting_codes_and_unknown_paths() {
    let c = Collection::new();
    let file = c.masters.join("original.flac");
    for (title, isrc) in [
        ("Звезда (Live)", "USABC1200001"),
        ("Звезда", "USABC1200002"),
    ] {
        audio(&file, "sine_44100_s16.flac", title, isrc);
        assert_eq!(c.json("upgrade", &["--apply"])["available"], 0);
        assert!(c.old.exists());
    }
    audio(&file, "sine_44100_s16.flac", "Звезда", "USABC1200001");
    let other = c.old.with_extension("flac");
    fs::write(&other, b"unrelated").unwrap();
    assert!(!c.run("upgrade", &["--apply"]).status.success());
    assert_eq!(fs::read(&other).unwrap(), b"unrelated");
    assert!(c.old.exists());
}

#[test]
fn upgrade_filters_before_limit_and_resumes_without_rechecking() {
    let c = Collection::new();
    let args = ["--artist", "другой", "--limit", "1"];
    assert_eq!(c.json("upgrade", &args)["checked"], 0);
    let args = ["--artist", "автор", "--album", "(☆▽☆)", "--resume"];
    assert_eq!(c.json("upgrade", &args)["checked"], 1);
    assert_eq!(c.json("upgrade", &args)["checked"], 0);
    let args = ["--apply", "--resume"];
    assert_eq!(c.json("upgrade", &args)["applied"], 1);
}

#[test]
fn upgrade_does_not_clobber_existing_backup_or_cross_library_boundaries() {
    let c = Collection::new();
    let original = fs::read(&c.old).unwrap();
    let backup = c.root.join(".backup/Мой альбом/07 - звезда.mp3");
    fs::create_dir_all(backup.parent().unwrap()).unwrap();
    fs::write(&backup, b"other recording").unwrap();
    let out = c.run("upgrade", &["--apply"]);
    assert!(!out.status.success());
    assert_eq!(fs::read(&backup).unwrap(), b"other recording");
    assert_eq!(fs::read(&c.old).unwrap(), original);
    assert!(!c.old.with_extension("flac").exists());
    fs::remove_file(backup).unwrap();
    let args = ["--library", c.masters.to_str().unwrap(), "--apply"];
    assert_eq!(c.json("upgrade", &args)["checked"], 0);
    assert_eq!(fs::read(&c.old).unwrap(), original);
}

#[test]
fn upgrade_resume_rechecks_a_newly_available_recording() {
    let c = Collection::new();
    let path = c.masters.join("original.flac");
    fs::remove_file(&path).unwrap();
    assert_eq!(c.json("upgrade", &["--resume"])["available"], 0);
    assert_eq!(c.json("upgrade", &["--resume"])["skipped"], 1);
    audio(&path, "sine_44100_s16.flac", "Звезда", "USABC1200001");
    assert_eq!(c.json("upgrade", &["--resume"])["available"], 1);
}

#[test]
fn upgrade_lossless_resolution_requires_opt_in_and_respects_lossy_filter() {
    let c = Collection::new();
    assert_eq!(c.json("upgrade", &["--apply"])["applied"], 1);
    audio(
        &c.masters.join("original.flac"),
        "sine_48000_s24.flac",
        "Звезда",
        "USABC1200001",
    );
    assert_eq!(c.json("upgrade", &[])["checked"], 0);
    let args = ["--hi-res", "--lossy-only"];
    assert_eq!(c.json("upgrade", &args)["checked"], 0);
    let args = ["--hi-res", "--apply", "--original", "keep"];
    assert_eq!(c.json("upgrade", &args)["applied"], 1);
    let replacement = c.old.with_extension("upgrade.flac");
    assert!(c.old.with_extension("flac").exists());
    let audio = maxfetch::probe::probe(&replacement).unwrap();
    assert_eq!(audio.bit_depth, Some(24));
    assert_eq!(audio.sample_rate, Some(48000));
    assert_eq!(c.json("upgrade", &["--hi-res"])["available"], 0);
}

#[cfg(unix)]
#[test]
fn upgrade_does_not_write_through_a_redirected_backup_directory() {
    let c = Collection::new();
    let external = c.home.path().join("outside");
    fs::create_dir(&external).unwrap();
    std::os::unix::fs::symlink(&external, c.root.join(".backup")).unwrap();
    assert!(!c.run("upgrade", &["--apply"]).status.success());
    assert!(c.old.exists());
    assert!(!c.old.with_extension("flac").exists());
    assert_eq!(fs::read_dir(external).unwrap().count(), 0);
}

#[test]
fn upgrade_preserves_cover_and_personal_comment_across_containers() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use lofty::config::WriteOptions;
    use lofty::file::TaggedFileExt;
    use lofty::picture::{Picture, PictureType};
    use lofty::tag::{ItemKey, TagExt};

    let png = STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNIKf8MAAMRAc/6MRcFAAAAAElFTkSuQmCC")
        .unwrap();
    let comment = "Мой комментарий (☆▽☆)";
    let c = Collection::with_original(|path| {
        let mut picture = Picture::from_reader(&mut png.as_slice()).unwrap();
        picture.set_pic_type(PictureType::CoverFront);
        let mut file = lofty::read_from_path(path).unwrap();
        let tag = file.primary_tag_mut().unwrap();
        tag.push_picture(picture);
        tag.insert_text(ItemKey::Comment, comment.into());
        tag.save_to_path(path, WriteOptions::new()).unwrap();
    });
    let original = fs::read(&c.old).unwrap();
    assert_eq!(c.json("upgrade", &["--apply"])["applied"], 1);
    let new = lofty::read_from_path(c.old.with_extension("flac")).unwrap();
    let tag = new.primary_tag().unwrap();
    assert_eq!(tag.get_string(ItemKey::Comment), Some(comment));
    assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
    assert_eq!(tag.pictures()[0].data(), png);
    let saved = c.root.join(".backup/Мой альбом/07 - звезда.mp3");
    assert_eq!(fs::read(saved).unwrap(), original);
}
