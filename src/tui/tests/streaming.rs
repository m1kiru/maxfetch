use super::*;

struct Catalog(SourceId);

#[async_trait]
impl Source for Catalog {
    fn id(&self) -> SourceId {
        self.0
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            metadata_only: false,
            lossless: true,
            needs_auth: false,
        }
    }

    fn auth_state(&self) -> AuthState {
        if self.0 == SourceId::Tidal {
            AuthState::Missing
        } else {
            AuthState::NotNeeded
        }
    }

    async fn search(&self, _: &Query) -> anyhow::Result<Vec<Release>> {
        unreachable!()
    }

    async fn search_observed(
        &self,
        _: &Query,
        observer: &dyn SearchObserver,
    ) -> anyhow::Result<Vec<Release>> {
        match self.0 {
            SourceId::Bandcamp => {
                let mut first = release("alpha");
                first.source = self.0;
                Ok(vec![first])
            }
            SourceId::Soulseek => {
                tokio::task::yield_now().await;
                observer.on_partial(&[group("draft")]);
                observer.on_partial(&[group("beta"), group("draft")]);
                Ok(vec![release("beta")])
            }
            SourceId::Jamendo => Ok(Vec::new()),
            SourceId::Qobuz => {
                let mut draft = group("temporary");
                draft.primary.source = self.0;
                observer.on_partial(&[draft]);
                std::future::pending().await
            }
            SourceId::Deezer => anyhow::bail!("private server reply"),
            SourceId::Archive => Err(crate::sources::archive::status_error(429, "поиск")),
            SourceId::Spotify => anyhow::bail!("Spotify: плейлист вернул статус 401"),
            SourceId::Youtube => {
                let error = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
                Err(anyhow!(error).context("private server reply"))
            }
            SourceId::Telegram => anyhow::bail!("операция не поддерживается"),
            _ => unreachable!(),
        }
    }

    async fn resolve(&self, q: &Query) -> anyhow::Result<Vec<Release>> {
        use crate::sources::QueryItem;
        let mut track = release("linked");
        track.source = self.0;
        track.source_item_id = match &q.items[..] {
            [QueryItem::Track { source, id }] if *source == self.0 => id.clone(),
            [] if self.0 == SourceId::Bandcamp => q.url.clone().unwrap(),
            _ => anyhow::bail!("wrong catalogue"),
        };
        Ok(vec![track])
    }

    async fn candidates(&self, _: &Release) -> anyhow::Result<Vec<Candidate>> {
        unreachable!()
    }

    async fn download(&self, _: &Candidate, _: &Path, _: &dyn ProgressSink) -> anyhow::Result<()> {
        unreachable!()
    }
}

pub(super) fn catalogs() -> Pipeline {
    let mut cfg = Config::default();
    cfg.sources.enabled.clear();
    cfg.download.timeout_sec = 1;
    let ids = [
        SourceId::Bandcamp,
        SourceId::Soulseek,
        SourceId::Jamendo,
        SourceId::Qobuz,
        SourceId::Tidal,
        SourceId::Deezer,
    ];
    let sources = ids
        .into_iter()
        .map(|id| Box::new(Catalog(id)) as Box<dyn Source>)
        .collect();
    Pipeline::new(cfg, Db::open_in_memory().unwrap(), sources)
}

#[derive(Default)]
struct Snapshots(std::sync::Mutex<Vec<Vec<String>>>);

impl SearchObserver for Snapshots {
    fn on_partial(&self, groups: &[ReleaseGroup]) {
        let titles = groups.iter().map(|g| g.primary.title.clone()).collect();
        self.0.lock().unwrap().push(titles);
    }
}

#[tokio::test]
async fn streaming_replaces_only_its_own_results() {
    let observer = Snapshots::default();
    let query = Query {
        text: Some("song".into()),
        ..Query::default()
    };
    let groups = catalogs().search_observed(&query, &observer).await.unwrap();
    assert_eq!(groups.len(), 2);
    let snapshots = observer.0.into_inner().unwrap();
    let combined = ["alpha", "beta", "draft", "temporary"];
    assert!(snapshots.iter().any(|s| s == &combined));
    assert_eq!(snapshots.last().unwrap(), &["alpha", "beta"]);
}

#[tokio::test]
async fn only_runnable_sources_finish_once_and_old_reports_are_ignored() {
    let mut worker = worker::start_with(|| Ok(catalogs())).unwrap();
    let mut app = App::new(Config::default());
    app.config.sources.enabled.clear();
    app.query = "song".into();
    apply_action(&mut app, &worker, Action::Search);
    let id = app.search_job.unwrap();
    let mut completed = 0;
    while app.search_job.is_some() {
        let event = tokio::time::timeout(Duration::from_secs(5), worker.events.recv())
            .await
            .unwrap()
            .unwrap();
        app.apply_worker_event(event);
        if let Some(progress) = &app.search_progress {
            assert_eq!(progress.len(), 5);
            let done = progress
                .iter()
                .filter(|p| !matches!(p.state, SearchState::Waiting(_)))
                .count();
            assert!(done >= completed);
            completed = done;
        }
    }
    assert_eq!(completed, 5);
    let report = app.search_progress.clone().unwrap();
    let status = |id| report.iter().find(|p| p.source == id).unwrap();
    assert_eq!(status(SourceId::Jamendo).records, 0);
    assert_eq!(status(SourceId::Soulseek).records, 1);
    let timeout = status(SourceId::Qobuz);
    assert!(matches!(timeout.state, SearchState::Timeout(_)));
    assert_eq!(timeout.records, 0, "the rejected draft no longer counts");
    let failed = status(SourceId::Deezer);
    assert!(matches!(failed.state, SearchState::Failed(_)));
    assert!(app.log.iter().any(|line| line.message.contains("qobuz")));
    assert!(!app.log.iter().any(|line| line.message.contains("private")));
    app.search_job = Some(id + 1);
    app.apply_worker_event(WorkerEvent::SearchProgress(id, Vec::new()));
    assert_eq!(app.search_progress.as_ref(), Some(&report));
}

