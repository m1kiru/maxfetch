use std::io::Write;

use maxfetch::fetch::NoopSink;
use maxfetch::model::{Candidate, Container, Locator, Quality, Release, SourceId};
use maxfetch::sources::Source;
use maxfetch::sources::bandcamp::{
    BandcampFormat, BandcampSource, RedownloadEntry, match_album_members, parse_download_page,
    quality_of_format, verify_purchased_quality,
};

fn fixture() -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/bandcamp/download_page.html",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn entry() -> RedownloadEntry {
    RedownloadEntry {
        sale_item_type: "a".into(),
        sale_item_id: 345678901,
        album_title: "Random Access Memories".into(),
        redownload_url: "https://bandcamp.com/download?id=345678901".into(),
    }
}

#[test]
fn the_download_page_lists_available_formats() {
    let formats = parse_download_page(&fixture()).unwrap();
    assert_eq!(formats.len(), 2);
    assert_eq!(formats[0].key, "flac");
    assert!(formats[0].url.contains("enc=flac"));
    assert_eq!(formats[0].size_mb, Some(412.5));
    assert_eq!(
        formats[0].encoding_name.as_deref(),
        Some("FLAC 24bit/44.1kHz")
    );
    assert_eq!(formats[1].key, "mp3-v0");
}

#[test]
fn formats_with_an_empty_url_are_dropped() {
    let keys: Vec<String> = parse_download_page(&fixture())
        .unwrap()
        .into_iter()
        .map(|f| f.key)
        .collect();
    assert!(!keys.contains(&"mp3-320".to_string()));
}

#[test]
fn flac_24bit_is_lossless_with_the_declared_depth() {
    let q = quality_of_format(BandcampFormat::Flac, Some("FLAC 24bit/44.1kHz"));
    assert!(q.lossless);
    assert_eq!(q.container, Container::Flac);
    assert_eq!(q.bit_depth, Some(24));
    assert_eq!(q.sample_rate, Some(44100));
    assert_eq!(q.bitrate_kbps, None);
}

#[test]
fn an_undeclared_depth_is_not_invented() {
    let q = quality_of_format(BandcampFormat::Flac, Some("FLAC"));
    assert!(q.lossless);
    assert_eq!((q.bit_depth, q.sample_rate), (None, None));
}

#[test]
fn lossy_variants_map_to_their_bitrates() {
    assert_eq!(
        quality_of_format(BandcampFormat::Mp3V0, Some("MP3 V0")).bitrate_kbps,
        None
    );
    assert_eq!(
        quality_of_format(BandcampFormat::Mp3_320, None).bitrate_kbps,
        Some(320)
    );
    assert_eq!(
        quality_of_format(BandcampFormat::AacHi, None).bitrate_kbps,
        None
    );
    assert!(!quality_of_format(BandcampFormat::Vorbis, None).lossless);
    assert_eq!(
        quality_of_format(BandcampFormat::Vorbis, None).bitrate_kbps,
        None
    );
    assert_eq!(BandcampFormat::all()[0], BandcampFormat::Flac);
}

#[test]
fn candidates_prefer_lossless_and_keep_the_buy_url() {
    let src = BandcampSource::without_credentials();
    let cands = src.download_candidates(&entry(), &fixture()).unwrap();
    assert_eq!(cands.len(), 1);
    assert!(cands[0].quality.lossless);
    assert_eq!(cands[0].source, SourceId::Bandcamp);
    assert_eq!(cands[0].release.source_item_id, "a345678901");
    assert_eq!(cands[0].size_bytes, Some((412.5 * 1024.0 * 1024.0) as u64));
    match &cands[0].locator {
        Locator::Bandcamp { url, encoding } => {
            assert!(url.contains("enc=flac"));
            assert_eq!(encoding, "flac");
        }
        other => panic!("unexpected locator {other:?}"),
    }
}

#[test]
fn an_album_zip_is_unpacked_into_per_track_files() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("album.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("01 Get Lucky.flac", opts).unwrap();
        zip.write_all(b"flac-bytes").unwrap();
        zip.start_file("cover.jpg", opts).unwrap();
        zip.write_all(b"jpeg-bytes").unwrap();
        zip.start_file("../escape.flac", opts).unwrap();
        zip.write_all(b"nope").unwrap();
        zip.start_file("02 Instant Crush.flac", opts).unwrap();
        zip.write_all(b"flac-bytes-2").unwrap();
        zip.finish().unwrap();
    }
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let written = BandcampSource::without_credentials()
        .unpack_album_zip(&zip_path, &out)
        .unwrap();
    assert_eq!(written.len(), 2);
    assert_eq!(written[0].file_name().unwrap(), "01 Get Lucky.flac");
    assert_eq!(written[1].file_name().unwrap(), "02 Instant Crush.flac");
    assert!(!out.join("cover.jpg").exists());
    assert!(!dir.path().join("escape.flac").exists());
}

