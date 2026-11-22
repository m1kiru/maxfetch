//! The Torrent source id and its Prowlarr credentials section.
//!
//! Only the pure pieces Task 1 introduces are covered here: `auth_status` is a
//! function over `Credentials`, so nothing touches the network or the real
//! `$XDG_CONFIG_HOME`.

use maxfetch::auth::auth_status;
use maxfetch::config::{Credentials, ProwlarrCredentials};
use maxfetch::model::SourceId;
use maxfetch::sources::AuthState;

#[test]
fn source_id_torrent_roundtrip() {
    assert_eq!(SourceId::Torrent.as_str(), "torrent");
    assert_eq!(SourceId::from_str("torrent"), Some(SourceId::Torrent));
}

#[test]
fn auth_state_torrent_missing() {
    let statuses = auth_status(&Credentials::default());
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Missing);

    // An empty section is not enough: both fields have to be filled.
    let empty = Credentials {
        prowlarr: Some(ProwlarrCredentials::default()),
        ..Credentials::default()
    };
    let statuses = auth_status(&empty);
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Missing);
}

#[test]
fn auth_state_torrent_ok() {
    let credentials = Credentials {
        prowlarr: Some(ProwlarrCredentials {
            url: "http://localhost:9696".into(),
            api_key: "secret".into(),
        }),
        ..Credentials::default()
    };
    let statuses = auth_status(&credentials);
    let torrent = statuses
        .iter()
        .find(|status| status.id == SourceId::Torrent)
        .expect("the torrent source is listed");
    assert_eq!(torrent.auth, AuthState::Ok);
}

#[test]
fn prowlarr_credentials_parse() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("credentials.toml"),
        "[prowlarr]\nurl = \"http://localhost:9696\"\napi_key = \"secret\"\n",
    )
    .unwrap();

    let credentials = Credentials::load_from(dir.path()).unwrap();
    let prowlarr = credentials.prowlarr.expect("the [prowlarr] section parses");
    assert_eq!(prowlarr.url, "http://localhost:9696");
    assert_eq!(prowlarr.api_key, "secret");
}
