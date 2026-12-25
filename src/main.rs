#![deny(unsafe_code)]

mod api;
mod connect;
mod index;
mod model;
#[cfg(test)]
mod tests;
mod util;
mod views;

use std::collections::BTreeMap;

use runecall_plugin_sdk::builders::*;
use runecall_plugin_sdk::proto::PROTOCOL_VERSION;
use runecall_plugin_sdk::proto::capabilities;
use runecall_plugin_sdk::proto::rpc::{
    ActionInvokedParams, CommandIndexSyncParams, CommandNoViewParams, CommandOpenParams,
    CommandOutcome, ERR_INVALID_PARAMS, FormSubmittedParams, IndexSyncResult, InitializeParams,
    InitializeResult, LoadMoreParams, NavPoppedParams, OAuthAuthorizeParams, RpcError,
    SearchChangedParams,
};
use runecall_plugin_sdk::{HostClient, Plugin, SdkError, run_stdio};
use serde_json::{Value, json};

use crate::api::{
    AUTH_URL, ApiError, ApiErrorKind, CACHE_ALBUMS, CACHE_LIKED, CACHE_PLAYLISTS, CALLBACK_PATH,
    NO_DEVICE_MESSAGE, REDIRECT_PORTS, SCOPES, SpotifyApi, TOKEN_URL,
};
use crate::model::{Album, Artist, Device, Page, Playback, Playlist, Track};
use crate::util::id_from_spotify_uri;
use crate::views::{
    HomeData, LibraryState, LibraryTab, PluginConfig, VIEW_ACCOUNT, VIEW_DEVICES, VIEW_NOW_PLAYING,
};

const PROGRAM_NAME: &str = "runecall-spotify";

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

#[derive(Clone, Debug)]
enum ViewContext {
    Root(RootContext),
    Album {
        view_id: String,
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
    },
    Artist {
        view_id: String,
    },
    TrackDetail {
        view_id: String,
    },
    Devices,
    SetupGuide,
}

