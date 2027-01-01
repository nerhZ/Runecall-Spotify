#![deny(unsafe_code)]

mod api;
mod connect;
mod index;
mod model;
#[cfg(test)]
mod tests;
mod util;
mod views;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use runecall_plugin_sdk::builders::*;
use runecall_plugin_sdk::proto::PROTOCOL_VERSION;
use runecall_plugin_sdk::proto::capabilities;
use runecall_plugin_sdk::proto::rpc::{
    ActionInvokedParams, CommandIndexSyncParams, CommandNoViewParams, CommandOpenParams,
    CommandOutcome, ERR_INVALID_PARAMS, FormSubmittedParams, IndexSyncResult, InitializeParams,
    InitializeResult, LoadMoreParams, NavPoppedParams, OAuthAuthorizeParams, ReopenedParams,
    RpcError, SearchChangedParams,
};
use runecall_plugin_sdk::{HostClient, Plugin, SdkError, run_stdio};
use serde_json::{Value, json};

use crate::api::{
    AUTH_URL, ApiError, ApiErrorKind, CACHE_ALBUMS, CACHE_LIKED, CACHE_PLAYLISTS, CALLBACK_PATH,
    NO_DEVICE_MESSAGE, REDIRECT_PORTS, SCOPES, SpotifyApi, TOKEN_URL,
};
use crate::model::{
    Album, AlbumDetail, Artist, CachedContextTracks, ContextTrackCache, Device, Page, Playback,
    Playlist, SearchResults, Track, inherit_album_track_metadata, merge_track_results,
};
use crate::util::id_from_spotify_uri;
use crate::views::{
    HomeData, LibraryState, LibraryTab, PlayingContext, PluginConfig, SearchScope, VIEW_ACCOUNT,
    VIEW_DEVICES, VIEW_NOW_PLAYING,
};

const PROGRAM_NAME: &str = "runecall-spotify";
const PLAYBACK_SYNC_ATTEMPTS: usize = 5;
const PLAYBACK_SYNC_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RootKind {
    #[default]
    Library,
    NowPlaying,
    Devices,
    Account,
}

impl RootKind {
    fn from_target(target: RootKind) -> Self {
        if target == Self::Account {
            Self::Library
        } else {
            target
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RootContext {
    kind: RootKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionState {
    Connected,
    NotConnected,
    RefreshFailed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SetupStep {
    #[default]
    OpenDashboard,
    RedirectUri,
    Connect,
}

#[derive(Clone, Debug)]
enum ViewContext {
    Root(RootContext),
    Album {
        view_id: String,
        detail: Option<AlbumDetail>,
        bound_context_uri: Option<String>,
    },
    AlbumDetail {
        view_id: String,
    },
    Playlist {
        view_id: String,
        playlist_id: String,
        title: String,
        uri: String,
        image_url: String,
        tracks: Vec<Track>,
        has_more: bool,
        next_offset: Option<usize>,
        bound_context_uri: Option<String>,
    },
    Artist {
        view_id: String,
    },
    TrackDetail {
        view_id: String,
    },
    Devices,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlaybackExpectation {
    is_playing: bool,
    track_id: Option<String>,
    track_uri: Option<String>,
    context_uri: Option<String>,
    match_context_only: bool,
    previous_track: Option<Track>,
}

impl PlaybackExpectation {
    fn playing(playback: Option<&Playback>) -> Self {
        let track = playback.and_then(|playback| playback.item.as_ref());
        Self {
            is_playing: true,
            track_id: track
                .map(|track| track.id.clone())
                .filter(|id| !id.is_empty()),
            track_uri: track
                .map(|track| track.uri.clone())
                .filter(|uri| !uri.is_empty()),
            context_uri: playback
                .and_then(|playback| playback.context_uri.clone())
                .filter(|uri| !uri.is_empty()),
            match_context_only: false,
            previous_track: None,
        }
    }

    fn playing_context(
        _playback: Option<&Playback>,
        context_uri: &str,
        first_track: Option<&Track>,
        previous_playback: Option<&Playback>,
    ) -> Self {
        let track = first_track;
        let previous_track = previous_playback
            .filter(|previous| {
                previous.context_uri.as_deref() == Some(context_uri)
                    || context_uri
                        .strip_prefix("spotify:album:")
                        .is_some_and(|album_id| {
                            previous
                                .item
                                .as_ref()
                                .and_then(|track| track.album_id.as_deref())
                                == Some(album_id)
                        })
            })
            .and_then(|previous| previous.item.clone());
        Self {
            is_playing: true,
            track_id: track
                .map(|track| track.id.clone())
                .filter(|id| !id.is_empty()),
            track_uri: track
                .map(|track| track.uri.clone())
                .filter(|uri| !uri.is_empty()),
            context_uri: (!context_uri.is_empty()).then(|| context_uri.to_string()),
            match_context_only: true,
            previous_track,
        }
    }

    fn previous_track_matches(&self, item: Option<&Track>) -> bool {
        let Some(previous) = self.previous_track.as_ref() else {
            return false;
        };
        item.is_some_and(|item| track_identity_matches(item, &previous.id, &previous.uri))
    }

    fn matches(&self, playback: &Playback) -> bool {
        if playback.is_playing != self.is_playing {
            return false;
        }
        let item = playback.item.as_ref();
        let expects_track = self.track_id.as_deref().is_some_and(|id| !id.is_empty())
            || self.track_uri.as_deref().is_some_and(|uri| !uri.is_empty());
        let track_matches = if expects_track {
            item.is_some_and(|item| {
                let id_matches = self
                    .track_id
                    .as_deref()
                    .filter(|id| !id.is_empty())
                    .is_some_and(|expected| !item.id.is_empty() && item.id == expected);
                let uri_matches = self
                    .track_uri
                    .as_deref()
                    .filter(|uri| !uri.is_empty())
                    .is_some_and(|expected| !item.uri.is_empty() && item.uri == expected);
                id_matches || uri_matches
            })
        } else {
            false
        };
        let playback_context = playback
            .context_uri
            .as_deref()
            .filter(|uri| !uri.is_empty());
        let context_matches = self
            .context_uri
            .as_deref()
            .filter(|uri| !uri.is_empty())
            .is_some_and(|expected_context| {
                if playback_context.is_some() {
                    return playback_context == Some(expected_context);
                }
                if let Some(album_id) = expected_context.strip_prefix("spotify:album:") {
                    return item.and_then(|track| track.album_id.as_deref()) == Some(album_id);
                }
                false
            });
        if self.context_uri.is_some() {
            if self.match_context_only {
                if expects_track && track_matches {
                    return context_matches || playback_context.is_none();
                }
                return context_matches && !self.previous_track_matches(item);
            }
            if expects_track {
                return track_matches;
            }
            return context_matches;
        }
        if expects_track {
            return track_matches;
        }
        if !self.is_playing {
            return true;
        }
        item.is_some()
    }
}

#[derive(Clone, Debug)]
struct PendingPlayback {
    expectation: PlaybackExpectation,
    expires_at: Instant,
    previous_playback: Option<Playback>,
    previous_playing_context: Option<PlayingContext>,
}

impl PendingPlayback {
    fn new(expectation: PlaybackExpectation) -> Self {
        Self {
            expectation,
            expires_at: Instant::now() + PLAYBACK_SYNC_TIMEOUT,
            previous_playback: None,
            previous_playing_context: None,
        }
    }

    fn with_previous(
        expectation: PlaybackExpectation,
        previous_playback: Option<Playback>,
        previous_playing_context: Option<PlayingContext>,
    ) -> Self {
        Self {
            expectation,
            expires_at: Instant::now() + PLAYBACK_SYNC_TIMEOUT,
            previous_playback,
            previous_playing_context,
        }
    }
}

fn context_type_from_uri(uri: &str) -> Option<String> {
    uri.strip_prefix("spotify:")
        .and_then(|rest| rest.split(':').next())
        .filter(|kind| !kind.is_empty())
        .map(str::to_string)
}

fn track_identity_matches(track: &Track, id: &str, uri: &str) -> bool {
    (!id.is_empty() && track.id == id) || (!uri.is_empty() && track.uri == uri)
}

fn context_cache_uri(context_type: &str, id: &str) -> String {
    format!("spotify:{context_type}:{id}")
}

fn track_matches_query(track: &Track, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return false;
    }
    track.name.to_lowercase().contains(&query)
        || track
            .artists
            .iter()
            .any(|artist| artist.to_lowercase().contains(&query))
        || track
            .album_name
            .as_deref()
            .is_some_and(|album| album.to_lowercase().contains(&query))
}

fn track_reconcile_key(track: &Track) -> String {
    if !track.id.is_empty() {
        format!("id:{}", track.id)
    } else if !track.uri.is_empty() {
        format!("uri:{}", track.uri)
    } else {
        format!("name:{}:{}", track.name, track.artist_line())
    }
}

fn reconcile_recent_tracks(existing: &[Track], fresh: &[Track]) -> Vec<Track> {
    if existing.is_empty() {
        return fresh.to_vec();
    }
    let existing_keys: HashSet<String> = existing.iter().map(track_reconcile_key).collect();
    let fresh_by_key: HashMap<String, &Track> = fresh
        .iter()
        .map(|track| (track_reconcile_key(track), track))
        .collect();
    let mut result = Vec::with_capacity(fresh.len());
    let mut seen = HashSet::new();
    for track in fresh {
        let key = track_reconcile_key(track);
        if !existing_keys.contains(&key) && seen.insert(key) {
            result.push(track.clone());
        }
    }
    for track in existing {
        let key = track_reconcile_key(track);
        if let Some(updated) = fresh_by_key.get(&key)
            && seen.insert(key)
        {
            result.push((*updated).clone());
        }
    }
    result
}

fn reconcile_top_tracks(existing: &[Track], fresh: &[Track]) -> Vec<Track> {
    if existing.is_empty() {
        return fresh.to_vec();
    }
    let fresh_by_key: HashMap<String, &Track> = fresh
        .iter()
        .map(|track| (track_reconcile_key(track), track))
        .collect();
    let mut result = Vec::with_capacity(fresh.len());
    let mut seen = HashSet::new();
    for track in existing {
        let key = track_reconcile_key(track);
        if let Some(updated) = fresh_by_key.get(&key)
            && seen.insert(key)
        {
            result.push((*updated).clone());
        }
    }
    for track in fresh {
        let key = track_reconcile_key(track);
        if seen.insert(key) {
            result.push(track.clone());
        }
    }
    result
}

#[derive(Debug)]
struct SpotifyPlugin {
    preferences: BTreeMap<String, Value>,
    config: PluginConfig,
    connected: bool,
    root: RootKind,
    setup_target: RootKind,
    setup_step: SetupStep,
    setup_field_error: Option<String>,
    nav_stack: Vec<ViewContext>,
    library: LibraryState,
    playback: Option<Playback>,
    confirmed_track: Option<Track>,
    pending_playback: Option<PendingPlayback>,
    playing_context: Option<PlayingContext>,
    playlist_cache: HashMap<String, Playlist>,
    played_history: Vec<Track>,
    local_recent: Vec<Track>,
    devices: Vec<Device>,
    devices_error: Option<String>,
    now_playing_error: Option<String>,
}

impl Default for SpotifyPlugin {
    fn default() -> Self {
        Self {
            preferences: BTreeMap::new(),
            config: PluginConfig::default(),
            connected: false,
            root: RootKind::Library,
            setup_target: RootKind::Library,
            setup_step: SetupStep::default(),
            setup_field_error: None,
            nav_stack: Vec::new(),
            library: LibraryState::default(),
            playback: None,
            confirmed_track: None,
            pending_playback: None,
            playing_context: None,
            playlist_cache: HashMap::new(),
            played_history: Vec::new(),
            local_recent: Vec::new(),
            devices: Vec::new(),
            devices_error: None,
            now_playing_error: None,
        }
    }
}

fn preference_text(preferences: &BTreeMap<String, Value>, key: &str) -> String {
    preferences
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn normalize_config(config: PluginConfig) -> PluginConfig {
    PluginConfig {
        client_id: config.client_id.trim().to_string(),
        market: config.market.trim().to_ascii_uppercase(),
        preferred_device: config.preferred_device.trim().to_string(),
    }
}

fn is_valid_spotify_client_id(client_id: &str) -> bool {
    let client_id = client_id.trim();
    client_id.len() == 32 && client_id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn error_toast(title: impl Into<String>, message: impl Into<String>) -> Toast {
    Toast {
        title: title.into(),
        message: Some(message.into()),
        style: ToastStyle::Error,
    }
}

fn success_toast(title: impl Into<String>, message: impl Into<String>) -> Toast {
    Toast {
        title: title.into(),
        message: Some(message.into()),
        style: ToastStyle::Success,
    }
}

fn info_toast(title: impl Into<String>, message: impl Into<String>) -> Toast {
    Toast {
        title: title.into(),
        message: Some(message.into()),
        style: ToastStyle::Info,
    }
}

fn toast_for_api_error(error: &ApiError) -> Toast {
    match &error.kind {
        ApiErrorKind::Unauthorized => Toast {
            title: "Spotify session expired".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
        ApiErrorKind::NoDevice => Toast {
            title: NO_DEVICE_MESSAGE.to_string(),
            message: None,
            style: ToastStyle::Error,
        },
        ApiErrorKind::RateLimited { retry_after_secs } => Toast {
            title: "Spotify rate limit reached".to_string(),
            message: Some(match retry_after_secs {
                Some(seconds) => format!("Try again in {seconds} seconds."),
                None => "Try again shortly.".to_string(),
            }),
            style: ToastStyle::Error,
        },
        ApiErrorKind::NotFound { .. } => Toast {
            title: "Spotify item not found".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
        ApiErrorKind::NoActiveDevice => Toast {
            title: "No active Spotify playback".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
        ApiErrorKind::Network => Toast {
            title: "Could not reach Spotify".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
        ApiErrorKind::Parse => Toast {
            title: "Spotify returned an unexpected response".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
        ApiErrorKind::ClientError(_) | ApiErrorKind::ServerError(_) => Toast {
            title: "Spotify request failed".to_string(),
            message: Some(error.message.clone()),
            style: ToastStyle::Error,
        },
    }
}

fn payload_text<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn payload_position(payload: &Value) -> usize {
    payload
        .get("position")
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
        })
        .unwrap_or(0) as usize
}

fn resolve_object_id(id: &str, uri: &str) -> String {
    let id = id.trim();
    if !id.is_empty() {
        return id.to_string();
    }
    id_from_spotify_uri(uri.trim()).unwrap_or_default()
}

fn finalize_push(loading_pushed: bool, view: impl IntoView) -> RenderFrame {
    if loading_pushed {
        RenderFrame::replace(view)
    } else {
        RenderFrame::push(view)
    }
}

fn emit_replace_logged(host: &mut HostClient<'_>, frame: &RenderFrame, label: &str) {
    if let Err(error) = host.emit_render(frame) {
        eprintln!("{PROGRAM_NAME}: failed to emit {label} frame: {error}");
    }
}

fn append_auto_load_page<T>(page: &mut Page<T>, offset: usize, next_page: Page<T>) {
    let next_offset = next_page.next_offset.filter(|next| *next > offset);
    page.items.extend(next_page.items);
    page.total = next_page.total.max(page.items.len());
    page.next_offset = next_offset;
}

fn auto_load_page<'h, T, F, P>(
    page: &mut Page<T>,
    host: &mut HostClient<'h>,
    mut fetch: F,
    mut on_progress: P,
) -> Result<Option<Toast>, ApiError>
where
    F: FnMut(&mut HostClient<'h>, usize) -> Result<Page<T>, ApiError>,
    P: FnMut(&Page<T>) -> RenderFrame,
{
    while let Some(offset) = page.next_offset {
        match fetch(host, offset) {
            Ok(next_page) => {
                append_auto_load_page(page, offset, next_page);
                if page.next_offset.is_some() {
                    let frame = on_progress(page);
                    emit_replace_logged(host, &frame, "search progress");
                }
            }
            Err(error) if error.is_unauthorized() => return Err(error),
            Err(error) => return Ok(Some(toast_for_api_error(&error))),
        }
    }
    Ok(None)
}

fn filter_artist_search_tracks(tracks: Vec<Track>, artist_name: &str) -> Vec<Track> {
    let needle = artist_name.trim().to_lowercase();
    if needle.is_empty() {
        return tracks;
    }
    let matching: Vec<Track> = tracks
        .iter()
        .filter(|track| {
            track
                .artists
                .iter()
                .any(|artist| artist.trim().to_lowercase() == needle)
        })
        .cloned()
        .collect();
    if matching.is_empty() {
        tracks
    } else {
        matching
    }
}

fn fetch_artist_bundle(
    host: &mut HostClient<'_>,
    market: Option<&str>,
    artist_id: &str,
) -> Result<(Artist, Vec<Track>, Vec<Album>), ApiError> {
    let mut spotify = SpotifyApi::new(host, market);
    let artist = spotify.artist(artist_id)?;
    let top_tracks = match spotify.artist_top_tracks(artist_id) {
        Ok(tracks) => tracks,
        Err(error) if error.is_unauthorized() => return Err(error),
        Err(error)
            if matches!(
                &error.kind,
                ApiErrorKind::ClientError(403) | ApiErrorKind::NotFound { .. }
            ) =>
        {
            eprintln!(
                "{PROGRAM_NAME}: artist top tracks unavailable ({error}); falling back to track search"
            );
            match spotify.search_artist_tracks(&artist.name) {
                Ok(tracks) => filter_artist_search_tracks(tracks, &artist.name),
                Err(fallback_error) if fallback_error.is_unauthorized() => {
                    return Err(fallback_error);
                }
                Err(fallback_error) => {
                    eprintln!(
                        "{PROGRAM_NAME}: artist track search fallback failed: {fallback_error}"
                    );
                    Vec::new()
                }
            }
        }
        Err(error) => {
            eprintln!("{PROGRAM_NAME}: failed to load artist top tracks: {error}");
            Vec::new()
        }
    };
    let albums = match spotify.artist_albums(artist_id) {
        Ok(albums) => albums,
        Err(error) if error.is_unauthorized() => return Err(error),
        Err(error) => {
            eprintln!("{PROGRAM_NAME}: failed to load artist albums: {error}");
            Vec::new()
        }
    };
    Ok((artist, top_tracks, albums))
}

fn save_settings(host: &mut HostClient<'_>, config: &PluginConfig) -> Result<(), SdkError> {
    host.secrets_set("client_id", config.client_id.clone())?;
    host.secrets_set("market", config.market.clone())?;
    host.secrets_set("preferred_device", config.preferred_device.clone())?;
    Ok(())
}

fn playback_started_toast(result: &connect::PlaybackResult, title: &str) -> Toast {
    let message = match result.device_name.as_deref() {
        Some(device) => format!("Playing on {device}"),
        None if !title.is_empty() => format!("Now playing {title}"),
        None => "Playback started".to_string(),
    };
    success_toast("Playing", message)
}

fn playback_paused_toast(result: &connect::PlaybackResult) -> Toast {
    let message = match result.device_name.as_deref() {
        Some(device) => format!("Paused on {device}"),
        None => "Playback paused".to_string(),
    };
    success_toast("Paused", message)
}

impl SpotifyPlugin {
    fn read_setting(&self, host: &mut HostClient<'_>, key: &str) -> String {
        match host.secrets_get(key) {
            Ok(Some(value)) => value,
            Ok(None) => preference_text(&self.preferences, key),
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: could not read setting {key}: {error}");
                preference_text(&self.preferences, key)
            }
        }
    }

    fn resolve_config(&mut self, host: &mut HostClient<'_>) -> PluginConfig {
        let config = PluginConfig {
            client_id: self.read_setting(host, "client_id"),
            market: self.read_setting(host, "market"),
            preferred_device: self.read_setting(host, "preferred_device"),
        };
        normalize_config(config)
    }

    fn has_token(&mut self, host: &mut HostClient<'_>) -> ConnectionState {
        match host.oauth_token("spotify", false) {
            Ok(Some(token)) if !token.access_token.trim().is_empty() => ConnectionState::Connected,
            Ok(_) => ConnectionState::NotConnected,
            Err(error) => {
                self.connected = false;
                if api::error_indicates_failed_refresh(&error) {
                    eprintln!(
                        "{PROGRAM_NAME}: stored Spotify token could not be refreshed: {error}"
                    );
                    let _ = host.oauth_delete("spotify");
                    ConnectionState::RefreshFailed
                } else {
                    eprintln!("{PROGRAM_NAME}: could not reach Spotify token service: {error}");
                    ConnectionState::NotConnected
                }
            }
        }
    }

    fn prepare_connected(&mut self, host: &mut HostClient<'_>) -> ConnectionState {
        self.config = self.resolve_config(host);
        let state = self.has_token(host);
        if state == ConnectionState::RefreshFailed {
            self.connected = false;
            return state;
        }
        if state != ConnectionState::Connected || self.config.client_id.is_empty() {
            self.connected = false;
            return ConnectionState::NotConnected;
        }
        self.connected = true;
        ConnectionState::Connected
    }

    fn show_connection_setup(&mut self, target: RootKind, state: ConnectionState) -> RenderFrame {
        if state == ConnectionState::Connected {
            return self.show_account_form(target, None);
        }
        self.connected = false;
        let has_saved_client_id = !self.config.client_id.trim().is_empty();
        let frame = if has_saved_client_id {
            self.show_account_form(target, None)
        } else {
            self.show_setup_step_one(target)
        };
        if state == ConnectionState::RefreshFailed {
            frame.with_toast(Toast {
                title: "Spotify session expired - press Enter to reconnect".to_string(),
                message: None,
                style: ToastStyle::Error,
            })
        } else {
            frame
        }
    }

    fn root_view_id(&self) -> String {
        match self.root {
            RootKind::Library => views::library_root_view_id(&self.library).to_string(),
            RootKind::NowPlaying => VIEW_NOW_PLAYING.to_string(),
            RootKind::Devices => VIEW_DEVICES.to_string(),
            RootKind::Account => match self.setup_step {
                SetupStep::OpenDashboard => views::VIEW_SETUP_CREATE_APP.to_string(),
                SetupStep::RedirectUri => views::VIEW_SETUP_REDIRECT_URI.to_string(),
                SetupStep::Connect => VIEW_ACCOUNT.to_string(),
            },
        }
    }

    fn context_id(&self, context: &ViewContext) -> String {
        match context {
            ViewContext::Root(_) => self.root_view_id(),
            ViewContext::Album { view_id, .. }
            | ViewContext::AlbumDetail { view_id }
            | ViewContext::Artist { view_id }
            | ViewContext::TrackDetail { view_id }
            | ViewContext::Playlist { view_id, .. } => view_id.clone(),
            ViewContext::Devices => VIEW_DEVICES.to_string(),
        }
    }

    fn merge_recent_tracks(
        local: &[Track],
        remote: &[Track],
        current_track_id: Option<&str>,
    ) -> Vec<Track> {
        let mut seen = HashSet::new();
        let mut merged = Vec::with_capacity(10);
        for track in local.iter().chain(remote.iter()) {
            if track.id.is_empty() {
                continue;
            }
            if current_track_id.is_some_and(|current| current == track.id) {
                continue;
            }
            if seen.insert(track.id.clone()) {
                merged.push(track.clone());
                if merged.len() >= 10 {
                    break;
                }
            }
        }
        merged
    }

    fn record_recent_track(&mut self, host: &mut HostClient<'_>, track: Track) {
        if track.id.is_empty() || track.uri.is_empty() {
            return;
        }
        self.local_recent.retain(|existing| existing.id != track.id);
        self.local_recent.insert(0, track.clone());
        self.local_recent.truncate(10);
        if let Ok(raw) = serde_json::to_string(&self.local_recent) {
            let _ = host.cache_set(
                api::CACHE_LOCAL_RECENT,
                raw,
                api::CACHE_LOCAL_RECENT_TTL_SECS,
            );
        }
        if let Some(home) = self.library.home.as_mut() {
            let current_id = self
                .playback
                .as_ref()
                .and_then(|p| p.item.as_ref())
                .map(|t| t.id.as_str());
            home.recently_played.retain(|existing| {
                existing.id != track.id && Some(existing.id.as_str()) != current_id
            });
            home.recently_played.insert(0, track);
            home.recently_played.truncate(10);
        }
    }

    fn is_now_playing_root(&self) -> bool {
        matches!(
            self.nav_stack.last(),
            Some(ViewContext::Root(RootContext {
                kind: RootKind::NowPlaying,
                ..
            }))
        )
    }

    fn set_root(&mut self, kind: RootKind, target: RootKind) {
        self.root = kind;
        self.setup_target = target;
        self.nav_stack = vec![ViewContext::Root(RootContext { kind })];
    }

    fn show_setup_step_one(&mut self, target: RootKind) -> RenderFrame {
        self.set_root(RootKind::Account, target);
        self.setup_step = SetupStep::OpenDashboard;
        self.setup_field_error = None;
        RenderFrame::replace(views::build_setup_step_one_view()).clear_status_bar()
    }

    fn show_setup_step_two(&mut self, target: RootKind) -> RenderFrame {
        self.set_root(RootKind::Account, target);
        self.setup_step = SetupStep::RedirectUri;
        self.setup_field_error = None;
        RenderFrame::replace(views::build_setup_step_two_view()).clear_status_bar()
    }

    fn show_account_form(
        &mut self,
        target: RootKind,
        client_id_error: Option<String>,
    ) -> RenderFrame {
        self.set_root(RootKind::Account, target);
        self.setup_step = SetupStep::Connect;
        self.setup_field_error = client_id_error;
        let view = if self.connected {
            views::build_account_form(&self.config, self.setup_field_error.as_deref())
        } else {
            views::build_connect_form(&self.config, self.setup_field_error.as_deref())
        };
        RenderFrame::replace(view).clear_status_bar()
    }

    fn reconnect_target(&self) -> RootKind {
        match self.root {
            RootKind::Account => RootKind::from_target(self.setup_target),
            other => other,
        }
    }

    fn clear_session_state(&mut self) {
        self.library = LibraryState::fresh("");
        self.playback = None;
        self.confirmed_track = None;
        self.pending_playback = None;
        self.playing_context = None;
        self.playlist_cache.clear();
        self.played_history.clear();
        self.local_recent.clear();
        self.devices.clear();
        self.devices_error = None;
        self.now_playing_error = None;
        self.setup_field_error = None;
    }

    fn reconnect_frame(&mut self, host: &mut HostClient<'_>, error: &ApiError) -> RenderFrame {
        let target = self.reconnect_target();
        if self.nav_stack.len() > 1
            && let Err(pop_err) = host.emit_render(&RenderFrame::pop_to_root())
        {
            eprintln!(
                "{PROGRAM_NAME}: failed to emit pop_to_root before reconnect frame: {pop_err}"
            );
        }
        api::clear_user_cache(host);
        self.connected = false;
        self.clear_session_state();
        let frame = self.show_connection_setup(target, ConnectionState::NotConnected);
        frame
            .with_toast(toast_for_api_error(error))
            .clear_status_bar()
    }

    fn action_error_frame(&mut self, host: &mut HostClient<'_>, error: &ApiError) -> RenderFrame {
        if error.is_unauthorized() {
            self.reconnect_frame(host, error)
        } else {
            views::apply_status_bar(
                RenderFrame::noop().with_toast(toast_for_api_error(error)),
                self.playback.as_ref(),
            )
        }
    }

    fn emit_push_loading(&mut self, host: &mut HostClient<'_>, view: impl IntoView) -> bool {
        match host.emit_render(&RenderFrame::push(view)) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: failed to emit loading push frame: {error}");
                false
            }
        }
    }

    fn pop_pushed_loading_before_reconnect(
        &mut self,
        host: &mut HostClient<'_>,
        loading_pushed: bool,
    ) {
        if !loading_pushed {
            return;
        }
        if let Err(error) = host.emit_render(&RenderFrame::pop_to_root()) {
            eprintln!("{PROGRAM_NAME}: failed to emit pop_to_root before reconnect frame: {error}");
        }
    }

    fn library_error_message(&self) -> Option<String> {
        match self.library.tab {
            LibraryTab::Search if self.library.query.trim().is_empty() => {
                self.library.home_error.clone()
            }
            LibraryTab::Search => self.library.search_error.clone(),
            LibraryTab::Albums => self.library.albums_error.clone(),
            LibraryTab::Playlists => self.library.playlists_error.clone(),
            LibraryTab::Liked => self.library.liked_error.clone(),
        }
    }

    fn library_root_frame(&self) -> RenderFrame {
        let mut frame = views::apply_status_bar(
            RenderFrame::replace(views::build_library_view(
                &self.library,
                self.playback.as_ref(),
                self.playing_context.as_ref(),
            )),
            self.playback.as_ref(),
        );
        if self.library.tab == LibraryTab::Search {
            frame = frame.with_search_text(self.library.query.clone());
        }
        if let Some(error) = self.library_error_message() {
            frame = frame.with_toast(error_toast("Could not load Spotify", error));
        }
        frame
    }

    fn fetch_home(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let cached_recent: Option<Vec<Track>> = api::cache_read(host, api::CACHE_RECENT);
        let cached_top: Option<Vec<Track>> = api::cache_read(host, api::CACHE_TOP_TRACKS);
        let recent: Option<Vec<Track>>;
        let mut fetched_live_recent = false;
        let mut top = cached_top.clone();
        let mut playback = None;
        let mut playback_is_live = false;
        let mut error = None;
        let mut player_idle = false;
        let mut player_error = false;

        {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(Some(value)) => {
                    playback = Some(value);
                    playback_is_live = true;
                }
                Ok(None) => match spotify.get_currently_playing() {
                    Ok(Some(value)) => {
                        playback = Some(value);
                        playback_is_live = true;
                    }
                    Ok(None) => player_idle = true,
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        player_error = true;
                        if error.is_none() {
                            error = Some(issue.message);
                        }
                    }
                },
                Err(issue) if issue.is_unauthorized() => return Err(issue),
                Err(issue) => {
                    player_error = true;
                    error = Some(issue.message);
                }
            }
            match spotify.recently_played(10) {
                Ok(tracks) => {
                    recent = Some(tracks);
                    fetched_live_recent = true;
                }
                Err(issue) if issue.is_unauthorized() => return Err(issue),
                Err(issue) => {
                    recent = cached_recent.clone();
                    if error.is_none() {
                        error = Some(issue.message);
                    }
                }
            }
            if top.is_none() {
                match spotify.top_tracks(10) {
                    Ok(tracks) => top = Some(tracks),
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        if error.is_none() {
                            error = Some(issue.message);
                        }
                    }
                }
            }
        }

        if fetched_live_recent && let Some(tracks) = recent.as_ref() {
            api::cache_write(host, api::CACHE_RECENT, tracks);
        }
        if cached_top.is_none()
            && let Some(tracks) = top.as_ref()
        {
            api::cache_write(host, api::CACHE_TOP_TRACKS, tracks);
        }

        if playback.is_none() {
            api::clear_playback_cache(host);
            let preferred = self.config.preferred_device.clone();
            let devices = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.get_devices()
            };
            if !player_error
                && player_idle
                && let Ok(devices) = devices
                && let Some(device) = connect::rank_target_devices(&devices, &preferred, false)
                    .into_iter()
                    .next()
            {
                playback = Some(Playback {
                    is_playing: false,
                    progress_ms: 0,
                    device: Some(device),
                    item: None,
                    ..Playback::default()
                });
            }
        } else {
            api::clear_playback_cache(host);
        }

        if self.local_recent.is_empty() {
            self.local_recent =
                api::cache_read::<Vec<Track>>(host, api::CACHE_LOCAL_RECENT).unwrap_or_default();
        }
        let current_track_id = playback
            .as_ref()
            .and_then(|p| p.item.as_ref())
            .map(|track| track.id.as_str());
        let remote_recent = recent.unwrap_or_default();
        let merged_recent =
            Self::merge_recent_tracks(&self.local_recent, &remote_recent, current_track_id);

        self.playback = playback;
        self.confirmed_track = if playback_is_live {
            self.playback.as_ref().and_then(|p| p.item.clone())
        } else {
            None
        };
        self.pending_playback = None;
        self.resolve_playing_context(host)?;
        self.library.home = Some(HomeData {
            recently_played: merged_recent,
            top_tracks: top.unwrap_or_default(),
        });
        self.library.home_error = error;
        Ok(())
    }

    fn refresh_home_warm(&mut self, host: &mut HostClient<'_>) -> Result<Option<String>, ApiError> {
        let market = self.config.market.clone();
        let cached_recent: Option<Vec<Track>> = api::cache_read(host, api::CACHE_RECENT);
        let cached_top: Option<Vec<Track>> = api::cache_read(host, api::CACHE_TOP_TRACKS);
        let mut error = None;
        let mut player_idle = false;
        let mut player_error = false;
        let mut playback_update: Option<Option<Playback>> = None;
        let mut playback_is_live = false;
        let mut recent_update: Option<Vec<Track>> = cached_recent;
        let mut fetched_live_recent = false;
        let mut top_update: Option<Vec<Track>> = cached_top;
        let mut fetched_live_top = false;

        {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(Some(value)) => {
                    playback_update = Some(Some(value));
                    playback_is_live = true;
                }
                Ok(None) => match spotify.get_currently_playing() {
                    Ok(Some(value)) => {
                        playback_update = Some(Some(value));
                        playback_is_live = true;
                    }
                    Ok(None) => {
                        player_idle = true;
                        playback_update = Some(None);
                    }
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        player_error = true;
                        if error.is_none() {
                            error = Some(issue.message);
                        }
                    }
                },
                Err(issue) if issue.is_unauthorized() => return Err(issue),
                Err(issue) => {
                    player_error = true;
                    error = Some(issue.message);
                }
            }
            if recent_update.is_none() {
                match spotify.recently_played(10) {
                    Ok(tracks) => {
                        recent_update = Some(tracks);
                        fetched_live_recent = true;
                    }
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        if error.is_none() {
                            error = Some(issue.message);
                        }
                    }
                }
            }
            if top_update.is_none() {
                match spotify.top_tracks(10) {
                    Ok(tracks) => {
                        top_update = Some(tracks);
                        fetched_live_top = true;
                    }
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        if error.is_none() {
                            error = Some(issue.message);
                        }
                    }
                }
            }
        }

