use super::*;
use crate::tags::{TagMeta, write_tags};
use std::fs;

fn recording(root: &Path, name: &str, container: Container) {
    fs::create_dir_all(root).unwrap();
    let path = root.join(format!("{name}.{}", container.as_str()));
    let fixture = if container == Container::Mp3 {
        "sine_128k.mp3"
    } else {
        "sine_44100_s16.flac"
    };
    fs::copy(Path::new("tests/fixtures/probe").join(fixture), &path).unwrap();
    let meta = TagMeta {
        title: name.into(),
        artist: "Автор".into(),
        album: Some("Зима".into()),
        track_no: Some(1),
        year: None,
        isrc: None,
        quality: Quality {
            container,
            lossless: container.is_lossless(),
            ..Quality::default()
        },
        source: SourceId::Bandcamp,
        acquired_at: String::new(),
        quality_comment: String::new(),
    };
    write_tags(&path, &meta).unwrap();
}

struct Library {
    app: App,
    worker: WorkerHandle,
    root: PathBuf,
    masters: PathBuf,
    _home: tempfile::TempDir,
}

impl Library {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("music");
        let masters = home.path().join("masters");
        for title in ["Один", "Два"] {
            recording(&root, title, Container::Mp3);
            recording(&masters, title, Container::Flac);
        }
        let mut config = Config::default();
        config.library.path = root.clone();
        config.library.upgrade_from = Some(masters.clone());
        let db = Db::open(&home.path().join("state.db")).unwrap();
        let mut app = App::new(config.clone());
        app.screen = Screen::Downloads;
        let worker = worker::start_with(move || Ok(Pipeline::new(config, db, vec![]))).unwrap();
        Self {
            app,
            worker,
            root,
            masters,
            _home: home,
        }
    }

    fn press(&mut self, code: KeyCode) {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        step(&mut self.app, &self.worker, UiEvent::Key(key)).unwrap();
    }

    async fn wait(&mut self, text: &str) {
        let wait = async {
            while !render_text(&self.app).contains(text) {
                let event = self.worker.events.recv().await.unwrap();
                step(&mut self.app, &self.worker, UiEvent::Worker(Some(event))).unwrap();
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .is_err()
        {
            panic!("{text}: {}", render_text(&self.app));
        }
    }

    async fn preview(&mut self) {
        self.press(KeyCode::Tab);
        assert_eq!(self.app.screen.title(), "Библиотека");
        self.wait("Индекс пуст").await;
        self.press(KeyCode::Char('s'));
        self.wait("Один").await;
        self.press(KeyCode::Char(' '));
        self.press(KeyCode::Down);
        self.press(KeyCode::Char('u'));
        self.wait("FLAC").await;
    }
}

#[tokio::test]
async fn library_upgrade_requires_confirmation_and_keeps_marks_across_resizes() {
    let mut lib = Library::new();
    lib.preview().await;
    for (width, height) in [(120, 30), (80, 24), (40, 12)] {
        let rows = render_rows(&lib.app, width, height);
        let marked = rows.iter().find(|r| r.contains("[x]")).unwrap();
        assert!(marked.contains("FLAC"), "{marked}");
        let selected = rows.iter().find(|r| r.contains('>')).unwrap();
        assert!(!selected.contains("[x]"));
    }
    let old = if render_text(&lib.app).contains("[x] Автор · Один") {
        "Один.mp3"
    } else {
        "Два.mp3"
    };
    lib.press(KeyCode::Char('a'));
    lib.wait(".backup").await;
    lib.press(KeyCode::Esc);
    assert!(lib.root.join(old).exists());
    lib.press(KeyCode::Char('a'));
    lib.press(KeyCode::Char('y'));
    lib.wait("Применено: 1").await;
    assert!(lib.root.join(".backup").join(old).exists());
    assert!(!lib.root.join(old).exists());
    assert!(lib.root.join(old).with_extension("flac").exists());
    assert!(lib.masters.join("Один.flac").exists());
    assert!(lib.masters.join("Два.flac").exists());
}

#[tokio::test]
async fn library_upgrade_rejects_a_changed_offer_after_preview() {
    let mut lib = Library::new();
    lib.preview().await;
    fs::remove_dir_all(&lib.masters).unwrap();
    fs::create_dir(&lib.masters).unwrap();
    lib.press(KeyCode::Char('a'));
    lib.press(KeyCode::Char('y'));
    lib.wait("план изменился").await;
    for name in ["Один.mp3", "Два.mp3"] {
        assert!(lib.root.join(name).exists());
    }
}

#[tokio::test]
async fn library_upgrade_delete_needs_a_separate_confirmation() {
    let mut lib = Library::new();
    lib.preview().await;
    lib.press(KeyCode::Char('o'));
    lib.press(KeyCode::Char('o'));
    lib.press(KeyCode::Char('a'));
    lib.wait("удалить оригинал").await;
    lib.press(KeyCode::Char('y'));
    lib.wait("Замена отменена").await;
    assert!(lib.root.join("Один.mp3").exists());
    assert!(lib.root.join("Два.mp3").exists());
    lib.press(KeyCode::Char('a'));
    lib.press(KeyCode::Char('D'));
    lib.wait("Применено: 1").await;
    assert!(!lib.root.join(".backup").exists());
    assert_ne!(
        lib.root.join("Один.mp3").exists(),
        lib.root.join("Два.mp3").exists()
    );
}
