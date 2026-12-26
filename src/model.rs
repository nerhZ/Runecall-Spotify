use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::util::{format_duration, join_artists, uri_to_web};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Track {
    pub id: String,
    pub name: String,
    pub uri: String,
    pub duration_ms: u64,
    pub explicit: bool,
    pub artists: Vec<String>,
    pub album_id: Option<String>,
    pub album_name: Option<String>,
    pub image_url: Option<String>,
    pub external_url: Option<String>,
    pub is_episode: bool,
    pub track_number: u32,
    pub playlist_position: Option<usize>,
    pub context_uri: Option<String>,
}

impl Track {
    pub fn artist_line(&self) -> String {
        join_artists(&self.artists)
    }

    pub fn album_line(&self) -> Option<&str> {
        self.album_name.as_deref().filter(|name| !name.is_empty())
    }

    pub fn spotify_uri(&self) -> String {
        if !self.uri.is_empty() {
            return self.uri.clone();
        }
        if self.id.is_empty() {
            return String::new();
        }
        let kind = if self.is_episode { "episode" } else { "track" };
        format!("spotify:{kind}:{}", self.id)
    }

    pub fn web_url(&self) -> String {
        if let Some(url) = self.external_url.as_deref().filter(|url| !url.is_empty()) {
            return url.to_string();
        }
        if !self.id.is_empty() {
            let kind = if self.is_episode { "episode" } else { "track" };
            return format!("https://open.spotify.com/{kind}/{}", self.id);
        }
        uri_to_web(&self.uri).unwrap_or_else(|| "https://open.spotify.com/".to_string())
    }

    pub fn duration_text(&self) -> String {
        format_duration(self.duration_ms)
    }

    pub fn is_likeable(&self) -> bool {
        !self.is_episode && !self.id.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub uri: String,
    pub album_type: String,
    pub artists: Vec<String>,
    pub image_url: Option<String>,
    pub release_date: String,
    pub total_tracks: u32,
    pub external_url: Option<String>,
}

impl Album {
    pub fn artist_line(&self) -> String {
        join_artists(&self.artists)
    }

    pub fn spotify_uri(&self) -> String {
        if !self.uri.is_empty() {
            return self.uri.clone();
        }
        if self.id.is_empty() {
            return String::new();
        }
        format!("spotify:album:{}", self.id)
    }

    pub fn web_url(&self) -> String {
        if let Some(url) = self.external_url.as_deref().filter(|url| !url.is_empty()) {
            return url.to_string();
        }
        if !self.id.is_empty() {
            return format!("https://open.spotify.com/album/{}", self.id);
        }
        "https://open.spotify.com/".to_string()
    }

    pub fn release_year(&self) -> String {
        let year: String = self.release_date.chars().take(4).collect();
        if year.len() == 4 {
            year
        } else if self.release_date.is_empty() {
            "Unknown".to_string()
        } else {
            self.release_date.clone()
        }
    }

