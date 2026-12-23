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
            _ => unreachable!(),
        }
    }

    async fn resolve(&self, _: &Query) -> anyhow::Result<Vec<Release>> {
        unreachable!()
    }

    async fn candidates(&self, _: &Release) -> anyhow::Result<Vec<Candidate>> {
        unreachable!()
    }

    async fn download(&self, _: &Candidate, _: &Path, _: &dyn ProgressSink) -> anyhow::Result<()> {
        unreachable!()
    }
}

fn catalogs() -> Pipeline {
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