        if fetched_live_recent && let Some(tracks) = recent_update.as_ref() {
            api::cache_write(host, api::CACHE_RECENT, tracks);
        }
        if fetched_live_top && let Some(tracks) = top_update.as_ref() {
            api::cache_write(host, api::CACHE_TOP_TRACKS, tracks);
        }

        if player_idle && !player_error {
            let preferred = self.config.preferred_device.clone();
            let devices = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.get_devices()
            };
            if let Ok(devices) = devices
                && let Some(device) = connect::rank_target_devices(&devices, &preferred, false)
                    .into_iter()
                    .next()
            {
                playback_update = Some(Some(Playback {
                    is_playing: false,
                    progress_ms: 0,
                    device: Some(device),
                    item: None,
                    ..Playback::default()
                }));
            }
        }

        if let Some(update) = playback_update {
            let previous_track = self.confirmed_track.clone();
            self.playback = update;
            let current_id = self
                .playback
                .as_ref()
                .and_then(|playback| playback.item.as_ref())
                .map(|track| track.id.clone());
            if let Some(previous) = previous_track
                && current_id.as_deref() != Some(previous.id.as_str())
            {
                self.record_recent_track(host, previous);
            }
            self.confirmed_track = if playback_is_live {
                self.playback.as_ref().and_then(|p| p.item.clone())
            } else {
                None
            };
            self.pending_playback = None;
            self.resolve_playing_context(host)?;
        }
        api::clear_playback_cache(host);

        if self.local_recent.is_empty() {
            self.local_recent =
                api::cache_read::<Vec<Track>>(host, api::CACHE_LOCAL_RECENT).unwrap_or_default();
        }
        let current_track_id = self
            .playback
            .as_ref()
            .and_then(|p| p.item.as_ref())
            .map(|track| track.id.as_str());
        let existing_home = self.library.home.clone().unwrap_or_default();
        let mut home = existing_home.clone();
        if let Some(remote_recent) = recent_update {
            let merged_recent =
                Self::merge_recent_tracks(&self.local_recent, &remote_recent, current_track_id);
            home.recently_played =
                reconcile_recent_tracks(&existing_home.recently_played, &merged_recent);
        }
        if let Some(fresh_top) = top_update {
            home.top_tracks = reconcile_top_tracks(&existing_home.top_tracks, &fresh_top);
        }
        self.library.home = Some(home);
        self.library.home_error = None;
        Ok(error)
    }

    fn cached_search_results(&self, host: &mut HostClient<'_>, query: &str) -> SearchResults {
        let cache = api::cache_read::<ContextTrackCache>(host, api::CACHE_CONTEXT_TRACKS)
            .unwrap_or_default();
        let active_context = self.playing_context.as_ref();
        let tracks = cache
            .entries
            .values()
            .filter(|entry| {
                active_context.is_none_or(|context| {
                    entry.context_uri == context.uri
                        || entry.context_uri == context_cache_uri(&context.kind, &context.id)
                })
            })
            .flat_map(|entry| {
                let context_uri = entry.context_uri.clone();
                entry.tracks.iter().cloned().map(move |mut track| {
                    track.context_uri = Some(context_uri.clone());
                    track
                })
            })
            .filter(|track| track_matches_query(track, query))
            .collect();
        SearchResults {
            tracks: merge_track_results(tracks, Vec::new()),
            ..SearchResults::default()
        }
    }

    fn fetch_search(&mut self, host: &mut HostClient<'_>, query: &str) -> Result<(), ApiError> {
        let cached = self.cached_search_results(host, query);
        let has_cached_results = !cached.tracks.is_empty();
        self.library.cached_search = has_cached_results.then_some(cached);
        self.library.cached_search_query = query.to_string();
        self.library.search_error = None;
        if has_cached_results {
            let frame = self.library_root_frame();
            emit_replace_logged(host, &frame, "cached search");
        }

        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.search(query)
        };
        match result {
            Ok(results) => {
                self.library.search = Some(results);
                self.library.search_query = query.to_string();
                self.library.search_error = None;
                Ok(())
            }
            Err(error) if error.is_unauthorized() => {
                self.library.search = None;
                Err(error)
            }
            Err(error) => {
                self.library.search = None;
                self.library.search_query = query.to_string();
                self.library.search_error = Some(error.message);
                Ok(())
            }
        }
    }

    fn ensure_search_loaded(
        &mut self,
        host: &mut HostClient<'_>,
        query: &str,
    ) -> Result<(), ApiError> {
        if query.trim().is_empty() {
            if self.library.home.is_none() || self.library.home_error.is_some() {
                self.library.home_error = None;
                self.fetch_home(host)?;
            }
            return Ok(());
        }
        let effective_query = self.library.search_effective_query.clone();
        if effective_query.is_empty() {
            return Ok(());
        }
        if self.library.search_query == effective_query && self.library.search.is_some() {
            return Ok(());
        }
        self.fetch_search(host, &effective_query)
    }

    fn ensure_albums_loaded(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        if self.library.albums.is_some() && self.library.albums_error.is_none() {
            return Ok(());
        }
        let market = self.config.market.clone();
        match api::load_albums_page(host, Some(market.as_str()), 0) {
            Ok(page) => {
                self.library.albums = Some(page);
                self.library.albums_error = None;
                self.sync_index_best_effort(host);
                Ok(())
            }
            Err(error) if error.is_unauthorized() => {
                self.library.albums = None;
                Err(error)
            }
            Err(error) => {
                self.library.albums = None;
                self.library.albums_error = Some(error.message);
                Ok(())
            }
        }
    }

    fn ensure_playlists_loaded(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        if self.library.playlists.is_some() && self.library.playlists_error.is_none() {
            return Ok(());
        }
        let market = self.config.market.clone();
        match api::load_playlists_page(host, Some(market.as_str()), 0) {
            Ok(page) => {
                for playlist in &page.items {
                    self.playlist_cache
                        .insert(playlist.id.clone(), playlist.clone());
                }
                self.library.playlists = Some(page);
                self.library.playlists_error = None;
                self.sync_index_best_effort(host);
                Ok(())
            }
            Err(error) if error.is_unauthorized() => {
                self.library.playlists = None;
                Err(error)
            }
            Err(error) => {
                self.library.playlists = None;
                self.library.playlists_error = Some(error.message);
                Ok(())
            }
        }
    }

    fn ensure_liked_loaded(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        if self.library.liked.is_some() && self.library.liked_error.is_none() {
            return Ok(());
        }
        let market = self.config.market.clone();
        match api::load_liked_page(host, Some(market.as_str()), 0) {
            Ok(page) => {
                self.library.liked = Some(page);
                self.library.liked_error = None;
                Ok(())
            }
            Err(error) if error.is_unauthorized() => {
                self.library.liked = None;
                Err(error)
            }
            Err(error) => {
                self.library.liked = None;
                self.library.liked_error = Some(error.message);
                Ok(())
            }
        }
    }

    fn ensure_current_tab_loaded(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        match self.library.tab {
            LibraryTab::Search => {
                let query = self.library.query.clone();
                self.ensure_search_loaded(host, &query)
            }
            LibraryTab::Albums => self.ensure_albums_loaded(host),
            LibraryTab::Playlists => self.ensure_playlists_loaded(host),
            LibraryTab::Liked => self.ensure_liked_loaded(host),
        }
    }

    fn auto_load_albums(&mut self, host: &mut HostClient<'_>) -> Result<Option<Toast>, ApiError> {
        let market = self.config.market.clone();
        let Some(mut page) = self.library.albums.clone() else {
            return Ok(None);
        };
        let outcome = auto_load_page(
            &mut page,
            host,
            |host, offset| api::load_albums_page(host, Some(market.as_str()), offset),
            |page| {
                let view = views::build_albums_view(
                    Some(page),
                    self.library.albums_error.as_deref(),
                    self.playback.as_ref(),
                    self.playing_context.as_ref(),
                )
                .loading(true)
                .pagination(false, None);
                RenderFrame::replace(view)
            },
        );
        self.library.albums = Some(page);
        if let Some(page) = self.library.albums.as_ref() {
            api::cache_write(host, CACHE_ALBUMS, page);
        }
        outcome
    }

    fn auto_load_playlists(
        &mut self,
        host: &mut HostClient<'_>,
    ) -> Result<Option<Toast>, ApiError> {
        let market = self.config.market.clone();
        let Some(mut page) = self.library.playlists.clone() else {
            return Ok(None);
        };
        let outcome = auto_load_page(
            &mut page,
            host,
            |host, offset| api::load_playlists_page(host, Some(market.as_str()), offset),
            |page| {
                let view = views::build_playlists_view(
                    Some(page),
                    self.library.playlists_error.as_deref(),
                    self.playback.as_ref(),
                    self.playing_context.as_ref(),
                )
                .loading(true)
                .pagination(false, None);
                RenderFrame::replace(view)
            },
        );
        self.library.playlists = Some(page);
        if let Some(page) = self.library.playlists.as_ref() {
            api::cache_write(host, CACHE_PLAYLISTS, page);
            for playlist in &page.items {
                self.playlist_cache
                    .insert(playlist.id.clone(), playlist.clone());
            }
        }
        outcome
    }

    fn auto_load_liked(&mut self, host: &mut HostClient<'_>) -> Result<Option<Toast>, ApiError> {
        let market = self.config.market.clone();
        let Some(mut page) = self.library.liked.clone() else {
            return Ok(None);
        };
        let outcome = auto_load_page(
            &mut page,
            host,
            |host, offset| api::load_liked_page(host, Some(market.as_str()), offset),
            |page| {
                let view = views::build_liked_view(
                    Some(page),
                    self.library.showing_detail,
                    self.library.liked_error.as_deref(),
                )
                .loading(true)
                .pagination(false, None);
                RenderFrame::replace(view)
            },
        );
        self.library.liked = Some(page);
        if let Some(page) = self.library.liked.as_ref() {
            api::cache_write(host, CACHE_LIKED, page);
        }
        outcome
    }

    fn auto_load_tab(
        &mut self,
        host: &mut HostClient<'_>,
        tab: LibraryTab,
    ) -> Result<Option<Toast>, ApiError> {
        match tab {
            LibraryTab::Albums => self.auto_load_albums(host),
            LibraryTab::Playlists => self.auto_load_playlists(host),
            LibraryTab::Liked => self.auto_load_liked(host),
            LibraryTab::Search => Ok(None),
        }
    }

    fn auto_load_playlist_view(
        &mut self,
        host: &mut HostClient<'_>,
    ) -> Result<Option<Toast>, ApiError> {
        let Some(ViewContext::Playlist {
            playlist_id,
            title,
            uri,
            image_url,
            tracks,
            next_offset,
            ..
        }) = self.nav_stack.last()
        else {
            return Ok(None);
        };
        let playlist_id = playlist_id.clone();
        let title = title.clone();
        let uri = uri.clone();
        let image_url = image_url.clone();
        let cache_uri = context_cache_uri("playlist", &playlist_id);
        let mut page = Page {
            items: tracks.clone(),
            next_offset: *next_offset,
            total: tracks.len(),
        };
        if let Some(cached) = api::read_context_tracks(host, &cache_uri)
            && (cached.tracks.len() > page.items.len()
                || (cached.complete && cached.tracks.len() == page.items.len()))
        {
            page = cached.page();
        }
        let market = self.config.market.clone();
        let outcome = auto_load_page(
            &mut page,
            host,
            |host, offset| {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.playlist_tracks(&playlist_id, offset, api::PAGE_SIZE)
            },
            |page| {
                let view = views::build_playlist_view(
                    &playlist_id,
                    &title,
                    &uri,
                    &image_url,
                    &page.items,
                    false,
                    None,
                    self.playback.as_ref(),
                )
                .loading(true);
                RenderFrame::replace(view)
            },
        );
        api::write_context_tracks(
            host,
            &CachedContextTracks::from_page(&cache_uri, "playlist", &page),
        );
        if let Some(ViewContext::Playlist {
            tracks,
            has_more,
            next_offset,
            ..
        }) = self.nav_stack.last_mut()
        {
            *tracks = page.items;
            *has_more = page.next_offset.is_some();
            *next_offset = page.next_offset;
        }
        outcome
    }

    fn auto_load_album_view(
        &mut self,
        host: &mut HostClient<'_>,
    ) -> Result<Option<Toast>, ApiError> {
        let Some(ViewContext::Album {
            detail: Some(detail),
            ..
        }) = self.nav_stack.last()
        else {
            return Ok(None);
        };
        let mut updated = detail.clone();
        let album = updated.album.clone();
        let cache_uri = context_cache_uri("album", &album.id);
        let mut page = Page {
            items: updated.tracks.clone(),
            next_offset: updated.next_offset,
            total: updated.tracks.len(),
        };
        if let Some(cached) = api::read_context_tracks(host, &cache_uri)
            && (cached.tracks.len() > page.items.len()
                || (cached.complete && cached.tracks.len() == page.items.len()))
        {
            page = cached.page();
        }
        let market = self.config.market.clone();
        let outcome = auto_load_page(
            &mut page,
            host,
            |host, offset| {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                let mut fetched = spotify.album_tracks(&album.id, offset, api::PAGE_SIZE)?;
                for track in &mut fetched.items {
                    inherit_album_track_metadata(track, &album);
                }
                Ok(fetched)
            },
            |page| {
                let mut progress = updated.clone();
                progress.tracks = page.items.clone();
                progress.next_offset = page.next_offset;
                let view = views::build_album_tracks_view(&progress, self.playback.as_ref())
                    .loading(true)
                    .pagination(false, None);
                RenderFrame::replace(view)
            },
        );
        api::write_context_tracks(
            host,
            &CachedContextTracks::from_page(
                &cache_uri,
                "album",
                &Page {
                    items: page.items.clone(),
                    next_offset: page.next_offset,
                    total: album.total_tracks as usize,
                },
            ),
        );
        updated.tracks = page.items;
        updated.next_offset = page.next_offset;
        if let Some(ViewContext::Album { detail, .. }) = self.nav_stack.last_mut() {
            *detail = Some(updated);
        }
        outcome
    }

    fn playlist_context_frame(&self) -> RenderFrame {
        let Some(ViewContext::Playlist {
            playlist_id,
            title,
            uri,
            image_url,
            tracks,
            has_more,
            next_offset,
            ..
        }) = self.nav_stack.last()
        else {
            return RenderFrame::noop();
        };
        RenderFrame::replace(views::build_playlist_view(
            playlist_id,
            title,
            uri,
            image_url,
            tracks,
            *has_more,
            *next_offset,
            self.playback.as_ref(),
        ))
    }

    fn album_context_frame(&self) -> RenderFrame {
        let Some(ViewContext::Album {
            detail: Some(detail),
            ..
        }) = self.nav_stack.last()
        else {
            return RenderFrame::noop();
        };
        RenderFrame::replace(views::build_album_tracks_view(
            detail,
            self.playback.as_ref(),
        ))
    }

    fn sync_index_best_effort(&mut self, host: &mut HostClient<'_>) {
        let albums = self
            .library
            .albums
            .clone()
            .or_else(|| api::cache_read::<Page<Album>>(host, CACHE_ALBUMS));
        let playlists = self
            .library
            .playlists
            .clone()
            .or_else(|| api::cache_read::<Page<Playlist>>(host, CACHE_PLAYLISTS));
        if albums.is_none() && playlists.is_none() {
            return;
        }
        let entries = index::build_index_entries(
            albums
                .as_ref()
                .map(|page| page.items.as_slice())
                .unwrap_or(&[]),
            playlists
                .as_ref()
                .map(|page| page.items.as_slice())
                .unwrap_or(&[]),
        );
        if let Err(error) = host.index_replace(entries) {
            eprintln!("{PROGRAM_NAME}: automatic index sync failed: {error}");
        }
    }

    fn remember_playlist(&mut self, playlist_id: &str, title: &str, uri: &str, image_url: &str) {
        let id = playlist_id.trim();
        if id.is_empty() {
            return;
        }
        let entry = self
            .playlist_cache
            .entry(id.to_string())
            .or_insert_with(|| Playlist {
                id: id.to_string(),
                name: "Playlist".to_string(),
                uri: format!("spotify:playlist:{id}"),
                owner: String::new(),
                image_url: None,
                track_count: 0,
                external_url: None,
            });
        if !title.trim().is_empty() {
            entry.name = title.trim().to_string();
        }
        if !uri.trim().is_empty() {
            entry.uri = uri.trim().to_string();
        }
        if !image_url.trim().is_empty() {
            entry.image_url = Some(image_url.trim().to_string());
        }
    }

    fn find_cached_playlist(
        &self,
        host: &mut HostClient<'_>,
        playlist_id: &str,
    ) -> Option<Playlist> {
        if let Some(page) = self.library.playlists.as_ref()
            && let Some(playlist) = page
                .items
                .iter()
                .find(|playlist| playlist.id == playlist_id)
        {
            return Some(playlist.clone());
        }
        if let Some(playlist) = self.playlist_cache.get(playlist_id) {
            return Some(playlist.clone());
        }
        api::cache_read::<Page<Playlist>>(host, CACHE_PLAYLISTS).and_then(|page| {
            page.items
                .into_iter()
                .find(|playlist| playlist.id == playlist_id)
        })
    }

    fn resolve_playing_context(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let Some(playback) = self.playback.clone() else {
            self.playing_context = None;
            return Ok(());
        };
        let context_uri = playback.context_uri.clone().filter(|uri| !uri.is_empty());
        let kind = playback
            .context_type
            .as_deref()
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                context_uri
                    .as_deref()
                    .and_then(|uri| uri.split(':').nth(1).map(str::to_ascii_lowercase))
            });
        match kind.as_deref() {
            Some("album") => {
                let Some(track) = playback.item.as_ref() else {
                    self.playing_context = None;
                    return Ok(());
                };
                let Some(album_id) = track.album_id.clone().filter(|id| !id.is_empty()) else {
                    self.playing_context = None;
                    return Ok(());
                };
                let uri = context_uri.unwrap_or_else(|| format!("spotify:album:{album_id}"));
                let title = track
                    .album_name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "Album".to_string());
                self.playing_context = Some(PlayingContext {
                    kind: "album".to_string(),
                    id: album_id,
                    uri,
                    title,
                    image_url: track.image_url.clone(),
                });
                Ok(())
            }
            Some("playlist") => {
                let Some(playlist_id) = context_uri
                    .as_deref()
                    .and_then(id_from_spotify_uri)
                    .filter(|id| !id.is_empty())
                else {
                    self.playing_context = None;
                    return Ok(());
                };
                let playlist = if let Some(playlist) = self.find_cached_playlist(host, &playlist_id)
                {
                    self.playlist_cache
                        .entry(playlist_id.clone())
                        .or_insert_with(|| playlist.clone());
                    playlist
                } else {
                    let market = self.config.market.clone();
                    let result = {
                        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                        spotify.playlist_metadata(&playlist_id)
                    };
                    match result {
                        Ok(playlist) => {
                            self.playlist_cache
                                .insert(playlist_id.clone(), playlist.clone());
                            playlist
                        }
                        Err(error) if error.is_unauthorized() => return Err(error),
                        Err(error) => {
                            eprintln!(
                                "{PROGRAM_NAME}: could not load playlist context metadata: {error}"
                            );
                            Playlist {
                                id: playlist_id.clone(),
                                name: "Playlist".to_string(),
                                uri: context_uri
                                    .clone()
                                    .unwrap_or_else(|| format!("spotify:playlist:{playlist_id}")),
                                owner: String::new(),
                                image_url: None,
                                track_count: 0,
                                external_url: None,
                            }
                        }
                    }
                };
                let uri = context_uri.unwrap_or_else(|| playlist.spotify_uri());
                self.playing_context = Some(PlayingContext {
                    kind: "playlist".to_string(),
                    id: playlist_id,
                    uri,
                    title: playlist.name,
                    image_url: playlist.image_url,
                });
                Ok(())
            }
            _ => {
                self.playing_context = None;
                Ok(())
            }
        }
    }

    fn warm_playing_context_tracks(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let Some(context) = self.playing_context.clone() else {
            return Ok(());
        };
        if !context.is_album() && !context.is_playlist() {
            return Ok(());
        }
        let cache_uri = context_cache_uri(&context.kind, &context.id);
        let cached = api::read_context_tracks(host, &cache_uri);
        if cached.as_ref().is_some_and(|entry| entry.complete) {
            return Ok(());
        }
        let had_cache = cached.is_some();
        let mut page = cached.map(|entry| entry.page()).unwrap_or_default();
        let mut offset = if had_cache { page.next_offset } else { Some(0) };
        if offset.is_none() {
            return Ok(());
        }
        let album = Album {
            id: context.id.clone(),
            name: context.title.clone(),
            image_url: context.image_url.clone(),
            ..Album::default()
        };
        let mut fetched_any = false;
        let mut warm_error = None;
        while let Some(current_offset) = offset {
            let market = self.config.market.clone();
            let next = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                if context.is_playlist() {
                    spotify.playlist_tracks(&context.id, current_offset, api::PAGE_SIZE)
                } else {
                    spotify
                        .album_tracks(&context.id, current_offset, api::PAGE_SIZE)
                        .map(|mut next_page| {
                            for track in &mut next_page.items {
                                inherit_album_track_metadata(track, &album);
                            }
                            next_page
                        })
                }
            };
            match next {
                Ok(next_page) => {
                    fetched_any = true;
                    append_auto_load_page(&mut page, current_offset, next_page);
                    offset = page.next_offset;
                    api::write_context_tracks(
                        host,
                        &CachedContextTracks::from_page(&cache_uri, &context.kind, &page),
                    );
                }
                Err(error) if error.is_unauthorized() => return Err(error),
                Err(error) => {
                    warm_error = Some(error);
                    break;
                }
            }
        }
        if fetched_any || had_cache {
            api::write_context_tracks(
                host,
                &CachedContextTracks::from_page(&cache_uri, &context.kind, &page),
            );
        }
        if let Some(error) = warm_error {
            eprintln!("{PROGRAM_NAME}: could not warm track cache for {cache_uri}: {error}");
        }
        Ok(())
    }

    fn fetch_playback_for_status(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_player()
        };
        match result {
            Ok(playback) => {
                self.playback = playback.filter(|playback| playback.item.is_some());
                self.confirmed_track = self.playback.as_ref().and_then(|p| p.item.clone());
            }
            Err(error) if error.is_unauthorized() => return Err(error),
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: could not refresh playback for status bar: {error}");
                self.playback = None;
                self.confirmed_track = None;
            }
        }
        self.invalidate_playback_cache(host);
        self.resolve_playing_context(host)
    }

    fn refresh_devices_data(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_devices()
        };
        match result {
            Ok(devices) => {
                self.devices = devices;
                self.devices_error = None;
                Ok(())
            }
            Err(error) if error.is_unauthorized() => Err(error),
            Err(error) => {
                self.devices_error = Some(error.message);
                Ok(())
            }
        }
    }

    fn active_playback_expectation(&mut self) -> Option<PlaybackExpectation> {
        if self
            .pending_playback
            .as_ref()
            .is_some_and(|pending| pending.expires_at <= Instant::now())
            && let Some(pending) = self.pending_playback.take()
        {
            self.playback = pending.previous_playback;
            self.playing_context = pending.previous_playing_context;
            self.confirmed_track = self
                .playback
                .as_ref()
                .and_then(|playback| playback.item.clone());
        }
        self.pending_playback
            .as_ref()
            .map(|pending| pending.expectation.clone())
    }

    fn invalidate_playback_cache(&self, host: &mut HostClient<'_>) {
        // Playback is always restored from live Spotify state. Remove any entry
        // written by older plugin versions instead of refreshing it.
        api::clear_playback_cache(host);
    }

    fn adopt_playback_state(
        &mut self,
        host: &mut HostClient<'_>,
        playback: Option<Playback>,
    ) -> Result<(), ApiError> {
        let previous_track = self.confirmed_track.clone();
        self.invalidate_playback_cache(host);
        self.playback = playback;
        if let Some(prev) = previous_track {
            let current_id = self
                .playback
                .as_ref()
                .and_then(|p| p.item.as_ref())
                .map(|t| t.id.as_str());
            if current_id != Some(prev.id.as_str()) {
                self.record_recent_track(host, prev);
            }
        }
        self.confirmed_track = self.playback.as_ref().and_then(|p| p.item.clone());
        self.now_playing_error = None;
        self.resolve_playing_context(host)
    }

    fn set_optimistic_playback(&mut self, host: &mut HostClient<'_>, playback: Playback) {
        let previous = self.playback.as_ref().and_then(|p| p.item.clone());
        let next_id = playback.item.as_ref().map(|track| track.id.as_str());
        if let Some(previous) = previous
            && Some(previous.id.as_str()) != next_id
            && self.confirmed_track.as_ref().is_some_and(|confirmed| {
                confirmed.id == previous.id && confirmed.uri == previous.uri
            })
        {
            self.record_recent_track(host, previous);
        }
        self.playback = Some(playback);
        self.now_playing_error = None;
    }

    fn sync_playback_after_play(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        for _ in 0..PLAYBACK_SYNC_ATTEMPTS {
            #[cfg(not(test))]
            std::thread::sleep(Duration::from_millis(250));
            let Some(expectation) = self.active_playback_expectation() else {
                return Ok(());
            };
            let market = self.config.market.clone();
            let fetched = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.get_player()
            };
            match fetched {
                Ok(Some(playback)) if expectation.matches(&playback) => {
                    self.pending_playback = None;
                    self.adopt_playback_state(host, Some(playback))?;
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) if error.is_unauthorized() => {
                    self.pending_playback = None;
                    return Err(error);
                }
                Err(error) => {
                    eprintln!("{PROGRAM_NAME}: failed to confirm playback start: {error}");
                }
            }
        }
        Ok(())
    }

    fn fetch_now_playing_data(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
        let playback = match spotify.get_player() {
            Ok(value) => value,
            Err(error) if error.is_unauthorized() => return Err(error),
            Err(error) => {
                if self.active_playback_expectation().is_some() {
                    self.now_playing_error = None;
                    return Ok(());
                }
                self.playback = None;
                self.confirmed_track = None;
                self.pending_playback = None;
                self.playing_context = None;
                drop(spotify);
                api::clear_playback_cache(host);
                self.now_playing_error = Some(error.message);
                return Ok(());
            }
        };
        if let Some(expectation) = self.active_playback_expectation() {
            let confirmed = playback
                .as_ref()
                .is_some_and(|playback| expectation.matches(playback));
            if !confirmed {
                self.now_playing_error = None;
                return Ok(());
            }
            self.pending_playback = None;
        }
        if let Some(playback) = playback.filter(|playback| playback.item.is_some()) {
            drop(spotify);
            self.adopt_playback_state(host, Some(playback))?;
            return Ok(());
        }
        self.playback = None;
        self.confirmed_track = None;
        self.pending_playback = None;
        self.playing_context = None;
        drop(spotify);
        api::clear_playback_cache(host);
        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
        match spotify.get_devices() {
            Ok(devices) => {
                self.devices = devices;
                self.devices_error = None;
                self.now_playing_error = None;
            }
            Err(error) if error.is_unauthorized() => return Err(error),
            Err(error) => {
                self.devices.clear();
                self.devices_error = Some(error.message.clone());
                self.now_playing_error = Some(error.message);
            }
        }
        Ok(())
    }

    fn now_playing_root_frame(&self) -> RenderFrame {
        views::apply_status_bar(
            RenderFrame::replace(views::build_now_playing_view(
                self.playback.as_ref(),
                &self.devices,
                self.now_playing_error.as_deref(),
            )),
            self.playback.as_ref(),
        )
    }

    fn playback_view_frame(&self) -> RenderFrame {
        match self.nav_stack.last() {
            Some(ViewContext::Root(RootContext {
                kind: RootKind::Library,
            })) => self.library_root_frame(),
            Some(ViewContext::Root(RootContext {
                kind: RootKind::NowPlaying,
            })) => self.now_playing_root_frame(),
            Some(ViewContext::Root(RootContext {
                kind: RootKind::Devices,
            }))
            | Some(ViewContext::Devices) => views::apply_status_bar(
                RenderFrame::replace(views::build_devices_view(
                    &self.devices,
                    &self.config.preferred_device,
                    self.devices_error.as_deref(),
                )),
                self.playback.as_ref(),
            ),
            Some(ViewContext::Playlist { .. }) => {
                views::apply_status_bar(self.playlist_context_frame(), self.playback.as_ref())
            }
            Some(ViewContext::Album {
                detail: Some(_), ..
            }) => views::apply_status_bar(self.album_context_frame(), self.playback.as_ref()),
            _ => views::apply_status_bar(RenderFrame::noop(), self.playback.as_ref()),
        }
    }

    fn retained_playback_frame(&self) -> Option<RenderFrame> {
        let mut frame = self.playback_view_frame();
        if frame.view.is_some() {
            frame.nav = NavDirective::Retain;
            Some(frame)
        } else {
            None
        }
    }

    fn popped_parent_frame(
        &mut self,
        host: &mut HostClient<'_>,
    ) -> Result<Option<RenderFrame>, SdkError> {
        if let Err(error) = self.refresh_view_devices_if_needed(host) {
            return Ok(Some(self.reconnect_frame(host, &error)));
        }
        Ok(self.retained_playback_frame())
    }

    fn refresh_view_devices_if_needed(
        &mut self,
        host: &mut HostClient<'_>,
    ) -> Result<(), ApiError> {
        let needs_devices = match self.nav_stack.last() {
            Some(ViewContext::Root(RootContext {
                kind: RootKind::Devices,
                ..
            }))
            | Some(ViewContext::Devices) => true,
            Some(ViewContext::Root(RootContext {
                kind: RootKind::NowPlaying,
                ..
            })) => self.playback.is_none(),
            _ => false,
        };
        if needs_devices {
            self.refresh_devices_data(host)?;
        }
        Ok(())
    }

    fn adopt_live_playback(
        &mut self,
        host: &mut HostClient<'_>,
        playback: Option<Playback>,
    ) -> Result<bool, ApiError> {
        if let Some(expectation) = self.active_playback_expectation() {
            let confirmed = playback
                .as_ref()
                .is_some_and(|playback| expectation.matches(playback));
            if !confirmed {
                return Ok(false);
            }
            self.pending_playback = None;
        }
        self.adopt_playback_state(host, playback)?;
        Ok(true)
    }

    fn refreshed_view_with_toast(&self, toast: Toast) -> RenderFrame {
        self.retained_playback_frame()
            .unwrap_or_else(|| views::apply_status_bar(RenderFrame::noop(), self.playback.as_ref()))
            .with_toast(toast)
    }

    fn refreshed_action_error_frame(
        &mut self,
        host: &mut HostClient<'_>,
        error: &ApiError,
    ) -> RenderFrame {
        if error.is_unauthorized() {
            self.reconnect_frame(host, error)
        } else {
            let toast = toast_for_api_error(error);
            self.refreshed_view_with_toast(toast)
        }
    }

    fn refresh_live_playback_for_action(
        &mut self,
        host: &mut HostClient<'_>,
        action: &str,
    ) -> Option<RenderFrame> {
        let market = self.config.market.clone();
        let fresh = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_player()
        };
        match fresh {
            Ok(playback) => {
                if let Err(error) = self.adopt_live_playback(host, playback) {
                    return Some(self.reconnect_frame(host, &error));
                }
            }
            Err(error) if error.is_unauthorized() => {
                return Some(self.reconnect_frame(host, &error));
            }
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: failed to refresh playback before {action}: {error}");
            }
        }
        None
    }

    fn reload_now_playing_frame(
        &mut self,
        host: &mut HostClient<'_>,
        toast: Option<Toast>,
    ) -> RenderFrame {
        if let Err(error) = self.fetch_now_playing_data(host) {
            return self.reconnect_frame(host, &error);
        }
        let mut frame = self.now_playing_root_frame();
        if let Some(toast) = toast {
            frame = frame.with_toast(toast);
        }
        frame
    }

    fn refresh_playback_state(&mut self, host: &mut HostClient<'_>) {
        let market = self.config.market.clone();
        let fetched = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_player()
        };
        match fetched {
            Ok(playback) => {
                if let Err(error) = self.adopt_live_playback(host, playback) {
                    eprintln!("{PROGRAM_NAME}: failed to resolve playing context: {error}");
                }
            }
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: failed to refresh playback state: {error}");
                if self.active_playback_expectation().is_some() {
                    return;
                }
                self.playback = None;
                self.confirmed_track = None;
                self.pending_playback = None;
                self.playing_context = None;
                self.invalidate_playback_cache(host);
            }
        }
    }

    fn record_played_track(&mut self, track: Track) {
        if track.id.is_empty() || track.uri.is_empty() {
            return;
        }
        if self
            .played_history
            .last()
            .is_some_and(|last| last.id == track.id)
        {
            return;
        }
        self.played_history.push(track);
        if self.played_history.len() > 20 {
            let overflow = self.played_history.len() - 20;
            self.played_history.drain(0..overflow);
        }
    }

    fn refresh_playback_after_change(
        &mut self,
        host: &mut HostClient<'_>,
        previous_track_id: Option<&str>,
    ) {
        self.pending_playback = None;
        #[cfg(not(test))]
        std::thread::sleep(std::time::Duration::from_millis(250));
        self.refresh_playback_state(host);
        #[cfg(not(test))]
        if let Some(prev) = previous_track_id
            && !prev.is_empty()
            && self
                .playback
                .as_ref()
                .and_then(|p| p.item.as_ref())
                .map(|t| t.id.as_str())
                == Some(prev)
        {
            std::thread::sleep(std::time::Duration::from_millis(350));
            self.refresh_playback_state(host);
        }
        #[cfg(test)]
        let _ = previous_track_id;
    }

    fn after_playback_action(&mut self, host: &mut HostClient<'_>, toast: Toast) -> RenderFrame {
        if let Err(error) = self.sync_playback_after_play(host) {
            self.pending_playback = None;
            return self.reconnect_frame(host, &error);
        }
        self.finish_playback_action_without_refetch(host, toast)
    }

    fn finish_playback_action_without_refetch(
        &mut self,
        _host: &mut HostClient<'_>,
        toast: Toast,
    ) -> RenderFrame {
        self.playback_view_frame().with_toast(toast)
    }

    fn open_library(
        &mut self,
        host: &mut HostClient<'_>,
        params: &CommandOpenParams,
    ) -> RenderFrame {
        let state = self.prepare_connected(host);
        if state != ConnectionState::Connected {
            return self.show_connection_setup(RootKind::Library, state);
        }
        self.open_library_connected(host, params.query.trim(), &params.arguments)
    }

    fn open_library_connected(
        &mut self,
        host: &mut HostClient<'_>,
        query: &str,
        arguments: &Value,
    ) -> RenderFrame {
        let query = query.trim().to_string();
        let open_context = arguments.get("action").and_then(Value::as_str) == Some("open-context");
        let home_has_content =
            self.library.home.as_ref().is_some_and(|home| {
                !home.recently_played.is_empty() || !home.top_tracks.is_empty()
            }) || self.playback.is_some();
        let previous_home = if query.is_empty()
            && !open_context
            && self.library.home.is_some()
            && (self.library.home_error.is_none() || home_has_content)
        {
            self.library.home.clone()
        } else {
            None
        };
        self.library = LibraryState::fresh(&query);
        if let Some(home) = previous_home {
            self.library.home = Some(home);
        } else {
            self.playback = None;
            self.confirmed_track = None;
            self.pending_playback = None;
            self.playing_context = None;
        }
        self.set_root(RootKind::Library, RootKind::Library);
        self.setup_field_error = None;

        if self.library.home.is_some() {
            self.pending_playback = None;
            let cached_frame = self.library_root_frame();
            emit_replace_logged(host, &cached_frame, "cached library home");
            let partial_error = match self.refresh_home_warm(host) {
                Ok(error) => error,
                Err(error) => return self.reconnect_frame(host, &error),
            };
            if let Err(error) = self.warm_playing_context_tracks(host) {
                return self.reconnect_frame(host, &error);
            }
            let mut refreshed_frame = self.library_root_frame();
            if let Some(error) = partial_error {
                refreshed_frame =
                    refreshed_frame.with_toast(error_toast("Could not load Spotify", error));
            }
            if refreshed_frame == cached_frame {
                return RenderFrame::noop();
            }
            return refreshed_frame;
        }

        let loading = RenderFrame::replace(views::build_search_loading_view(
            &query,
            self.library.showing_detail,
        ));
        emit_replace_logged(host, &loading, "library loading");

        if !query.is_empty() {
            if let Err(error) = self.fetch_playback_for_status(host) {
                return self.reconnect_frame(host, &error);
            }
            if let Err(error) = self.warm_playing_context_tracks(host) {
                return self.reconnect_frame(host, &error);
            }
        }
        if let Err(error) = self.ensure_search_loaded(host, &query) {
            return self.reconnect_frame(host, &error);
        }
        let root_frame = self.library_root_frame();
        if query.is_empty() {
            emit_replace_logged(host, &root_frame, "library root");
            if let Err(error) = self.warm_playing_context_tracks(host) {
                return self.reconnect_frame(host, &error);
            }
        }
        if open_context {
            emit_replace_logged(host, &root_frame, "library root");
            return self.open_index_context(host, arguments);
        }
        root_frame
    }

    fn open_index_context(&mut self, host: &mut HostClient<'_>, arguments: &Value) -> RenderFrame {
        let kind = payload_text(arguments, "kind");
        let id = payload_text(arguments, "id");
        let uri = payload_text(arguments, "uri");
        let title = payload_text(arguments, "title");
        let image_url = payload_text(arguments, "image_url");
        match kind {
            "album" => self.push_album(host, id, title, uri),
            "playlist" => self.push_playlist(host, id, title, uri, image_url),
            _ => RenderFrame::noop().with_toast(error_toast(
                "Could not open Spotify item",
                "This library entry type is not supported.",
            )),
        }
    }

    fn open_now_playing(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let state = self.prepare_connected(host);
        if state != ConnectionState::Connected {
            return self.show_connection_setup(RootKind::NowPlaying, state);
        }
        self.open_now_playing_connected(host)
    }

    fn open_now_playing_connected(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        self.library = LibraryState::fresh("");
        self.playback = None;
        self.confirmed_track = None;
        self.pending_playback = None;
        self.playing_context = None;
        self.devices.clear();
        self.devices_error = None;
        self.now_playing_error = None;
        self.setup_field_error = None;
        self.set_root(RootKind::NowPlaying, RootKind::NowPlaying);

        let loading = RenderFrame::replace(views::build_now_playing_loading_view());
        emit_replace_logged(host, &loading, "now playing loading");
        if let Err(error) = self.fetch_now_playing_data(host) {
            return self.reconnect_frame(host, &error);
        }
        let mut frame = views::apply_status_bar(
            RenderFrame::replace(views::build_now_playing_view(
                self.playback.as_ref(),
                &self.devices,
                self.now_playing_error.as_deref(),
            )),
            self.playback.as_ref(),
        );
        if let Some(error) = self.now_playing_error.clone() {
            frame = frame.with_toast(error_toast("Could not load Spotify playback", error));
        }
        frame
    }

    fn open_devices(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let state = self.prepare_connected(host);
        if state != ConnectionState::Connected {
            return self.show_connection_setup(RootKind::Devices, state);
        }
        self.open_devices_connected(host)
    }

    fn open_devices_connected(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        self.library = LibraryState::fresh("");
        self.devices.clear();
        self.devices_error = None;
        self.now_playing_error = None;
        self.setup_field_error = None;
        self.set_root(RootKind::Devices, RootKind::Devices);

        let loading = RenderFrame::replace(views::build_devices_loading_view());
        emit_replace_logged(host, &loading, "devices loading");
        if let Err(error) = self.refresh_devices_data(host) {
            return self.reconnect_frame(host, &error);
        }
        let mut frame = views::apply_status_bar(
            RenderFrame::replace(views::build_devices_view(
                &self.devices,
                &self.config.preferred_device,
                self.devices_error.as_deref(),
            )),
            self.playback.as_ref(),
        );
        if let Some(error) = self.devices_error.clone() {
            frame = frame.with_toast(error_toast("Could not load Spotify devices", error));
        }
        frame
    }

    fn push_album(
        &mut self,
        host: &mut HostClient<'_>,
        id: &str,
        title: &str,
        uri: &str,
    ) -> RenderFrame {
        let album_id = resolve_object_id(id, uri);
        if album_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not open album",
                "The Spotify album ID is missing.",
            ));
        }
        let view_id = views::album_view_id(&album_id);
        let loading_pushed =
            self.emit_push_loading(host, views::build_album_loading_view(&album_id, title));
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.album(&album_id)
        };
        match result {
            Ok(mut detail) => {
                let cache_uri = context_cache_uri("album", &album_id);
                if let Some(cached) = api::read_context_tracks(host, &cache_uri) {
                    let cached_matches_album = (cached.total > 0
                        && cached.total == detail.album.total_tracks as usize)
                        || cached.tracks.len() >= detail.tracks.len();
                    if cached_matches_album {
                        detail.tracks = cached.tracks;
                        detail.next_offset = if cached.complete {
                            None
                        } else {
                            cached.next_offset
                        };
                    }
                }
                api::write_context_tracks(
                    host,
                    &CachedContextTracks::from_page(
                        &cache_uri,
                        "album",
                        &Page {
                            items: detail.tracks.clone(),
                            next_offset: detail.next_offset,
                            total: detail.album.total_tracks as usize,
                        },
                    ),
                );
                let bound_context_uri = self.playing_context.as_ref().map(|c| c.uri.clone());
                self.nav_stack.push(ViewContext::Album {
                    view_id: view_id.clone(),
                    detail: Some(detail.clone()),
                    bound_context_uri,
                });
                finalize_push(
                    loading_pushed,
                    views::build_album_tracks_view(&detail, self.playback.as_ref()),
                )
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                let bound_context_uri = self.playing_context.as_ref().map(|c| c.uri.clone());
                self.nav_stack.push(ViewContext::Album {
                    view_id: view_id.clone(),
                    detail: None,
                    bound_context_uri,
                });
                let failed = views::build_failed_list_view(&view_id, title, &error.message);
                finalize_push(loading_pushed, failed).with_toast(toast_for_api_error(&error))
            }
        }
    }

    fn push_album_detail(
        &mut self,
        host: &mut HostClient<'_>,
        id: &str,
        title: &str,
        uri: &str,
    ) -> RenderFrame {
        let album_id = resolve_object_id(id, uri);
        if album_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not open album",
                "The Spotify album ID is missing.",
            ));
        }
        let view_id = views::album_detail_view_id(&album_id);
        let loading_pushed = self.emit_push_loading(
            host,
            views::build_album_detail_loading_view(&album_id, title),
        );
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.album(&album_id)
        };
        match result {
            Ok(detail) => {
                self.nav_stack.push(ViewContext::AlbumDetail {
                    view_id: view_id.clone(),
                });
                finalize_push(loading_pushed, views::build_album_detail_view(&detail))
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                self.nav_stack.push(ViewContext::AlbumDetail {
                    view_id: view_id.clone(),
                });
                let failed = views::build_failed_list_view(&view_id, title, &error.message);
                finalize_push(loading_pushed, failed).with_toast(toast_for_api_error(&error))
            }
        }
    }

    fn push_playlist(
        &mut self,
        host: &mut HostClient<'_>,
        id: &str,
        title: &str,
        uri: &str,
        image_url: &str,
    ) -> RenderFrame {
        let playlist_id = resolve_object_id(id, uri);
        if playlist_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not open playlist",
                "The Spotify playlist ID is missing.",
            ));
        }
        let view_id = views::playlist_view_id(&playlist_id);
        let loading_pushed = self.emit_push_loading(
            host,
            views::build_playlist_loading_view(&playlist_id, title),
        );
        let playlist_uri = if uri.trim().is_empty() {
            format!("spotify:playlist:{playlist_id}")
        } else {
            uri.trim().to_string()
        };
        let cache_uri = context_cache_uri("playlist", &playlist_id);
        let cached_page = api::read_context_tracks(host, &cache_uri).map(|entry| entry.page());
        let result = match cached_page {
            Some(page) => Ok(page),
            None => {
                let market = self.config.market.clone();
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.playlist_tracks(&playlist_id, 0, api::PAGE_SIZE)
            }
        };
        match result {
            Ok(page) => {
                api::write_context_tracks(
                    host,
                    &CachedContextTracks::from_page(&cache_uri, "playlist", &page),
                );
                let has_more = page.has_more();
                let next_offset = page.next_offset;
                let tracks = page.items;
                self.remember_playlist(&playlist_id, title, &playlist_uri, image_url);
                let bound_context_uri = self.playing_context.as_ref().map(|c| c.uri.clone());
                self.nav_stack.push(ViewContext::Playlist {
                    view_id: view_id.clone(),
                    playlist_id: playlist_id.clone(),
                    title: title.trim().to_string(),
                    uri: playlist_uri.clone(),
                    image_url: image_url.trim().to_string(),
                    tracks: tracks.clone(),
                    has_more,
                    next_offset,
                    bound_context_uri,
                });
                finalize_push(
                    loading_pushed,
                    views::build_playlist_view(
                        &playlist_id,
                        title,
                        &playlist_uri,
                        image_url,
                        &tracks,
                        has_more,
                        next_offset,
                        self.playback.as_ref(),
                    ),
                )
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                let bound_context_uri = self.playing_context.as_ref().map(|c| c.uri.clone());
                self.nav_stack.push(ViewContext::Playlist {
                    view_id: view_id.clone(),
                    playlist_id: playlist_id.clone(),
                    title: title.trim().to_string(),
                    uri: playlist_uri.clone(),
                    image_url: image_url.trim().to_string(),
                    tracks: Vec::new(),
                    has_more: false,
                    next_offset: None,
                    bound_context_uri,
                });
                let failed = views::build_failed_list_view(&view_id, title, &error.message);
                finalize_push(loading_pushed, failed).with_toast(toast_for_api_error(&error))
            }
        }
    }

    fn push_artist(
        &mut self,
        host: &mut HostClient<'_>,
        id: &str,
        title: &str,
        uri: &str,
    ) -> RenderFrame {
        let artist_id = resolve_object_id(id, uri);
        if artist_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not open artist",
                "The Spotify artist ID is missing.",
            ));
        }
        let view_id = views::artist_view_id(&artist_id);
        let loading_pushed =
            self.emit_push_loading(host, views::build_artist_loading_view(&artist_id, title));
        let market = self.config.market.clone();
        let result = fetch_artist_bundle(host, Some(market.as_str()), &artist_id);
        match result {
            Ok((artist, top_tracks, albums)) => {
                self.nav_stack.push(ViewContext::Artist {
                    view_id: view_id.clone(),
                });
                finalize_push(
                    loading_pushed,
                    views::build_artist_view(&artist, &top_tracks, &albums),
                )
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                self.nav_stack.push(ViewContext::Artist {
                    view_id: view_id.clone(),
                });
                let failed = views::build_failed_list_view(&view_id, title, &error.message);
                finalize_push(loading_pushed, failed).with_toast(toast_for_api_error(&error))
            }
        }
    }

    fn push_devices(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let loading_pushed = self.emit_push_loading(host, views::build_devices_loading_view());
        if let Err(error) = self.refresh_devices_data(host) {
            self.pop_pushed_loading_before_reconnect(host, loading_pushed);
            return self.reconnect_frame(host, &error);
        }
        self.nav_stack.push(ViewContext::Devices);
        let view = views::build_devices_view(
            &self.devices,
            &self.config.preferred_device,
            self.devices_error.as_deref(),
        );
        let mut frame = finalize_push(loading_pushed, view);
        if let Some(error) = self.devices_error.clone() {
            frame = frame.with_toast(error_toast("Could not refresh devices", error));
        }
        frame
    }

    fn find_track_for_play(&self, payload: &Value) -> Option<Track> {
        if let Some(track) = payload
            .get("track")
            .cloned()
            .and_then(|value| serde_json::from_value::<Track>(value).ok())
        {
            return Some(track);
        }
        let id = payload_text(payload, "id");
        let uri = payload_text(payload, "uri");
        if !id.is_empty() || !uri.is_empty() {
            let mut candidates: Vec<&Track> = Vec::new();
            if let Some(track) = self
                .playback
                .as_ref()
                .and_then(|playback| playback.item.as_ref())
            {
                candidates.push(track);
            }
            if let Some(home) = self.library.home.as_ref() {
                candidates.extend(home.recently_played.iter());
                candidates.extend(home.top_tracks.iter());
            }
            if let Some(search) = self.library.search.as_ref() {
                candidates.extend(search.tracks.iter());
            }
            if let Some(liked) = self.library.liked.as_ref() {
                candidates.extend(liked.items.iter());
            }
            for context in self.nav_stack.iter().rev() {
                match context {
                    ViewContext::Playlist { tracks, .. } => candidates.extend(tracks.iter()),
                    ViewContext::Album {
                        detail: Some(detail),
                        ..
                    } => candidates.extend(detail.tracks.iter()),
                    _ => {}
                }
            }
            candidates.extend(self.local_recent.iter());
            candidates.extend(self.played_history.iter());
            if let Some(track) = candidates
                .into_iter()
                .find(|track| track_identity_matches(track, id, uri))
            {
                return Some(track.clone());
            }
        }
        let title = {
            let title = payload_text(payload, "title");
            if title.is_empty() {
                payload_text(payload, "name")
            } else {
                title
            }
        };
        let id = if id.is_empty() {
            id_from_spotify_uri(uri).unwrap_or_default()
        } else {
            id.to_string()
        };
        if id.is_empty() && uri.is_empty() {
            return None;
        }
        let is_episode = payload
            .get("is_episode")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let track_uri = if !uri.is_empty() {
            uri.to_string()
        } else {
            format!(
                "spotify:{}:{}",
                if is_episode { "episode" } else { "track" },
                id
            )
        };
        let image_url = payload_text(payload, "image_url");
        Some(Track {
            id,
            name: if title.is_empty() {
                "Unknown Track".to_string()
            } else {
                title.to_string()
            },
            uri: track_uri,
            image_url: (!image_url.is_empty()).then(|| image_url.to_string()),
            is_episode,
            ..Track::default()
        })
    }

    fn context_first_track(&self, kind: &str, id: &str, context_uri: &str) -> Option<Track> {
        for context in self.nav_stack.iter().rev() {
            match (kind, context) {
                (
                    "playlist",
                    ViewContext::Playlist {
                        playlist_id,
                        uri,
                        tracks,
                        ..
                    },
                ) if playlist_id == id || uri == context_uri || playlist_id == context_uri => {
                    if let Some(track) = tracks.first() {
                        return Some(track.clone());
                    }
                }
                (
                    "album",
                    ViewContext::Album {
                        detail: Some(detail),
                        ..
                    },
                ) if detail.album.id == id
                    || detail.album.spotify_uri() == context_uri
                    || detail.album.id == context_uri =>
                {
                    if let Some(track) = detail.tracks.first() {
                        return Some(track.clone());
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn optimistic_playback_for_track(&self, track: Track, context_uri: Option<&str>) -> Playback {
        let mut playback = self.playback.clone().unwrap_or_default();
        playback.is_playing = true;
        playback.progress_ms = 0;
        playback.item = Some(track);
        if let Some(context_uri) = context_uri.filter(|uri| !uri.is_empty()) {
            playback.context_uri = Some(context_uri.to_string());
            playback.context_type = context_type_from_uri(context_uri);
        } else {
            playback.context_uri = None;
            playback.context_type = None;
        }
        playback
    }

    fn optimistic_playback_for_context(
        &self,
        kind: &str,
        id: &str,
        context_uri: &str,
        first_track: Option<Track>,
    ) -> Playback {
        let existing_matches = self.playback.as_ref().is_some_and(|existing| {
            match existing
                .context_uri
                .as_deref()
                .filter(|uri| !uri.is_empty())
            {
                Some(existing_context) => existing_context == context_uri,
                None => {
                    self.playing_context.as_ref().is_some_and(|context| {
                        (kind.eq_ignore_ascii_case("playlist")
                            && context.is_playlist()
                            && context.id == id)
                            || (kind.eq_ignore_ascii_case("album")
                                && context.is_album()
                                && context.id == id)
                    }) || (kind.eq_ignore_ascii_case("album")
                        && existing
                            .item
                            .as_ref()
                            .and_then(|track| track.album_id.as_deref())
                            == Some(id))
                }
            }
        });
        let mut playback = self.playback.clone().unwrap_or_default();
        playback.is_playing = true;
        playback.progress_ms = 0;
        playback.context_type = Some(kind.to_string());
        playback.context_uri = Some(context_uri.to_string());
        if let Some(track) = first_track {
            playback.item = Some(track);
        } else if !existing_matches {
            playback.item = None;
        }
        playback
    }

    fn handle_play_track(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        let uri = payload_text(payload, "uri").to_string();
        if uri.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not play track",
                "The track does not have a playable Spotify URI.",
            ));
        }
        let body = if let Some(context_uri) =
            Some(payload_text(payload, "context_uri")).filter(|uri| !uri.is_empty())
        {
            let offset = if uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:")
            {
                json!({ "uri": uri })
            } else {
                json!({ "position": payload_position(payload) })
            };
            json!({
                "context_uri": context_uri,
                "offset": offset,
            })
        } else {
            json!({ "uris": [uri] })
        };
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::play_with_recovery(&mut spotify, Some(body), &preferred)
        };
        match result {
            Ok(outcome) => {
                let toast = playback_started_toast(&outcome, payload_text(payload, "title"));
                let context_uri = Some(payload_text(payload, "context_uri"))
                    .filter(|uri| !uri.is_empty())
                    .map(str::to_string);
                if let Some(track) = self.find_track_for_play(payload) {
                    let playback =
                        self.optimistic_playback_for_track(track, context_uri.as_deref());
                    let expectation = PlaybackExpectation::playing(Some(&playback));
                    let previous_playback = self.playback.clone();
                    let previous_playing_context = self.playing_context.clone();
                    self.set_optimistic_playback(host, playback);
                    self.pending_playback = Some(PendingPlayback::with_previous(
                        expectation,
                        previous_playback,
                        previous_playing_context,
                    ));
                    if let Err(error) = self.resolve_playing_context(host) {
                        eprintln!(
                            "{PROGRAM_NAME}: failed to resolve optimistic playing context: {error}"
                        );
                    }
                    if let Some(uri) = context_uri.as_deref() {
                        self.bind_active_context_uri(uri);
                    }
                } else {
                    self.pending_playback = None;
                }
                self.after_playback_action(host, toast)
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_play_context(
        &mut self,
        host: &mut HostClient<'_>,
        payload: &Value,
        kind: &str,
        label: &str,
    ) -> RenderFrame {
        let id = payload_text(payload, "id");
        let uri = payload_text(payload, "uri");
        let context_uri = if !uri.is_empty() {
            uri.to_string()
        } else if !id.is_empty() {
            format!("spotify:{kind}:{id}")
        } else {
            String::new()
        };
        if context_uri.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                format!("Could not play {label}"),
                format!("The Spotify {label} URI is missing."),
            ));
        }
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::play_with_recovery(
                &mut spotify,
                Some(json!({ "context_uri": context_uri })),
                &preferred,
            )
        };
        match result {
            Ok(outcome) => {
                let title = payload_text(payload, "title");
                let image_url = payload_text(payload, "image_url");
                if kind == "playlist" {
                    self.remember_playlist(id, title, &context_uri, image_url);
                }
                let first_track = self.context_first_track(kind, id, &context_uri);
                let previous_playback = self.playback.clone();
                let playback = self.optimistic_playback_for_context(
                    kind,
                    id,
                    &context_uri,
                    first_track.clone(),
                );
                let expectation = PlaybackExpectation::playing_context(
                    Some(&playback),
                    &context_uri,
                    first_track.as_ref(),
                    previous_playback.as_ref(),
                );
                let previous_playing_context = self.playing_context.clone();
                self.set_optimistic_playback(host, playback);
                self.playing_context = Some(PlayingContext {
                    kind: kind.to_string(),
                    id: id.to_string(),
                    uri: context_uri.clone(),
                    title: if title.is_empty() {
                        if kind == "playlist" {
                            "Playlist".to_string()
                        } else {
                            "Album".to_string()
                        }
                    } else {
                        title.to_string()
                    },
                    image_url: (!image_url.is_empty()).then(|| image_url.to_string()),
                });
                self.pending_playback = Some(PendingPlayback::with_previous(
                    expectation,
                    previous_playback,
                    previous_playing_context,
                ));
                self.bind_active_context_uri(&context_uri);
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Playing {label} on {device}"),
                    None if !title.is_empty() => format!("Playing {title}"),
                    None => format!("Playing {label}"),
                };
                self.after_playback_action(host, success_toast(format!("Playing {label}"), message))
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn bind_active_context_uri(&mut self, uri: &str) {
        if uri.is_empty() {
            return;
        }
        if let Some(
            ViewContext::Playlist {
                bound_context_uri, ..
            }
            | ViewContext::Album {
                bound_context_uri, ..
            },
        ) = self.nav_stack.last_mut()
        {
            *bound_context_uri = Some(uri.to_string());
        }
    }

    fn handle_queue_track(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        let uri = payload_text(payload, "uri").to_string();
        if uri.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not queue track",
                "The track does not have a playable Spotify URI.",
            ));
        }
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::queue_with_recovery(&mut spotify, &uri, &preferred)
        };
        match result {
            Ok(outcome) => {
                let title = payload_text(payload, "title");
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Queued on {device}"),
                    None if !title.is_empty() => format!("{title} will play next"),
                    None => "Track added to the queue".to_string(),
                };
                RenderFrame::noop().with_toast(success_toast("Added to Queue", message))
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn skip_standalone_track(
        &mut self,
        host: &mut HostClient<'_>,
        current: &Track,
        repeat_state: &str,
    ) -> Option<RenderFrame> {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();

        if repeat_state == "track" && !current.uri.is_empty() {
            let result = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                connect::play_with_recovery(
                    &mut spotify,
                    Some(json!({ "uris": [current.uri] })),
                    &preferred,
                )
            };
            return Some(match result {
                Ok(_) => {
                    self.pending_playback = None;
                    if let Some(playback) = self.playback.as_mut() {
                        playback.is_playing = true;
                        playback.progress_ms = 0;
                        playback.item = Some(current.clone());
                    }
                    self.finish_playback_action_without_refetch(
                        host,
                        success_toast("Replaying track", current.name.clone()),
                    )
                }
                Err(error) => self.action_error_frame(host, &error),
            });
        }

        fn push_unique_tracks(
            candidates: &mut Vec<Track>,
            seen_ids: &mut std::collections::HashSet<String>,
            tracks: Vec<Track>,
        ) {
            for track in tracks {
                if track.uri.is_empty() || track.id.is_empty() {
                    continue;
                }
                if seen_ids.insert(track.id.clone()) {
                    candidates.push(track);
                }
            }
        }

        let mut candidates: Vec<Track> = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        if !current.id.is_empty() {
            seen_ids.insert(current.id.clone());
        }

        if let Some(primary_artist) = current
            .artists
            .first()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
        {
            let fetched = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.search_artist_tracks(&primary_artist)
            };
            match fetched {
                Ok(tracks) => push_unique_tracks(
                    &mut candidates,
                    &mut seen_ids,
                    filter_artist_search_tracks(tracks, &primary_artist),
                ),
                Err(error) if error.is_unauthorized() => {
                    return Some(self.action_error_frame(host, &error));
                }
                Err(error) => {
                    eprintln!("{PROGRAM_NAME}: standalone skip artist search failed: {error}");
                }
            }
        }

        if candidates.is_empty()
            && let Some(home) = &self.library.home
        {
            push_unique_tracks(&mut candidates, &mut seen_ids, home.top_tracks.clone());
            push_unique_tracks(&mut candidates, &mut seen_ids, home.recently_played.clone());
        }

        if candidates.is_empty() {
            let fetched = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.recently_played(10)
            };
            match fetched {
                Ok(tracks) => push_unique_tracks(&mut candidates, &mut seen_ids, tracks),
                Err(error) if error.is_unauthorized() => {
                    return Some(self.action_error_frame(host, &error));
                }
                Err(error) => {
                    eprintln!("{PROGRAM_NAME}: standalone skip recent fetch failed: {error}");
                }
            }
        }

        if candidates.is_empty() {
            if repeat_state == "context" && !current.uri.is_empty() {
                let result = {
                    let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                    connect::play_with_recovery(
                        &mut spotify,
                        Some(json!({ "uris": [current.uri] })),
                        &preferred,
                    )
                };
                return Some(match result {
                    Ok(_) => {
                        self.pending_playback = None;
                        if let Some(playback) = self.playback.as_mut() {
                            playback.is_playing = true;
                            playback.progress_ms = 0;
                            playback.item = Some(current.clone());
                        }
                        self.finish_playback_action_without_refetch(
                            host,
                            success_toast("Replaying track", current.name.clone()),
                        )
                    }
                    Err(error) => self.action_error_frame(host, &error),
                });
            }
            return None;
        }

        let uris: Vec<String> = candidates
            .iter()
            .take(10)
            .map(|track| track.uri.clone())
            .collect();
        let next_track = candidates[0].clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::play_with_recovery(&mut spotify, Some(json!({ "uris": uris })), &preferred)
        };
        Some(match result {
            Ok(_) => {
                self.pending_playback = None;
                self.record_played_track(current.clone());
                if let Some(playback) = self.playback.as_mut() {
                    playback.item = Some(next_track.clone());
                    playback.is_playing = true;
                    playback.progress_ms = 0;
                    playback.context_uri = None;
                }
                self.confirmed_track = Some(next_track.clone());
                self.record_recent_track(host, current.clone());
                self.playing_context = None;
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast("Next Track", format!("Playing {}", next_track.name)),
                )
            }
            Err(error) => self.action_error_frame(host, &error),
        })
    }

    fn handle_next_track(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let before = self.playback.clone();
        let before_track = before.as_ref().and_then(|playback| playback.item.clone());
        let before_id = before_track.as_ref().map(|track| track.id.clone());
        let before_standalone = before
            .as_ref()
            .is_some_and(|playback| playback.context_uri.is_none() && playback.item.is_some());
        let before_repeat = before
            .as_ref()
            .map(|playback| playback.repeat_state.clone())
            .unwrap_or_default();

        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::next_track_with_recovery(&mut spotify, &preferred)
        };
        match result {
            Ok(outcome) => {
                self.refresh_playback_after_change(host, before_id.as_deref());
                if let Some(current) = before_track.as_ref() {
                    let after_id = self
                        .playback
                        .as_ref()
                        .and_then(|playback| playback.item.as_ref())
                        .map(|track| track.id.clone());
                    if after_id.is_some() && after_id.as_deref() != Some(current.id.as_str()) {
                        self.record_played_track(current.clone());
                    }
                    if before_standalone {
                        let did_not_advance = self.playback.is_none()
                            || self
                                .playback
                                .as_ref()
                                .is_some_and(|playback| !playback.is_playing)
                            || after_id.as_deref() == Some(current.id.as_str());
                        if did_not_advance
                            && let Some(frame) =
                                self.skip_standalone_track(host, current, &before_repeat)
                        {
                            return frame;
                        }
                    }
                }
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Switched to {device} and skipped ahead"),
                    None => "Skipped to the next track".to_string(),
                };
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast("Next Track", message),
                )
            }
            Err(error)
                if error.is_restriction_violated()
                    && before_standalone
                    && let Some(current) = before_track.as_ref() =>
            {
                if let Some(frame) = self.skip_standalone_track(host, current, &before_repeat) {
                    frame
                } else {
                    self.action_error_frame(host, &error)
                }
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn take_previous_history_track(&mut self, exclude_id: Option<&str>) -> Option<Track> {
        while let Some(track) = self.played_history.pop() {
            if !track.uri.is_empty() && Some(track.id.as_str()) != exclude_id {
                return Some(track);
            }
        }
        self.library.home.as_ref().and_then(|home| {
            home.recently_played
                .iter()
                .find(|track| !track.uri.is_empty() && Some(track.id.as_str()) != exclude_id)
                .cloned()
        })
    }

    fn handle_previous_track(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let before = self.playback.clone();
        let before_track = before.as_ref().and_then(|playback| playback.item.clone());
        let before_id = before_track.as_ref().map(|track| track.id.clone());
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();

        let first_result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::previous_track_with_recovery(&mut spotify, &preferred)
        };
        let result = match first_result {
            Err(first_error)
                if !first_error.is_unauthorized()
                    && !matches!(
                        first_error.kind,
                        ApiErrorKind::RateLimited { .. }
                            | ApiErrorKind::NoDevice
                            | ApiErrorKind::Network
                    ) =>
            {
                // On Spotifast / Spotify Connect, the first `previous` call can return an error
                // while still rewinding to 0:00, making the second call step back cleanly.
                #[cfg(not(test))]
                std::thread::sleep(std::time::Duration::from_millis(250));
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                connect::previous_track_with_recovery(&mut spotify, &preferred)
            }
            other => other,
        };
        match result {
            Ok(outcome) => {
                self.refresh_playback_after_change(host, before_id.as_deref());
                let first_after_id = self
                    .playback
                    .as_ref()
                    .and_then(|playback| playback.item.as_ref())
                    .map(|track| track.id.as_str());
                // Spotify Connect often rewinds the current track on the first `previous` call;
                // automatically send a second `previous` when playback stayed on the same track.
                if before_id.is_some() && first_after_id == before_id.as_deref() {
                    let retry = {
                        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                        connect::previous_track_with_recovery(&mut spotify, &preferred)
                    };
                    if retry.is_ok() {
                        self.refresh_playback_after_change(host, before_id.as_deref());
                    }
                }
                let after_id = self
                    .playback
                    .as_ref()
                    .and_then(|playback| playback.item.as_ref())
                    .map(|track| track.id.as_str());
                let stayed_stuck = before_id.is_some()
                    && (self.playback.is_none() || after_id == before_id.as_deref());
                if stayed_stuck {
                    if let Some(prev_track) = self.take_previous_history_track(before_id.as_deref())
                    {
                        let play_result = {
                            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                            connect::play_with_recovery(
                                &mut spotify,
                                Some(json!({ "uris": [prev_track.uri] })),
                                &preferred,
                            )
                        };
                        return match play_result {
                            Ok(_) => {
                                self.pending_playback = None;
                                if let Some(playback) = self.playback.as_mut() {
                                    playback.item = Some(prev_track.clone());
                                    playback.is_playing = true;
                                    playback.progress_ms = 0;
                                    playback.context_uri = None;
                                }
                                self.confirmed_track = Some(prev_track.clone());
                                if let Some(current) = before_track.as_ref() {
                                    self.record_recent_track(host, current.clone());
                                }
                                self.playing_context = None;
                                self.finish_playback_action_without_refetch(
                                    host,
                                    success_toast(
                                        "Previous Track",
                                        format!("Playing {}", prev_track.name),
                                    ),
                                )
                            }
                            Err(error) => self.action_error_frame(host, &error),
                        };
                    }
                    let title = before_track
                        .as_ref()
                        .map(|track| track.name.clone())
                        .unwrap_or_else(|| "Current track".to_string());
                    if let Some(playback) = self.playback.as_mut() {
                        playback.progress_ms = 0;
                    }
                    return self.finish_playback_action_without_refetch(
                        host,
                        success_toast("Restarted Track", title),
                    );
                }
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Switched to {device} and went back"),
                    None => "Went back to the previous track".to_string(),
                };
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast("Previous Track", message),
                )
            }
            Err(error) if error.is_restriction_violated() => {
                if let Some(prev_track) = self.take_previous_history_track(before_id.as_deref()) {
                    let play_result = {
                        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                        connect::play_with_recovery(
                            &mut spotify,
                            Some(json!({ "uris": [prev_track.uri] })),
                            &preferred,
                        )
                    };
                    return match play_result {
                        Ok(_) => {
                            self.pending_playback = None;
                            if let Some(playback) = self.playback.as_mut() {
                                playback.item = Some(prev_track.clone());
                                playback.is_playing = true;
                                playback.progress_ms = 0;
                                playback.context_uri = None;
                            }
                            self.confirmed_track = Some(prev_track.clone());
                            self.playing_context = None;
                            self.finish_playback_action_without_refetch(
                                host,
                                success_toast(
                                    "Previous Track",
                                    format!("Playing {}", prev_track.name),
                                ),
                            )
                        }
                        Err(play_error) => self.action_error_frame(host, &play_error),
                    };
                }
                let seek_result = {
                    let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                    connect::seek_with_recovery(&mut spotify, 0, &preferred)
                };
                match seek_result {
                    Ok(_) => {
                        let title = before_track
                            .as_ref()
                            .map(|track| track.name.clone())
                            .unwrap_or_else(|| "Current track".to_string());
                        if let Some(playback) = self.playback.as_mut() {
                            playback.progress_ms = 0;
                        }
                        self.finish_playback_action_without_refetch(
                            host,
                            success_toast("Restarted Track", title),
                        )
                    }
                    Err(_) => self.action_error_frame(host, &error),
                }
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_seek_relative(&mut self, host: &mut HostClient<'_>, delta_ms: i64) -> RenderFrame {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let fresh = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_player()
        };
        if let Ok(Some(playback)) = fresh
            && let Err(error) = self.adopt_live_playback(host, Some(playback))
        {
            return self.reconnect_frame(host, &error);
        }
        let current_progress = self.playback.as_ref().map(|p| p.progress_ms).unwrap_or(0);
        let duration_ms = self
            .playback
            .as_ref()
            .and_then(|p| p.item.as_ref())
            .map(|t| t.duration_ms)
            .unwrap_or(0);
        let target_i64 = (current_progress as i64).saturating_add(delta_ms);
        let target_ms = if duration_ms > 0 {
            target_i64.clamp(0, duration_ms as i64) as u64
        } else {
            target_i64.max(0) as u64
        };
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::seek_with_recovery(&mut spotify, target_ms, &preferred)
        };
        match result {
            Ok(_) => {
                if let Some(playback) = self.playback.as_mut() {
                    playback.progress_ms = target_ms;
                }
                let title = if delta_ms < 0 {
                    "Rewound 15s"
                } else {
                    "Skipped +15s"
                };
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast(title, util::format_duration(target_ms)),
                )
            }
            Err(error) => self.refreshed_action_error_frame(host, &error),
        }
    }

    fn handle_status_bar_elapsed_end(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        self.refresh_playback_state(host);
        if let Err(error) = self.refresh_view_devices_if_needed(host) {
            return self.reconnect_frame(host, &error);
        }
        self.retained_playback_frame()
            .unwrap_or_else(|| views::apply_status_bar(RenderFrame::noop(), self.playback.as_ref()))
    }

    fn handle_adjust_volume(&mut self, host: &mut HostClient<'_>, delta: i32) -> RenderFrame {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let (fresh_player, current_vol) = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(Some(player)) => {
                    let vol = player.device.as_ref().and_then(|d| d.volume_percent);
                    let can_adopt = self
                        .active_playback_expectation()
                        .is_none_or(|expectation| expectation.matches(&player));
                    (can_adopt.then_some(player), Ok(vol))
                }
                Ok(None) => match spotify.get_devices() {
                    Ok(devices) => {
                        let vol = connect::rank_target_devices(&devices, &preferred, false)
                            .into_iter()
                            .next()
                            .and_then(|d| d.volume_percent);
                        (None, Ok(vol))
                    }
                    Err(error) => (None, Err(error)),
                },
                Err(error) => (None, Err(error)),
            }
        };
        let current_vol = match current_vol {
            Ok(Some(vol)) => vol,
            Ok(None) => {
                if let Some(player) = fresh_player {
                    self.pending_playback = None;
                    if let Err(error) = self.adopt_playback_state(host, Some(player)) {
                        return self.reconnect_frame(host, &error);
                    }
                }
                return self.refreshed_view_with_toast(error_toast(
                    "Volume Unavailable",
                    "Active device does not report adjustable volume.",
                ));
            }
            Err(error) => return self.action_error_frame(host, &error),
        };
        let next_vol = (current_vol as i32 + delta).clamp(0, 100) as u32;
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::volume_with_recovery(&mut spotify, next_vol, &preferred)
        };
        match result {
            Ok(_) => {
                if let Some(mut player) = fresh_player {
                    if let Some(device) = player.device.as_mut() {
                        device.volume_percent = Some(next_vol);
                    }
                    self.pending_playback = None;
                    if let Err(error) = self.adopt_playback_state(host, Some(player)) {
                        return self.reconnect_frame(host, &error);
                    }
                } else if let Some(playback) = self.playback.as_mut()
                    && let Some(device) = playback.device.as_mut()
                {
                    device.volume_percent = Some(next_vol);
                }
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast("Volume", format!("{next_vol}%")),
                )
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_toggle_shuffle(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        if let Some(frame) = self.refresh_live_playback_for_action(host, "shuffle") {
            return frame;
        }
        let Some(playback) = self.playback.as_ref() else {
            return self.refreshed_view_with_toast(error_toast(
                "Shuffle Unavailable",
                "Start playback in Spotify first.",
            ));
        };
        let next_state = !playback.shuffle_state;
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::shuffle_with_recovery(&mut spotify, next_state, &preferred)
        };
        match result {
            Ok(_) => {
                if let Some(playback) = self.playback.as_mut() {
                    playback.shuffle_state = next_state;
                }
                self.finish_playback_action_without_refetch(
                    host,
                    success_toast("Shuffle", if next_state { "On" } else { "Off" }),
                )
            }
            Err(error) => self.refreshed_action_error_frame(host, &error),
        }
    }

    fn handle_cycle_repeat(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        if let Some(frame) = self.refresh_live_playback_for_action(host, "repeat") {
            return frame;
        }
        let Some(playback) = self.playback.as_ref() else {
            return self.refreshed_view_with_toast(error_toast(
                "Repeat Unavailable",
                "Start playback in Spotify first.",
            ));
        };
        let next_state = playback.next_repeat_state();
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::repeat_with_recovery(&mut spotify, next_state, &preferred)
        };
        match result {
            Ok(_) => {
                if let Some(playback) = self.playback.as_mut() {
                    playback.repeat_state = next_state.to_string();
                }
                let (title, message) = match next_state {
                    "context" => ("Repeat", "Context"),
                    "track" => ("Repeat One", "Track"),
                    _ => ("Repeat Off", "Off"),
                };
                self.finish_playback_action_without_refetch(host, success_toast(title, message))
            }
            Err(error) => self.refreshed_action_error_frame(host, &error),
        }
    }

    fn merge_toggle_playback(
        &self,
        fresh: Option<Playback>,
        expectation: Option<&PlaybackExpectation>,
    ) -> Option<Playback> {
        if let Some(expectation) = expectation
            && let Some(previous) = self.playback.clone()
            && fresh
                .as_ref()
                .is_none_or(|fresh| !expectation.matches(fresh))
        {
            return Some(previous);
        }
        match fresh {
            Some(mut fresh) => {
                if let Some(previous) = self.playback.clone() {
                    if fresh.item.is_none() {
                        fresh.item = previous.item;
                        if fresh.context_uri.is_none() {
                            fresh.context_uri = previous.context_uri;
                            fresh.context_type = previous.context_type;
                        }
                        if fresh.progress_ms == 0 {
                            fresh.progress_ms = previous.progress_ms;
                        }
                    }
                    if fresh.device.is_none() {
                        fresh.device = previous.device;
                    }
                }
                Some(fresh)
            }
            None => self.playback.clone(),
        }
    }

    fn handle_toggle_playback(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let pending_expectation = self.active_playback_expectation();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(playback) => {
                    let fresh_matches_expectation =
                        pending_expectation.as_ref().is_none_or(|exp| {
                            playback.as_ref().is_some_and(|fresh| exp.matches(fresh))
                        });
                    let was_playing = if pending_expectation.is_some() && !fresh_matches_expectation
                    {
                        self.playback
                            .as_ref()
                            .map(|playback| playback.is_playing)
                            .unwrap_or(false)
                    } else {
                        playback
                            .as_ref()
                            .map(|playback| playback.is_playing)
                            .unwrap_or(false)
                    };
                    if was_playing {
                        connect::pause_with_recovery(&mut spotify, &preferred)
                            .map(|outcome| (true, playback, outcome))
                    } else {
                        connect::play_with_recovery(&mut spotify, None, &preferred)
                            .map(|outcome| (false, playback, outcome))
                    }
                }
                Err(error) => Err(error),
            }
        };
        match result {
            Ok((was_playing, fresh_playback, outcome)) => {
                let playback =
                    self.merge_toggle_playback(fresh_playback, pending_expectation.as_ref());
                if was_playing {
                    self.pending_playback = None;
                    if let Some(mut playback) = playback {
                        playback.is_playing = false;
                        if let Err(error) = self.adopt_playback_state(host, Some(playback)) {
                            return self.reconnect_frame(host, &error);
                        }
                    }
                } else {
                    if let Some(mut playback) = playback {
                        playback.is_playing = true;
                        let expectation = PlaybackExpectation::playing(Some(&playback));
                        let previous_playback = self.playback.clone();
                        let previous_playing_context = self.playing_context.clone();
                        self.set_optimistic_playback(host, playback);
                        self.pending_playback = Some(PendingPlayback::with_previous(
                            expectation,
                            previous_playback,
                            previous_playing_context,
                        ));
                    } else {
                        self.pending_playback =
                            Some(PendingPlayback::new(PlaybackExpectation::playing(None)));
                    }
                    if let Err(error) = self.sync_playback_after_play(host) {
                        self.pending_playback = None;
                        return self.reconnect_frame(host, &error);
                    }
                }
                let toast = if was_playing {
                    playback_paused_toast(&outcome)
                } else {
                    playback_started_toast(&outcome, "")
                };
                self.finish_playback_action_without_refetch(host, toast)
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn invalidate_liked_cache(&mut self, host: &mut HostClient<'_>) {
        if let Err(error) = host.cache_delete(CACHE_LIKED) {
            eprintln!("{PROGRAM_NAME}: failed to invalidate liked cache: {error}");
        }
        self.library.liked = None;
        self.library.liked_error = None;
    }

    fn handle_toggle_like(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        if payload.get("is_episode").and_then(Value::as_bool) == Some(true) {
            return RenderFrame::noop().with_toast(error_toast(
                "Cannot Like Podcast Episode",
                "Only music tracks can be saved to Liked Songs.",
            ));
        }
        let mut track_id = payload_text(payload, "id").to_string();
        if track_id.is_empty() {
            let market = self.config.market.clone();
            let fetched = {
                let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
                spotify.get_player()
            };
            match fetched {
                Ok(Some(playback)) => match playback.item {
                    Some(track) if track.is_likeable() => track_id = track.id,
                    Some(_) => {
                        return RenderFrame::noop().with_toast(error_toast(
                            "Cannot Like This Item",
                            "Only music tracks can be saved to Liked Songs.",
                        ));
                    }
                    None => {
                        return RenderFrame::noop().with_toast(info_toast(
                            "Nothing is Playing",
                            "Start playback in Spotify first.",
                        ));
                    }
                },
                Ok(None) => {
                    return RenderFrame::noop().with_toast(info_toast(
                        "Nothing is Playing",
                        "Start playback in Spotify first.",
                    ));
                }
                Err(error) => return self.action_error_frame(host, &error),
            }
        }
        if track_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Cannot Like This Track",
                "Spotify did not provide a track ID.",
            ));
        }
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.track_is_saved(&track_id) {
                Ok(saved) => spotify.set_track_saved(&track_id, !saved).map(|_| !saved),
                Err(error) => Err(error),
            }
        };
        match result {
            Ok(saved) => {
                self.invalidate_liked_cache(host);
                let title = payload_text(payload, "title");
                let toast = if saved {
                    success_toast(
                        "Added to Liked Songs",
                        if title.is_empty() {
                            "Saved to your Spotify library".to_string()
                        } else {
                            title.to_string()
                        },
                    )
                } else {
                    success_toast(
                        "Removed from Liked Songs",
                        if title.is_empty() {
                            "Removed from your Spotify library".to_string()
                        } else {
                            title.to_string()
                        },
                    )
                };
                if self.is_now_playing_root() {
                    self.reload_now_playing_frame(host, Some(toast))
                } else {
                    RenderFrame::noop().with_toast(toast)
                }
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_remove_liked(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        let track_id = payload_text(payload, "id").to_string();
        if track_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not remove track",
                "The Spotify track ID is missing.",
            ));
        }
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.set_track_saved(&track_id, false)
        };
        if let Err(error) = result {
            return self.action_error_frame(host, &error);
        }
        if let Err(error) = host.cache_delete(CACHE_LIKED) {
            eprintln!("{PROGRAM_NAME}: failed to invalidate liked cache: {error}");
        }
        if let Some(page) = self.library.liked.as_mut() {
            let before = page.items.len();
            page.items.retain(|track| track.id != track_id);
            let removed = before.saturating_sub(page.items.len());
            page.total = page.total.saturating_sub(removed);
            if removed > 0 {
                page.next_offset = page
                    .next_offset
                    .map(|offset| offset.saturating_sub(removed));
            }
        }
        let title = payload_text(payload, "title");
        let toast = success_toast(
            "Removed from Liked Songs",
            if title.is_empty() {
                "Removed from your Spotify library".to_string()
            } else {
                title.to_string()
            },
        );
        views::apply_status_bar(
            RenderFrame::replace(views::build_library_view(
                &self.library,
                self.playback.as_ref(),
                self.playing_context.as_ref(),
            ))
            .with_toast(toast),
            self.playback.as_ref(),
        )
    }

    fn handle_open_album(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        self.push_album(
            host,
            payload_text(payload, "id"),
            payload_text(payload, "title"),
            payload_text(payload, "uri"),
        )
    }

    fn handle_refresh_album_details(
        &mut self,
        host: &mut HostClient<'_>,
        payload: &Value,
    ) -> RenderFrame {
        let album_id = resolve_object_id(payload_text(payload, "id"), payload_text(payload, "uri"));
        if album_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not refresh album",
                "The Spotify album ID is missing.",
            ));
        }
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.album(&album_id)
        };
        match result {
            Ok(detail) => RenderFrame::replace(views::build_album_detail_view(&detail)),
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_refresh_artist(&mut self, host: &mut HostClient<'_>, payload: &Value) -> RenderFrame {
        let artist_id =
            resolve_object_id(payload_text(payload, "id"), payload_text(payload, "uri"));
        if artist_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not refresh artist",
                "The Spotify artist ID is missing.",
            ));
        }
        let market = self.config.market.clone();
        match fetch_artist_bundle(host, Some(market.as_str()), &artist_id) {
            Ok((artist, top_tracks, albums)) => {
                RenderFrame::replace(views::build_artist_view(&artist, &top_tracks, &albums))
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_refresh_devices(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        if let Err(error) = self.refresh_devices_data(host) {
            return self.reconnect_frame(host, &error);
        }
        let mut frame = RenderFrame::replace(views::build_devices_view(
            &self.devices,
            &self.config.preferred_device,
            self.devices_error.as_deref(),
        ));
        if let Some(error) = self.devices_error.clone() {
            frame = frame.with_toast(error_toast("Could not refresh devices", error));
        }
        frame
    }

    fn handle_transfer_device(
        &mut self,
        host: &mut HostClient<'_>,
        payload: &Value,
    ) -> RenderFrame {
        let device_id = payload_text(payload, "id").to_string();
        if device_id.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not switch playback",
                "The Connect device ID is missing.",
            ));
        }
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::transfer_playback(&mut spotify, &device_id)
        };
        match result {
            Ok(()) => {
                let mut name = payload_text(payload, "name").to_string();
                for device in &mut self.devices {
                    device.is_active = device.target_id() == Some(device_id.as_str());
                    if device.target_id() == Some(device_id.as_str()) && name.is_empty() {
                        name = device.name.clone();
                    }
                }
                if name.is_empty() {
                    name = "Spotify Connect device".to_string();
                }
                let toast = success_toast(
                    format!("Switched playback to {name}"),
                    "Playback transferred",
                );
                views::apply_status_bar(
                    RenderFrame::replace(views::build_devices_view(
                        &self.devices,
                        &self.config.preferred_device,
                        self.devices_error.as_deref(),
                    ))
                    .with_toast(toast),
                    self.playback.as_ref(),
                )
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_set_preferred_device(
        &mut self,
        host: &mut HostClient<'_>,
        payload: &Value,
    ) -> RenderFrame {
        let name = payload_text(payload, "name").to_string();
        if name.is_empty() {
            return RenderFrame::noop().with_toast(error_toast(
                "Could not save preferred device",
                "The device name is missing.",
            ));
        }
        match host.secrets_set("preferred_device", name.clone()) {
            Ok(_) => {
                self.config.preferred_device = name.clone();
                RenderFrame::replace(views::build_devices_view(
                    &self.devices,
                    &self.config.preferred_device,
                    self.devices_error.as_deref(),
                ))
                .with_toast(success_toast(
                    "Preferred device saved",
                    format!("Preferred device set to {name}"),
                ))
            }
            Err(error) => RenderFrame::noop().with_toast(error_toast(
                "Could not save preferred device",
                error.to_string(),
            )),
        }
    }

    fn handle_disconnect(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let target = self.setup_target;
        match host.oauth_delete("spotify") {
            Ok(true) => {}
            Ok(false) => {
                let form = self.show_account_form(target, None);
                return form.with_toast(error_toast(
                    "Could not disconnect Spotify",
                    "Spotify did not confirm that stored tokens were removed.",
                ));
            }
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: failed to delete Spotify tokens: {error}");
                let form = self.show_account_form(target, None);
                return form.with_toast(error_toast(
                    "Could not disconnect Spotify",
                    error.to_string(),
                ));
            }
        }
        api::clear_user_cache(host);
        let _ = host.index_replace(Vec::new());
        self.connected = false;
        self.clear_session_state();
        let frame = self.show_connection_setup(RootKind::Account, ConnectionState::NotConnected);
        frame
            .with_toast(success_toast(
                "Disconnected from Spotify",
                "Stored Spotify tokens and cached library data were removed.",
            ))
            .clear_status_bar()
    }

    fn load_more_albums(
        &mut self,
        host: &mut HostClient<'_>,
        _params: &LoadMoreParams,
    ) -> RenderFrame {
        let Some(page) = self.library.albums.as_ref() else {
            return RenderFrame::noop();
        };
        let Some(offset) = page.next_offset else {
            return RenderFrame::noop();
        };
        let market = self.config.market.clone();
        match api::load_albums_page(host, Some(market.as_str()), offset) {
            Ok(next_page) => {
                if let Some(page) = self.library.albums.as_mut() {
                    page.items.extend(next_page.items);
                    page.next_offset = next_page.next_offset;
                    page.total = next_page.total;
                }
                if let Some(page) = self.library.albums.as_ref() {
                    api::cache_write(host, CACHE_ALBUMS, page);
                }
                RenderFrame::replace(views::build_albums_view(
                    self.library.albums.as_ref(),
                    self.library.albums_error.as_deref(),
                    self.playback.as_ref(),
                    self.playing_context.as_ref(),
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_albums_view(
                self.library.albums.as_ref(),
                self.library.albums_error.as_deref(),
                self.playback.as_ref(),
                self.playing_context.as_ref(),
            ))
            .with_toast(error_toast("Could not load more albums", error.message)),
        }
    }

    fn load_more_playlists(
        &mut self,
        host: &mut HostClient<'_>,
        _params: &LoadMoreParams,
    ) -> RenderFrame {
        let Some(page) = self.library.playlists.as_ref() else {
            return RenderFrame::noop();
        };
        let Some(offset) = page.next_offset else {
            return RenderFrame::noop();
        };
        let market = self.config.market.clone();
        match api::load_playlists_page(host, Some(market.as_str()), offset) {
            Ok(next_page) => {
                if let Some(page) = self.library.playlists.as_mut() {
                    page.items.extend(next_page.items);
                    page.next_offset = next_page.next_offset;
                    page.total = next_page.total;
                }
                if let Some(page) = self.library.playlists.as_ref() {
                    api::cache_write(host, CACHE_PLAYLISTS, page);
                }
                RenderFrame::replace(views::build_playlists_view(
                    self.library.playlists.as_ref(),
                    self.library.playlists_error.as_deref(),
                    self.playback.as_ref(),
                    self.playing_context.as_ref(),
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_playlists_view(
                self.library.playlists.as_ref(),
                self.library.playlists_error.as_deref(),
                self.playback.as_ref(),
                self.playing_context.as_ref(),
            ))
            .with_toast(error_toast("Could not load more playlists", error.message)),
        }
    }

    fn load_more_liked(
        &mut self,
        host: &mut HostClient<'_>,
        _params: &LoadMoreParams,
    ) -> RenderFrame {
        let Some(page) = self.library.liked.as_ref() else {
            return RenderFrame::noop();
        };
        let Some(offset) = page.next_offset else {
            return RenderFrame::noop();
        };
        let market = self.config.market.clone();
        match api::load_liked_page(host, Some(market.as_str()), offset) {
            Ok(next_page) => {
                if let Some(page) = self.library.liked.as_mut() {
                    page.items.extend(next_page.items);
                    page.next_offset = next_page.next_offset;
                    page.total = next_page.total;
                }
                if let Some(page) = self.library.liked.as_ref() {
                    api::cache_write(host, CACHE_LIKED, page);
                }
                RenderFrame::replace(views::build_liked_view(
                    self.library.liked.as_ref(),
                    self.library.showing_detail,
                    self.library.liked_error.as_deref(),
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_liked_view(
                self.library.liked.as_ref(),
                self.library.showing_detail,
                self.library.liked_error.as_deref(),
            ))
            .with_toast(error_toast(
                "Could not load more liked songs",
                error.message,
            )),
        }
    }

    fn load_more_playlist(
        &mut self,
        host: &mut HostClient<'_>,
        _params: &LoadMoreParams,
    ) -> RenderFrame {
        let Some(ViewContext::Playlist {
            playlist_id,
            title,
            uri,
            image_url,
            tracks,
            has_more,
            next_offset,
            ..
        }) = self.nav_stack.last()
        else {
            return RenderFrame::noop();
        };
        let playlist_id = playlist_id.clone();
        let title = title.clone();
        let uri = uri.clone();
        let image_url = image_url.clone();
        let cache_uri = context_cache_uri("playlist", &playlist_id);
        let existing_tracks = tracks.clone();
        let existing_has_more = *has_more;
        let existing_next_offset = *next_offset;
        let Some(offset) = existing_next_offset else {
            return RenderFrame::noop();
        };
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.playlist_tracks(&playlist_id, offset, api::PAGE_SIZE)
        };
        match result {
            Ok(page) => {
                let has_more = page.has_more();
                let next_offset = page.next_offset;
                let total = page.total.max(existing_tracks.len() + page.items.len());
                let mut merged = existing_tracks;
                merged.extend(page.items);
                api::write_context_tracks(
                    host,
                    &CachedContextTracks::from_page(
                        &cache_uri,
                        "playlist",
                        &Page {
                            items: merged.clone(),
                            next_offset,
                            total,
                        },
                    ),
                );
                if let Some(ViewContext::Playlist {
                    tracks,
                    has_more: stored_has_more,
                    next_offset: stored_next_offset,
                    ..
                }) = self.nav_stack.last_mut()
                {
                    *tracks = merged.clone();
                    *stored_has_more = has_more;
                    *stored_next_offset = next_offset;
                }
                RenderFrame::replace(views::build_playlist_view(
                    &playlist_id,
                    &title,
                    &uri,
                    &image_url,
                    &merged,
                    has_more,
                    next_offset,
                    self.playback.as_ref(),
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_playlist_view(
                &playlist_id,
                &title,
                &uri,
                &image_url,
                &existing_tracks,
                existing_has_more,
                existing_next_offset,
                self.playback.as_ref(),
            ))
            .with_toast(error_toast(
                "Could not load more playlist tracks",
                error.message,
            )),
        }
    }

    fn load_more_album(
        &mut self,
        host: &mut HostClient<'_>,
        _params: &LoadMoreParams,
    ) -> RenderFrame {
        let Some(ViewContext::Album {
            detail: Some(detail),
            ..
        }) = self.nav_stack.last()
        else {
            return RenderFrame::noop();
        };
        let Some(offset) = detail.next_offset else {
            return RenderFrame::noop();
        };
        let mut updated = detail.clone();
        let album = updated.album.clone();
        let cache_uri = context_cache_uri("album", &album.id);
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.album_tracks(&album.id, offset, api::PAGE_SIZE)
        };
        match result {
            Ok(mut page) => {
                for track in &mut page.items {
                    inherit_album_track_metadata(track, &album);
                }
                updated.tracks.extend(page.items);
                updated.next_offset = page.next_offset;
                api::write_context_tracks(
                    host,
                    &CachedContextTracks::from_page(
                        &cache_uri,
                        "album",
                        &Page {
                            items: updated.tracks.clone(),
                            next_offset: updated.next_offset,
                            total: album.total_tracks as usize,
                        },
                    ),
                );
                if let Some(ViewContext::Album { detail, .. }) = self.nav_stack.last_mut() {
                    *detail = Some(updated.clone());
                }
                RenderFrame::replace(views::build_album_tracks_view(
                    &updated,
                    self.playback.as_ref(),
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_album_tracks_view(
                detail,
                self.playback.as_ref(),
            ))
            .with_toast(error_toast(
                "Could not load more album tracks",
                error.message,
            )),
        }
    }

    fn no_view_outcome_for_error(error: &ApiError) -> CommandOutcome {
        CommandOutcome {
            toast: Some(toast_for_api_error(error)),
            close_overlay: false,
        }
    }

    fn no_view_play_pause(&mut self, host: &mut HostClient<'_>) -> CommandOutcome {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(playback) => {
                    let was_playing = playback
                        .as_ref()
                        .map(|playback| playback.is_playing)
                        .unwrap_or(false);
                    if was_playing {
                        connect::pause_with_recovery(&mut spotify, &preferred)
                            .map(|outcome| (true, outcome))
                    } else {
                        connect::play_with_recovery(&mut spotify, None, &preferred)
                            .map(|outcome| (false, outcome))
                    }
                }
                Err(error) => Err(error),
            }
        };
        match result {
            Ok((true, outcome)) => CommandOutcome {
                toast: Some(playback_paused_toast(&outcome)),
                close_overlay: false,
            },
            Ok((false, outcome)) => CommandOutcome {
                toast: Some(playback_started_toast(&outcome, "")),
                close_overlay: false,
            },
            Err(error) => Self::no_view_outcome_for_error(&error),
        }
    }

    fn no_view_skip(&mut self, host: &mut HostClient<'_>, next: bool) -> CommandOutcome {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            if next {
                connect::next_track_with_recovery(&mut spotify, &preferred)
            } else {
                connect::previous_track_with_recovery(&mut spotify, &preferred)
            }
        };
        match result {
            Ok(outcome) => {
                let (title, default_message, recovered_message) = if next {
                    (
                        "Next Track",
                        "Skipped to the next track",
                        "Switched device and skipped ahead",
                    )
                } else {
                    (
                        "Previous Track",
                        "Went back to the previous track",
                        "Switched device and went back",
                    )
                };
                let message = if outcome.device_name.is_some() {
                    recovered_message.to_string()
                } else {
                    default_message.to_string()
                };
                CommandOutcome {
                    toast: Some(success_toast(title, message)),
                    close_overlay: false,
                }
            }
            Err(error) => Self::no_view_outcome_for_error(&error),
        }
    }

    fn no_view_like_current(&mut self, host: &mut HostClient<'_>) -> CommandOutcome {
        let market = self.config.market.clone();
        let fetched = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.get_player()
        };
        let playback = match fetched {
            Ok(Some(playback)) => playback,
            Ok(None) => {
                return CommandOutcome {
                    toast: Some(info_toast(
                        "Nothing is Playing",
                        "Start playback in Spotify first.",
                    )),
                    close_overlay: false,
                };
            }
            Err(error) => return Self::no_view_outcome_for_error(&error),
        };
        let Some(track) = playback.item else {
            return CommandOutcome {
                toast: Some(info_toast(
                    "Nothing is Playing",
                    "Start playback in Spotify first.",
                )),
                close_overlay: false,
            };
        };
        if !track.is_likeable() {
            return CommandOutcome {
                toast: Some(error_toast(
                    "Cannot Like This Item",
                    "Only music tracks can be saved to Liked Songs.",
                )),
                close_overlay: false,
            };
        }
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.track_is_saved(&track.id) {
                Ok(saved) => spotify.set_track_saved(&track.id, !saved).map(|_| !saved),
                Err(error) => Err(error),
            }
        };
        match result {
            Ok(saved) => {
                if let Err(error) = host.cache_delete(CACHE_LIKED) {
                    eprintln!("{PROGRAM_NAME}: failed to invalidate liked cache: {error}");
                }
                self.library.liked = None;
                self.library.liked_error = None;
                CommandOutcome {
                    toast: Some(success_toast(
                        if saved {
                            "Added to Liked Songs"
                        } else {
                            "Removed from Liked Songs"
                        },
                        track.name,
                    )),
                    close_overlay: false,
                }
            }
            Err(error) => Self::no_view_outcome_for_error(&error),
        }
    }
}

impl Plugin for SpotifyPlugin {
    fn initialize(
        &mut self,
        params: InitializeParams,
        _host: &mut HostClient<'_>,
    ) -> Result<InitializeResult, SdkError> {
        if params.protocol_version != PROTOCOL_VERSION {
            return Err(SdkError::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                got: params.protocol_version,
            });
        }
        self.preferences = params.preferences;
        self.config = normalize_config(PluginConfig {
            client_id: preference_text(&self.preferences, "client_id"),
            market: preference_text(&self.preferences, "market"),
            preferred_device: preference_text(&self.preferences, "preferred_device"),
        });
        Ok(InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            capabilities: vec![
                capabilities::LIST.to_string(),
                capabilities::GRID.to_string(),
                capabilities::DETAIL.to_string(),
                capabilities::FORM.to_string(),
                capabilities::ACTION_PANEL.to_string(),
                capabilities::HTTP_FETCH.to_string(),
                capabilities::OAUTH_PKCE.to_string(),
                capabilities::SECRETS.to_string(),
                capabilities::CACHE.to_string(),
                capabilities::INDEX_SYNC.to_string(),
                capabilities::HUD.to_string(),
                capabilities::CLIPBOARD.to_string(),
                capabilities::OPEN_URI.to_string(),
                capabilities::CLIENT_FILTERING.to_string(),
                capabilities::LOAD_MORE.to_string(),
                capabilities::CONFIRM_ACTION.to_string(),
            ],
        })
    }

    fn open_command(
        &mut self,
        params: CommandOpenParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        let frame = match params.command_id.as_str() {
            "library" => self.open_library(host, &params),
            "now-playing" => self.open_now_playing(host),
            "devices" => self.open_devices(host),
            "account" => {
                self.config = self.resolve_config(host);
                let state = self.has_token(host);
                self.connected = state == ConnectionState::Connected;
                self.setup_field_error = None;
                self.show_connection_setup(RootKind::Account, state)
            }
            other => {
                return Err(SdkError::Rpc(RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("unknown command: {other}"),
                )));
            }
        };
        Ok(frame)
    }

    fn search_changed(
        &mut self,
        params: SearchChangedParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        let raw_query = params.query.trim().to_string();
        let filter_id = params
            .filter_id
            .as_deref()
            .map(str::trim)
            .filter(|filter| !filter.is_empty());

        let active_context = match self.nav_stack.last() {
            Some(ViewContext::Playlist { view_id, .. }) if view_id == &params.view_id => {
                Some("playlist")
            }
            Some(ViewContext::Album { view_id, .. }) if view_id == &params.view_id => Some("album"),
            _ => None,
        };
        if active_context == Some("playlist") {
            if raw_query.is_empty()
                || !matches!(
                    self.nav_stack.last(),
                    Some(ViewContext::Playlist { has_more: true, .. })
                )
            {
                return Ok(RenderFrame::noop());
            }
            return Ok(match self.auto_load_playlist_view(host) {
                Ok(toast) => {
                    let mut frame = self.playlist_context_frame();
                    if let Some(toast) = toast {
                        frame = frame.with_toast(toast);
                    }
                    frame
                }
                Err(error) => self.reconnect_frame(host, &error),
            });
        }
        if active_context == Some("album") {
            let needs_more = matches!(
                self.nav_stack.last(),
                Some(ViewContext::Album {
                    detail: Some(detail),
                    ..
                }) if detail.next_offset.is_some()
            );
            if raw_query.is_empty() || !needs_more {
                return Ok(RenderFrame::noop());
            }
            return Ok(match self.auto_load_album_view(host) {
                Ok(toast) => {
                    let mut frame = self.album_context_frame();
                    if let Some(toast) = toast {
                        frame = frame.with_toast(toast);
                    }
                    frame
                }
                Err(error) => self.reconnect_frame(host, &error),
            });
        }

        let current_tab = self.library.tab;
        let was_search_results =
            current_tab == LibraryTab::Search && !self.library.query.is_empty();
        let raw_nonempty = !raw_query.is_empty();
        if current_tab == LibraryTab::Search {
            if raw_nonempty {
                if raw_query != self.library.query || !was_search_results {
                    self.library.apply_search_query(&raw_query);
                } else if let Some(scope) = filter_id.and_then(SearchScope::from_filter_id) {
                    self.library.set_search_scope(scope);
                }
            } else if was_search_results {
                self.library.apply_search_query("");
            } else if let Some(tab) = filter_id.and_then(LibraryTab::from_filter_id) {
                if tab == LibraryTab::Search {
                    self.library.reset_and_apply_search_query("");
                } else {
                    self.library.tab = tab;
                }
            } else {
                self.library.apply_search_query("");
            }
        } else if let Some(tab) = filter_id.and_then(LibraryTab::from_filter_id)
            && tab != current_tab
        {
            self.library.tab = tab;
            if tab == LibraryTab::Search {
                self.library.reset_and_apply_search_query(&raw_query);
            }
        }

        match self.library.tab {
            LibraryTab::Search => {
                if let Err(error) = self.ensure_current_tab_loaded(host) {
                    return Ok(self.reconnect_frame(host, &error));
                }
                let mut frame = self.library_root_frame();
                if params.query.ends_with(char::is_whitespace) && !raw_query.is_empty() {
                    frame = frame.with_search_text(params.query);
                }
                Ok(frame)
            }
            tab => {
                if let Err(error) = self.ensure_current_tab_loaded(host) {
                    return Ok(self.reconnect_frame(host, &error));
                }
                let mut partial_error_toast = None;
                if raw_nonempty {
                    match self.auto_load_tab(host, tab) {
                        Ok(toast) => partial_error_toast = toast,
                        Err(error) => return Ok(self.reconnect_frame(host, &error)),
                    }
                }
                let mut frame = self.library_root_frame();
                if let Some(toast) = partial_error_toast {
                    frame = frame.with_toast(toast);
                }
                Ok(frame)
            }
        }
    }

    fn load_more(
        &mut self,
        params: LoadMoreParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        let frame = if matches!(
            self.nav_stack.last(),
            Some(ViewContext::Album {
                view_id,
                detail: Some(_),
                ..
            }) if view_id == &params.view_id
        ) {
            self.load_more_album(host, &params)
        } else if matches!(
            self.nav_stack.last(),
            Some(ViewContext::Playlist { view_id, .. }) if view_id == &params.view_id
        ) {
            self.load_more_playlist(host, &params)
        } else if matches!(self.nav_stack.last(), Some(ViewContext::Root(_))) {
            match LibraryTab::from_view_id(&params.view_id) {
                Some(LibraryTab::Albums) => self.load_more_albums(host, &params),
                Some(LibraryTab::Playlists) => self.load_more_playlists(host, &params),
                Some(LibraryTab::Liked) => self.load_more_liked(host, &params),
                _ => RenderFrame::noop(),
            }
        } else {
            RenderFrame::noop()
        };
        Ok(frame)
    }

    fn action_invoked(
        &mut self,
        params: ActionInvokedParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        let payload = &params.payload;
        let frame = match params.action_id.as_str() {
            "play-track" => self.handle_play_track(host, payload),
            "play-album" => self.handle_play_context(host, payload, "album", "album"),
            "play-playlist" => self.handle_play_context(host, payload, "playlist", "playlist"),
            "queue-track" => self.handle_queue_track(host, payload),
            "status-toggle-playback" | "toggle-playback" | "play-pause" => {
                self.handle_toggle_playback(host)
            }
            "status-next-track" | "next-track" => self.handle_next_track(host),
            "status-prev-track" | "prev-track" => self.handle_previous_track(host),
            "status-seek-back" => self.handle_seek_relative(host, -15_000),
            "status-seek-forward" => self.handle_seek_relative(host, 15_000),
            "status-vol-down" => self.handle_adjust_volume(host, -10),
            "status-vol-up" => self.handle_adjust_volume(host, 10),
            "status-toggle-shuffle" => self.handle_toggle_shuffle(host),
            "status-cycle-repeat" => self.handle_cycle_repeat(host),
            "__status_bar_elapsed_end" => self.handle_status_bar_elapsed_end(host),
            "toggle-like" => self.handle_toggle_like(host, payload),
            "remove-liked" => self.handle_remove_liked(host, payload),
            "open-album" => self.handle_open_album(host, payload),
            "album-details" => self.push_album_detail(
                host,
                payload_text(payload, "id"),
                payload_text(payload, "title"),
                payload_text(payload, "uri"),
            ),
            "open-playlist" => self.push_playlist(
                host,
                payload_text(payload, "id"),
                payload_text(payload, "title"),
                payload_text(payload, "uri"),
                payload_text(payload, "image_url"),
            ),
            "open-artist" => self.push_artist(
                host,
                payload_text(payload, "id"),
                payload_text(payload, "title"),
                payload_text(payload, "uri"),
            ),
            "open-track-detail" => match payload
                .get("track")
                .cloned()
                .and_then(|value| serde_json::from_value::<Track>(value).ok())
            {
                Some(track) => {
                    let view_id = views::track_view_id(&track);
                    self.nav_stack.push(ViewContext::TrackDetail { view_id });
                    RenderFrame::push(views::build_track_detail_view(&track))
                }
                None => RenderFrame::noop().with_toast(error_toast(
                    "Could not open track details",
                    "The track metadata is missing.",
                )),
            },
            "refresh-now-playing" => self.reload_now_playing_frame(host, None),
            "refresh-album-details" => self.handle_refresh_album_details(host, payload),
            "refresh-artist" => self.handle_refresh_artist(host, payload),
            "switch-device" => self.push_devices(host),
            "refresh-devices" => self.handle_refresh_devices(host),
            "transfer-device" => self.handle_transfer_device(host, payload),
            "set-preferred-device" => self.handle_set_preferred_device(host, payload),
            "setup-next" => self.show_setup_step_two(self.setup_target),
            "setup-connect" | "already-have-client-id" => {
                self.show_account_form(self.setup_target, None)
            }
            "back-to-step-1" => self.show_setup_step_one(self.setup_target),
            "back-to-step-2" => self.show_setup_step_two(self.setup_target),
            "disconnect" => self.handle_disconnect(host),
            _ => RenderFrame::noop(),
        };
        Ok(frame)
    }

    fn form_submitted(
        &mut self,
        params: FormSubmittedParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        if !self.connected {
            match self.setup_step {
                SetupStep::OpenDashboard => {
                    let opened = host.open_uri(views::SETUP_DASHBOARD_URL).unwrap_or(false);
                    let frame = self.show_setup_step_two(self.setup_target);
                    let toast = if opened {
                        success_toast(
                            "Spotify Developer Dashboard opened",
                            "Next, add the Redirect URI to your Spotify app.",
                        )
                    } else {
                        error_toast(
                            "Could not open the dashboard",
                            format!(
                                "Open {} manually, then continue to Step 2.",
                                views::SETUP_DASHBOARD_URL
                            ),
                        )
                    };
                    return Ok(frame.with_toast(toast));
                }
                SetupStep::RedirectUri => {
                    let copied = host
                        .clipboard_copy(views::SETUP_REDIRECT_URI, false)
                        .unwrap_or(false);
                    let frame = self.show_setup_step_two(self.setup_target);
                    let toast = if copied {
                        success_toast(
                            "Redirect URI copied",
                            "Paste it under Redirect URIs in your Spotify app settings, then select Next: Enter Client ID.",
                        )
                    } else {
                        error_toast(
                            "Could not copy Redirect URI",
                            format!("Copy {} manually.", views::SETUP_REDIRECT_URI),
                        )
                    };
                    return Ok(frame.with_toast(toast));
                }
                SetupStep::Connect => {}
            }
        }

        let value = |key: &str| {
            params
                .values
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let client_id = value("client_id");
        let preferred_device = params
            .values
            .get("preferred_device")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| self.config.preferred_device.clone());
        let market = params
            .values
            .get("market")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_uppercase())
            .unwrap_or_else(|| self.config.market.clone());

        if client_id.is_empty() {
            let form = self.show_account_form(
                self.setup_target,
                Some("Enter your Spotify app Client ID to continue.".to_string()),
            );
            return Ok(form.with_toast(error_toast(
                "Spotify Client ID required",
                "Enter your Spotify app Client ID to connect.",
            )));
        }

        if !is_valid_spotify_client_id(&client_id) {
            let form = self.show_account_form(
                self.setup_target,
                Some(
                    "Enter a valid 32-character Spotify Client ID from your app settings."
                        .to_string(),
                ),
            );
            return Ok(form.with_toast(error_toast(
                "Invalid Spotify Client ID",
                "Spotify Client IDs are 32 hexadecimal characters. Copy the Client ID from your Spotify app settings.",
            )));
        }

        let new_config = normalize_config(PluginConfig {
            client_id,
            market,
            preferred_device,
        });
        self.config = new_config.clone();
        self.setup_field_error = None;
        if let Err(error) = save_settings(host, &self.config) {
            let form = self.show_account_form(self.setup_target, None);
            return Ok(form.with_toast(error_toast(
                "Could not save Spotify settings",
                error.to_string(),
            )));
        }

        let auth = host.oauth_authorize(OAuthAuthorizeParams {
            provider: "spotify".to_string(),
            auth_url: AUTH_URL.to_string(),
            token_url: TOKEN_URL.to_string(),
            client_id: self.config.client_id.clone(),
            scopes: SCOPES.iter().map(|scope| (*scope).to_string()).collect(),
            extra_params: BTreeMap::new(),
            redirect_ports: REDIRECT_PORTS.to_vec(),
            callback_path: Some(CALLBACK_PATH.to_string()),
        });
        match auth {
            Ok(token) if !token.access_token.trim().is_empty() => {
                self.connected = true;
                self.setup_field_error = None;
                let target = RootKind::from_target(self.setup_target);
                let mut frame = match target {
                    RootKind::NowPlaying => self.open_now_playing_connected(host),
                    RootKind::Devices => self.open_devices_connected(host),
                    RootKind::Library | RootKind::Account => {
                        self.open_library_connected(host, "", &Value::Null)
                    }
                };
                if !matches!(frame.view, Some(View::Form(_))) {
                    frame = frame.with_toast(success_toast(
                        "Spotify connected",
                        "Your Spotify account is ready.",
                    ));
                }
                Ok(frame)
            }
            Ok(_) => {
                let form = self.show_account_form(self.setup_target, None);
                Ok(form.with_toast(error_toast(
                    "Spotify connection failed",
                    "Spotify did not return an access token. Check the Client ID and redirect URI, then try again.",
                )))
            }
            Err(error) => {
                let form = self.show_account_form(self.setup_target, None);
                Ok(form.with_toast(error_toast("Spotify connection failed", error.to_string())))
            }
        }
    }

    fn nav_popped(
        &mut self,
        params: NavPoppedParams,
        host: &mut HostClient<'_>,
    ) -> Result<Option<RenderFrame>, SdkError> {
        if params.active_view_id == self.root_view_id() {
            while self.nav_stack.len() > 1 {
                self.nav_stack.pop();
            }
            return self.popped_parent_frame(host);
        }
        if let Some(position) = self
            .nav_stack
            .iter()
            .rposition(|context| self.context_id(context) == params.active_view_id)
        {
            self.nav_stack.truncate(position + 1);
            return self.popped_parent_frame(host);
        }
        if let Some(tab) = LibraryTab::from_view_id(&params.active_view_id) {
            self.root = RootKind::Library;
            self.library.tab = tab;
            self.setup_target = RootKind::Library;
            self.nav_stack = vec![ViewContext::Root(RootContext {
                kind: RootKind::Library,
            })];
            return self.popped_parent_frame(host);
        }
        Ok(None)
    }

    fn reopened(
        &mut self,
        _params: ReopenedParams,
        host: &mut HostClient<'_>,
    ) -> Result<Option<RenderFrame>, SdkError> {
        let state = self.prepare_connected(host);
        if state != ConnectionState::Connected {
            return Ok(Some(self.show_connection_setup(self.root, state)));
        }
        // Refresh live playback and context; treat 204 idle as not hijacked.
        self.pending_playback = None;
        self.refresh_playback_state(host);
        let live_context_uri = self
            .playing_context
            .as_ref()
            .map(|ctx| ctx.uri.as_str())
            .filter(|uri| !uri.is_empty());
        let hijacked = match self.nav_stack.last() {
            Some(
                ViewContext::Playlist {
                    bound_context_uri: Some(bound),
                    ..
                }
                | ViewContext::Album {
                    bound_context_uri: Some(bound),
                    ..
                },
            ) => live_context_uri.is_some_and(|live| live != bound.as_str()),
            _ => false,
        };
        if hijacked {
            self.library.tab = LibraryTab::Search;
            self.library.query.clear();
            self.set_root(RootKind::Library, RootKind::Library);
            if self.library.home.is_some() {
                if let Err(error) = self.refresh_home_warm(host) {
                    return Ok(Some(self.reconnect_frame(host, &error)));
                }
            } else if let Err(error) = self.ensure_search_loaded(host, "") {
                return Ok(Some(self.reconnect_frame(host, &error)));
            }
            if let Err(error) = self.warm_playing_context_tracks(host) {
                return Ok(Some(self.reconnect_frame(host, &error)));
            }
            return Ok(Some(self.library_root_frame()));
        }
        if let Err(error) = self.refresh_view_devices_if_needed(host) {
            return Ok(Some(self.reconnect_frame(host, &error)));
        }
        if let Some(frame) = self.retained_playback_frame() {
            return Ok(Some(frame));
        }
        Ok(Some(views::apply_status_bar(
            RenderFrame::noop(),
            self.playback.as_ref(),
        )))
    }

    fn run_no_view(
        &mut self,
        params: CommandNoViewParams,
        host: &mut HostClient<'_>,
    ) -> Result<CommandOutcome, SdkError> {
        let state = self.prepare_connected(host);
        if state != ConnectionState::Connected {
            let toast = if state == ConnectionState::RefreshFailed {
                error_toast(
                    "Spotify session expired",
                    "Reconnect in Spotify Account to continue.",
                )
            } else {
                error_toast(
                    "Spotify is not connected",
                    "Open Spotify Account in Runecall to connect your account.",
                )
            };
            return Ok(CommandOutcome {
                toast: Some(toast),
                close_overlay: false,
            });
        }
        let outcome = match params.command_id.as_str() {
            "play-pause" => self.no_view_play_pause(host),
            "next-track" => self.no_view_skip(host, true),
            "prev-track" => self.no_view_skip(host, false),
            "like-current" => self.no_view_like_current(host),
            other => {
                return Err(SdkError::Rpc(RpcError::new(
                    ERR_INVALID_PARAMS,
                    format!("unknown command: {other}"),
                )));
            }
        };
        Ok(outcome)
    }

    fn sync_index(
        &mut self,
        _params: CommandIndexSyncParams,
        host: &mut HostClient<'_>,
    ) -> Result<IndexSyncResult, SdkError> {
        if self.prepare_connected(host) != ConnectionState::Connected {
            eprintln!("{PROGRAM_NAME}: index sync skipped because Spotify is not connected");
            return Ok(IndexSyncResult { count: 0 });
        }
        let market = self.config.market.clone();
        let first_albums = match api::load_albums_page(host, Some(market.as_str()), 0) {
            Ok(page) => page,
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: index sync could not load saved albums: {error}");
                return Ok(IndexSyncResult { count: 0 });
            }
        };
        let first_playlists = match api::load_playlists_page(host, Some(market.as_str()), 0) {
            Ok(page) => page,
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: index sync could not load playlists: {error}");
                return Ok(IndexSyncResult { count: 0 });
            }
        };
        self.library.albums = Some(first_albums.clone());
        self.library.playlists = Some(first_playlists.clone());

        let mut albums = first_albums.items;
        let mut playlists = first_playlists.items;
        let mut album_next = first_albums.next_offset;
        let mut playlist_next = first_playlists.next_offset;
        let mut capacity = index::MAX_INDEX_ENTRIES.saturating_sub(albums.len() + playlists.len());

        let mut extra_pages = 0;
        while capacity > 0 && playlist_next.is_some() && extra_pages < 4 {
            let offset = playlist_next.unwrap_or(0);
            match api::load_playlists_page(host, Some(market.as_str()), offset) {
                Ok(page) => {
                    let take = page.items.len().min(capacity);
                    playlists.extend(page.items.into_iter().take(take));
                    capacity = capacity.saturating_sub(take);
                    playlist_next = page.next_offset;
                    extra_pages += 1;
                }
                Err(error) => {
                    eprintln!("{PROGRAM_NAME}: index sync could not load more playlists: {error}");
                    return Ok(IndexSyncResult { count: 0 });
                }
            }
        }

        extra_pages = 0;
        while capacity > 0 && album_next.is_some() && extra_pages < 4 {
            let offset = album_next.unwrap_or(0);
            match api::load_albums_page(host, Some(market.as_str()), offset) {
                Ok(page) => {
                    let take = page.items.len().min(capacity);
                    albums.extend(page.items.into_iter().take(take));
                    capacity = capacity.saturating_sub(take);
                    album_next = page.next_offset;
                    extra_pages += 1;
                }
                Err(error) => {
                    eprintln!(
                        "{PROGRAM_NAME}: index sync could not load more saved albums: {error}"
                    );
                    return Ok(IndexSyncResult { count: 0 });
                }
            }
        }

        let entries = index::build_index_entries(&albums, &playlists);
        match host.index_replace(entries) {
            Ok(count) => Ok(IndexSyncResult { count }),
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: index sync replace failed: {error}");
                Ok(IndexSyncResult { count: 0 })
            }
        }
    }

    fn shutdown(&mut self, _host: &mut HostClient<'_>) -> Result<(), SdkError> {
        self.nav_stack.clear();
        self.clear_session_state();
        Ok(())
    }
}

fn main() {
    let mut plugin = SpotifyPlugin::default();
    if let Err(error) = run_stdio(&mut plugin) {
        eprintln!("{PROGRAM_NAME}: fatal error: {error}");
        std::process::exit(1);
    }
}