    pub fn type_label(&self) -> String {
        match self.album_type.to_ascii_lowercase().as_str() {
            "single" => "Single".to_string(),
            "compilation" => "Compilation".to_string(),
            "appears_on" => "Appears On".to_string(),
            "album" => "Album".to_string(),
            "" => "Album".to_string(),
            other => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => "Album".to_string(),
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlbumDetail {
    pub album: Album,
    pub label: Option<String>,
    pub genres: Vec<String>,
    pub copyrights: Vec<String>,
    pub tracks: Vec<Track>,
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub uri: String,
    pub owner: String,
    pub image_url: Option<String>,
    pub track_count: u64,
    pub external_url: Option<String>,
}

impl Playlist {
    pub fn spotify_uri(&self) -> String {
        if !self.uri.is_empty() {
            return self.uri.clone();
        }
        if self.id.is_empty() {
            return String::new();
        }
        format!("spotify:playlist:{}", self.id)
    }

    pub fn web_url(&self) -> String {
        if let Some(url) = self.external_url.as_deref().filter(|url| !url.is_empty()) {
            return url.to_string();
        }
        if !self.id.is_empty() {
            return format!("https://open.spotify.com/playlist/{}", self.id);
        }
        "https://open.spotify.com/".to_string()
    }

    pub fn owner_line(&self) -> String {
        if self.owner.trim().is_empty() {
            "Spotify".to_string()
        } else {
            self.owner.clone()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub uri: String,
    pub image_url: Option<String>,
    pub genres: Vec<String>,
    pub followers: u64,
    pub external_url: Option<String>,
}

impl Artist {
    pub fn spotify_uri(&self) -> String {
        if !self.uri.is_empty() {
            return self.uri.clone();
        }
        if self.id.is_empty() {
            return String::new();
        }
        format!("spotify:artist:{}", self.id)
    }

    pub fn web_url(&self) -> String {
        if let Some(url) = self.external_url.as_deref().filter(|url| !url.is_empty()) {
            return url.to_string();
        }
        if !self.id.is_empty() {
            return format!("https://open.spotify.com/artist/{}", self.id);
        }
        "https://open.spotify.com/".to_string()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchResults {
    #[serde(default)]
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub albums: Vec<Album>,
    #[serde(default)]
    pub artists: Vec<Artist>,
    #[serde(default)]
    pub playlists: Vec<Playlist>,
}

pub fn merge_track_results(local: Vec<Track>, remote: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for track in local.into_iter().chain(remote) {
        let key = if !track.id.is_empty() {
            format!("id:{}", track.id)
        } else if !track.uri.is_empty() {
            format!("uri:{}", track.uri)
        } else {
            format!("title:{}:{}", track.name, track.artist_line())
        };
        if seen.insert(key) {
            merged.push(track);
        }
    }
    merged
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Page<T> {
    #[serde(default)]
    pub items: Vec<T>,
    #[serde(default)]
    pub next_offset: Option<usize>,
    #[serde(default)]
    pub total: usize,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            next_offset: None,
            total: 0,
        }
    }
}

impl<T> Page<T> {
    pub fn has_more(&self) -> bool {
        self.next_offset.is_some()
    }

    pub fn next_cursor(&self) -> Option<String> {
        self.next_offset.map(|offset| offset.to_string())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedContextTracks {
    pub context_uri: String,
    pub context_type: String,
    pub tracks: Vec<Track>,
    pub next_offset: Option<usize>,
    pub total: usize,
    pub complete: bool,
}

impl CachedContextTracks {
    pub fn from_page(context_uri: &str, context_type: &str, page: &Page<Track>) -> Self {
        Self {
            context_uri: context_uri.to_string(),
            context_type: context_type.to_string(),
            tracks: page.items.clone(),
            next_offset: page.next_offset,
            total: page.total,
            complete: page.next_offset.is_none(),
        }
    }

    pub fn page(&self) -> Page<Track> {
        Page {
            items: self.tracks.clone(),
            next_offset: if self.complete {
                None
            } else {
                self.next_offset
            },
            total: self.total,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextTrackCache {
    pub entries: BTreeMap<String, CachedContextTracks>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Device {
    pub id: Option<String>,
    pub name: String,
    pub kind: String,
    pub is_active: bool,
    pub is_restricted: bool,
    pub volume_percent: Option<u32>,
}

impl Device {
    pub fn target_id(&self) -> Option<&str> {
        self.id.as_deref().filter(|id| !id.is_empty())
    }

    pub fn kind_label(&self) -> String {
        if self.kind.trim().is_empty() {
            "Connect device".to_string()
        } else {
            self.kind.clone()
        }
    }

    pub fn volume_label(&self) -> String {
        match self.volume_percent {
            Some(volume) => format!("{volume}%"),
            None => "Volume unavailable".to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playback {
    pub is_playing: bool,
    pub progress_ms: u64,
    pub shuffle_state: bool,
    pub repeat_state: String,
    pub device: Option<Device>,
    pub item: Option<Track>,
    pub context_type: Option<String>,
    pub context_uri: Option<String>,
}

pub fn next_repeat_state(current: &str) -> &'static str {
    match current {
        "context" => "track",
        "track" => "off",
        _ => "context",
    }
}

impl Playback {
    pub fn repeat_label(&self) -> &'static str {
        match self.repeat_state.as_str() {
            "track" => "Track",
            "context" => "Context",
            _ => "Off",
        }
    }

    pub fn next_repeat_state(&self) -> &'static str {
        next_repeat_state(&self.repeat_state)
    }

    pub fn context_label(&self) -> String {
        match self.context_type.as_deref() {
            Some("album") => "Album".to_string(),
            Some("playlist") => "Playlist".to_string(),
            Some("artist") => "Artist".to_string(),
            Some("show") => "Podcast".to_string(),
            Some(other) if !other.is_empty() => {
                let mut chars = other.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => "Single track".to_string(),
                }
            }
            _ => "Single track".to_string(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawExternalUrls {
    spotify: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawImage {
    url: Option<String>,
    height: Option<u32>,
    width: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawFollowers {
    total: Option<u64>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawArtist {
    id: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<RawImage>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    genres: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    followers: RawFollowers,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    external_urls: RawExternalUrls,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawShow {
    name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawCopyright {
    text: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPaging<T> {
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        bound(deserialize = "T: Deserialize<'de>")
    )]
    items: Vec<T>,
    next: Option<String>,
    total: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawTrack {
    id: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    duration_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    explicit: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<RawArtist>,
    album: Option<RawAlbum>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<RawImage>,
    show: Option<RawShow>,
    #[serde(rename = "type")]
    kind: Option<String>,
    track_number: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    external_urls: RawExternalUrls,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawAlbum {
    id: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    album_type: Option<String>,
    total_tracks: Option<u32>,
    release_date: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<RawImage>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    artists: Vec<RawArtist>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    external_urls: RawExternalUrls,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    genres: Vec<String>,
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    copyrights: Vec<RawCopyright>,
    tracks: Option<RawPaging<Option<RawTrack>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPlaylistTracks {
    total: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawOwner {
    display_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPlaylist {
    id: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    owner: RawOwner,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    images: Vec<RawImage>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: RawPlaylistTracks,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tracks: RawPlaylistTracks,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    external_urls: RawExternalUrls,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawDevices {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    devices: Vec<RawDevice>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawDevice {
    id: Option<String>,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_active: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_restricted: bool,
    volume_percent: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawContext {
    #[serde(rename = "type")]
    kind: Option<String>,
    uri: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPlayback {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    is_playing: bool,
    progress_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    shuffle_state: bool,
    repeat_state: Option<String>,
    device: Option<RawDevice>,
    item: Option<RawTrack>,
    context: Option<RawContext>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawSearch {
    tracks: Option<RawPaging<Option<RawTrack>>>,
    albums: Option<RawPaging<Option<RawAlbum>>>,
    artists: Option<RawPaging<Option<RawArtist>>>,
    playlists: Option<RawPaging<Option<RawPlaylist>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawSavedAlbum {
    album: Option<RawAlbum>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawSavedTrack {
    track: Option<RawTrack>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPlaylistTrack {
    item: Option<RawTrack>,
    track: Option<RawTrack>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawPlayedItem {
    track: Option<RawTrack>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawArtistTopTracks {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    tracks: Vec<Option<RawTrack>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawRecentlyPlayed {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    items: Vec<RawPlayedItem>,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn best_image(images: &[RawImage]) -> Option<String> {
    images
        .iter()
        .filter_map(|image| {
            let url = image.url.as_deref().filter(|url| !url.is_empty())?;
            let width = image.width.unwrap_or(0) as u64;
            let height = image.height.unwrap_or(0) as u64;
            Some((url, width * height))
        })
        .max_by_key(|(_, area)| *area)
        .map(|(url, _)| url.to_string())
}

fn parse_track(raw: &RawTrack) -> Track {
    let kind = raw.kind.as_deref().unwrap_or("track");
    let is_episode = kind.eq_ignore_ascii_case("episode");
    let album = raw.album.as_ref();
    let show_name = raw
        .show
        .as_ref()
        .and_then(|show| non_empty(show.name.as_deref()));
    let album_id = if is_episode {
        None
    } else {
        album.and_then(|album| non_empty(album.id.as_deref()))
    };
    let album_name = if is_episode {
        show_name.clone()
    } else {
        album
            .and_then(|album| non_empty(album.name.as_deref()))
            .or_else(|| show_name.clone())
    };
    let mut artists: Vec<String> = raw
        .artists
        .iter()
        .filter_map(|artist| non_empty(artist.name.as_deref()))
        .collect();
    if artists.is_empty()
        && let Some(show_name) = show_name
    {
        artists.push(show_name);
    }
    let image_url = album
        .and_then(|album| best_image(&album.images))
        .or_else(|| best_image(&raw.images));
    let id = non_empty(raw.id.as_deref()).unwrap_or_default();
    let uri = non_empty(raw.uri.as_deref()).unwrap_or_else(|| {
        if id.is_empty() {
            String::new()
        } else {
            format!("spotify:{kind}:{id}")
        }
    });
    let external_url = non_empty(raw.external_urls.spotify.as_deref()).or_else(|| {
        if id.is_empty() {
            None
        } else {
            Some(format!("https://open.spotify.com/{kind}/{id}"))
        }
    });
    Track {
        id,
        name: non_empty(raw.name.as_deref()).unwrap_or_else(|| "Unknown Track".to_string()),
        uri,
        duration_ms: raw.duration_ms.unwrap_or(0),
        explicit: raw.explicit,
        artists,
        album_id,
        album_name,
        image_url,
        external_url,
        is_episode,
        track_number: raw.track_number.unwrap_or(0),
        playlist_position: None,
        context_uri: None,
    }
}

fn parse_album(raw: &RawAlbum) -> Album {
    let id = non_empty(raw.id.as_deref()).unwrap_or_default();
    let uri = non_empty(raw.uri.as_deref()).unwrap_or_else(|| {
        if id.is_empty() {
            String::new()
        } else {
            format!("spotify:album:{id}")
        }
    });
    let external_url = non_empty(raw.external_urls.spotify.as_deref()).or_else(|| {
        if id.is_empty() {
            None
        } else {
            Some(format!("https://open.spotify.com/album/{id}"))
        }
    });
    Album {
        id,
        name: non_empty(raw.name.as_deref()).unwrap_or_else(|| "Unknown Album".to_string()),
        uri,
        album_type: raw.album_type.clone().unwrap_or_default(),
        artists: raw
            .artists
            .iter()
            .filter_map(|artist| non_empty(artist.name.as_deref()))
            .collect(),
        image_url: best_image(&raw.images),
        release_date: raw.release_date.clone().unwrap_or_default(),
        total_tracks: raw.total_tracks.unwrap_or(0),
        external_url,
    }
}

pub(crate) fn parse_playlist(raw: &RawPlaylist) -> Playlist {
    let id = non_empty(raw.id.as_deref()).unwrap_or_default();
    let uri = non_empty(raw.uri.as_deref()).unwrap_or_else(|| {
        if id.is_empty() {
            String::new()
        } else {
            format!("spotify:playlist:{id}")
        }
    });
    let external_url = non_empty(raw.external_urls.spotify.as_deref()).or_else(|| {
        if id.is_empty() {
            None
        } else {
            Some(format!("https://open.spotify.com/playlist/{id}"))
        }
    });
    Playlist {
        id,
        name: non_empty(raw.name.as_deref()).unwrap_or_else(|| "Untitled Playlist".to_string()),
        uri,
        owner: non_empty(raw.owner.display_name.as_deref()).unwrap_or_default(),
        image_url: best_image(&raw.images),
        track_count: raw.items.total.or(raw.tracks.total).unwrap_or(0),
        external_url,
    }
}

fn to_artist(raw: &RawArtist) -> Artist {
    let id = non_empty(raw.id.as_deref()).unwrap_or_default();
    let uri = non_empty(raw.uri.as_deref()).unwrap_or_else(|| {
        if id.is_empty() {
            String::new()
        } else {
            format!("spotify:artist:{id}")
        }
    });
    let external_url = non_empty(raw.external_urls.spotify.as_deref()).or_else(|| {
        if id.is_empty() {
            None
        } else {
            Some(format!("https://open.spotify.com/artist/{id}"))
        }
    });
    Artist {
        id,
        name: non_empty(raw.name.as_deref()).unwrap_or_else(|| "Unknown Artist".to_string()),
        uri,
        image_url: best_image(&raw.images),
        genres: raw.genres.clone(),
        followers: raw.followers.total.unwrap_or(0),
        external_url,
    }
}

fn query_offset(url: &str) -> Option<usize> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == "offset")
            .then(|| value.parse::<usize>().ok())
            .flatten()
    })
}

fn to_page<Raw, T>(
    raw: RawPaging<Raw>,
    requested_offset: usize,
    map: impl Fn(Raw) -> Option<T>,
) -> Page<T> {
    let next_offset = raw
        .next
        .as_deref()
        .filter(|next| !next.is_empty())
        .map(|next| {
            query_offset(next)
                .unwrap_or_else(|| raw.offset.unwrap_or(requested_offset) + raw.items.len())
        });
    let total = raw.total;
    let items: Vec<T> = raw.items.into_iter().filter_map(map).collect();
    Page {
        total: total.unwrap_or(items.len()),
        items,
        next_offset,
    }
}

fn to_device(device: RawDevice) -> Device {
    Device {
        id: non_empty(device.id.as_deref()),
        name: non_empty(device.name.as_deref())
            .unwrap_or_else(|| "Spotify Connect Device".to_string()),
        kind: device.kind.unwrap_or_default(),
        is_active: device.is_active,
        is_restricted: device.is_restricted,
        volume_percent: device.volume_percent,
    }
}

pub(crate) fn parse_devices(raw: RawDevices) -> Vec<Device> {
    raw.devices.into_iter().map(to_device).collect()
}

pub(crate) fn parse_playback(raw: RawPlayback) -> Playback {
    let (context_type, context_uri) = match raw.context {
        Some(context) => (context.kind, non_empty(context.uri.as_deref())),
        None => (None, None),
    };
    Playback {
        is_playing: raw.is_playing,
        progress_ms: raw.progress_ms.unwrap_or(0),
        shuffle_state: raw.shuffle_state,
        repeat_state: raw.repeat_state.unwrap_or_else(|| "off".to_string()),
        device: raw.device.map(to_device),
        item: raw.item.as_ref().map(parse_track),
        context_type,
        context_uri,
    }
}

pub(crate) fn parse_search(raw: RawSearch) -> SearchResults {
    let tracks = raw
        .tracks
        .map(|page| {
            page.items
                .iter()
                .flatten()
                .map(parse_track)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let albums = raw
        .albums
        .map(|page| page.items.iter().flatten().map(parse_album).collect())
        .unwrap_or_default();
    let artists = raw
        .artists
        .map(|page| {
            page.items
                .iter()
                .flatten()
                .map(to_artist)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let playlists = raw
        .playlists
        .map(|page| page.items.iter().flatten().map(parse_playlist).collect())
        .unwrap_or_default();
    SearchResults {
        tracks,
        albums,
        artists,
        playlists,
    }
}

pub(crate) fn inherit_album_track_metadata(track: &mut Track, album: &Album) {
    if track.album_id.is_none() && !album.id.is_empty() {
        track.album_id = Some(album.id.clone());
    }
    if track.album_name.is_none() && !album.name.is_empty() {
        track.album_name = Some(album.name.clone());
    }
    if track.image_url.is_none() {
        track.image_url = album.image_url.clone();
    }
}

pub(crate) fn parse_album_detail(raw: RawAlbum) -> AlbumDetail {
    let album = parse_album(&raw);
    let (tracks, next_offset) = match raw.tracks.as_ref() {
        Some(page) => {
            let next_offset = page
                .next
                .as_deref()
                .filter(|next| !next.is_empty())
                .map(|next| {
                    query_offset(next)
                        .unwrap_or_else(|| page.offset.unwrap_or(0) + page.items.len())
                });
            let tracks = page
                .items
                .iter()
                .flatten()
                .map(|raw_track| {
                    let mut track = parse_track(raw_track);
                    inherit_album_track_metadata(&mut track, &album);
                    track
                })
                .collect();
            (tracks, next_offset)
        }
        None => (Vec::new(), None),
    };
    AlbumDetail {
        album,
        label: non_empty(raw.label.as_deref()),
        genres: raw.genres,
        copyrights: raw
            .copyrights
            .iter()
            .filter_map(|entry| non_empty(entry.text.as_deref()))
            .collect(),
        tracks,
        next_offset,
    }
}

pub(crate) fn parse_album_tracks_page(
    raw: RawPaging<Option<RawTrack>>,
    requested_offset: usize,
    album_id: &str,
) -> Page<Track> {
    to_page(raw, requested_offset, |entry| {
        entry.map(|raw_track| {
            let mut track = parse_track(&raw_track);
            if track.album_id.is_none() && !album_id.is_empty() {
                track.album_id = Some(album_id.to_string());
            }
            track
        })
    })
}

pub(crate) fn parse_saved_albums(
    raw: RawPaging<Option<RawSavedAlbum>>,
    requested_offset: usize,
) -> Page<Album> {
    to_page(raw, requested_offset, |entry| {
        entry.and_then(|saved| saved.album.as_ref().map(parse_album))
    })
}

pub(crate) fn parse_saved_tracks(
    raw: RawPaging<Option<RawSavedTrack>>,
    requested_offset: usize,
) -> Page<Track> {
    to_page(raw, requested_offset, |entry| {
        entry.and_then(|saved| saved.track.as_ref().map(parse_track))
    })
}

pub(crate) fn parse_playlist_tracks(
    raw: RawPaging<Option<RawPlaylistTrack>>,
    requested_offset: usize,
) -> Page<Track> {
    let next_offset = raw
        .next
        .as_deref()
        .filter(|next| !next.is_empty())
        .map(|next| {
            query_offset(next)
                .unwrap_or_else(|| raw.offset.unwrap_or(requested_offset) + raw.items.len())
        });
    let base_offset = raw.offset.unwrap_or(requested_offset);
    let total = raw.total;
    let items: Vec<Track> = raw
        .items
        .into_iter()
        .enumerate()
        .filter_map(|(slot_idx, entry)| {
            entry.and_then(|item| {
                item.item.or(item.track).as_ref().map(|raw_track| {
                    let mut track = parse_track(raw_track);
                    track.playlist_position = Some(base_offset + slot_idx);
                    track
                })
            })
        })
        .collect();
    Page {
        total: total.unwrap_or(items.len()),
        items,
        next_offset,
    }
}

pub(crate) fn parse_playlists(
    raw: RawPaging<Option<RawPlaylist>>,
    requested_offset: usize,
) -> Page<Playlist> {
    to_page(raw, requested_offset, |entry| {
        entry.as_ref().map(parse_playlist)
    })
}

pub(crate) fn parse_recently_played(raw: RawRecentlyPlayed) -> Vec<Track> {
    raw.items
        .iter()
        .filter_map(|item| item.track.as_ref().map(parse_track))
        .collect()
}

pub(crate) fn parse_top_tracks(raw: RawPaging<Option<RawTrack>>) -> Vec<Track> {
    raw.items.iter().flatten().map(parse_track).collect()
}

pub(crate) fn parse_artist(raw: RawArtist) -> Artist {
    to_artist(&raw)
}

pub(crate) fn parse_artist_albums(raw: RawPaging<Option<RawAlbum>>) -> Vec<Album> {
    raw.items.iter().flatten().map(parse_album).collect()
}

pub(crate) fn parse_artist_top_tracks(raw: RawArtistTopTracks) -> Vec<Track> {
    raw.tracks.iter().flatten().map(parse_track).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn raw_image(url: &str, width: u32, height: u32) -> serde_json::Value {
        json!({ "url": url, "width": width, "height": height })
    }

    #[test]
    fn parses_search_results_and_picks_largest_artwork() {
        let raw: RawSearch = serde_json::from_value(json!({
            "tracks": {
                "items": [{
                    "id": "track-1",
                    "name": "Midnight City",
                    "uri": "spotify:track:track-1",
                    "duration_ms": 243000,
                    "explicit": true,
                    "artists": [{ "name": "M83" }, { "name": "Guest" }],
                    "album": {
                        "id": "album-1",
                        "name": "Hurry Up, We're Dreaming",
                        "images": [
                            raw_image("https://i.scdn.co/small.jpg", 64, 64),
                            raw_image("https://i.scdn.co/large.jpg", 640, 640)
                        ]
                    }
                }]
            },
            "albums": {
                "items": [{
                    "id": "album-1",
                    "name": "Hurry Up, We're Dreaming",
                    "album_type": "album",
                    "release_date": "2011-10-18",
                    "total_tracks": 22,
                    "artists": [{ "name": "M83" }],
                    "images": [raw_image("https://i.scdn.co/album.jpg", 300, 300)]
                }]
            },
            "artists": {
                "items": [{
                    "id": "artist-1",
                    "name": "M83",
                    "genres": ["electronic"],
                    "followers": { "total": 1234567 },
                    "images": [raw_image("https://i.scdn.co/artist.jpg", 320, 320)]
                }]
            },
            "playlists": {
                "items": [{
                    "id": "playlist-1",
                    "name": "Focus Flow",
                    "owner": { "display_name": "Runecall" },
                    "tracks": { "total": 42 },
                    "images": [raw_image("https://i.scdn.co/playlist.jpg", 300, 300)]
                }]
            }
        }))
        .unwrap();

        let parsed = parse_search(raw);
        assert_eq!(parsed.tracks.len(), 1);
        let track = &parsed.tracks[0];
        assert_eq!(track.name, "Midnight City");
        assert_eq!(track.artists, vec!["M83", "Guest"]);
        assert_eq!(
            track.image_url.as_deref(),
            Some("https://i.scdn.co/large.jpg")
        );
        assert_eq!(track.album_id.as_deref(), Some("album-1"));
        assert!(track.explicit);
        assert_eq!(track.duration_text(), "04:03");
        assert_eq!(parsed.albums[0].release_year(), "2011");
        assert_eq!(parsed.albums[0].artist_line(), "M83");
        assert_eq!(parsed.artists[0].followers, 1_234_567);
        assert_eq!(parsed.playlists[0].owner_line(), "Runecall");
        assert_eq!(parsed.playlists[0].track_count, 42);
    }

    #[test]
    fn parses_playback_with_device_and_context() {
        let raw: RawPlayback = serde_json::from_value(json!({
            "is_playing": true,
            "progress_ms": 102000,
            "shuffle_state": true,
            "repeat_state": "track",
            "device": {
                "id": "soloist-id",
                "name": "Spotifast (Soloist)",
                "type": "Computer",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 65
            },
            "context": { "type": "playlist", "uri": "spotify:playlist:playlist-42" },
            "item": {
                "id": "track-1",
                "name": "Midnight City",
                "uri": "spotify:track:track-1",
                "duration_ms": 234000,
                "artists": [{ "name": "M83" }]
            }
        }))
        .unwrap();
        let playback = parse_playback(raw);
        assert!(playback.is_playing);
        assert_eq!(playback.progress_ms, 102_000);
        assert_eq!(playback.repeat_label(), "Track");
        assert_eq!(playback.context_label(), "Playlist");
        assert_eq!(
            playback.context_uri.as_deref(),
            Some("spotify:playlist:playlist-42")
        );
        let device = playback.device.unwrap();
        assert_eq!(device.target_id(), Some("soloist-id"));
        assert_eq!(device.volume_label(), "65%");
        let item = playback.item.unwrap();
        assert_eq!(item.artist_line(), "M83");
        assert_eq!(item.web_url(), "https://open.spotify.com/track/track-1");
    }

    #[test]
    fn parses_episode_items_with_show_metadata() {
        let raw: RawTrack = serde_json::from_value(json!({
            "id": "episode-1",
            "name": "Episode One",
            "type": "episode",
            "duration_ms": 1800000,
            "show": { "name": "A Podcast" },
            "album": { "id": "show-1", "name": "Not An Album" },
            "images": [raw_image("https://i.scdn.co/episode.jpg", 640, 640)]
        }))
        .unwrap();
        let track = parse_track(&raw);
        assert!(track.is_episode);
        assert!(!track.is_likeable());
        assert_eq!(track.album_id, None);
        assert_eq!(track.artists, vec!["A Podcast"]);
        assert_eq!(track.album_name.as_deref(), Some("A Podcast"));
        assert_eq!(
            track.image_url.as_deref(),
            Some("https://i.scdn.co/episode.jpg")
        );
        assert_eq!(track.uri, "spotify:episode:episode-1");
    }

    #[test]
    fn parses_paged_collections_with_next_offsets() {
        let albums: RawPaging<Option<RawSavedAlbum>> = serde_json::from_value(json!({
            "items": [
                { "album": { "id": "album-1", "name": "One", "album_type": "album" } },
                null
            ],
            "next": "https://api.spotify.com/v1/me/albums?offset=2&limit=1",
            "total": 5,
            "offset": 1
        }))
        .unwrap();
        let page = parse_saved_albums(albums, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].name, "One");
        assert_eq!(page.next_offset, Some(2));
        assert!(page.has_more());
        assert_eq!(page.next_cursor().as_deref(), Some("2"));
        assert_eq!(page.total, 5);

        let with_nulls: RawPaging<Option<RawSavedAlbum>> = serde_json::from_value(json!({
            "items": [
                { "album": { "id": "album-1", "name": "One" } },
                { "album": null },
                null
            ],
            "next": "https://api.spotify.com/v1/me/albums?offset=13&limit=3",
            "total": 20,
            "offset": 10
        }))
        .unwrap();
        let page = parse_saved_albums(with_nulls, 10);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_offset, Some(13));

        let fallback_cursor: RawPaging<Option<RawSavedAlbum>> = serde_json::from_value(json!({
            "items": [
                { "album": { "id": "album-1", "name": "One" } },
                { "album": null },
                null
            ],
            "next": "https://api.spotify.com/v1/me/albums?limit=3",
            "total": 20,
            "offset": 10
        }))
        .unwrap();
        let page = parse_saved_albums(fallback_cursor, 10);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_offset, Some(13));

        let tracks: RawPaging<Option<RawSavedTrack>> = serde_json::from_value(json!({
            "items": [
                { "track": { "id": "t1", "name": "Saved", "duration_ms": 1000 } },
                null
            ],
            "next": null,
            "total": 2
        }))
        .unwrap();
        let liked = parse_saved_tracks(tracks, 0);
        assert_eq!(liked.items.len(), 1);
        assert!(!liked.has_more());
    }

    #[test]
    fn parses_album_detail_playlist_tracks_and_artist() {
        let album: RawAlbum = serde_json::from_value(json!({
            "id": "album-1",
            "name": "Album",
            "album_type": "album",
            "label": "Mute",
            "genres": ["electronic"],
            "copyrights": [{ "text": "2026 Example" }],
            "tracks": {
                "items": [
                    { "id": "t1", "name": "First", "track_number": 1, "duration_ms": 61000 },
                    { "id": "t2", "name": "Second", "track_number": 2, "duration_ms": 62000 }
                ]
            }
        }))
        .unwrap();
        let detail = parse_album_detail(album);
        assert_eq!(detail.label.as_deref(), Some("Mute"));
        assert_eq!(detail.genres, vec!["electronic"]);
        assert_eq!(detail.copyrights, vec!["2026 Example"]);
        assert_eq!(detail.tracks.len(), 2);
        assert_eq!(detail.tracks[1].track_number, 2);
        assert_eq!(detail.next_offset, None);

        let playlist_tracks: RawPaging<Option<RawPlaylistTrack>> = serde_json::from_value(json!({
            "items": [
                { "added_at": "2026-01-01T00:00:00Z", "item": { "id": "t-new", "name": "New Shape" } },
                { "added_at": "2026-01-02T00:00:00Z", "track": { "id": "t-old", "name": "Old Shape" } },
                { "added_at": "2026-01-03T00:00:00Z", "item": null, "track": null },
                null
            ],
            "next": "https://api.spotify.com/v1/playlists/p/items?offset=4&limit=4"
        }))
        .unwrap();
        let page = parse_playlist_tracks(playlist_tracks, 0);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].name, "New Shape");
        assert_eq!(page.items[1].name, "Old Shape");
        assert_eq!(page.next_offset, Some(4));

        let artist: RawArtist = serde_json::from_value(json!({
            "id": "artist-1",
            "name": "M83",
            "genres": ["electronic", "dream pop"],
            "followers": { "total": 2000000 }
        }))
        .unwrap();
        let artist = parse_artist(artist);
        assert_eq!(artist.name, "M83");
        assert_eq!(artist.followers, 2_000_000);
        assert_eq!(artist.web_url(), "https://open.spotify.com/artist/artist-1");

        let top_tracks: RawArtistTopTracks = serde_json::from_value(json!({
            "tracks": [
                { "id": "t1", "name": "Top One", "duration_ms": 61000 },
                { "id": "t2", "name": "Top Two", "duration_ms": 62000 }
            ]
        }))
        .unwrap();
        let top_tracks = parse_artist_top_tracks(top_tracks);
        assert_eq!(top_tracks.len(), 2);
        assert_eq!(top_tracks[1].name, "Top Two");
    }

    #[test]
    fn album_detail_tracks_inherit_parent_metadata_only_when_missing() {
        let album: RawAlbum = serde_json::from_value(json!({
            "id": "album-1",
            "name": "Parent Album",
            "album_type": "album",
            "images": [raw_image("https://i.scdn.co/parent.jpg", 640, 640)],
            "tracks": {
                "items": [
                    { "id": "t1", "name": "Inherited", "duration_ms": 1000 },
                    {
                        "id": "t2",
                        "name": "Track Specific",
                        "duration_ms": 2000,
                        "album": {
                            "id": "other",
                            "name": "Other Album",
                            "images": [raw_image("https://i.scdn.co/other.jpg", 300, 300)]
                        }
                    },
                    {
                        "id": "t3",
                        "name": "Partial",
                        "duration_ms": 3000,
                        "album": { "name": "Track Name", "images": [] }
                    }
                ]
            }
        }))
        .unwrap();

        let detail = parse_album_detail(album);
        assert_eq!(detail.tracks.len(), 3);

        let inherited = &detail.tracks[0];
        assert_eq!(inherited.album_id.as_deref(), Some("album-1"));
        assert_eq!(inherited.album_name.as_deref(), Some("Parent Album"));
        assert_eq!(
            inherited.image_url.as_deref(),
            Some("https://i.scdn.co/parent.jpg")
        );

        let specific = &detail.tracks[1];
        assert_eq!(specific.album_id.as_deref(), Some("other"));
        assert_eq!(specific.album_name.as_deref(), Some("Other Album"));
        assert_eq!(
            specific.image_url.as_deref(),
            Some("https://i.scdn.co/other.jpg")
        );

        let partial = &detail.tracks[2];
        assert_eq!(partial.album_id.as_deref(), Some("album-1"));
        assert_eq!(partial.album_name.as_deref(), Some("Track Name"));
        assert_eq!(
            partial.image_url.as_deref(),
            Some("https://i.scdn.co/parent.jpg")
        );
    }

    #[test]
    fn album_detail_tracks_next_offset_and_album_tracks_page_inherit_parent_id() {
        let album: RawAlbum = serde_json::from_value(json!({
            "id": "album-big",
            "name": "Big Album",
            "album_type": "album",
            "total_tracks": 52,
            "images": [raw_image("https://i.scdn.co/big.jpg", 640, 640)],
            "tracks": {
                "items": [
                    { "id": "big-0", "name": "Track 0", "duration_ms": 1000 }
                ],
                "next": "https://api.spotify.com/v1/albums/album-big/tracks?offset=50&limit=50",
                "total": 52,
                "offset": 0
            }
        }))
        .unwrap();
        let detail = parse_album_detail(album);
        assert_eq!(detail.next_offset, Some(50));
        assert_eq!(detail.tracks[0].album_id.as_deref(), Some("album-big"));
        assert_eq!(detail.tracks[0].album_name.as_deref(), Some("Big Album"));

        let page: RawPaging<Option<RawTrack>> = serde_json::from_value(json!({
            "items": [
                { "id": "big-50", "name": "Track 50", "duration_ms": 1000 },
                null
            ],
            "next": null,
            "total": 52
        }))
        .unwrap();
        let page = parse_album_tracks_page(page, 50, "album-big");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].album_id.as_deref(), Some("album-big"));
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn playlist_track_count_prefers_items_total_and_falls_back_to_tracks_total() {
        let raw: RawPaging<Option<RawPlaylist>> = serde_json::from_value(json!({
            "items": [
                {
                    "id": "p1",
                    "name": "Items Total",
                    "items": { "total": 7 },
                    "tracks": { "total": 5 }
                },
                {
                    "id": "p2",
                    "name": "Tracks Total",
                    "tracks": { "total": 5 }
                },
                {
                    "id": "p3",
                    "name": "No Total"
                }
            ]
        }))
        .unwrap();
        let page = parse_playlists(raw, 0);
        assert_eq!(page.items[0].track_count, 7);
        assert_eq!(page.items[1].track_count, 5);
        assert_eq!(page.items[2].track_count, 0);
    }

    #[test]
    fn playlists_handle_explicit_null_arrays_and_objects() {
        let raw: RawPaging<Option<RawPlaylist>> = serde_json::from_value(json!({
            "items": [
                {
                    "id": "p-null",
                    "name": "Empty Coverless",
                    "images": null,
                    "owner": null,
                    "items": null,
                    "tracks": null,
                    "external_urls": null
                }
            ]
        }))
        .unwrap();
        let page = parse_playlists(raw, 0);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "p-null");
        assert_eq!(page.items[0].name, "Empty Coverless");
        assert_eq!(page.items[0].image_url, None);
        assert_eq!(page.items[0].owner, "");
        assert_eq!(page.items[0].track_count, 0);
    }

    #[test]
    fn next_repeat_state_cycles_and_treats_unknown_as_off() {
        assert_eq!(next_repeat_state("off"), "context");
        assert_eq!(next_repeat_state("context"), "track");
        assert_eq!(next_repeat_state("track"), "off");
        assert_eq!(next_repeat_state("unknown"), "context");
        assert_eq!(next_repeat_state(""), "context");
    }
}
