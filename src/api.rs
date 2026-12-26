use std::collections::BTreeMap;
use std::fmt;

use runecall_plugin_sdk::proto::rpc::{HttpFetchParams, HttpFetchResult};
use runecall_plugin_sdk::{HostClient, SdkError};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::model::{
    Album, AlbumDetail, Artist, CachedContextTracks, ContextTrackCache, Device, Page, Playback,
    Playlist, RawAlbum, RawArtist, RawArtistTopTracks, RawDevices, RawPaging, RawPlayback,
    RawPlaylist, RawPlaylistTrack, RawRecentlyPlayed, RawSavedAlbum, RawSavedTrack, RawSearch,
    RawTrack, SearchResults, Track, parse_album_detail, parse_album_tracks_page, parse_artist,
    parse_artist_albums, parse_artist_top_tracks, parse_devices, parse_playback, parse_playlist,
    parse_playlist_tracks, parse_playlists, parse_recently_played, parse_saved_albums,
    parse_saved_tracks, parse_search, parse_top_tracks,
};
use crate::util::percent_encode;

pub const API_BASE: &str = "https://api.spotify.com";
pub const AUTH_URL: &str = "https://accounts.spotify.com/authorize";
pub const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
pub const REDIRECT_PORTS: [u16; 3] = [43821, 43822, 43823];
pub const CALLBACK_PATH: &str = "/callback";
pub const SCOPES: [&str; 9] = [
    "user-read-playback-state",
    "user-modify-playback-state",
    "user-read-currently-playing",
    "user-library-read",
    "user-library-modify",
    "playlist-read-private",
    "playlist-read-collaborative",
    "user-read-recently-played",
    "user-top-read",
];
pub const PAGE_SIZE: usize = 50;
pub const CACHE_TTL_SECS: u64 = 60;
pub const CACHE_PLAYLISTS: &str = "spotify:v1:playlists";
pub const CACHE_ALBUMS: &str = "spotify:v1:saved_albums";
pub const CACHE_TOP_TRACKS: &str = "spotify:v1:top_tracks";
pub const CACHE_RECENT: &str = "spotify:v1:recently_played";
pub const CACHE_LIKED: &str = "spotify:v1:liked_tracks";
pub const CACHE_LAST_PLAYBACK: &str = "spotify:v1:last_playback";
pub const CACHE_LOCAL_RECENT: &str = "spotify:v1:local_recent";
pub const CACHE_LOCAL_RECENT_TTL_SECS: u64 = 900;
pub const CACHE_CONTEXT_TRACKS: &str = "spotify:v1:context_tracks";
pub const CACHE_CONTEXT_TRACKS_TTL_SECS: u64 = 900;
pub const CONTEXT_TRACK_CACHE_LIMIT: usize = 4;
pub const CACHE_KEYS: [&str; 8] = [
    CACHE_PLAYLISTS,
    CACHE_ALBUMS,
    CACHE_TOP_TRACKS,
    CACHE_RECENT,
    CACHE_LIKED,
    CACHE_LAST_PLAYBACK,
    CACHE_LOCAL_RECENT,
    CACHE_CONTEXT_TRACKS,
];
pub const NO_DEVICE_MESSAGE: &str =
    "No active Spotify Connect device - open Spotifast / Soloist or Spotify";
pub const SESSION_EXPIRED_MESSAGE: &str = "Spotify session expired. Reconnect your account.";
pub const PLAYLIST_ITEMS_FORBIDDEN_MESSAGE: &str = "Spotify Developer Mode may restrict reading items from playlists owned by other users. Choose a playlist you own or use a Spotify app with extended access.";