#[derive(Debug)]
struct SpotifyPlugin {
    preferences: BTreeMap<String, Value>,
    config: PluginConfig,
    connected: bool,
    root: RootKind,
    setup_target: RootKind,
    setup_field_error: Option<String>,
    nav_stack: Vec<ViewContext>,
    library: LibraryState,
    playback: Option<Playback>,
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
            setup_field_error: None,
            nav_stack: Vec::new(),
            library: LibraryState::default(),
            playback: None,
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
                eprintln!("{PROGRAM_NAME}: stored Spotify token could not be refreshed: {error}");
                let _ = host.oauth_delete("spotify");
                self.connected = false;
                ConnectionState::RefreshFailed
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
        let frame = self.show_setup(target, None);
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
            RootKind::Library => self.library.tab.view_id().to_string(),
            RootKind::NowPlaying => VIEW_NOW_PLAYING.to_string(),
            RootKind::Devices => VIEW_DEVICES.to_string(),
            RootKind::Account => VIEW_ACCOUNT.to_string(),
        }
    }

    fn context_id(&self, context: &ViewContext) -> String {
        match context {
            ViewContext::Root(_) => self.root_view_id(),
            ViewContext::Album { view_id }
            | ViewContext::AlbumDetail { view_id }
            | ViewContext::Artist { view_id }
            | ViewContext::TrackDetail { view_id }
            | ViewContext::Playlist { view_id, .. } => view_id.clone(),
            ViewContext::Devices => VIEW_DEVICES.to_string(),
            ViewContext::SetupGuide => views::VIEW_SETUP_GUIDE.to_string(),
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

    fn show_setup(&mut self, target: RootKind, client_id_error: Option<String>) -> RenderFrame {
        self.set_root(RootKind::Account, target);
        self.setup_field_error = client_id_error;
        RenderFrame::replace(views::build_setup_form(
            &self.config,
            self.connected,
            self.setup_field_error.as_deref(),
        ))
    }

    fn reconnect_target(&self) -> RootKind {
        match self.root {
            RootKind::Account => RootKind::from_target(self.setup_target),
            other => other,
        }
    }

    fn reconnect_frame(&mut self, _host: &mut HostClient<'_>, error: &ApiError) -> RenderFrame {
        let target = self.reconnect_target();
        self.connected = false;
        let frame = self.show_setup(target, None);
        frame.with_toast(toast_for_api_error(error))
    }

    fn action_error_frame(&mut self, host: &mut HostClient<'_>, error: &ApiError) -> RenderFrame {
        if error.is_unauthorized() {
            self.reconnect_frame(host, error)
        } else {
            RenderFrame::noop().with_toast(toast_for_api_error(error))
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
        let mut frame = RenderFrame::replace(views::build_library_view(
            &self.library,
            self.playback.as_ref(),
        ));
        if let Some(error) = self.library_error_message() {
            frame = frame.with_toast(error_toast("Could not load Spotify", error));
        }
        frame
    }

    fn fetch_home(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let cached_recent: Option<Vec<Track>> = api::cache_read(host, api::CACHE_RECENT);
        let cached_top: Option<Vec<Track>> = api::cache_read(host, api::CACHE_TOP_TRACKS);
        let mut recent = cached_recent.clone();
        let mut top = cached_top.clone();
        let mut playback = None;
        let mut error = None;

        {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            match spotify.get_player() {
                Ok(value) => playback = value,
                Err(issue) if issue.is_unauthorized() => return Err(issue),
                Err(issue) => error = Some(issue.message),
            }
            if recent.is_none() {
                match spotify.recently_played(10) {
                    Ok(tracks) => recent = Some(tracks),
                    Err(issue) if issue.is_unauthorized() => return Err(issue),
                    Err(issue) => {
                        if error.is_none() {
                            error = Some(issue.message);
                        }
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

        if cached_recent.is_none()
            && let Some(tracks) = recent.as_ref()
        {
            api::cache_write(host, api::CACHE_RECENT, tracks);
        }
        if cached_top.is_none()
            && let Some(tracks) = top.as_ref()
        {
            api::cache_write(host, api::CACHE_TOP_TRACKS, tracks);
        }

        self.playback = playback;
        self.library.home = Some(HomeData {
            recently_played: recent.unwrap_or_default(),
            top_tracks: top.unwrap_or_default(),
        });
        self.library.home_error = error;
        Ok(())
    }

    fn fetch_search(&mut self, host: &mut HostClient<'_>, query: &str) -> Result<(), ApiError> {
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
        let query = query.trim();
        if query.is_empty() {
            if self.library.home.is_none() || self.library.home_error.is_some() {
                self.library.home_error = None;
                self.fetch_home(host)?;
            }
            return Ok(());
        }
        if self.library.search_query == query && self.library.search.is_some() {
            return Ok(());
        }
        self.fetch_search(host, query)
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

    fn fetch_now_playing_data(&mut self, host: &mut HostClient<'_>) -> Result<(), ApiError> {
        let market = self.config.market.clone();
        let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
        let playback = match spotify.get_player() {
            Ok(value) => value,
            Err(error) if error.is_unauthorized() => return Err(error),
            Err(error) => {
                self.playback = None;
                self.now_playing_error = Some(error.message);
                return Ok(());
            }
        };
        if let Some(playback) = playback.filter(|playback| playback.item.is_some()) {
            self.playback = Some(playback);
            self.now_playing_error = None;
            return Ok(());
        }
        self.playback = None;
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

    fn reload_now_playing_frame(
        &mut self,
        host: &mut HostClient<'_>,
        toast: Option<Toast>,
    ) -> RenderFrame {
        if let Err(error) = self.fetch_now_playing_data(host) {
            return self.reconnect_frame(host, &error);
        }
        let mut frame = RenderFrame::replace(views::build_now_playing_view(
            self.playback.as_ref(),
            &self.devices,
            self.now_playing_error.as_deref(),
        ));
        if let Some(toast) = toast {
            frame = frame.with_toast(toast);
        }
        frame
    }

    fn after_playback_action(&mut self, host: &mut HostClient<'_>, toast: Toast) -> RenderFrame {
        if self.is_now_playing_root() {
            self.reload_now_playing_frame(host, Some(toast))
        } else {
            RenderFrame::noop().with_toast(toast)
        }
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
        self.library = LibraryState::fresh(&query);
        self.playback = None;
        self.set_root(RootKind::Library, RootKind::Library);
        self.setup_field_error = None;

        let loading = RenderFrame::replace(views::build_search_loading_view(
            &query,
            self.library.showing_detail,
        ));
        emit_replace_logged(host, &loading, "library loading");

        if let Err(error) = self.ensure_search_loaded(host, &query) {
            return self.reconnect_frame(host, &error);
        }
        let root_frame = self.library_root_frame();
        let open_context = arguments.get("action").and_then(Value::as_str) == Some("open-context");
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
        let mut frame = RenderFrame::replace(views::build_now_playing_view(
            self.playback.as_ref(),
            &self.devices,
            self.now_playing_error.as_deref(),
        ));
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
        self.playback = None;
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
        let mut frame = RenderFrame::replace(views::build_devices_view(
            &self.devices,
            &self.config.preferred_device,
            self.devices_error.as_deref(),
        ));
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
            Ok(detail) => {
                self.nav_stack.push(ViewContext::Album {
                    view_id: view_id.clone(),
                });
                finalize_push(loading_pushed, views::build_album_tracks_view(&detail))
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                self.nav_stack.push(ViewContext::Album {
                    view_id: view_id.clone(),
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
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.playlist_tracks(&playlist_id, 0, 50)
        };
        let playlist_uri = if uri.trim().is_empty() {
            format!("spotify:playlist:{playlist_id}")
        } else {
            uri.trim().to_string()
        };
        match result {
            Ok(page) => {
                let has_more = page.has_more();
                let next_offset = page.next_offset;
                let tracks = page.items;
                self.nav_stack.push(ViewContext::Playlist {
                    view_id: view_id.clone(),
                    playlist_id: playlist_id.clone(),
                    title: title.trim().to_string(),
                    uri: playlist_uri.clone(),
                    image_url: image_url.trim().to_string(),
                    tracks: tracks.clone(),
                    has_more,
                    next_offset,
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
                    ),
                )
            }
            Err(error) if error.is_unauthorized() => {
                self.pop_pushed_loading_before_reconnect(host, loading_pushed);
                self.reconnect_frame(host, &error)
            }
            Err(error) => {
                self.nav_stack.push(ViewContext::Playlist {
                    view_id: view_id.clone(),
                    playlist_id: playlist_id.clone(),
                    title: title.trim().to_string(),
                    uri: playlist_uri.clone(),
                    image_url: image_url.trim().to_string(),
                    tracks: Vec::new(),
                    has_more: false,
                    next_offset: None,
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
            json!({
                "context_uri": context_uri,
                "offset": { "position": payload_position(payload) },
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
                RenderFrame::noop().with_toast(toast)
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
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Playing {label} on {device}"),
                    None if !title.is_empty() => format!("Playing {title}"),
                    None => format!("Playing {label}"),
                };
                RenderFrame::noop().with_toast(success_toast(format!("Playing {label}"), message))
            }
            Err(error) => self.action_error_frame(host, &error),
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

    fn handle_next_track(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::next_track_with_recovery(&mut spotify, &preferred)
        };
        match result {
            Ok(outcome) => {
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Switched to {device} and skipped ahead"),
                    None => "Skipped to the next track".to_string(),
                };
                self.after_playback_action(host, success_toast("Next Track", message))
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_previous_track(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
        let preferred = self.config.preferred_device.clone();
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            connect::previous_track_with_recovery(&mut spotify, &preferred)
        };
        match result {
            Ok(outcome) => {
                let message = match outcome.device_name.as_deref() {
                    Some(device) => format!("Switched to {device} and went back"),
                    None => "Went back to the previous track".to_string(),
                };
                self.after_playback_action(host, success_toast("Previous Track", message))
            }
            Err(error) => self.action_error_frame(host, &error),
        }
    }

    fn handle_toggle_playback(&mut self, host: &mut HostClient<'_>) -> RenderFrame {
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
            Ok((true, outcome)) => {
                self.after_playback_action(host, playback_paused_toast(&outcome))
            }
            Ok((false, outcome)) => {
                self.after_playback_action(host, playback_started_toast(&outcome, ""))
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
        RenderFrame::replace(views::build_library_view(
            &self.library,
            self.playback.as_ref(),
        ))
        .with_toast(toast)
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
                RenderFrame::replace(views::build_devices_view(
                    &self.devices,
                    &self.config.preferred_device,
                    self.devices_error.as_deref(),
                ))
                .with_toast(toast)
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
                let form = self.show_setup(target, None);
                return form.with_toast(error_toast(
                    "Could not disconnect Spotify",
                    "Spotify did not confirm that stored tokens were removed.",
                ));
            }
            Err(error) => {
                eprintln!("{PROGRAM_NAME}: failed to delete Spotify tokens: {error}");
                let form = self.show_setup(target, None);
                return form.with_toast(error_toast(
                    "Could not disconnect Spotify",
                    error.to_string(),
                ));
            }
        }
        api::clear_user_cache(host);
        self.connected = false;
        self.library = LibraryState::fresh("");
        self.playback = None;
        self.devices.clear();
        self.devices_error = None;
        self.now_playing_error = None;
        self.setup_field_error = None;
        let frame = self.show_setup(RootKind::Account, None);
        frame.with_toast(success_toast(
            "Disconnected from Spotify",
            "Stored Spotify tokens and cached library data were removed.",
        ))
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
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_albums_view(
                self.library.albums.as_ref(),
                self.library.albums_error.as_deref(),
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
                ))
            }
            Err(error) if error.is_unauthorized() => self.reconnect_frame(host, &error),
            Err(error) => RenderFrame::replace(views::build_playlists_view(
                self.library.playlists.as_ref(),
                self.library.playlists_error.as_deref(),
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
        let existing_tracks = tracks.clone();
        let existing_has_more = *has_more;
        let existing_next_offset = *next_offset;
        let Some(offset) = existing_next_offset else {
            return RenderFrame::noop();
        };
        let market = self.config.market.clone();
        let result = {
            let mut spotify = SpotifyApi::new(host, Some(market.as_str()));
            spotify.playlist_tracks(&playlist_id, offset, 50)
        };
        match result {
            Ok(page) => {
                let has_more = page.has_more();
                let next_offset = page.next_offset;
                let mut merged = existing_tracks;
                merged.extend(page.items);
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
            ))
            .with_toast(error_toast(
                "Could not load more playlist tracks",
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
        let filter_tab = params
            .filter_id
            .as_deref()
            .filter(|filter| !filter.is_empty())
            .map(LibraryTab::from_filter_id);
        if let Some(tab) = filter_tab {
            if tab == LibraryTab::Search {
                self.library.query = params.query.trim().to_string();
            }
            self.library.tab = tab;
        } else if self.library.tab == LibraryTab::Search {
            self.library.query = params.query.trim().to_string();
        }
        if let Err(error) = self.ensure_current_tab_loaded(host) {
            return Ok(self.reconnect_frame(host, &error));
        }
        Ok(self.library_root_frame())
    }

    fn load_more(
        &mut self,
        params: LoadMoreParams,
        host: &mut HostClient<'_>,
    ) -> Result<RenderFrame, SdkError> {
        let frame = if matches!(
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
            "toggle-playback" | "play-pause" => self.handle_toggle_playback(host),
            "next-track" => self.handle_next_track(host),
            "prev-track" => self.handle_previous_track(host),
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
            "setup-guide" => {
                self.nav_stack.push(ViewContext::SetupGuide);
                RenderFrame::push(views::build_setup_guide_view())
            }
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
        let preferred_device = value("preferred_device");
        let market = value("market").to_ascii_uppercase();

        if client_id.is_empty() {
            let form = self.show_setup(
                self.setup_target,
                Some("Enter your Spotify app Client ID to continue.".to_string()),
            );
            return Ok(form.with_toast(error_toast(
                "Spotify Client ID required",
                "Enter your Spotify app Client ID to connect.",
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
            let form = self.show_setup(self.setup_target, None);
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
                let form = self.show_setup(self.setup_target, None);
                Ok(form.with_toast(error_toast(
                    "Spotify connection failed",
                    "Spotify did not return an access token. Check the Client ID and redirect URI, then try again.",
                )))
            }
            Err(error) => {
                let form = self.show_setup(self.setup_target, None);
                Ok(form.with_toast(error_toast("Spotify connection failed", error.to_string())))
            }
        }
    }

    fn nav_popped(
        &mut self,
        params: NavPoppedParams,
        _host: &mut HostClient<'_>,
    ) -> Result<Option<RenderFrame>, SdkError> {
        if params.active_view_id == self.root_view_id() {
            while self.nav_stack.len() > 1 {
                self.nav_stack.pop();
            }
            return Ok(None);
        }
        if let Some(position) = self
            .nav_stack
            .iter()
            .rposition(|context| self.context_id(context) == params.active_view_id)
        {
            self.nav_stack.truncate(position + 1);
            return Ok(None);
        }
        if let Some(tab) = LibraryTab::from_view_id(&params.active_view_id) {
            self.root = RootKind::Library;
            self.library.tab = tab;
            self.setup_target = RootKind::Library;
            self.nav_stack = vec![ViewContext::Root(RootContext {
                kind: RootKind::Library,
            })];
        }
        Ok(None)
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
        self.library = LibraryState::fresh("");
        self.playback = None;
        self.devices.clear();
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
