//! Album containers on the search screen: the hits a search already returns
//! name their albums, so the album can be listed as one expandable group
//! without a second request. These tests are offline: the API seam is faked.

use std::sync::Arc;

use maxfetch::matching::{GroupKind, ReleaseGroup};
use maxfetch::model::SourceId;
use maxfetch::sources::spotify::{SpotifyApi, SpotifySource};
use maxfetch::sources::{Query, Source};

/// Answers every search with the same records; the metadata calls must never
/// be reached by a search test.
#[derive(Debug)]
struct SearchHits(Vec<serde_json::Value>);

impl SpotifyApi for SearchHits {
    fn search_tracks(&self, _query: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        Ok(self.0.clone())
    }

    fn track(&self, _id: &str) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("поиск не должен запрашивать отдельный трек")
    }

    fn album(&self, _id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("поиск не должен запрашивать альбом")
    }

    fn playlist_items(&self, _id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        anyhow::bail!("поиск не должен запрашивать плейлист")
    }
}

fn source(hits: Vec<serde_json::Value>) -> SpotifySource {
    SpotifySource::new(Arc::new(SearchHits(hits)), "id".into(), "secret".into())
}

fn query() -> Query {
    Query {
        text: Some("daft punk".into()),
        url: None,
        items: Vec::new(),
        isrc: None,
    }
}

/// One search hit: a track that names its album, optionally with the album id.
fn hit(album_id: Option<&str>) -> serde_json::Value {
    let album = match album_id {
        Some(id) => serde_json::json!({
            "id": id,
            "name": "Random Access Memories",
            "release_date": "2013-05-17",
            "artists": [{"name": "Daft Punk"}],
        }),
        None => serde_json::json!({
            "name": "Random Access Memories",
            "release_date": "2013-05-17",
        }),
    };
    serde_json::json!({
        "id": "4uLU6hMCjMI75M1A2tKUQC",
        "name": "Get Lucky",
        "artists": [{"name": "Daft Punk"}],
        "album": album,
        "duration_ms": 369000,
        "track_number": 8,
        "external_ids": {"isrc": "USQX91300108"},
    })
}

fn albums(groups: &[ReleaseGroup]) -> Vec<&ReleaseGroup> {
    groups
        .iter()
        .filter(|group| group.kind == GroupKind::Album)
        .collect()
}

#[test]
fn spotify_search_returns_album_container() {
    let source = source(vec![hit(Some("2mzMIrDV0sDHjMIFuKtnwG"))]);
    let groups = source.search_groups(&query()).unwrap();

    let albums = albums(&groups);
    assert_eq!(albums.len(), 1, "one album id must yield one container");

    let album = albums[0];
    assert_eq!(album.kind, GroupKind::Album);
    assert_eq!(album.primary.source_item_id, "2mzMIrDV0sDHjMIFuKtnwG");
    assert_eq!(album.primary.title, "Random Access Memories");
    assert_eq!(album.primary.artist, "Daft Punk");
    assert_eq!(album.primary.year, Some(2013));
    assert_eq!(album.primary.source, SourceId::Spotify);
    assert!(
        album.members.is_empty(),
        "the tracks must wait for the expand, not arrive with the search"
    );
    assert_eq!(album.sources, vec![SourceId::Spotify]);
}

#[test]
fn the_album_container_is_listed_once_per_album() {
    let source = source(vec![
        hit(Some("2mzMIrDV0sDHjMIFuKtnwG")),
        hit(Some("2mzMIrDV0sDHjMIFuKtnwG")),
    ]);
    let groups = source.search_groups(&query()).unwrap();

    assert_eq!(albums(&groups).len(), 1);
    assert_eq!(
        groups
            .iter()
            .filter(|g| g.kind == GroupKind::Release)
            .count(),
        2,
        "both track hits stay in the plain track list"
    );
}

#[test]
fn an_album_without_an_id_yields_no_container() {
    let source = source(vec![hit(None)]);
    let groups = source.search_groups(&query()).unwrap();

    assert!(
        albums(&groups).is_empty(),
        "a container without an id cannot be expanded, so it is not shown"
    );
    assert_eq!(groups.len(), 1, "the track itself is still returned");
    assert_eq!(groups[0].kind, GroupKind::Release);
}

#[tokio::test]
async fn plain_search_still_returns_tracks_only() {
    let source = source(vec![hit(Some("2mzMIrDV0sDHjMIFuKtnwG"))]);
    let releases = source.search(&query()).await.unwrap();

    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].title, "Get Lucky");
    assert_eq!(releases[0].source_item_id, "4uLU6hMCjMI75M1A2tKUQC");
    assert_eq!(releases[0].album.as_deref(), Some("Random Access Memories"));
}
