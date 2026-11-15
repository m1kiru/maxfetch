use maxfetch::config::BandcampCredentials;
use maxfetch::sources::AuthState;
use maxfetch::sources::bandcamp::{
    BandcampSource, NO_PURCHASES_MESSAGE, fan_id_from_html, parse_search_items,
};

fn fixture(rel: &str) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/bandcamp/{}",
        env!("CARGO_MANIFEST_DIR"),
        rel
    ))
    .unwrap()
}

#[test]
fn the_fan_id_comes_from_the_collect_info_block() {
    assert_eq!(
        fan_id_from_html(&fixture("album_collect.html")),
        Some(8453211)
    );
}

#[test]
fn a_page_without_the_block_has_no_fan_id() {
    assert_eq!(fan_id_from_html("<html><body>nothing</body></html>"), None);
}

#[test]
fn redownload_urls_are_keyed_by_type_and_id() {
    let entries = parse_search_items(&fixture("search_items.json")).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].sale_item_type, "a");
    assert_eq!(entries[0].sale_item_id, 345678901);
    assert_eq!(entries[0].album_title, "Random Access Memories");
    assert!(entries[0].redownload_url.contains("enc=flac"));
}

#[test]
fn an_empty_collection_parses_to_an_empty_list() {
    assert!(
        parse_search_items(&fixture("empty_collection.json"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_expired_cookie_yields_no_purchases_instead_of_a_crash() {
    let src = BandcampSource::with_lookups(
        BandcampCredentials {
            identity_cookie: "expired".into(),
        },
        Box::new(|_fan, _title| Ok(fixture("empty_collection.json"))),
    );
    let entries = src
        .lookup_purchases(8453211, "Random Access Memories")
        .await
        .unwrap();
    assert!(entries.is_empty());
    assert_eq!(src.purchase_state(), AuthState::Expired);
    assert_eq!(NO_PURCHASES_MESSAGE, "нет доступа к покупкам");
}

#[tokio::test]
async fn a_successful_lookup_marks_purchases_as_ok() {
    let src = BandcampSource::with_lookups(
        BandcampCredentials {
            identity_cookie: "good".into(),
        },
        Box::new(|_fan, _title| Ok(fixture("search_items.json"))),
    );
    let entries = src
        .lookup_purchases(8453211, "Random Access Memories")
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(src.purchase_state(), AuthState::Ok);
}

#[test]
fn no_bandcamp_section_means_purchases_are_not_needed() {
    assert_eq!(
        BandcampSource::without_credentials().purchase_state(),
        AuthState::NotNeeded
    );
}
