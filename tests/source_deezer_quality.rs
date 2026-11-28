use maxfetch::model::Container;
use maxfetch::sources::deezer::{
    detail_for_tier, hifi_from_account, mp3_128_quality, quality_for_tier,
};

#[test]
fn without_hifi_the_tier_is_mp3_128() {
    assert_eq!(quality_for_tier(false), mp3_128_quality());
}

#[test]
fn with_hifi_the_tier_is_cd_flac() {
    let q = quality_for_tier(true);
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(16));
    assert_eq!(q.sample_rate, Some(44100));
}

#[test]
fn the_downgrade_is_reported_in_russian() {
    assert_eq!(
        detail_for_tier(false).as_deref(),
        Some("подписка HiFi не активна, отдано MP3 128")
    );
    assert_eq!(detail_for_tier(true), None);
}

#[test]
fn lossless_account_gets_flac() {
    assert!(hifi_from_account(true));
}

#[test]
fn hq_only_account_stays_mp3() {
    assert!(!hifi_from_account(false));
}