pub(crate) fn error_indicates_failed_refresh(error: &SdkError) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    [
        "invalid_grant",
        "invalid_token",
        "revoked",
        "http 400",
        "http 401",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn playlist_items_path(playlist_id: &str, offset: usize, limit: usize) -> String {
    format!(
        "/v1/playlists/{}/items?limit={limit}&offset={offset}",
        percent_encode(playlist_id)
    )
}

fn friendly_playlist_items_error(error: ApiError) -> ApiError {
    if error.kind == ApiErrorKind::ClientError(403) {
        ApiError::new(
            ApiErrorKind::ClientError(403),
            PLAYLIST_ITEMS_FORBIDDEN_MESSAGE,
        )
    } else {
        error
    }
}

fn library_uri(track_id: &str) -> String {
    format!("spotify:track:{track_id}")
}

fn library_contains_path(track_id: &str) -> String {
    format!(
        "/v1/me/library/contains?uris={}",
        percent_encode(&library_uri(track_id))
    )
}

fn library_tracks_path(track_id: &str) -> String {
    format!(
        "/v1/me/library?uris={}",
        percent_encode(&library_uri(track_id))
    )
}

fn artist_track_search_path(artist_name: &str) -> String {
    let query = format!("artist:\"{}\"", artist_name.trim());
    format!(
        "/v1/search?q={}&type=track&limit=10",
        percent_encode(&query)
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResponseClass {
    Success,
    NoContent,
    Unauthorized,
    NotFound { no_active_device: bool },
    NoActiveDevice,
    RateLimited { retry_after_secs: Option<u64> },
    ClientError,
    ServerError,
}

pub fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

pub fn retry_after_seconds(headers: &BTreeMap<String, String>) -> Option<u64> {
    header_value(headers, "retry-after")
        .map(str::trim)
        .and_then(|value| value.parse::<u64>().ok())
}

pub fn rate_limit_message(retry_after_secs: Option<u64>) -> String {
    match retry_after_secs {
        Some(seconds) => format!("Spotify rate limit reached. Try again in {seconds} seconds."),
        None => "Spotify rate limit reached. Try again shortly.".to_string(),
    }
}

pub fn classify_response(
    status: u16,
    headers: &BTreeMap<String, String>,
    body: &str,
) -> ResponseClass {
    if status == 204 {
        return ResponseClass::NoContent;
    }
    if (200..300).contains(&status) {
        return ResponseClass::Success;
    }
    if status == 401 {
        return ResponseClass::Unauthorized;
    }
    if status == 429 {
        return ResponseClass::RateLimited {
            retry_after_secs: retry_after_seconds(headers),
        };
    }
    let has_no_active_device = body.to_ascii_uppercase().contains("NO_ACTIVE_DEVICE");
    if status == 404 {
        return ResponseClass::NotFound {
            no_active_device: has_no_active_device,
        };
    }
    if has_no_active_device {
        return ResponseClass::NoActiveDevice;
    }
    if (400..500).contains(&status) {
        ResponseClass::ClientError
    } else {
        ResponseClass::ServerError
    }
}

fn spotify_error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let message = value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))?
        .trim();
    (!message.is_empty()).then(|| message.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    Unauthorized,
    NotFound { no_active_device: bool },
    NoActiveDevice,
    RateLimited { retry_after_secs: Option<u64> },
    ClientError(u16),
    ServerError(u16),
    Network,
    Parse,
    NoDevice,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub message: String,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Unauthorized, message)
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Network, message)
    }

    pub fn parse(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Parse, message)
    }

    pub fn no_device() -> Self {
        Self::new(ApiErrorKind::NoDevice, NO_DEVICE_MESSAGE)
    }

    pub fn is_unauthorized(&self) -> bool {
        self.kind == ApiErrorKind::Unauthorized
    }

    pub fn is_no_active_device(&self) -> bool {
        matches!(
            self.kind,
            ApiErrorKind::NotFound {
                no_active_device: true
            } | ApiErrorKind::NoActiveDevice
        )
    }

    pub fn is_restriction_violated(&self) -> bool {
        self.kind == ApiErrorKind::ClientError(403)
            && self
                .message
                .to_ascii_lowercase()
                .contains("restriction violated")
    }

    pub fn is_server_error(&self) -> bool {
        matches!(self.kind, ApiErrorKind::ServerError(_))
    }

    pub fn is_recoverable_playback_error(&self) -> bool {
        self.is_no_active_device() || self.is_restriction_violated()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

#[derive(Clone, Debug)]
pub struct ApiResponse {
    pub status: u16,
    pub body: String,
}

impl ApiResponse {
    pub fn is_no_content(&self) -> bool {
        self.status == 204
    }
}

pub struct SpotifyApi<'a, 'h> {
    host: &'a mut HostClient<'h>,
    token: Option<String>,
    market: Option<String>,
}

impl<'a, 'h> SpotifyApi<'a, 'h> {
    pub fn new(host: &'a mut HostClient<'h>, market: Option<&str>) -> Self {
        Self {
            host,
            token: None,
            market: market
                .map(str::trim)
                .filter(|market| !market.is_empty())
                .map(str::to_ascii_uppercase),
        }
    }

    fn ensure_token(&mut self, force_refresh: bool) -> Result<String, ApiError> {
        if !force_refresh
            && let Some(token) = self.token.as_deref().filter(|token| !token.is_empty())
        {
            return Ok(token.to_string());
        }
        match self.host.oauth_token("spotify", force_refresh) {
            Ok(Some(result)) if !result.access_token.trim().is_empty() => {
                let token = result.access_token;
                self.token = Some(token.clone());
                Ok(token)
            }
            Ok(_) => {
                self.token = None;
                Err(ApiError::unauthorized(
                    "Spotify is not connected. Open Spotify Account to connect.",
                ))
            }
            Err(error) if error_indicates_failed_refresh(&error) => {
                let _ = self.host.oauth_delete("spotify");
                self.token = None;
                Err(ApiError::unauthorized(SESSION_EXPIRED_MESSAGE))
            }
            Err(error) if force_refresh => Err(ApiError::network(format!(
                "Could not refresh the Spotify token: {error}"
            ))),
            Err(error) => Err(ApiError::network(format!(
                "Could not read the Spotify token: {error}"
            ))),
        }
    }

    fn fetch(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: &str,
    ) -> Result<HttpFetchResult, ApiError> {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        headers.insert("Accept".to_string(), "application/json".to_string());
        let body = match body {
            Some(value) => {
                headers.insert("Content-Type".to_string(), "application/json".to_string());
                Some(serde_json::to_string(value).map_err(|error| {
                    ApiError::parse(format!("Could not encode Spotify request: {error}"))
                })?)
            }
            None => None,
        };
        let params = HttpFetchParams {
            method: method.to_string(),
            url: format!("{API_BASE}{path}"),
            headers,
            body,
            timeout_ms: Some(15_000),
        };
        self.host
            .http_fetch(params)
            .map_err(|error| ApiError::network(format!("Could not reach Spotify: {error}")))
    }

    fn finish(&self, response: HttpFetchResult) -> Result<ApiResponse, ApiError> {
        let class = classify_response(response.status, &response.headers, &response.body);
        match class {
            ResponseClass::Success | ResponseClass::NoContent => Ok(ApiResponse {
                status: response.status,
                body: response.body,
            }),
            ResponseClass::Unauthorized => Err(ApiError::unauthorized(
                "Spotify authorization expired. Reconnect your account.",
            )),
            ResponseClass::NotFound { no_active_device } => {
                let message = spotify_error_message(&response.body)
                    .unwrap_or_else(|| "Spotify could not find the requested item.".to_string());
                Err(ApiError::new(
                    ApiErrorKind::NotFound { no_active_device },
                    message,
                ))
            }
            ResponseClass::NoActiveDevice => {
                let message = spotify_error_message(&response.body)
                    .unwrap_or_else(|| "Spotify reported no active playback device.".to_string());
                Err(ApiError::new(ApiErrorKind::NoActiveDevice, message))
            }
            ResponseClass::RateLimited { retry_after_secs } => Err(ApiError::new(
                ApiErrorKind::RateLimited { retry_after_secs },
                rate_limit_message(retry_after_secs),
            )),
            ResponseClass::ClientError => {
                let message = spotify_error_message(&response.body)
                    .unwrap_or_else(|| format!("Spotify returned HTTP {}.", response.status));
                Err(ApiError::new(
                    ApiErrorKind::ClientError(response.status),
                    message,
                ))
            }
            ResponseClass::ServerError => {
                let message = spotify_error_message(&response.body)
                    .unwrap_or_else(|| format!("Spotify returned HTTP {}.", response.status));
                Err(ApiError::new(
                    ApiErrorKind::ServerError(response.status),
                    message,
                ))
            }
        }
    }

    pub fn send(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<ApiResponse, ApiError> {
        let method = method.to_ascii_uppercase();
        let token = self.ensure_token(false)?;
        let first = self.fetch(&method, path, body.as_ref(), &token)?;
        if first.status == 401 {
            let refreshed = self.ensure_token(true)?;
            let retry = self.fetch(&method, path, body.as_ref(), &refreshed)?;
            return self.finish(retry);
        }
        self.finish(first)
    }

    fn decode_json<T: DeserializeOwned>(
        response: ApiResponse,
        context: &str,
    ) -> Result<Option<T>, ApiError> {
        if response.is_no_content() || response.body.trim().is_empty() {
            return Ok(None);
        }
        serde_json::from_str(&response.body)
            .map(Some)
            .map_err(|error| {
                ApiError::parse(format!(
                    "Spotify returned invalid JSON for {context}: {error}"
                ))
            })
    }

    fn get_json<T: DeserializeOwned>(&mut self, path: &str) -> Result<Option<T>, ApiError> {
        let response = self.send("GET", path, None)?;
        Self::decode_json(response, path)
    }

    fn require_json<T: DeserializeOwned>(value: Option<T>, context: &str) -> Result<T, ApiError> {
        value.ok_or_else(|| {
            ApiError::parse(format!("Spotify returned an empty response for {context}."))
        })
    }

    pub fn get_devices(&mut self) -> Result<Vec<Device>, ApiError> {
        let raw: RawDevices =
            Self::require_json(self.get_json("/v1/me/player/devices")?, "player devices")?;
        Ok(parse_devices(raw))
    }

    pub fn get_player(&mut self) -> Result<Option<Playback>, ApiError> {
        let raw: Option<RawPlayback> = self.get_json("/v1/me/player")?;
        Ok(raw.map(parse_playback))
    }

    pub fn get_currently_playing(&mut self) -> Result<Option<Playback>, ApiError> {
        let raw: Option<RawPlayback> = self.get_json("/v1/me/player/currently-playing")?;
        Ok(raw.map(parse_playback))
    }

    pub fn search(&mut self, query: &str) -> Result<SearchResults, ApiError> {
        let mut path = format!(
            "/v1/search?q={}&type=track,album,artist,playlist&limit=8",
            percent_encode(query)
        );
        if let Some(market) = self.market.as_deref() {
            path.push_str("&market=");
            path.push_str(&percent_encode(market));
        }
        let raw: RawSearch = Self::require_json(self.get_json(&path)?, "search")?;
        Ok(parse_search(raw))
    }

    pub fn saved_albums(&mut self, offset: usize, limit: usize) -> Result<Page<Album>, ApiError> {
        let path = format!("/v1/me/albums?limit={limit}&offset={offset}");
        let raw: RawPaging<Option<RawSavedAlbum>> =
            Self::require_json(self.get_json(&path)?, "saved albums")?;
        Ok(parse_saved_albums(raw, offset))
    }

    pub fn saved_playlists(
        &mut self,
        offset: usize,
        limit: usize,
    ) -> Result<Page<crate::model::Playlist>, ApiError> {
        let path = format!("/v1/me/playlists?limit={limit}&offset={offset}");
        let raw: RawPaging<Option<crate::model::RawPlaylist>> =
            Self::require_json(self.get_json(&path)?, "playlists")?;
        Ok(parse_playlists(raw, offset))
    }

    pub fn saved_tracks(&mut self, offset: usize, limit: usize) -> Result<Page<Track>, ApiError> {
        let path = format!("/v1/me/tracks?limit={limit}&offset={offset}");
        let raw: RawPaging<Option<RawSavedTrack>> =
            Self::require_json(self.get_json(&path)?, "liked songs")?;
        Ok(parse_saved_tracks(raw, offset))
    }

    pub fn recently_played(&mut self, limit: usize) -> Result<Vec<Track>, ApiError> {
        let path = format!("/v1/me/player/recently-played?limit={limit}");
        let raw: RawRecentlyPlayed =
            Self::require_json(self.get_json(&path)?, "recently played tracks")?;
        Ok(parse_recently_played(raw))
    }

    pub fn top_tracks(&mut self, limit: usize) -> Result<Vec<Track>, ApiError> {
        let path = format!("/v1/me/top/tracks?limit={limit}&time_range=medium_term");
        let raw: RawPaging<Option<RawTrack>> =
            Self::require_json(self.get_json(&path)?, "top tracks")?;
        Ok(parse_top_tracks(raw))
    }

    pub fn album(&mut self, album_id: &str) -> Result<AlbumDetail, ApiError> {
        let path = format!("/v1/albums/{}", percent_encode(album_id));
        let raw: RawAlbum = Self::require_json(self.get_json(&path)?, "album")?;
        Ok(parse_album_detail(raw))
    }

    pub fn album_tracks(
        &mut self,
        album_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Page<Track>, ApiError> {
        let path = format!(
            "/v1/albums/{}/tracks?limit={limit}&offset={offset}",
            percent_encode(album_id)
        );
        let raw: RawPaging<Option<RawTrack>> =
            Self::require_json(self.get_json(&path)?, "album tracks")?;
        Ok(parse_album_tracks_page(raw, offset, album_id))
    }

    pub fn playlist_metadata(&mut self, playlist_id: &str) -> Result<Playlist, ApiError> {
        let path = format!(
            "/v1/playlists/{}?fields=id,name,uri,images,owner(display_name)",
            percent_encode(playlist_id)
        );
        let raw: RawPlaylist = Self::require_json(self.get_json(&path)?, "playlist metadata")?;
        Ok(parse_playlist(&raw))
    }

    pub fn playlist_tracks(
        &mut self,
        playlist_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Page<Track>, ApiError> {
        let path = playlist_items_path(playlist_id, offset, limit);
        let raw: RawPaging<Option<RawPlaylistTrack>> = Self::require_json(
            self.get_json(&path)
                .map_err(friendly_playlist_items_error)?,
            "playlist items",
        )?;
        Ok(parse_playlist_tracks(raw, offset))
    }

    pub fn artist(&mut self, artist_id: &str) -> Result<Artist, ApiError> {
        let path = format!("/v1/artists/{}", percent_encode(artist_id));
        let raw: RawArtist = Self::require_json(self.get_json(&path)?, "artist")?;
        Ok(parse_artist(raw))
    }

    pub fn artist_top_tracks(&mut self, artist_id: &str) -> Result<Vec<Track>, ApiError> {
        let market = self.market.as_deref().unwrap_or("US");
        let path = format!(
            "/v1/artists/{}/top-tracks?market={}",
            percent_encode(artist_id),
            percent_encode(market)
        );
        let raw: RawArtistTopTracks =
            Self::require_json(self.get_json(&path)?, "artist top tracks")?;
        Ok(parse_artist_top_tracks(raw))
    }

    pub fn search_artist_tracks(&mut self, artist_name: &str) -> Result<Vec<Track>, ApiError> {
        let path = artist_track_search_path(artist_name);
        let raw: RawSearch = Self::require_json(self.get_json(&path)?, "artist track search")?;
        Ok(parse_search(raw).tracks)
    }

    pub fn artist_albums(&mut self, artist_id: &str) -> Result<Vec<Album>, ApiError> {
        let path = format!(
            "/v1/artists/{}/albums?include_groups=album,single&limit=20",
            percent_encode(artist_id)
        );
        let raw: RawPaging<Option<RawAlbum>> =
            Self::require_json(self.get_json(&path)?, "artist albums")?;
        Ok(parse_artist_albums(raw))
    }

    pub fn track_is_saved(&mut self, track_id: &str) -> Result<bool, ApiError> {
        let path = library_contains_path(track_id);
        let saved: Vec<bool> = Self::require_json(self.get_json(&path)?, "liked status")?;
        Ok(saved.first().copied().unwrap_or(false))
    }

    pub fn set_track_saved(&mut self, track_id: &str, saved: bool) -> Result<(), ApiError> {
        let path = library_tracks_path(track_id);
        let method = if saved { "PUT" } else { "DELETE" };
        self.send(method, &path, None).map(|_| ())
    }
}

pub fn cache_read<T: DeserializeOwned>(host: &mut HostClient<'_>, key: &str) -> Option<T> {
    match host.cache_get(key) {
        Ok(Some(raw)) => match serde_json::from_str::<T>(&raw) {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("runecall-spotify: could not decode cache entry {key}: {error}");
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            eprintln!("runecall-spotify: cache read failed for {key}: {error}");
            None
        }
    }
}

pub fn cache_write<T: Serialize>(host: &mut HostClient<'_>, key: &str, value: &T) {
    cache_write_with_ttl(host, key, value, CACHE_TTL_SECS);
}

pub fn cache_write_with_ttl<T: Serialize>(
    host: &mut HostClient<'_>,
    key: &str,
    value: &T,
    ttl_secs: u64,
) {
    let raw = match serde_json::to_string(value) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("runecall-spotify: could not encode cache entry {key}: {error}");
            return;
        }
    };
    if let Err(error) = host.cache_set(key, raw, ttl_secs) {
        eprintln!("runecall-spotify: cache write failed for {key}: {error}");
    }
}

pub fn read_context_tracks(
    host: &mut HostClient<'_>,
    context_uri: &str,
) -> Option<CachedContextTracks> {
    cache_read::<ContextTrackCache>(host, CACHE_CONTEXT_TRACKS)?
        .entries
        .get(context_uri)
        .cloned()
}

pub fn write_context_tracks(host: &mut HostClient<'_>, entry: &CachedContextTracks) {
    let mut cache = cache_read::<ContextTrackCache>(host, CACHE_CONTEXT_TRACKS).unwrap_or_default();
    if !cache.entries.contains_key(&entry.context_uri)
        && cache.entries.len() >= CONTEXT_TRACK_CACHE_LIMIT
        && let Some(oldest_key) = cache.entries.keys().next().cloned()
    {
        cache.entries.remove(&oldest_key);
    }
    cache
        .entries
        .insert(entry.context_uri.clone(), entry.clone());
    cache_write_with_ttl(
        host,
        CACHE_CONTEXT_TRACKS,
        &cache,
        CACHE_CONTEXT_TRACKS_TTL_SECS,
    );
}

pub fn clear_playback_cache(host: &mut HostClient<'_>) {
    if let Err(error) = host.cache_delete(CACHE_LAST_PLAYBACK) {
        eprintln!("runecall-spotify: could not clear playback cache: {error}");
    }
}

pub fn clear_user_cache(host: &mut HostClient<'_>) {
    for key in CACHE_KEYS {
        if let Err(error) = host.cache_delete(key) {
            eprintln!("runecall-spotify: cache delete failed for {key}: {error}");
        }
    }
}

pub fn load_albums_page(
    host: &mut HostClient<'_>,
    market: Option<&str>,
    offset: usize,
) -> Result<Page<Album>, ApiError> {
    if offset == 0
        && let Some(cached) = cache_read::<Page<Album>>(host, CACHE_ALBUMS)
    {
        return Ok(cached);
    }
    let mut api = SpotifyApi::new(host, market);
    let page = api.saved_albums(offset, PAGE_SIZE)?;
    drop(api);
    if offset == 0 {
        cache_write(host, CACHE_ALBUMS, &page);
    }
    Ok(page)
}

pub fn load_playlists_page(
    host: &mut HostClient<'_>,
    market: Option<&str>,
    offset: usize,
) -> Result<Page<crate::model::Playlist>, ApiError> {
    if offset == 0
        && let Some(cached) = cache_read::<Page<crate::model::Playlist>>(host, CACHE_PLAYLISTS)
    {
        return Ok(cached);
    }
    let mut api = SpotifyApi::new(host, market);
    let page = api.saved_playlists(offset, PAGE_SIZE)?;
    drop(api);
    if offset == 0 {
        cache_write(host, CACHE_PLAYLISTS, &page);
    }
    Ok(page)
}

pub fn load_liked_page(
    host: &mut HostClient<'_>,
    market: Option<&str>,
    offset: usize,
) -> Result<Page<Track>, ApiError> {
    if offset == 0
        && let Some(cached) = cache_read::<Page<Track>>(host, CACHE_LIKED)
    {
        return Ok(cached);
    }
    let mut api = SpotifyApi::new(host, market);
    let page = api.saved_tracks(offset, PAGE_SIZE)?;
    drop(api);
    if offset == 0 {
        cache_write(host, CACHE_LIKED, &page);
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn classifies_no_content_success_and_unauthorized() {
        let none = BTreeMap::new();
        assert_eq!(classify_response(204, &none, ""), ResponseClass::NoContent);
        assert_eq!(classify_response(200, &none, "{}"), ResponseClass::Success);
        assert_eq!(
            classify_response(401, &none, r#"{"error":{"message":"expired"}}"#),
            ResponseClass::Unauthorized
        );
        assert_eq!(
            classify_response(500, &none, "{}"),
            ResponseClass::ServerError
        );
    }

    #[test]
    fn classifies_not_found_and_no_active_device_bodies() {
        let none = BTreeMap::new();
        let body =
            r#"{"error":{"status":404,"message":"No active device","reason":"NO_ACTIVE_DEVICE"}}"#;
        assert_eq!(
            classify_response(404, &none, body),
            ResponseClass::NotFound {
                no_active_device: true
            }
        );
        assert_eq!(
            classify_response(404, &none, "{}"),
            ResponseClass::NotFound {
                no_active_device: false
            }
        );
        assert_eq!(
            classify_response(403, &none, body),
            ResponseClass::NoActiveDevice
        );
    }

    #[test]
    fn classifies_rate_limits_and_reads_retry_after_case_insensitively() {
        let none = BTreeMap::new();
        let with_header = headers(&[("Retry-After", "17")]);
        assert_eq!(
            classify_response(429, &with_header, "{}"),
            ResponseClass::RateLimited {
                retry_after_secs: Some(17)
            }
        );
        assert_eq!(
            rate_limit_message(Some(17)),
            "Spotify rate limit reached. Try again in 17 seconds."
        );
        assert_eq!(
            classify_response(429, &none, "{}"),
            ResponseClass::RateLimited {
                retry_after_secs: None
            }
        );
        assert_eq!(
            rate_limit_message(None),
            "Spotify rate limit reached. Try again shortly."
        );
        assert_eq!(header_value(&with_header, "retry-after"), Some("17"));
    }

    #[test]
    fn extracts_spotify_error_messages_without_leaking_raw_html() {
        assert_eq!(
            spotify_error_message(r#"{"error":{"status":400,"message":"Invalid market"}}"#)
                .as_deref(),
            Some("Invalid market")
        );
        assert_eq!(spotify_error_message("<html>bad gateway</html>"), None);
    }

    #[test]
    fn classifies_restriction_violated_and_recoverable_playback_errors() {
        let restriction = ApiError::new(
            ApiErrorKind::ClientError(403),
            "Player command failed: Restriction violated",
        );
        assert!(restriction.is_restriction_violated());
        assert!(restriction.is_recoverable_playback_error());
        assert!(!restriction.is_no_active_device());
        assert!(!restriction.is_server_error());

        let uppercase = ApiError::new(
            ApiErrorKind::ClientError(403),
            "PLAYER COMMAND FAILED: RESTRICTION VIOLATED",
        );
        assert!(uppercase.is_restriction_violated());
        assert!(uppercase.is_recoverable_playback_error());
    }

    #[test]
    fn restriction_violated_requires_403_and_matching_message() {
        let other_403 = ApiError::new(
            ApiErrorKind::ClientError(403),
            "Player command failed: Premium required",
        );
        assert!(!other_403.is_restriction_violated());
        assert!(!other_403.is_recoverable_playback_error());

        let other_status = ApiError::new(ApiErrorKind::ClientError(400), "Restriction violated");
        assert!(!other_status.is_restriction_violated());
        assert!(!other_status.is_recoverable_playback_error());

        let server_with_message =
            ApiError::new(ApiErrorKind::ServerError(500), "Restriction violated");
        assert!(!server_with_message.is_restriction_violated());
        assert!(!server_with_message.is_recoverable_playback_error());
    }

    #[test]
    fn classifies_server_errors_and_existing_playback_failures() {
        let server = ApiError::new(ApiErrorKind::ServerError(500), "Server error.");
        assert!(server.is_server_error());
        assert!(!server.is_recoverable_playback_error());

        let no_active = ApiError::new(
            ApiErrorKind::NotFound {
                no_active_device: true,
            },
            "No active device",
        );
        assert!(no_active.is_no_active_device());
        assert!(no_active.is_recoverable_playback_error());
        assert!(!no_active.is_restriction_violated());

        let rate_limited = ApiError::new(
            ApiErrorKind::RateLimited {
                retry_after_secs: Some(10),
            },
            "Spotify rate limit reached.",
        );
        assert!(!rate_limited.is_recoverable_playback_error());
        assert!(!rate_limited.is_server_error());
    }

    #[test]
    fn builds_february_2026_playlist_and_library_paths() {
        assert_eq!(
            playlist_items_path("playlist-1", 50, 50),
            "/v1/playlists/playlist-1/items?limit=50&offset=50"
        );
        assert_eq!(
            library_contains_path("track-1"),
            "/v1/me/library/contains?uris=spotify%3Atrack%3Atrack-1"
        );
        assert_eq!(
            library_tracks_path("track-1"),
            "/v1/me/library?uris=spotify%3Atrack%3Atrack-1"
        );
        assert_eq!(
            artist_track_search_path("Daft Punk"),
            "/v1/search?q=artist%3A%22Daft%20Punk%22&type=track&limit=10"
        );
    }

    #[test]
    fn playlist_items_forbidden_maps_to_developer_mode_message() {
        let forbidden = ApiError::new(ApiErrorKind::ClientError(403), "Forbidden");
        let friendly = friendly_playlist_items_error(forbidden);
        assert_eq!(friendly.kind, ApiErrorKind::ClientError(403));
        assert_eq!(friendly.message, PLAYLIST_ITEMS_FORBIDDEN_MESSAGE);
        assert!(friendly.message.contains("Developer Mode"));
        assert!(friendly.message.contains("other users"));

        let rate_limited = ApiError::new(
            ApiErrorKind::RateLimited {
                retry_after_secs: Some(3),
            },
            "Slow down",
        );
        let unchanged = friendly_playlist_items_error(rate_limited.clone());
        assert_eq!(unchanged, rate_limited);
    }

    #[test]
    fn detects_failed_oauth_refresh_errors_case_insensitively() {
        use runecall_plugin_sdk::proto::rpc::{ERR_HOST_SERVICE, RpcError};

        for message in [
            "OAuth refresh failed: invalid_grant",
            "OAuth error: invalid_token",
            "Token was revoked by user",
            "Token endpoint returned HTTP 400",
            "Refresh request failed with http 401",
        ] {
            let error = SdkError::Rpc(RpcError::new(ERR_HOST_SERVICE, message));
            assert!(error_indicates_failed_refresh(&error), "{message}");
        }

        for transient in [
            "network unreachable",
            "OAuth token refresh failed: connection timed out",
            "Could not refresh token: DNS lookup failed",
            "token refresh HTTP 503",
        ] {
            let error = SdkError::Rpc(RpcError::new(ERR_HOST_SERVICE, transient));
            assert!(!error_indicates_failed_refresh(&error), "{transient}");
        }
    }

    #[test]
    fn is_no_active_device_ignores_non_device_404s() {
        let missing_track = ApiError::new(
            ApiErrorKind::NotFound {
                no_active_device: false,
            },
            "Resource not found",
        );
        assert!(!missing_track.is_no_active_device());

        let no_active = ApiError::new(
            ApiErrorKind::NotFound {
                no_active_device: true,
            },
            "Player command failed: No active device found",
        );
        assert!(no_active.is_no_active_device());
        assert!(
            ApiError::new(ApiErrorKind::NoActiveDevice, "No active device").is_no_active_device()
        );
    }
}
