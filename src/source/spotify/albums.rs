//! Album rows: the saved-albums list (`GET me/albums`) and the album head
//! of an album view (`GET albums/{id}`).
//!
//! Own row types instead of `rspotify::model::FullAlbum`: that model marks
//! fields as required that Spotify removes over time (`genres` went away in
//! 2026-12), and one missing field fails the whole response. These types
//! hold only the fields the views render.

use anyhow::{Context, Result};
use rspotify::AuthCodePkceSpotify;
use rspotify::model::{AlbumId, Page};
use rspotify::prelude::Id;
use serde::Deserialize;

use super::{parse_release_date_to_ts, raw};
use crate::types::{Entry, EntryKind, ItemDisplay};

#[derive(Deserialize)]
pub(super) struct SavedAlbumRow {
    album: AlbumRow,
}

#[derive(Deserialize)]
pub(super) struct AlbumRow {
    id: AlbumId<'static>,
    pub(super) name: String,
    #[serde(default)]
    release_date: String,
    #[serde(default)]
    artists: Vec<ArtistRow>,
    #[serde(default)]
    images: Vec<ImageRow>,
}

#[derive(Deserialize)]
struct ArtistRow {
    name: String,
}

#[derive(Deserialize)]
struct ImageRow {
    url: String,
    width: Option<u32>,
}

/// Fetch one page of saved albums. Goes through `raw::get_normalized` so a
/// 429 reads the real Retry-After header and sets an accurate gate.
pub(super) async fn fetch_saved_page(
    api: &AuthCodePkceSpotify,
    http: &reqwest::Client,
    offset: usize,
) -> Result<Page<SavedAlbumRow>> {
    raw::get_normalized(
        api,
        http,
        "me/albums",
        &[
            ("limit", raw::SAFE_LIMIT.to_string()),
            ("offset", offset.to_string()),
        ],
    )
    .await
    .context("paginated saved_albums")
}

/// Fetch one album for its name and cover images.
pub(super) async fn fetch_album(
    api: &AuthCodePkceSpotify,
    http: &reqwest::Client,
    id: &AlbumId<'_>,
) -> Result<AlbumRow> {
    raw::get_normalized(api, http, &format!("albums/{}", id.id()), &[])
        .await
        .context("album metadata")
}

impl AlbumRow {
    /// Smallest cover: the row thumbs.
    pub(super) fn art_thumb(&self) -> Option<String> {
        self.images
            .iter()
            .min_by_key(|i| i.width.unwrap_or(0))
            .map(|i| i.url.clone())
    }

    /// Largest cover: the Now-Playing art pane.
    pub(super) fn art_full(&self) -> Option<String> {
        self.images
            .iter()
            .max_by_key(|i| i.width.unwrap_or(0))
            .map(|i| i.url.clone())
    }
}

impl SavedAlbumRow {
    pub(super) fn to_entry(&self) -> Entry {
        let a = &self.album;
        let art = a.art_thumb();
        let year: Option<i32> = a.release_date.get(..4).and_then(|s| s.parse().ok());
        let year_suffix = year.map(|y| format!(" ({y})")).unwrap_or_default();
        // Sort hint = release-date timestamp so "RecentlyAdded"
        // axis renders newest-released first (matches the artist
        // page convention the user expects on this tab).
        let sort_hint = parse_release_date_to_ts(&a.release_date);
        let artist = a.artists.first().map(|x| x.name.clone());
        Entry {
            uri: a.id.to_string(),
            label: format!(
                "{} — {}{}",
                artist.as_deref().unwrap_or(""),
                a.name,
                year_suffix,
            ),
            kind: EntryKind::Album,
            display: Some(ItemDisplay {
                title: a.name.clone(),
                artist,
                album: None,
                art_uri: art,
                art_uri_full: None,
                duration: None,
                sort_hint,
                track_no: None,
                year_hint: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One real `me/albums` page as Spotify sends it since 2026-12: the album
    /// object has no `genres` and no `popularity`.
    const PAGE: &str = include_str!("testdata/saved_albums_page.json");

    #[test]
    fn saved_albums_list_loads_when_spotify_omits_genres() {
        let v: serde_json::Value = serde_json::from_str(PAGE).unwrap();
        assert!(v["items"][0]["album"].get("genres").is_none());

        let page: Page<SavedAlbumRow> = serde_json::from_str(PAGE).unwrap();
        assert_eq!(page.items.len(), 1);
        let e = page.items[0].to_entry();
        assert_eq!(e.uri, "spotify:album:3oJiSZ1Ie8WNPs8hfj5ejV");
        assert_eq!(e.label, "Cultura Profética — Canción de Alerta (1998)");
        assert!(matches!(e.kind, EntryKind::Album));
        let d = e.display.unwrap();
        // Smallest image wins: the list renders thumbs.
        assert_eq!(
            d.art_uri.as_deref(),
            Some("https://i.scdn.co/image/ab67616d00004851633e73e7358e5d09f7e513f7")
        );
        assert_eq!(d.sort_hint, parse_release_date_to_ts("1998-06-09"));
    }

    #[test]
    fn album_view_loads_when_spotify_omits_genres() {
        // One real `albums/{id}` body, same shape change.
        let body = include_str!("testdata/album.json");
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(v.get("genres").is_none());

        let album: AlbumRow = serde_json::from_str(body).unwrap();
        assert_eq!(album.name, "Canción de Alerta");
        assert_eq!(
            album.art_thumb().as_deref(),
            Some("https://i.scdn.co/image/ab67616d00004851633e73e7358e5d09f7e513f7")
        );
        assert_eq!(
            album.art_full().as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b273633e73e7358e5d09f7e513f7")
        );
    }
}
