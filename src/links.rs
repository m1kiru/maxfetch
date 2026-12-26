use anyhow::{Result, bail, ensure};
use reqwest::Url;

use crate::model::SourceId;
use crate::sources::{Query, QueryItem, archive, bandcamp, jamendo, telegram};

pub(crate) struct Link {
    pub source: SourceId,
    pub query: Query,
}

impl Query {
    pub(crate) fn from_input(input: &str) -> Self {
        let value = input.trim();
        let link = value
            .split_once("://")
            .is_some_and(|(prefix, _)| !prefix.is_empty() && !prefix.contains(char::is_whitespace));
        if link {
            Self {
                url: Some(value.to_string()),
                ..Self::default()
            }
        } else {
            Self {
                text: Some(input.to_string()),
                ..Self::default()
            }
        }
    }
}

impl Link {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        let mut url = Url::parse(input).map_err(|_| anyhow::anyhow!("Некорректная ссылка"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && !input.contains(char::is_whitespace),
            "Нужна публичная ссылка HTTP или HTTPS"
        );
        url.set_fragment(None);
        let host = url.host_str().unwrap_or_default();
        let path = url.path().trim_matches('/');
        let parts: Vec<_> = path.split('/').collect();
        let source = match host {
            "open.spotify.com" => return spotify(&parts),
            "play.qobuz.com" | "open.qobuz.com" => {
                return track(SourceId::Qobuz, &parts);
            }
            "www.deezer.com" | "deezer.com" => return track(SourceId::Deezer, &parts),
            "tidal.com" | "www.tidal.com" | "listen.tidal.com" => {
                return track(SourceId::Tidal, &parts);
            }
            "www.beatport.com" | "beatport.com" => return track(SourceId::Beatport, &parts),
            "youtu.be" if !path.is_empty() && parts.len() == 1 => SourceId::Youtube,
            "youtube.com" | "www.youtube.com" | "music.youtube.com" | "m.youtube.com" => {
                let param = |key: &str| url.query_pairs().any(|(k, v)| k == key && !v.is_empty());
                let valid = match parts.as_slice() {
                    ["watch"] => param("v"),
                    ["playlist"] => param("list"),
                    ["live" | "shorts" | "embed", id] => !id.is_empty(),
                    _ => false,
                };
                ensure!(valid, "Нужна ссылка на видео или плейлист YouTube");
                SourceId::Youtube
            }
            "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" | "on.soundcloud.com" => {
                ensure!(!path.is_empty(), "Нужна ссылка на запись SoundCloud");
                SourceId::SoundCloud
            }
            "t.me" | "telegram.me" | "www.t.me" | "www.telegram.me"
                if telegram::parse_message_url(url.as_str()).is_some() =>
            {
                SourceId::Telegram
            }
            "archive.org" if archive::identifier_from_url(url.as_str()).is_some() => {
                SourceId::Archive
            }
            _ if jamendo::track_id_from_url(url.as_str()).is_some() => SourceId::Jamendo,
            _ if bandcamp::classify_url(url.as_str()).is_some() => SourceId::Bandcamp,
            _ => bail!("Эта ссылка не поддерживается"),
        };
        let query = Query {
            url: Some(url.to_string()),
            ..Query::default()
        };
        Ok(Self { source, query })
    }

    fn item(source: SourceId, item: QueryItem) -> Self {
        let query = Query {
            items: vec![item],
            ..Query::default()
        };
        Self { source, query }
    }
}

fn spotify(parts: &[&str]) -> Result<Link> {
    let (kind, id) = match parts {
        [kind, id] => (*kind, *id),
        [locale, kind, id] if locale.starts_with("intl-") => (*kind, *id),
        _ => bail!("Нужна ссылка на трек, альбом или плейлист Spotify"),
    };
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Некорректная ссылка Spotify"
    );
    let id = id.to_string();
    let source = SourceId::Spotify;
    let item = match kind {
        "track" => QueryItem::Track { source, id },
        "album" => QueryItem::Album { source, id },
        "playlist" => QueryItem::Playlist { source, id },
        _ => bail!("Нужна ссылка на трек, альбом или плейлист Spotify"),
    };
    Ok(Link::item(source, item))
}

