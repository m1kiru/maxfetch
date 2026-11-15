use std::time::Duration;

use maxfetch::config::SpotifyCredentials;
use maxfetch::sources::spotify::{PlaylistItem, SpotifyMode, SpotifySource};
use maxfetch::sources::{AuthState, Source};

fn fixture() -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/spotify/playlist_items.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn user_creds() -> SpotifyCredentials {
    SpotifyCredentials {
        client_id: "id".into(),
        client_secret: "s".into(),
        refresh_token: "r".into(),
    }
}

#[test]
fn null_entries_are_dropped_and_fields_are_mapped() {
    let items = SpotifySource::parse_playlist_items(&fixture()).unwrap();
    assert_eq!(items.len(), 1);
    let PlaylistItem {
        track_id,
        title,
        artist,
        album,
        duration_ms,
        isrc,
    } = items[0].clone();
    assert_eq!(track_id, "4cOdK2wGLETKBW3PvgPWqT");
    assert_eq!(title, "Get Lucky");
    assert_eq!(artist, "Daft Punk");
    assert_eq!(album.as_deref(), Some("Random Access Memories"));
    assert_eq!(duration_ms, Some(369000));
    assert_eq!(isrc.as_deref(), Some("USQX91300888"));
}

#[tokio::test]
async fn a_playlist_reads_through_a_mock_api() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let handle = std::thread::spawn(move || {
        let req = server.recv().unwrap();
        assert!(
            req.url()
                .contains("/v1/playlists/37i9dQZF1DXcBWIGoYBM5M/items")
        );
        assert!(req.url().contains("limit=100"));
        req.respond(tiny_http::Response::from_string(fixture()))
            .unwrap();
    });
    let src = SpotifySource::with_api_base(
        user_creds(),
        format!("http://127.0.0.1:{port}"),
        "access-token",
    );
    assert_eq!(src.mode(), SpotifyMode::User);
    let releases = src
        .playlist_releases("37i9dQZF1DXcBWIGoYBM5M")
        .await
        .unwrap();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].source_item_id, "4cOdK2wGLETKBW3PvgPWqT");
    assert_eq!(releases[0].isrc.as_deref(), Some("USQX91300888"));
    handle.join().unwrap();
}

#[tokio::test]
async fn a_playlist_without_a_user_token_reports_the_hint() {
    let src = SpotifySource::with_credentials(SpotifyCredentials {
        client_id: "id".into(),
        client_secret: "s".into(),
        refresh_token: String::new(),
    });
    assert_eq!(src.mode(), SpotifyMode::ClientCredentials);
    let err = src.fetch_playlist("any").await.unwrap_err();
    assert!(format!("{err}").contains("нужна повторная авторизация"));
    // Hybrid `auth_state()` (WD4): the client pair is present, so the source
    // is authorized for search and metadata; only the playlist path refuses.
    assert_eq!(src.auth_state(), AuthState::Ok);
}

#[tokio::test]
async fn an_unreachable_api_fails_fast_instead_of_hanging() {
    let src =
        SpotifySource::with_api_base(user_creds(), "http://127.0.0.1:1".into(), "access-token");
    let start = std::time::Instant::now();
    let err = src.fetch_playlist("any").await.unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(format!("{err}").contains("Spotify"));
}
