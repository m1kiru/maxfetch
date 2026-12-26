use super::*;
use crate::queue::tests::http::{AUDIO, CUT, Server, TAG, reply};
use crate::sources::Query;

struct Catalog(Candidate);

#[async_trait]
impl Source for Catalog {
    fn id(&self) -> SourceId {
        SourceId::Jamendo
    }

    fn capabilities(&self) -> Capabilities {
        Flaky::new().capabilities()
    }

    fn auth_state(&self) -> AuthState {
        AuthState::NotNeeded
    }

    async fn search(&self, _: &Query) -> Result<Vec<Release>> {
        unreachable!()
    }

    async fn resolve(&self, _: &Query) -> Result<Vec<Release>> {
        unreachable!()
    }

    fn supports_cross_source_lookup(&self) -> bool {
        true
    }

    async fn candidates(&self, release: &Release) -> Result<Vec<Candidate>> {
        let mut file = self.0.clone();
        file.release.title.clone_from(&release.title);
        if let Locator::Jamendo { track_id, .. } = &mut file.locator {
            track_id.clone_from(&release.title);
        }
        Ok(vec![file])
    }

    async fn http_request(&self, file: &Candidate) -> Result<Option<reqwest::RequestBuilder>> {
        let Locator::Jamendo { url, .. } = &file.locator else {
            unreachable!()
        };
        Ok(Some(reqwest::Client::new().get(url)))
    }
}

fn queue(server: &Server) -> Harness {
    let mut config = Config::default();
    config.library.path = server.root.path().into();
    config.sources.enabled = vec![SourceId::Jamendo.as_str().into()];
    let path = server.root.path().join("state.db");
    let catalog = Catalog(server.candidate("test-private-url"));
    Harness::with_source(
        config,
        &path,
        Box::new(catalog),
        mpsc::unbounded_channel().1,
    )
}

#[tokio::test]
async fn cancelling_one_transfer_keeps_the_other_paused_prefix() {
    let server = Server::new().await;
    let mut h = queue(&server);
    h.add(&["A"]);
    let (mut a, _) = server.request().await;
    reply(&mut a, 200, TAG, 0, &AUDIO[..CUT]).await;
    h.until(|app| app.downloads[0].transferred == CUT as u64)
        .await;
    h.add(&["B"]);
    let (mut b, _) = server.request().await;
    reply(&mut b, 200, TAG, 0, &AUDIO[..2 * CUT]).await;
    h.until(|app| app.downloads[1].transferred == (2 * CUT) as u64)
        .await;
    h.key(1, 'p');
    h.until(|app| app.downloads[1].state == "пауза").await;
    assert_eq!(server.parts().len(), 2);
    h.key(0, 'x');
    h.until(|app| app.downloads[0].state == CANCELLED).await;
    let parts = server.parts();
    assert_eq!(parts.len(), 1);
    assert_eq!(std::fs::read(&parts[0]).unwrap(), AUDIO[..2 * CUT]);
    h.key(1, 'p');
    let (mut resumed, request) = server.request().await;
    assert!(request.contains("range: bytes=8192-"));
    reply(&mut resumed, 206, TAG, 2 * CUT, &AUDIO[2 * CUT..]).await;
    h.until(|app| app.downloads[1].state == "готово").await;
    assert!(server.parts().is_empty());
}

#[tokio::test]
async fn resumed_bytes_are_visible_but_not_counted_as_new_traffic() {
    let server = Server::new().await;
    let mut h = queue(&server);
    h.add(&["A"]);
    let (mut first, _) = server.request().await;
    reply(&mut first, 200, TAG, 0, &AUDIO[..CUT]).await;
    h.until(|app| app.downloads[0].transferred == CUT as u64)
        .await;
    h.key(0, 'p');
    h.until(|app| app.downloads[0].state == "пауза").await;
    h.key(0, 'p');
    let (mut next, request) = server.request().await;
    assert!(request.contains("range: bytes=4096-"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    reply(&mut next, 206, TAG, CUT, &[]).await;
    h.until(|app| app.downloads[0].transferred == CUT as u64)
        .await;
    assert_eq!(h.app.downloads[0].speed, None);
    let screen = render_rows(&h.app, 40, 12).join("\n");
    assert!(screen.contains("докачка с 4.0 КиБ"), "{screen}");
    assert!(screen.contains("17%"), "{screen}");
    h.key(0, 'p');
    h.until(|app| app.downloads[0].state == "пауза").await;
    h.key(0, 'p');
    let (mut full, request) = server.request().await;
    assert!(request.contains("range: bytes=4096-"));
    reply(&mut full, 200, "\"v2\"", 0, &AUDIO[..2 * CUT]).await;
    h.until(|app| app.downloads[0].transferred == (2 * CUT) as u64)
        .await;
    let screen = render_rows(&h.app, 40, 12).join("\n");
    assert!(screen.contains("с нуля: файл изменился"), "{screen}");
    h.key(0, 'x');
    h.until(|app| app.downloads[0].state == CANCELLED).await;
    assert!(server.parts().is_empty());
}