fn track(source: SourceId, parts: &[&str]) -> Result<Link> {
    let id = match (source, parts) {
        (_, ["track", id]) => *id,
        (SourceId::Deezer, [locale, "track", id]) if locale.len() == 2 => *id,
        (SourceId::Tidal, ["browse", "track", id]) => *id,
        (SourceId::Beatport, ["track", _, id]) => *id,
        _ => bail!("Нужна ссылка на трек {}", source.as_str()),
    };
    ensure!(
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()),
        "В ссылке нужен числовой ID трека"
    );
    let id = id.to_string();
    Ok(Link::item(source, QueryItem::Track { source, id }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_links_extract_only_the_track_id() {
        let spotify = "https://open.spotify.com/intl-de/track/123";
        for (input, source) in [
            (spotify, SourceId::Spotify),
            ("https://play.qobuz.com/track/123", SourceId::Qobuz),
            ("https://www.deezer.com/fr/track/123", SourceId::Deezer),
            ("https://tidal.com/browse/track/123", SourceId::Tidal),
            ("https://beatport.com/track/slug/123", SourceId::Beatport),
        ] {
            let link = Link::parse(&format!("  {input}/?si=shared#part  ")).unwrap();
            assert_eq!(link.source, source);
            assert!(link.query.url.is_none() && link.query.text.is_none());
            let id = "123".to_string();
            assert_eq!(link.query.items, [QueryItem::Track { source, id }]);
        }
    }

    #[test]
    fn spotify_containers_are_not_tracks() {
        let album = Link::parse("https://open.spotify.com/album/abc123").unwrap();
        let list = Link::parse("https://open.spotify.com/playlist/abc123").unwrap();
        let source = SourceId::Spotify;
        let id = String::from("abc123");
        let expected = QueryItem::Album {
            source,
            id: id.clone(),
        };
        assert_eq!(album.query.items, [expected]);
        assert_eq!(list.query.items, [QueryItem::Playlist { source, id }]);
    }

    #[test]
    fn page_resolvers_keep_their_own_url() {
        let youtube = "https://www.youtube.com/playlist?list=PL1";
        let bandcamp = "https://artist.bandcamp.com/album/neon";
        let soundcloud = "https://soundcloud.com/artist/track";
        for (input, source) in [
            (youtube, SourceId::Youtube),
            (bandcamp, SourceId::Bandcamp),
            (soundcloud, SourceId::SoundCloud),
            ("https://t.me/s/channel/42", SourceId::Telegram),
            ("https://archive.org/details/record", SourceId::Archive),
            ("https://www.jamendo.com/track/123", SourceId::Jamendo),
        ] {
            let link = Link::parse(input).unwrap();
            assert_eq!(link.source, source);
            assert_eq!(link.query.url.as_deref(), Some(input));
            assert!(link.query.text.is_none() && link.query.items.is_empty());
        }
    }

    #[test]
    fn unsupported_links_are_not_search_terms() {
        for input in [
            "https://youtube.com.example.org/watch?v=abc",
            "https://open.spotify.com/playlist/",
            "https://open.spotify.com/episode/abc",
            "https://t.me/+invite",
            "https://tidal.com/track/abc",
            "https://music.youtube.com/playlist?list=",
            "https://example.org/track/1?marker=private",
            "file:///track/123",
        ] {
            let query = Query::from_input(input);
            assert!(query.text.is_none());
            let error = Link::parse(input).err().unwrap();
            assert!(!error.to_string().contains("private"));
        }
        let input = "Artist: https://example.org";
        assert_eq!(Query::from_input(input).text.as_deref(), Some(input));
    }
}