#[tokio::test]
async fn direct_links_only_contact_their_owner_and_count_one_source() {
    let mut worker = worker::start_with(|| Ok(catalogs())).unwrap();
    let mut app = App::new(Config::default());
    app.config.sources.enabled.clear();
    let page = "https://nightwave.bandcamp.com/track/neon";
    let qobuz = "https://play.qobuz.com/track/987654?ref=share";
    let deezer = "https://www.deezer.com/fr/track/654321";
    for (input, source, id) in [
        (page, SourceId::Bandcamp, page),
        (qobuz, SourceId::Qobuz, "987654"),
        (deezer, SourceId::Deezer, "654321"),
    ] {
        app.query = format!("  {input}  ");
        apply_action(&mut app, &worker, Action::Search);
        settle(&mut app, &mut worker).await;
        let progress = app.search_progress.as_ref().unwrap();
        assert_eq!(progress.len(), 1, "{input}");
        assert_eq!(progress[0].source, source);
        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.groups[0].primary.source_item_id, id);
    }
}

#[test]
fn rejected_links_keep_the_previous_results_and_do_not_queue_work() {
    for link in [
        "https://www.youtube.com.invalid/watch?v=abc",
        "https://open.spotify.com/artist/abcd",
        "https://open.spotify.com/track/",
        "https://www.deezer.com/track/123",
    ] {
        let mut app = App::new(Config::default());
        app.groups.push(group("previous"));
        app.marked.insert(0);
        app.query = link.into();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.screen, Screen::Search, "{link}");
        assert!(app.pending.is_empty());
        assert!(app.editing);
        assert_eq!(app.query, link);
        assert_eq!(app.groups[0].primary.title, "previous");
        assert!(app.marked.contains(&0));
        let message = render_text(&app);
        assert!(message.contains("ссылк") || message.contains("отключ"));
    }
}

#[tokio::test]
async fn unavailable_link_reports_its_source_before_any_progress() {
    let pipeline = catalogs();
    let observer = Snapshots::default();
    let query = Query::from_input("https://tidal.com/track/123");
    let err = pipeline
        .search_observed(&query, &observer)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("нет авторизации"));
    assert!(observer.0.lock().unwrap().is_empty());

    let mut app = App::new(Config::default());
    app.config.sources.enabled.clear();
    app.set_statuses(pipeline.source_statuses());
    app.query = "https://tidal.com/track/123".into();
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .unwrap();
    let text = render_rows(&app, 40, 12).join("\n");
    assert!(text.contains("нет авторизации"), "{text}");
    assert!(app.pending.is_empty());
}

async fn search_sources(ids: &[SourceId]) -> App {
    let sources: Vec<Box<dyn Source>> = ids
        .iter()
        .map(|&id| Box::new(Catalog(id)) as Box<dyn Source>)
        .collect();
    let mut cfg = Config::default();
    cfg.sources.enabled.clear();
    let mut app = App::new(cfg.clone());
    let mut worker = worker::start_with(move || {
        Ok(Pipeline::new(cfg, Db::open_in_memory().unwrap(), sources))
    })
    .unwrap();
    app.screen = Screen::Results;
    app.query = "Intro".into();
    apply_action(&mut app, &worker, Action::Search);
    while app.search_job.is_some() {
        let event = tokio::time::timeout(Duration::from_secs(5), worker.events.recv())
            .await
            .unwrap()
            .unwrap();
        app.apply_worker_event(event);
    }
    app
}

#[tokio::test]
async fn mixed_search_keeps_results_and_journals_each_safe_diagnosis_once() {
    let app = search_sources(&[
        SourceId::Bandcamp,
        SourceId::Archive,
        SourceId::Youtube,
        SourceId::Spotify,
        SourceId::Telegram,
    ])
    .await;
    let wide = render_rows(&app, 120, 32).join("\n");
    assert!(wide.contains("alpha"));
    for (id, category) in [
        ("archive", "лимит"),
        ("youtube", "сеть"),
        ("spotify", "вход"),
        ("telegram", "не поддерж"),
    ] {
        let mut rows = app.log.iter().filter(|line| {
            let message = &line.message;
            line.level == "источник" && message.contains(id) && message.contains(category)
        });
        assert!(rows.next().is_some(), "{id}: {category}\n{wide}");
        assert!(rows.next().is_none());
        assert!(wide.lines().any(|s| s.contains(id) && s.contains(category)));
    }
    assert!(!app.log.iter().any(|line| line.message.contains("private")));
}

#[tokio::test]
async fn compact_search_shows_the_source_and_reason_even_without_results() {
    let app = search_sources(&[SourceId::Archive]).await;
    let compact = render_rows(&app, 40, 12).join("\n");
    assert!(compact.contains("archive"), "{compact}");
    assert!(compact.contains("лимит"), "{compact}");
    assert!(!compact.contains("Уточните запрос"));
    let app = search_sources(&[SourceId::Jamendo, SourceId::Archive]).await;
    let mixed = render_rows(&app, 80, 24).join("\n");
    assert!(mixed.contains("Часть источников"), "{mixed}");
    assert!(!mixed.contains("Все источники"));
}