#[tokio::test]
async fn a_non_zip_body_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let cand = Candidate {
        source: SourceId::Bandcamp,
        release: Release {
            title: "Random Access Memories".into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Bandcamp,
            source_item_id: "a345678901".into(),
        },
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(24),
            sample_rate: Some(44100),
            bitrate_kbps: None,
        },
        size_bytes: None,
        locator: Locator::Bandcamp {
            url: "http://127.0.0.1:1/x.zip".into(),
            encoding: "flac".into(),
        },
    };
    let err = BandcampSource::without_credentials()
        .download_zip(&cand, dir.path(), &NoopSink)
        .await
        .unwrap_err();
    assert!(format!("{err}").contains("ZIP"), "{err}");
    assert!(
        !dir.path().join("x.zip").exists(),
        "a failed download leaves no partial archive"
    );
}

#[test]
fn members_are_matched_to_the_tracklist_by_normalized_title() {
    let out = match_album_members(
        &[
            "01 Get Lucky.flac",
            "Instant Crush.flac",
            "cover.jpg",
            "99 Bonus.flac",
        ],
        &["Get Lucky", "Instant Crush"],
    );
    assert_eq!(
        out,
        vec![
            ("01 Get Lucky.flac".to_string(), 1),
            ("Instant Crush.flac".to_string(), 2)
        ]
    );
}

#[test]
fn an_unmatched_member_is_skipped_not_guessed() {
    let out = match_album_members(&["04 Some Other Song.flac"], &["Get Lucky"]);
    assert!(
        out.is_empty(),
        "a file that matches no title gets no track number"
    );
}

fn album_zip(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, body) in members {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

fn purchased_candidate(url: String, encoding: &str, depth: u8, rate: u32) -> Candidate {
    Candidate {
        source: SourceId::Bandcamp,
        release: Release {
            title: "Random Access Memories".into(),
            artist: "Daft Punk".into(),
            album: None,
            track_no: None,
            duration_sec: None,
            isrc: None,
            year: None,
            source: SourceId::Bandcamp,
            source_item_id: "a345678901".into(),
        },
        quality: Quality {
            lossless: true,
            container: Container::Flac,
            bit_depth: Some(depth),
            sample_rate: Some(rate),
            bitrate_kbps: None,
        },
        size_bytes: None,
        locator: Locator::Bandcamp {
            url,
            encoding: encoding.into(),
        },
    }
}

#[tokio::test]
async fn a_purchased_album_download_yields_one_file_per_matched_track() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let zip_bytes = album_zip(&[
        ("01 Get Lucky.flac", b"flac-1".as_slice()),
        ("02 Instant Crush.flac", b"flac-2".as_slice()),
    ]);
    let handle = std::thread::spawn(move || {
        let req = server.recv().unwrap();
        req.respond(tiny_http::Response::from_data(zip_bytes))
            .unwrap();
    });
    let cand = purchased_candidate(
        format!("http://127.0.0.1:{port}/album.zip"),
        "flac",
        16,
        44100,
    );
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("download");
    std::fs::create_dir_all(&dest).unwrap();
    let src = BandcampSource::without_credentials();
    // The trait path (Source::download) unpacks and hands one file per matched track to the pipeline.
    src.download(&cand, &dest, &NoopSink).await.unwrap();
    let written = std::fs::read_dir(&dest).unwrap().count();
    assert_eq!(
        written, 2,
        "the trait path yields one file per matched track"
    );
    handle.join().unwrap();
}

#[tokio::test]
async fn a_file_below_its_claimed_quality_is_rejected_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("track.flac");
    std::fs::copy(
        format!(
            "{}/tests/fixtures/probe/sine_44100_s16.flac",
            env!("CARGO_MANIFEST_DIR")
        ),
        &file,
    )
    .unwrap();
    // Claimed 24/96 but the fixture measures 16/44.1: the claim must not survive into the DB.
    let claimed = Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(24),
        sample_rate: Some(96000),
        bitrate_kbps: None,
    };
    let verdict = verify_purchased_quality(&file, &claimed).unwrap();
    assert!(
        verdict.is_none(),
        "the measured quality is strictly worse than the claim"
    );
    assert!(
        !file.exists(),
        "a rejected file is deleted, never stored with the claim"
    );

    let honest = Quality {
        lossless: true,
        container: Container::Flac,
        bit_depth: Some(16),
        sample_rate: Some(44100),
        bitrate_kbps: None,
    };
    let file2 = dir.path().join("track2.flac");
    std::fs::copy(
        format!(
            "{}/tests/fixtures/probe/sine_44100_s16.flac",
            env!("CARGO_MANIFEST_DIR")
        ),
        &file2,
    )
    .unwrap();
    assert!(
        verify_purchased_quality(&file2, &honest).unwrap().is_some(),
        "an honest claim passes and is kept"
    );
}
