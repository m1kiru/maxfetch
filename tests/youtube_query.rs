use maxfetch::sources::youtube::query_variants;

#[test]
fn plain_query_has_one_variant() {
    assert_eq!(
        query_variants("daft punk get lucky"),
        vec!["daft punk get lucky"]
    );
}

#[test]
fn format_words_add_a_stripped_variant() {
    let variants = query_variants("daft punk get lucky flac 320");
    assert_eq!(variants[1], "daft punk get lucky");
}

#[test]
fn dash_query_adds_artist_title_variant() {
    let variants = query_variants("Daft Punk - Get Lucky");
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0], "Daft Punk - Get Lucky");
    assert!(!variants[1].contains(" - "));
    assert_eq!(variants[1], "Daft Punk Get Lucky");
}

#[test]
fn format_only_query_keeps_original() {
    assert_eq!(query_variants("flac 320"), vec!["flac 320"]);
}
