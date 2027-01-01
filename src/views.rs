use runecall_plugin_sdk::builders::*;
use serde_json::json;

use crate::connect::device_matches_preference;
use crate::model::{
    Album, AlbumDetail, Artist, Device, Page, Playback, Playlist, SearchResults, Track,
};
use crate::util::{
    device_icon_name, escape_markdown, format_count, format_device_rail, format_duration,
    format_progress_bar, id_from_spotify_uri, is_spotifast_name, uri_to_web,
};

pub const VIEW_LIBRARY_SEARCH: &str = "library-search";
pub const VIEW_LIBRARY_ALBUMS: &str = "library-albums";
pub const VIEW_LIBRARY_PLAYLISTS: &str = "library-playlists";
pub const VIEW_LIBRARY_LIKED: &str = "library-liked";
pub const VIEW_NOW_PLAYING: &str = "now-playing";
pub const VIEW_DEVICES: &str = "devices";
pub const VIEW_ACCOUNT: &str = "account";
pub const VIEW_SETUP_CREATE_APP: &str = "setup-create-app";
pub const VIEW_SETUP_REDIRECT_URI: &str = "setup-redirect-uri";
pub const SETUP_REDIRECT_URI: &str = "http://127.0.0.1:43821/callback";
pub const SETUP_DASHBOARD_URL: &str = "https://developer.spotify.com/dashboard";
pub const MARKET_OPTIONS: [(&str, &str); 8] = [
    ("", "Auto"),
    ("US", "United States"),
    ("GB", "United Kingdom"),
    ("CA", "Canada"),
    ("AU", "Australia"),
    ("DE", "Germany"),
    ("FR", "France"),
    ("JP", "Japan"),
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginConfig {
    pub client_id: String,
    pub market: String,
    pub preferred_device: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryTab {
    #[default]
    Search,
    Albums,
    Playlists,
    Liked,
}

impl LibraryTab {
    pub fn id(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Albums => "albums",
            Self::Playlists => "playlists",
            Self::Liked => "liked",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Search => "Home",
            Self::Albums => "Saved Albums",
            Self::Playlists => "Playlists",
            Self::Liked => "Liked Songs",
        }
    }

    pub fn from_filter_id(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "search" | "home" => Some(Self::Search),
            "albums" | "saved-albums" | "saved_albums" => Some(Self::Albums),
            "playlists" => Some(Self::Playlists),
            "liked" | "liked-songs" | "liked_songs" => Some(Self::Liked),
            _ => None,
        }
    }

    pub fn from_view_id(view_id: &str) -> Option<Self> {
        if view_id == VIEW_LIBRARY_SEARCH || view_id.starts_with("library-search-") {
            return Some(Self::Search);
        }
        match view_id {
            VIEW_LIBRARY_ALBUMS => Some(Self::Albums),
            VIEW_LIBRARY_PLAYLISTS => Some(Self::Playlists),
            VIEW_LIBRARY_LIKED => Some(Self::Liked),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchScope {
    #[default]
    All,
    Tracks,
    Albums,
    Artists,
    Playlists,
}

impl SearchScope {
    pub fn id(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Tracks => "tracks",
            Self::Albums => "albums",
            Self::Artists => "artists",
            Self::Playlists => "playlists",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Tracks => "Tracks",
            Self::Albums => "Albums",
            Self::Artists => "Artists",
            Self::Playlists => "Playlists",
        }
    }

    pub fn view_id(self) -> &'static str {
        match self {
            Self::All => "library-search-all",
            Self::Tracks => "library-search-tracks",
            Self::Albums => "library-search-albums",
            Self::Artists => "library-search-artists",
            Self::Playlists => "library-search-playlists",
        }
    }

    pub fn from_filter_id(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "tracks" | "track" => Some(Self::Tracks),
            "albums" | "album" => Some(Self::Albums),
            "artists" | "artist" => Some(Self::Artists),
            "playlists" | "playlist" => Some(Self::Playlists),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedSearchQuery {
    pub scope: SearchScope,
    pub query: String,
    pub has_prefix: bool,
}

pub fn parse_search_query(raw: &str) -> ParsedSearchQuery {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedSearchQuery::default();
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let token = parts.next().unwrap_or("").to_ascii_lowercase();
    let remainder = parts.next().unwrap_or("").trim().to_string();
    let scope = match token.as_str() {
        "a" | "album" => Some(SearchScope::Albums),
        "ar" | "artist" => Some(SearchScope::Artists),
        "p" | "playlist" => Some(SearchScope::Playlists),
        "t" | "track" => Some(SearchScope::Tracks),
        _ => None,
    };
    match scope {
        Some(scope) => ParsedSearchQuery {
            scope,
            query: remainder,
            has_prefix: true,
        },
        None => ParsedSearchQuery {
            scope: SearchScope::All,
            query: trimmed.to_string(),
            has_prefix: false,
        },
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayingContext {
    pub kind: String,
    pub id: String,
    pub uri: String,
    pub title: String,
    pub image_url: Option<String>,
}

impl PlayingContext {
    pub fn is_playlist(&self) -> bool {
        self.kind.eq_ignore_ascii_case("playlist")
    }

    pub fn is_album(&self) -> bool {
        self.kind.eq_ignore_ascii_case("album")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HomeData {
    pub recently_played: Vec<Track>,
    pub top_tracks: Vec<Track>,
}

#[derive(Clone, Debug)]
pub struct LibraryState {
    pub tab: LibraryTab,
    pub query: String,
    pub search_scope: SearchScope,
    pub search_effective_query: String,
    pub search_prefix_scope: Option<SearchScope>,
    search_scope_override: bool,
    pub showing_detail: bool,
    pub home: Option<HomeData>,
    pub home_error: Option<String>,
    pub search: Option<SearchResults>,
    pub search_query: String,
    pub search_error: Option<String>,
    pub cached_search: Option<SearchResults>,
    pub cached_search_query: String,
    pub albums: Option<Page<Album>>,
    pub albums_error: Option<String>,
    pub playlists: Option<Page<Playlist>>,
    pub playlists_error: Option<String>,
    pub liked: Option<Page<Track>>,
    pub liked_error: Option<String>,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self::fresh("")
    }
}

impl LibraryState {
    pub fn fresh(query: &str) -> Self {
        let mut state = Self {
            tab: LibraryTab::Search,
            query: String::new(),
            search_scope: SearchScope::All,
            search_effective_query: String::new(),
            search_prefix_scope: None,
            search_scope_override: false,
            showing_detail: true,
            home: None,
            home_error: None,
            search: None,
            search_query: String::new(),
            search_error: None,
            cached_search: None,
            cached_search_query: String::new(),
            albums: None,
            albums_error: None,
            playlists: None,
            playlists_error: None,
            liked: None,
            liked_error: None,
        };
        state.apply_search_query(query);
        state
    }

    pub fn apply_search_query(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.query.clear();
            self.search_scope = SearchScope::All;
            self.search_effective_query.clear();
            self.search_prefix_scope = None;
            self.search_scope_override = false;
            self.cached_search = None;
            self.cached_search_query.clear();
            return;
        }
        let previous_token = first_search_token(&self.query);
        let new_token = first_search_token(trimmed);
        let parsed = parse_search_query(trimmed);
        self.query = trimmed.to_string();
        self.search_effective_query = parsed.query;
        if parsed.has_prefix {
            if self.search_scope_override && previous_token == new_token {
                // Keep the scope the user explicitly chose while they edit the same prefixed query.
            } else {
                self.search_scope = parsed.scope;
                self.search_prefix_scope = Some(parsed.scope);
                self.search_scope_override = false;
            }
        } else {
            self.search_scope_override = false;
            if self.search_prefix_scope.take().is_some() {
                self.search_scope = SearchScope::All;
            }
        }
    }

    pub fn reset_and_apply_search_query(&mut self, raw: &str) {
        self.search_scope = SearchScope::All;
        self.search_prefix_scope = None;
        self.search_scope_override = false;
        self.search_effective_query.clear();
        self.apply_search_query(raw);
    }

    pub fn set_search_scope(&mut self, scope: SearchScope) {
        let parsed = parse_search_query(&self.query);
        self.search_scope = scope;
        self.search_prefix_scope = None;
        self.search_scope_override = parsed.has_prefix;
        self.search_effective_query = parsed.query;
    }

    pub fn merged_search_results(&self) -> SearchResults {
        let mut results = if self.search_query == self.search_effective_query {
            self.search.clone().unwrap_or_default()
        } else {
            SearchResults::default()
        };
        if self.cached_search_query == self.search_effective_query
            && let Some(cached) = self.cached_search.as_ref()
        {
            results.tracks =
                crate::model::merge_track_results(cached.tracks.clone(), results.tracks);
        }
        results
    }

    pub fn has_search_results(&self) -> bool {
        (self.search_query == self.search_effective_query && self.search.is_some())
            || (self.cached_search_query == self.search_effective_query
                && self.cached_search.is_some())
    }
}

fn first_search_token(raw: &str) -> String {
    raw.split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub fn library_root_view_id(state: &LibraryState) -> &'static str {
    match state.tab {
        LibraryTab::Search if state.query.is_empty() => VIEW_LIBRARY_SEARCH,
        LibraryTab::Search => state.search_scope.view_id(),
        LibraryTab::Albums => VIEW_LIBRARY_ALBUMS,
        LibraryTab::Playlists => VIEW_LIBRARY_PLAYLISTS,
        LibraryTab::Liked => VIEW_LIBRARY_LIKED,
    }
}

pub fn album_view_id(album_id: &str) -> String {
    format!("album-{album_id}")
}

pub fn album_detail_view_id(album_id: &str) -> String {
    format!("album-detail-{album_id}")
}

pub fn playlist_view_id(playlist_id: &str) -> String {
    format!("playlist-{playlist_id}")
}

pub fn artist_view_id(artist_id: &str) -> String {
    format!("artist-{artist_id}")
}

pub fn track_view_id(track: &Track) -> String {
    if track.id.is_empty() {
        "track-detail-local".to_string()
    } else {
        format!("track-detail-{}", track.id)
    }
}

fn named_icon(name: &str) -> IconRef {
    IconRef {
        source: IconSource::Named(name.to_string()),
        tint: None,
        rounded: false,
    }
}

fn cover_icon(url: Option<&str>, rounded: bool) -> IconRef {
    match url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => IconRef {
            source: IconSource::Url(url.to_string()),
            tint: None,
            rounded,
        },
        None => named_icon("music"),
    }
}

fn panel(actions: Vec<Action>) -> ActionPanel {
    let mut panel = ActionPanel::new();
    if !actions.is_empty() {
        panel.sections.push(ActionSection {
            title: None,
            actions,
        });
    }
    panel
}

fn web_action(url: String) -> Action {
    Action::open_uri("open-web", "Open in Web Player", url).icon(named_icon("external"))
}

fn spotify_uri_action(uri: String) -> Option<Action> {
    (!uri.trim().is_empty()).then(|| {
        Action::open_uri("open-spotify-uri", "Open Spotify URI", uri).icon(named_icon("link"))
    })
}

fn copy_link_action(url: String) -> Action {
    Action::copy_text("copy-link", "Copy Link", url, false)
        .shortcut("Ctrl+Shift+C")
        .icon(named_icon("link"))
}

fn switch_device_action() -> Action {
    Action::callback("switch-device", "Switch Device", json!({}))
        .shortcut("Ctrl+Shift+D")
        .icon(named_icon("speaker"))
}

fn toggle_detail_action() -> Action {
    Action::toggle_detail("toggle-detail", "Toggle Detail")
        .shortcut("Ctrl+D")
        .icon(named_icon("panel"))
}

fn toggle_playback_action(playback: &Playback) -> Action {
    let (title, icon) = if playback.is_playing {
        ("Pause", "pause")
    } else {
        ("Resume", "play")
    };
    Action::callback("toggle-playback", title, json!({}))
        .icon(named_icon(icon))
        .tone(Tone::Accent)
}

fn toggle_like_action(track: &Track) -> Option<Action> {
    track.is_likeable().then(|| {
        Action::callback(
            "toggle-like",
            "Toggle Like",
            json!({ "id": track.id, "is_episode": track.is_episode, "title": track.name }),
        )
        .shortcut("Ctrl+L")
        .icon(named_icon("heart"))
    })
}

fn play_track_action(track: &Track, context_uri: Option<&str>, position: Option<usize>) -> Action {
    let mut payload = json!({
        "id": track.id,
        "uri": track.spotify_uri(),
        "title": track.name,
        "image_url": track.image_url,
        "is_episode": track.is_episode,
        "track": track,
    });
    if let Some(context_uri) = context_uri.filter(|uri| !uri.is_empty()) {
        payload["context_uri"] = json!(context_uri);
        payload["position"] = json!(position.unwrap_or(0));
    }
    Action::callback(
        "play-track",
        if context_uri.is_some() {
            "Play Track"
        } else {
            "Play"
        },
        payload,
    )
    .icon(named_icon("play"))
    .tone(Tone::Accent)
}

fn queue_track_action(track: &Track) -> Action {
    Action::callback(
        "queue-track",
        "Add to Queue",
        json!({ "uri": track.spotify_uri(), "title": track.name }),
    )
    .shortcut("Ctrl+Q")
    .icon(named_icon("queue"))
}

fn open_track_detail_action(track: &Track) -> Action {
    Action::callback(
        "open-track-detail",
        "View Track Details",
        json!({ "track": track }),
    )
    .icon(named_icon("music"))
}

fn open_album_action(album_id: &str, title: &str, uri: &str, image_url: Option<&str>) -> Action {
    Action::callback(
        "open-album",
        "Open Album",
        json!({ "id": album_id, "title": title, "uri": uri, "image_url": image_url }),
    )
    .icon(named_icon("album"))
}

fn album_details_action(album_id: &str, title: &str, uri: &str, image_url: Option<&str>) -> Action {
    Action::callback(
        "album-details",
        "View Album Details",
        json!({ "id": album_id, "title": title, "uri": uri, "image_url": image_url }),
    )
    .icon(named_icon("album"))
}

fn play_album_action(album: &Album) -> Action {
    Action::callback(
        "play-album",
        "Play Album",
        json!({
            "id": album.id,
            "title": album.name,
            "uri": album.spotify_uri(),
            "image_url": album.image_url,
        }),
    )
    .icon(named_icon("play"))
    .tone(Tone::Accent)
}

fn play_full_album_action(album: &Album) -> Action {
    Action::callback(
        "play-album",
        "Play Full Album",
        json!({
            "id": album.id,
            "title": album.name,
            "uri": album.spotify_uri(),
            "image_url": album.image_url,
        }),
    )
    .icon(named_icon("play"))
    .tone(Tone::Accent)
}

fn open_album_action_for(album: &Album) -> Action {
    open_album_action(
        &album.id,
        &album.name,
        &album.spotify_uri(),
        album.image_url.as_deref(),
    )
}

fn open_playlist_action(playlist: &Playlist) -> Action {
    Action::callback(
        "open-playlist",
        "Open Playlist",
        json!({
            "id": playlist.id,
            "title": playlist.name,
            "uri": playlist.spotify_uri(),
            "image_url": playlist.image_url,
        }),
    )
    .icon(named_icon("playlist"))
}

fn play_playlist_action(playlist: &Playlist) -> Action {
    Action::callback(
        "play-playlist",
        "Play Playlist",
        json!({
            "id": playlist.id,
            "title": playlist.name,
            "uri": playlist.spotify_uri(),
            "image_url": playlist.image_url,
        }),
    )
    .icon(named_icon("play"))
    .tone(Tone::Accent)
}

fn open_artist_action(artist: &Artist) -> Action {
    Action::callback(
        "open-artist",
        "View Artist",
        json!({
            "id": artist.id,
            "title": artist.name,
            "uri": artist.spotify_uri(),
            "image_url": artist.image_url,
        }),
    )
    .icon(named_icon("artist"))
}

fn explicit_accessory(track: &Track) -> Option<Accessory> {
    track.explicit.then(|| Accessory {
        text: None,
        tag: Some("Explicit".to_string()),
        icon: None,
        tone: Tone::Warning,
        tooltip: Some("Explicit content".to_string()),
    })
}

fn artist_accessory(track: &Track) -> Accessory {
    Accessory {
        text: Some(track.artist_line()),
        tag: None,
        icon: None,
        tone: Tone::Neutral,
        tooltip: Some("Artist".to_string()),
    }
}

fn duration_accessory(track: &Track) -> Accessory {
    Accessory {
        text: Some(track.duration_text()),
        tag: None,
        icon: None,
        tone: Tone::Muted,
        tooltip: Some("Track duration".to_string()),
    }
}

fn number_accessory(number: u32) -> Accessory {
    Accessory {
        text: Some(number.to_string()),
        tag: None,
        icon: None,
        tone: Tone::Muted,
        tooltip: Some("Track number".to_string()),
    }
}

fn track_markdown(track: &Track) -> String {
    let mut markdown = format!(
        "### {}\n\n**{}**",
        escape_markdown(&track.name),
        escape_markdown(&track.artist_line())
    );
    if let Some(album) = track.album_line() {
        markdown.push_str(&format!("\n\n*{}*", escape_markdown(album)));
    }
    if track.is_episode {
        markdown.push_str("\n\nPodcast episode");
    }
    markdown.push_str(&format!(
        "\n\n**Duration:** {}  \n**Explicit:** {}",
        track.duration_text(),
        if track.explicit { "Yes" } else { "No" }
    ));
    markdown
}

fn track_detail_content(track: &Track) -> DetailContent {
    let mut metadata = vec![
        MetadataItem::Label {
            title: "Artist".to_string(),
            value: track.artist_line(),
            tone: Tone::Neutral,
        },
        MetadataItem::Label {
            title: "Album".to_string(),
            value: track
                .album_line()
                .unwrap_or(if track.is_episode {
                    "Podcast"
                } else {
                    "Single"
                })
                .to_string(),
            tone: Tone::Neutral,
        },
        MetadataItem::Label {
            title: "Duration".to_string(),
            value: track.duration_text(),
            tone: Tone::Muted,
        },
        MetadataItem::Label {
            title: "Explicit".to_string(),
            value: if track.explicit { "Yes" } else { "No" }.to_string(),
            tone: if track.explicit {
                Tone::Warning
            } else {
                Tone::Muted
            },
        },
    ];
    if track.is_episode {
        metadata.push(MetadataItem::Label {
            title: "Type".to_string(),
            value: "Podcast Episode".to_string(),
            tone: Tone::Muted,
        });
    }
    metadata.push(MetadataItem::Link {
        title: "Web Player".to_string(),
        text: track.name.clone(),
        url: track.web_url(),
    });
    DetailContent {
        markdown: Some(track_markdown(track)),
        image: Some(cover_icon(track.image_url.as_deref(), true)),
        metadata,
        ..DetailContent::default()
    }
}

fn home_track_item_id(prefix: &str, index: usize, track: &Track) -> String {
    if !track.id.is_empty() {
        format!("{prefix}-{}", track.id)
    } else if let Some(id) = id_from_spotify_uri(&track.uri) {
        format!("{prefix}-{id}")
    } else {
        format!("{prefix}-{index}")
    }
}

fn track_item(
    item_id: impl Into<String>,
    track: &Track,
    number: Option<u32>,
    actions: Vec<Action>,
) -> ListItem {
    let mut subtitle = track.artist_line();
    if let Some(album) = track.album_line() {
        subtitle.push_str(" - ");
        subtitle.push_str(album);
    }
    let mut item = ListItem::new(item_id, track.name.clone())
        .subtitle(subtitle)
        .icon(cover_icon(track.image_url.as_deref(), true))
        .detail(track_detail_content(track))
        .actions(panel(actions))
        .accessory(artist_accessory(track));
    if let Some(number) = number {
        item = item.accessory(number_accessory(number));
    }
    if let Some(explicit) = explicit_accessory(track) {
        item = item.accessory(explicit);
    }
    item.accessory(duration_accessory(track))
}

fn single_track_actions(track: &Track, liked_mode: bool) -> Vec<Action> {
    let mut actions = vec![play_track_action(track, None, None)];
    if let Some(album_id) = track.album_id.as_deref().filter(|id| !id.is_empty()) {
        let album_uri = format!("spotify:album:{album_id}");
        actions.push(open_album_action(
            album_id,
            track.album_line().unwrap_or("Album"),
            &album_uri,
            track.image_url.as_deref(),
        ));
    }
    actions.push(queue_track_action(track));
    actions.push(open_track_detail_action(track));
    if liked_mode {
        if !track.id.is_empty() {
            actions.push(
                Action::callback(
                    "remove-liked",
                    "Remove from Liked Songs",
                    json!({ "id": track.id, "uri": track.spotify_uri(), "title": track.name }),
                )
                .shortcut("Ctrl+L")
                .tone(Tone::Danger)
                .icon(named_icon("heart"))
                .confirm(ConfirmDialog {
                    title: format!("Remove \"{}\" from Liked Songs?", track.name),
                    message: Some("This removes the track from your Spotify library.".to_string()),
                    confirm_label: "Remove".to_string(),
                    cancel_label: "Cancel".to_string(),
                    destructive: true,
                }),
            );
        }
        actions.push(switch_device_action());
        actions.push(web_action(track.web_url()));
        if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
            actions.push(uri);
        }
        actions.push(copy_link_action(track.web_url()));
    } else {
        if let Some(like) = toggle_like_action(track) {
            actions.push(like);
        }
        actions.push(switch_device_action());
        actions.push(web_action(track.web_url()));
        if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
            actions.push(uri);
        }
        actions.push(copy_link_action(track.web_url()));
    }
    actions
}

fn context_track_actions(
    track: &Track,
    context_uri: &str,
    position: usize,
    include_open_album: bool,
) -> Vec<Action> {
    let mut actions = vec![
        play_track_action(track, Some(context_uri), Some(position)),
        queue_track_action(track),
        open_track_detail_action(track),
    ];
    if include_open_album
        && let Some(album_id) = track.album_id.as_deref().filter(|id| !id.is_empty())
    {
        let album_uri = format!("spotify:album:{album_id}");
        actions.push(open_album_action(
            album_id,
            track.album_line().unwrap_or("Album"),
            &album_uri,
            track.image_url.as_deref(),
        ));
    }
    if let Some(like) = toggle_like_action(track) {
        actions.push(like);
    }
    actions.push(switch_device_action());
    actions.push(web_action(track.web_url()));
    if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(track.web_url()));
    actions
}

fn search_track_actions(track: &Track, liked_mode: bool) -> Vec<Action> {
    let mut actions = single_track_actions(track, liked_mode);
    actions.push(toggle_detail_action());
    actions
}

fn search_track_actions_in_context(track: &Track) -> Vec<Action> {
    let Some(context_uri) = track.context_uri.as_deref().filter(|uri| !uri.is_empty()) else {
        return search_track_actions(track, false);
    };
    let position = track
        .playlist_position
        .unwrap_or_else(|| track.track_number.saturating_sub(1) as usize);
    let mut actions = context_track_actions(track, context_uri, position, true);
    actions.push(toggle_detail_action());
    actions
}

fn playback_state_badge(playback: Option<&Playback>, playing_text: &str) -> Accessory {
    let playing = playback.is_some_and(|playback| playback.is_playing);
    Accessory {
        text: Some(if playing {
            playing_text.to_string()
        } else {
            "Paused".to_string()
        }),
        tag: None,
        icon: None,
        tone: if playing { Tone::Success } else { Tone::Muted },
        tooltip: Some(if playing {
            "Currently playing".to_string()
        } else {
            "Playback is paused".to_string()
        }),
    }
}

fn active_context_badge(playback: Option<&Playback>, context: &PlayingContext) -> Accessory {
    let playing_text = if context.is_playlist() {
        "Playing Playlist"
    } else {
        "Playing Album"
    };
    playback_state_badge(playback, playing_text)
}

fn is_active_track(track: &Track, playback: Option<&Playback>) -> bool {
    let Some(item) = playback.and_then(|playback| playback.item.as_ref()) else {
        return false;
    };
    let uri_matches = !item.uri.is_empty() && !track.uri.is_empty() && item.uri == track.uri;
    let id_matches = !item.id.is_empty() && !track.id.is_empty() && item.id == track.id;
    uri_matches || id_matches
}

fn is_active_playlist(
    playlist: &Playlist,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> bool {
    if playback.is_none() {
        return false;
    }
    if let Some(context) = playing_context
        && context.is_playlist()
        && (context.id == playlist.id || context.uri == playlist.spotify_uri())
    {
        return true;
    }
    let Some(context_uri) = playback.and_then(|playback| playback.context_uri.as_deref()) else {
        return false;
    };
    context_uri.starts_with("spotify:playlist:")
        && (context_uri == playlist.spotify_uri()
            || id_from_spotify_uri(context_uri).as_deref() == Some(playlist.id.as_str()))
}

fn is_active_album(
    album: &Album,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> bool {
    let Some(playback) = playback else {
        return false;
    };
    if let Some(context) = playing_context
        && context.is_album()
        && (context.id == album.id || context.uri == album.spotify_uri())
    {
        return true;
    }
    if let Some(context_uri) = playback.context_uri.as_deref()
        && context_uri.starts_with("spotify:album:")
        && (context_uri == album.spotify_uri()
            || id_from_spotify_uri(context_uri).as_deref() == Some(album.id.as_str()))
    {
        return true;
    }
    if matches!(playback.context_type.as_deref(), None | Some("album")) {
        return playback
            .item
            .as_ref()
            .and_then(|track| track.album_id.as_deref())
            == Some(album.id.as_str());
    }
    false
}

fn album_detail_content(album: &Album) -> DetailContent {
    DetailContent {
        markdown: Some(format!(
            "### {}\n\n**{}**\n\n{} - {} - {} tracks",
            escape_markdown(&album.name),
            escape_markdown(&album.artist_line()),
            album.type_label(),
            escape_markdown(&album.release_year()),
            album.total_tracks
        )),
        image: Some(cover_icon(album.image_url.as_deref(), true)),
        metadata: vec![
            MetadataItem::Label {
                title: "Artist".to_string(),
                value: album.artist_line(),
                tone: Tone::Neutral,
            },
            MetadataItem::Label {
                title: "Released".to_string(),
                value: album.release_date.clone(),
                tone: Tone::Muted,
            },
            MetadataItem::Label {
                title: "Type".to_string(),
                value: album.type_label(),
                tone: Tone::Muted,
            },
            MetadataItem::Label {
                title: "Tracks".to_string(),
                value: album.total_tracks.to_string(),
                tone: Tone::Muted,
            },
        ],
        ..DetailContent::default()
    }
}

fn album_actions(album: &Album) -> Vec<Action> {
    let mut actions = vec![
        open_album_action_for(album),
        play_album_action(album),
        album_details_action(
            &album.id,
            &album.name,
            &album.spotify_uri(),
            album.image_url.as_deref(),
        ),
        switch_device_action(),
        web_action(album.web_url()),
    ];
    if let Some(uri) = spotify_uri_action(album.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(album.web_url()));
    actions
}

fn playlist_detail_content(playlist: &Playlist) -> DetailContent {
    DetailContent {
        markdown: Some(format!(
            "### {}\n\nBy **{}**\n\n{} tracks",
            escape_markdown(&playlist.name),
            escape_markdown(&playlist.owner_line()),
            playlist.track_count
        )),
        image: Some(cover_icon(playlist.image_url.as_deref(), true)),
        metadata: vec![
            MetadataItem::Label {
                title: "Owner".to_string(),
                value: playlist.owner_line(),
                tone: Tone::Neutral,
            },
            MetadataItem::Label {
                title: "Tracks".to_string(),
                value: playlist.track_count.to_string(),
                tone: Tone::Muted,
            },
        ],
        ..DetailContent::default()
    }
}

fn playlist_actions(playlist: &Playlist) -> Vec<Action> {
    let mut actions = vec![
        open_playlist_action(playlist),
        play_playlist_action(playlist),
        switch_device_action(),
        web_action(playlist.web_url()),
    ];
    if let Some(uri) = spotify_uri_action(playlist.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(playlist.web_url()));
    actions
}

fn artist_detail_content(artist: &Artist) -> DetailContent {
    let genres = if artist.genres.is_empty() {
        "Artist".to_string()
    } else {
        artist
            .genres
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    DetailContent {
        markdown: Some(format!(
            "### {}\n\n{}\n\n{} followers",
            escape_markdown(&artist.name),
            escape_markdown(&genres),
            format_count(artist.followers)
        )),
        image: Some(cover_icon(artist.image_url.as_deref(), true)),
        metadata: vec![
            MetadataItem::Label {
                title: "Genres".to_string(),
                value: genres,
                tone: Tone::Neutral,
            },
            MetadataItem::Label {
                title: "Followers".to_string(),
                value: format_count(artist.followers),
                tone: Tone::Muted,
            },
        ],
        ..DetailContent::default()
    }
}

fn artist_list_actions(artist: &Artist) -> Vec<Action> {
    let mut actions = vec![open_artist_action(artist), web_action(artist.web_url())];
    if let Some(uri) = spotify_uri_action(artist.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(artist.web_url()));
    actions
}

fn tab_filter(current: LibraryTab) -> FilterDropdown {
    FilterDropdown {
        id: "tab".to_string(),
        placeholder: Some("Library".to_string()),
        value: Some(current.id().to_string()),
        options: [
            LibraryTab::Search,
            LibraryTab::Albums,
            LibraryTab::Playlists,
            LibraryTab::Liked,
        ]
        .into_iter()
        .map(|tab| FilterOption {
            id: tab.id().to_string(),
            label: tab.label().to_string(),
        })
        .collect(),
    }
}

fn search_scope_filter(current: SearchScope) -> FilterDropdown {
    FilterDropdown {
        id: "tab".to_string(),
        placeholder: Some("Search scope".to_string()),
        value: Some(current.id().to_string()),
        options: [
            SearchScope::All,
            SearchScope::Tracks,
            SearchScope::Albums,
            SearchScope::Artists,
            SearchScope::Playlists,
        ]
        .into_iter()
        .map(|scope| FilterOption {
            id: scope.id().to_string(),
            label: scope.label().to_string(),
        })
        .collect(),
    }
}

fn status_icon(image_url: Option<&str>) -> IconRef {
    match image_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => IconRef {
            source: IconSource::Url(url.to_string()),
            tint: None,
            rounded: true,
        },
        None => IconRef {
            source: IconSource::Named("music".to_string()),
            tint: None,
            rounded: true,
        },
    }
}

fn status_toggle_action(playback: &Playback) -> Action {
    let (title, icon) = if playback.is_playing {
        ("Pause", "pause")
    } else {
        ("Play", "play")
    };
    Action::callback("status-toggle-playback", title, json!({}))
        .shortcut("Alt+1")
        .icon(named_icon(icon))
        .tone(Tone::Accent)
}

fn status_previous_action() -> Action {
    Action::callback("status-prev-track", "Previous", json!({}))
        .shortcut("Alt+2")
        .icon(named_icon("skip-back"))
        .tone(Tone::Neutral)
}

fn status_next_action() -> Action {
    Action::callback("status-next-track", "Next", json!({}))
        .shortcut("Alt+3")
        .icon(named_icon("skip-forward"))
        .tone(Tone::Neutral)
}

fn status_seek_back_action() -> Action {
    Action::callback(
        "status-seek-back",
        "-15s",
        json!({ "op": "seek_relative", "delta_ms": -15_000 }),
    )
    .shortcut("Alt+Left")
    .icon(named_icon("rewind-15"))
    .tone(Tone::Neutral)
}

fn status_seek_forward_action() -> Action {
    Action::callback(
        "status-seek-forward",
        "+15s",
        json!({ "op": "seek_relative", "delta_ms": 15_000 }),
    )
    .shortcut("Alt+Right")
    .icon(named_icon("forward-15"))
    .tone(Tone::Neutral)
}

fn status_volume_down_action() -> Action {
    Action::callback(
        "status-vol-down",
        "Vol -",
        json!({ "op": "adjust_volume", "delta": -10 }),
    )
    .shortcut("Alt+-")
    .icon(named_icon("volume-down"))
    .tone(Tone::Neutral)
}

fn status_volume_up_action() -> Action {
    Action::callback(
        "status-vol-up",
        "Vol +",
        json!({ "op": "adjust_volume", "delta": 10 }),
    )
    .shortcut("Alt+=")
    .icon(named_icon("volume-up"))
    .tone(Tone::Neutral)
}

fn status_toggle_shuffle_action(playback: &Playback) -> Action {
    let (title, tone) = if playback.shuffle_state {
        ("Shuffle", Tone::Success)
    } else {
        ("Shuffle Off", Tone::Muted)
    };
    Action::callback("status-toggle-shuffle", title, json!({}))
        .shortcut("Alt+H")
        .icon(named_icon("shuffle"))
        .tone(tone)
}

fn status_cycle_repeat_action(playback: &Playback) -> Action {
    let (title, icon, tone) = match playback.repeat_state.as_str() {
        "context" => ("Repeat", "repeat", Tone::Success),
        "track" => ("Repeat One", "repeat-one", Tone::Success),
        _ => ("Repeat Off", "repeat-off", Tone::Muted),
    };
    Action::callback("status-cycle-repeat", title, json!({}))
        .shortcut("Alt+R")
        .icon(named_icon(icon))
        .tone(tone)
}

pub fn build_now_playing_status_bar(playback: Option<&Playback>) -> Option<StatusBar> {
    let playback = playback?;
    let track = playback.item.as_ref()?;
    let artist = track.artist_line();
    let mut bar = StatusBar::new(track.name.clone())
        .icon(status_icon(track.image_url.as_deref()))
        .subtitle(artist)
        .activity(StatusActivity::Equalizer {
            active: playback.is_playing,
        })
        .action(status_toggle_action(playback))
        .action(status_previous_action())
        .action(status_next_action())
        .action(status_seek_back_action())
        .action(status_seek_forward_action())
        .action(status_volume_down_action())
        .action(status_volume_up_action())
        .action(status_toggle_shuffle_action(playback))
        .action(status_cycle_repeat_action(playback));
    if track.duration_ms > 0 {
        let total_secs = track.duration_ms / 1000;
        let elapsed_secs = (playback.progress_ms / 1000).min(total_secs);
        let progress = (playback.progress_ms as f32 / track.duration_ms as f32).clamp(0.0, 1.0);
        bar = bar
            .progress(progress)
            .elapsed_secs(elapsed_secs)
            .total_secs(total_secs);
        if playback.is_playing {
            bar = bar.progress_per_sec(1000.0 / track.duration_ms as f32);
        }
    }
    Some(bar)
}

pub fn apply_status_bar(frame: RenderFrame, playback: Option<&Playback>) -> RenderFrame {
    match build_now_playing_status_bar(playback) {
        Some(bar) => frame.with_status_bar(bar),
        None => frame.clear_status_bar(),
    }
}

pub fn build_setup_step_one_view() -> FormView {
    let dashboard_field = FormField {
        id: "dashboard_url".to_string(),
        label: "Spotify Developer Dashboard".to_string(),
        description: Some(
            "Create a Spotify app, enable Web API, and save. You will add the Redirect URI in Step 2 and copy the Client ID in Step 3."
                .to_string(),
        ),
        required: false,
        error: None,
        kind: FormFieldKind::Text {
            value: SETUP_DASHBOARD_URL.to_string(),
            placeholder: None,
        },
    };
    let actions = vec![
        Action::callback("setup-next", "Next: Copy Redirect URI", json!({})).tone(Tone::Accent),
        Action::callback(
            "already-have-client-id",
            "I already have a Client ID",
            json!({}),
        )
        .tone(Tone::Muted),
    ];

    FormView::new(VIEW_SETUP_CREATE_APP, "Step 1 of 3: Create a Spotify App")
        .submit_label("Open Spotify Developer Dashboard")
        .field(dashboard_field)
        .actions(panel(actions))
}

pub fn build_setup_step_two_view() -> FormView {
    let redirect_uri_field = FormField {
        id: "redirect_uri".to_string(),
        label: "Redirect URI".to_string(),
        description: Some(
            "In your Spotify app settings, select Edit settings, paste this Redirect URI under Redirect URIs, click Add, then Save. Optional fallback ports: 43822 and 43823."
                .to_string(),
        ),
        required: false,
        error: None,
        kind: FormFieldKind::Text {
            value: SETUP_REDIRECT_URI.to_string(),
            placeholder: None,
        },
    };
    let actions = vec![
        Action::callback("back-to-step-1", "Back to Step 1", json!({})).tone(Tone::Neutral),
        Action::callback("setup-connect", "Next: Enter Client ID", json!({})).tone(Tone::Accent),
        Action::open_uri("open-dashboard", "Open Dashboard", SETUP_DASHBOARD_URL)
            .icon(named_icon("external"))
            .tone(Tone::Neutral),
    ];

    FormView::new(VIEW_SETUP_REDIRECT_URI, "Step 2 of 3: Add Redirect URI")
        .submit_label("Copy Redirect URI")
        .field(redirect_uri_field)
        .actions(panel(actions))
}

fn client_id_field(config: &PluginConfig, client_id_error: Option<&str>) -> FormField {
    FormField {
        id: "client_id".to_string(),
        label: "Spotify Client ID".to_string(),
        description: Some(
            "Paste the 32-character Client ID from your Spotify app. No Client Secret is needed."
                .to_string(),
        ),
        required: true,
        error: client_id_error.map(str::to_string),
        kind: FormFieldKind::Text {
            value: config.client_id.clone(),
            placeholder: Some("Spotify app Client ID".to_string()),
        },
    }
}

fn preferred_device_field(config: &PluginConfig) -> FormField {
    FormField {
        id: "preferred_device".to_string(),
        label: "Preferred Playback Device".to_string(),
        description: Some(
            "Optional Connect device name, substring, or ID. Spotifast and Soloist devices are detected automatically when blank."
                .to_string(),
        ),
        required: false,
        error: None,
        kind: FormFieldKind::Text {
            value: config.preferred_device.clone(),
            placeholder: Some("Spotifast or Soloist (auto-detected if blank)".to_string()),
        },
    }
}

fn market_field(config: &PluginConfig) -> FormField {
    let market_value = if config.market.trim().is_empty() {
        String::new()
    } else {
        config.market.trim().to_ascii_uppercase()
    };
    FormField {
        id: "market".to_string(),
        label: "Market / Country".to_string(),
        description: Some(
            "Optional ISO 3166-1 alpha-2 market used for catalog search. Leave on Auto to use your Spotify account market."
                .to_string(),
        ),
        required: false,
        error: None,
        kind: FormFieldKind::Dropdown {
            value: Some(market_value),
            options: MARKET_OPTIONS
                .iter()
                .map(|(value, label)| FilterOption {
                    id: (*value).to_string(),
                    label: (*label).to_string(),
                })
                .collect(),
        },
    }
}

pub fn build_connect_form(config: &PluginConfig, client_id_error: Option<&str>) -> FormView {
    let actions = vec![
        Action::callback("back-to-step-2", "Back to Step 2", json!({})).tone(Tone::Neutral),
        Action::open_uri("open-dashboard", "Open Dashboard", SETUP_DASHBOARD_URL)
            .icon(named_icon("external"))
            .tone(Tone::Neutral),
    ];
    FormView::new(VIEW_ACCOUNT, "Step 3 of 3: Connect Spotify")
        .submit_label("Connect Spotify")
        .field(client_id_field(config, client_id_error))
        .actions(panel(actions))
}

pub fn build_account_form(config: &PluginConfig, client_id_error: Option<&str>) -> FormView {
    let actions = vec![
        Action::open_uri("open-dashboard", "Open Dashboard", SETUP_DASHBOARD_URL)
            .icon(named_icon("external"))
            .tone(Tone::Neutral),
        Action::callback("disconnect", "Disconnect Spotify", json!({}))
            .icon(named_icon("logout"))
            .tone(Tone::Danger)
            .confirm(ConfirmDialog {
                title: "Disconnect Spotify?".to_string(),
                message: Some(
                    "This removes stored Spotify tokens and cached library data from Runecall. Your Spotify account is not changed."
                        .to_string(),
                ),
                confirm_label: "Disconnect".to_string(),
                cancel_label: "Cancel".to_string(),
                destructive: true,
            }),
    ];
    FormView::new(VIEW_ACCOUNT, "Spotify Account")
        .submit_label("Save & Reconnect")
        .field(client_id_field(config, client_id_error))
        .field(preferred_device_field(config))
        .field(market_field(config))
        .actions(panel(actions))
}

pub fn build_search_loading_view(query: &str, showing_detail: bool) -> ListView {
    let parsed = parse_search_query(query);
    let (view_id, filter) = if query.trim().is_empty() {
        (VIEW_LIBRARY_SEARCH, tab_filter(LibraryTab::Search))
    } else {
        (parsed.scope.view_id(), search_scope_filter(parsed.scope))
    };
    ListView::new(view_id, "Spotify")
        .placeholder("Search Spotify tracks, albums, artists, playlists...")
        .loading(true)
        .showing_detail(showing_detail)
        .client_filtering(false)
        .filter(filter)
}

pub fn build_now_playing_loading_view() -> DetailView {
    DetailView::new(VIEW_NOW_PLAYING, "Now Playing")
        .loading(true)
        .markdown("Loading Spotify playback...")
}

pub fn build_devices_loading_view() -> ListView {
    ListView::new(VIEW_DEVICES, "Connect Devices")
        .placeholder("Filter devices...")
        .loading(true)
        .client_filtering(true)
}

pub fn build_failed_list_view(view_id: &str, title: &str, message: &str) -> ListView {
    ListView::new(view_id, display_title(title, "Spotify"))
        .placeholder("Search Spotify...")
        .client_filtering(true)
        .empty_state(EmptyState {
            title: "Could not open Spotify view".to_string(),
            description: Some(message.to_string()),
            icon: Some(named_icon("warning")),
        })
}

pub fn build_album_loading_view(album_id: &str, title: &str) -> ListView {
    ListView::new(album_view_id(album_id), display_title(title, "Album"))
        .placeholder("Loading tracks...")
        .loading(true)
        .client_filtering(true)
        .showing_detail(true)
}

pub fn build_album_detail_loading_view(album_id: &str, title: &str) -> DetailView {
    DetailView::new(
        album_detail_view_id(album_id),
        display_title(title, "Album"),
    )
    .loading(true)
    .markdown("Loading album details...")
}

pub fn build_playlist_loading_view(playlist_id: &str, title: &str) -> ListView {
    ListView::new(
        playlist_view_id(playlist_id),
        display_title(title, "Playlist"),
    )
    .placeholder("Loading tracks...")
    .loading(true)
    .client_filtering(true)
    .showing_detail(true)
}

pub fn build_artist_loading_view(artist_id: &str, title: &str) -> ListView {
    ListView::new(artist_view_id(artist_id), display_title(title, "Artist"))
        .placeholder("Loading top tracks and albums...")
        .loading(true)
        .client_filtering(true)
        .showing_detail(true)
}

fn display_title(title: &str, fallback: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn list_section(
    title: Option<&str>,
    subtitle: Option<String>,
    items: Vec<ListItem>,
) -> Option<ListSection> {
    (!items.is_empty()).then(|| ListSection {
        title: title.map(str::to_string),
        subtitle,
        items,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopResult {
    Artist(usize),
    Album(usize),
}

fn strong_match_score(name: &str, query_lower: &str) -> Option<f32> {
    let name_lower = name.trim().to_lowercase();
    if name_lower.is_empty() || query_lower.is_empty() {
        return None;
    }
    if name_lower == query_lower {
        return Some(1000.0);
    }
    let ratio = (query_lower.len() as f32 / name_lower.len() as f32).clamp(0.0, 1.0);
    if name_lower.starts_with(query_lower) {
        return Some(800.0 + ratio * 100.0);
    }
    if query_lower.starts_with(&name_lower) && name_lower.len() >= 3 {
        return Some(700.0 + (name_lower.len() as f32 / query_lower.len() as f32) * 50.0);
    }
    if query_lower.len() >= 3 && name_lower.contains(query_lower) {
        return Some(600.0 + ratio * 50.0);
    }
    None
}

fn top_result_for(results: &SearchResults, query: &str) -> Option<TopResult> {
    let query_lower = query.trim().to_lowercase();
    if query_lower.is_empty() {
        return None;
    }
    let top_track = results.tracks.first();
    let top_track_strong =
        top_track.is_some_and(|track| strong_match_score(&track.name, &query_lower).is_some());
    let top_track_exact =
        top_track.is_some_and(|track| track.name.trim().to_lowercase() == query_lower);

    let artist_matches_top_tracks = |artist_name: &str, count: usize| {
        let needle = artist_name.trim().to_lowercase();
        results.tracks.iter().take(count).any(|track| {
            track
                .artists
                .iter()
                .any(|credit| credit.trim().to_lowercase() == needle)
        })
    };

    let mut best: Option<(f32, u8, TopResult)> = None;
    let mut consider = |name: &str, tie: u8, result: TopResult| {
        let Some(score) = strong_match_score(name, &query_lower) else {
            return;
        };
        let better = match best {
            None => true,
            Some((best_score, best_tie, _)) => {
                score > best_score + f32::EPSILON
                    || ((score - best_score).abs() <= f32::EPSILON && tie < best_tie)
            }
        };
        if better {
            best = Some((score, tie, result));
        }
    };

    for (index, artist) in results.artists.iter().enumerate() {
        let allowed = if top_track_strong {
            artist.followers >= 10_000 || artist_matches_top_tracks(&artist.name, 1)
        } else if artist.followers == 0 && !results.tracks.is_empty() {
            artist_matches_top_tracks(&artist.name, 3)
        } else {
            true
        };
        if allowed {
            consider(&artist.name, 0, TopResult::Artist(index));
        }
    }
    if !top_track_exact {
        for (index, album) in results.albums.iter().enumerate() {
            consider(&album.name, 1, TopResult::Album(index));
        }
    }
    best.map(|(_, _, result)| result)
}

fn top_result_accessory() -> Accessory {
    Accessory {
        text: None,
        tag: Some("Top Result".to_string()),
        icon: None,
        tone: Tone::Accent,
        tooltip: Some("Best match for your search".to_string()),
    }
}

fn search_album_item(album: &Album, id: String, top_result: bool) -> ListItem {
    let mut actions = album_actions(album);
    actions.push(toggle_detail_action());
    let mut item = ListItem::new(id, album.name.clone())
        .subtitle(format!(
            "{} - {} - {}",
            album.artist_line(),
            album.type_label(),
            album.release_year()
        ))
        .icon(cover_icon(album.image_url.as_deref(), true))
        .detail(album_detail_content(album))
        .actions(panel(actions))
        .accessory(Accessory {
            text: Some(album.artist_line()),
            tag: None,
            icon: None,
            tone: Tone::Neutral,
            tooltip: Some("Artist".to_string()),
        });
    if top_result {
        item = item.accessory(top_result_accessory());
    }
    item
}

fn search_artist_item(artist: &Artist, id: String, top_result: bool) -> ListItem {
    let subtitle = if artist.genres.is_empty() {
        "Artist".to_string()
    } else {
        artist
            .genres
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut actions = artist_list_actions(artist);
    actions.push(toggle_detail_action());
    let mut item = ListItem::new(id, artist.name.clone())
        .subtitle(subtitle)
        .icon(cover_icon(artist.image_url.as_deref(), true))
        .detail(artist_detail_content(artist))
        .actions(panel(actions));
    if top_result {
        item = item.accessory(top_result_accessory());
    }
    if artist.followers > 0 {
        item = item.accessory(Accessory {
            text: Some(format!("{} followers", format_count(artist.followers))),
            tag: None,
            icon: None,
            tone: Tone::Muted,
            tooltip: None,
        });
    }
    item
}

fn search_playlist_item(playlist: &Playlist, id: String) -> ListItem {
    let mut actions = playlist_actions(playlist);
    actions.push(toggle_detail_action());
    ListItem::new(id, playlist.name.clone())
        .subtitle(format!(
            "By {} - {} tracks",
            playlist.owner_line(),
            playlist.track_count
        ))
        .icon(cover_icon(playlist.image_url.as_deref(), true))
        .detail(playlist_detail_content(playlist))
        .actions(panel(actions))
}

fn playing_context_payload(context: &PlayingContext) -> serde_json::Value {
    json!({
        "id": context.id,
        "title": context.title,
        "uri": context.uri,
        "image_url": context.image_url,
    })
}

fn open_playing_context_action(context: &PlayingContext) -> Action {
    let payload = playing_context_payload(context);
    if context.is_playlist() {
        Action::callback("open-playlist", "Open Playing Playlist", payload)
            .icon(named_icon("playlist"))
    } else {
        Action::callback("open-album", "Open Playing Album", payload).icon(named_icon("album"))
    }
}

fn play_full_context_action(context: &PlayingContext) -> Action {
    let payload = playing_context_payload(context);
    if context.is_playlist() {
        Action::callback("play-playlist", "Play Full Playlist", payload)
            .icon(named_icon("play"))
            .tone(Tone::Accent)
    } else {
        Action::callback("play-album", "Play Full Album", payload)
            .icon(named_icon("play"))
            .tone(Tone::Accent)
    }
}

fn home_playing_context_item(playback: &Playback, context: &PlayingContext) -> Option<ListItem> {
    if playback.item.is_none() || !(context.is_playlist() || context.is_album()) {
        return None;
    }
    let badge = active_context_badge(Some(playback), context);
    let status_text = badge.text.clone().unwrap_or_else(|| "Paused".to_string());
    let label = if context.is_playlist() {
        "Playlist"
    } else {
        "Album"
    };
    let subtitle = if context.is_playlist() {
        "Currently playing playlist".to_string()
    } else {
        "Currently playing album".to_string()
    };
    let web_url =
        uri_to_web(&context.uri).unwrap_or_else(|| "https://open.spotify.com/".to_string());
    let actions = vec![
        open_playing_context_action(context),
        play_full_context_action(context),
        switch_device_action(),
        web_action(web_url),
    ];
    let detail = DetailContent {
        markdown: Some(format!(
            "### {}\n\nPlaying from this {}. Press Enter to open it.",
            escape_markdown(&context.title),
            label.to_lowercase()
        )),
        image: Some(cover_icon(context.image_url.as_deref(), true)),
        metadata: vec![
            MetadataItem::Label {
                title: "Type".to_string(),
                value: label.to_string(),
                tone: Tone::Accent,
            },
            MetadataItem::Label {
                title: "Status".to_string(),
                value: status_text,
                tone: badge.tone,
            },
        ],
        ..DetailContent::default()
    };
    Some(
        ListItem::new("home-now-playing-context", context.title.clone())
            .subtitle(subtitle)
            .icon(cover_icon(context.image_url.as_deref(), true))
            .detail(detail)
            .actions(panel(actions))
            .accessory(badge),
    )
}

fn home_now_playing_item(
    playback: &Playback,
    playing_context: Option<&PlayingContext>,
) -> Option<ListItem> {
    let track = playback.item.as_ref()?;
    let mut actions = vec![toggle_playback_action(playback)];
    let mut context_album_id = None;
    if let Some(context) =
        playing_context.filter(|context| context.is_playlist() || context.is_album())
    {
        actions.push(open_playing_context_action(context));
        if context.is_album() {
            context_album_id = Some(context.id.as_str());
        }
    }
    if let Some(album_id) = track.album_id.as_deref().filter(|id| !id.is_empty())
        && context_album_id != Some(album_id)
    {
        let album_uri = format!("spotify:album:{album_id}");
        actions.push(open_album_action(
            album_id,
            track.album_line().unwrap_or("Album"),
            &album_uri,
            track.image_url.as_deref(),
        ));
    }
    actions.push(switch_device_action());
    actions.push(web_action(track.web_url()));
    if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(track.web_url()));
    actions.push(toggle_detail_action());

    let device_name = playback
        .device
        .as_ref()
        .map(|device| device.name.clone())
        .unwrap_or_else(|| "Spotify Connect".to_string());
    let subtitle = format!(
        "{} on {} - {} - {}",
        if playback.is_playing {
            "Playing"
        } else {
            "Paused"
        },
        device_name,
        track.artist_line(),
        track.duration_text()
    );
    let mut item = ListItem::new("home-now-playing", track.name.clone())
        .subtitle(subtitle)
        .icon(cover_icon(track.image_url.as_deref(), true))
        .detail(track_detail_content(track))
        .actions(panel(actions))
        .accessory(artist_accessory(track));
    if let Some(explicit) = explicit_accessory(track) {
        item = item.accessory(explicit);
    }
    Some(item.accessory(playback_state_badge(Some(playback), "Playing")))
}

fn home_idle_device_item(playback: &Playback, device: &Device) -> ListItem {
    let actions = vec![toggle_playback_action(playback), switch_device_action()];
    ListItem::new("home-idle-device", "Resume playback")
        .subtitle(format!("Idle on {} - resume current queue", device.name))
        .icon(named_icon("play"))
        .actions(panel(actions))
        .accessory(Accessory {
            text: Some("Idle".to_string()),
            tag: None,
            icon: None,
            tone: Tone::Muted,
            tooltip: None,
        })
}

fn search_results_empty_state(
    state: &LibraryState,
    title: String,
    description: String,
) -> EmptyState {
    let (title, description) = if let Some(error) = state.search_error.as_deref() {
        ("Could not search Spotify".to_string(), error.to_string())
    } else {
        (title, description)
    };
    EmptyState {
        title,
        description: Some(description),
        icon: Some(named_icon("music")),
    }
}

fn build_search_home_view(
    state: &LibraryState,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> ListView {
    let mut view = ListView::new(VIEW_LIBRARY_SEARCH, "Spotify")
        .placeholder("Search Spotify tracks, albums, artists, playlists...")
        .client_filtering(false)
        .showing_detail(state.showing_detail)
        .filter(tab_filter(LibraryTab::Search));
    let mut sections: Vec<ListSection> = Vec::new();

    let mut now_playing_items = Vec::new();
    if let Some(playback) = playback {
        if let Some(context) = playing_context
            && let Some(item) = home_playing_context_item(playback, context)
        {
            now_playing_items.push(item);
        }
        if let Some(item) = home_now_playing_item(playback, playing_context) {
            now_playing_items.push(item);
        } else if let Some(device) = playback.device.as_ref() {
            now_playing_items.push(home_idle_device_item(playback, device));
        }
    }
    let now_playing_subtitle = playback
        .and_then(|playback| playback.device.as_ref())
        .map(|device| format!("Active device: {}", format_device_rail(device)));
    if let Some(section) =
        list_section(Some("Now Playing"), now_playing_subtitle, now_playing_items)
    {
        sections.push(section);
    }

    if let Some(home) = state.home.as_ref() {
        let recent_items: Vec<ListItem> = home
            .recently_played
            .iter()
            .enumerate()
            .map(|(index, track)| {
                track_item(
                    home_track_item_id("recent", index, track),
                    track,
                    None,
                    search_track_actions(track, false),
                )
            })
            .collect();
        if let Some(section) = list_section(
            Some("Recently Played"),
            Some("Your latest listening history".to_string()),
            recent_items,
        ) {
            sections.push(section);
        }
        let top_items: Vec<ListItem> = home
            .top_tracks
            .iter()
            .enumerate()
            .map(|(index, track)| {
                track_item(
                    home_track_item_id("top", index, track),
                    track,
                    None,
                    search_track_actions(track, false),
                )
            })
            .collect();
        if let Some(section) = list_section(
            Some("Top Tracks"),
            Some("Your most played tracks this month".to_string()),
            top_items,
        ) {
            sections.push(section);
        }
    }

    if sections.is_empty() {
        let (title, description) = if let Some(error) = state.home_error.as_deref() {
            ("Could not load Spotify".to_string(), error.to_string())
        } else {
            (
                "Search Spotify".to_string(),
                "Search for tracks, albums, artists, or playlists. Your recently played and top tracks will appear here."
                    .to_string(),
            )
        };
        view = view.empty_state(EmptyState {
            title,
            description: Some(description),
            icon: Some(named_icon("music")),
        });
    }
    for section in sections {
        view = view.section(section);
    }
    view
}

fn build_search_prefix_prompt_view(state: &LibraryState) -> ListView {
    let (title, description, icon) = match state.search_scope {
        SearchScope::Albums => (
            "Keep typing to search albums...".to_string(),
            "Type an album name after `a` or `album`. Press Tab to switch scope.".to_string(),
            "album",
        ),
        SearchScope::Artists => (
            "Keep typing to search artists...".to_string(),
            "Type an artist name after `ar` or `artist`. Press Tab to switch scope.".to_string(),
            "artist",
        ),
        SearchScope::Playlists => (
            "Keep typing to search playlists...".to_string(),
            "Type a playlist name after `p` or `playlist`. Press Tab to switch scope.".to_string(),
            "playlist",
        ),
        SearchScope::Tracks => (
            "Keep typing to search tracks...".to_string(),
            "Type a track name after `t` or `track`. Press Tab to switch scope.".to_string(),
            "music",
        ),
        SearchScope::All => (
            "Keep typing to search...".to_string(),
            "Enter a track, album, artist, or playlist name.".to_string(),
            "music",
        ),
    };
    ListView::new(state.search_scope.view_id(), "Spotify")
        .placeholder("Search Spotify tracks, albums, artists, playlists...")
        .client_filtering(false)
        .showing_detail(state.showing_detail)
        .filter(search_scope_filter(state.search_scope))
        .empty_state(EmptyState {
            title,
            description: Some(description),
            icon: Some(named_icon(icon)),
        })
}

fn build_search_albums_grid(state: &LibraryState) -> GridView {
    let mut view = GridView::new(SearchScope::Albums.view_id(), "Spotify")
        .placeholder("Search Spotify albums...")
        .columns(5)
        .aspect(GridAspect::Square)
        .fit(ImageFit::Cover)
        .client_filtering(false)
        .filter(search_scope_filter(SearchScope::Albums));
    let results = state.search.as_ref();
    let Some(albums) = results
        .map(|results| results.albums.as_slice())
        .filter(|albums| !albums.is_empty())
    else {
        return view.empty_state(search_results_empty_state(
            state,
            format!("No albums found for \"{}\"", state.search_effective_query),
            "Try another album name or press Tab to switch scope.".to_string(),
        ));
    };
    for (index, album) in albums.iter().enumerate() {
        let item = GridItem::new(
            format!("search-album-{index}"),
            album.name.clone(),
            cover_icon(album.image_url.as_deref(), true),
        )
        .subtitle(album.artist_line())
        .badge(Accessory {
            text: Some(album.release_year()),
            tag: None,
            icon: None,
            tone: Tone::Muted,
            tooltip: Some(format!("{} - {}", album.type_label(), album.release_year())),
        })
        .detail(album_detail_content(album))
        .actions(panel(album_actions(album)));
        view = view.item(item);
    }
    view
}

fn build_search_playlists_grid(state: &LibraryState) -> GridView {
    let mut view = GridView::new(SearchScope::Playlists.view_id(), "Spotify")
        .placeholder("Search Spotify playlists...")
        .columns(5)
        .aspect(GridAspect::Square)
        .fit(ImageFit::Cover)
        .client_filtering(false)
        .filter(search_scope_filter(SearchScope::Playlists));
    let results = state.search.as_ref();
    let Some(playlists) = results
        .map(|results| results.playlists.as_slice())
        .filter(|playlists| !playlists.is_empty())
    else {
        return view.empty_state(search_results_empty_state(
            state,
            format!(
                "No playlists found for \"{}\"",
                state.search_effective_query
            ),
            "Try another playlist name or press Tab to switch scope.".to_string(),
        ));
    };
    for (index, playlist) in playlists.iter().enumerate() {
        let item = GridItem::new(
            format!("search-playlist-{index}"),
            playlist.name.clone(),
            cover_icon(playlist.image_url.as_deref(), true),
        )
        .subtitle(format!("By {}", playlist.owner_line()))
        .badge(Accessory {
            text: Some(format!("{} tracks", playlist.track_count)),
            tag: None,
            icon: None,
            tone: Tone::Muted,
            tooltip: Some(format!("Owned by {}", playlist.owner_line())),
        })
        .detail(playlist_detail_content(playlist))
        .actions(panel(playlist_actions(playlist)));
        view = view.item(item);
    }
    view
}

fn build_search_results_list_view(state: &LibraryState, _playback: Option<&Playback>) -> ListView {
    let scope = state.search_scope;
    let query = state.search_effective_query.as_str();
    let mut view = ListView::new(scope.view_id(), "Spotify")
        .placeholder("Search Spotify tracks, albums, artists, playlists...")
        .client_filtering(false)
        .showing_detail(state.showing_detail)
        .filter(search_scope_filter(scope));
    let results = state.merged_search_results();
    if !state.has_search_results() {
        let (title, description) = match scope {
            SearchScope::Tracks => (
                format!("No tracks found for \"{query}\""),
                "Try another track name or press Tab to switch scope.".to_string(),
            ),
            SearchScope::Artists => (
                format!("No artists found for \"{query}\""),
                "Try another artist name or press Tab to switch scope.".to_string(),
            ),
            _ => (
                format!("No results for \"{query}\""),
                "Try a different search or press Tab to switch scope.".to_string(),
            ),
        };
        return view.empty_state(search_results_empty_state(state, title, description));
    }
    let mut sections = Vec::new();
    match scope {
        SearchScope::All => {
            let top_result = top_result_for(&results, query);
            if let Some(top_result) = top_result {
                let item = match top_result {
                    TopResult::Artist(index) => search_artist_item(
                        &results.artists[index],
                        "search-top-result".to_string(),
                        true,
                    ),
                    TopResult::Album(index) => search_album_item(
                        &results.albums[index],
                        "search-top-result".to_string(),
                        true,
                    ),
                };
                sections.push(ListSection {
                    title: Some("Top Result".to_string()),
                    subtitle: None,
                    items: vec![item],
                });
            }
            let track_items: Vec<ListItem> = results
                .tracks
                .iter()
                .take(3)
                .enumerate()
                .map(|(index, track)| {
                    track_item(
                        format!("search-track-{index}"),
                        track,
                        None,
                        search_track_actions_in_context(track),
                    )
                })
                .collect();
            if let Some(section) = list_section(Some("Tracks"), None, track_items) {
                sections.push(section);
            }
            let album_items: Vec<ListItem> = results
                .albums
                .iter()
                .enumerate()
                .filter(|(index, _)| top_result != Some(TopResult::Album(*index)))
                .take(3)
                .map(|(index, album)| {
                    search_album_item(album, format!("search-album-{index}"), false)
                })
                .collect();
            if let Some(section) = list_section(Some("Albums"), None, album_items) {
                sections.push(section);
            }
            let artist_items: Vec<ListItem> = results
                .artists
                .iter()
                .enumerate()
                .filter(|(index, _)| top_result != Some(TopResult::Artist(*index)))
                .take(3)
                .map(|(index, artist)| {
                    search_artist_item(artist, format!("search-artist-{index}"), false)
                })
                .collect();
            if let Some(section) = list_section(Some("Artists"), None, artist_items) {
                sections.push(section);
            }
            let playlist_items: Vec<ListItem> = results
                .playlists
                .iter()
                .take(3)
                .enumerate()
                .map(|(index, playlist)| {
                    search_playlist_item(playlist, format!("search-playlist-{index}"))
                })
                .collect();
            if let Some(section) = list_section(Some("Playlists"), None, playlist_items) {
                sections.push(section);
            }
        }
        SearchScope::Tracks => {
            let track_items: Vec<ListItem> = results
                .tracks
                .iter()
                .enumerate()
                .map(|(index, track)| {
                    track_item(
                        format!("search-track-{index}"),
                        track,
                        None,
                        search_track_actions_in_context(track),
                    )
                })
                .collect();
            if let Some(section) = list_section(Some("Tracks"), None, track_items) {
                sections.push(section);
            }
        }
        SearchScope::Artists => {
            let artist_items: Vec<ListItem> = results
                .artists
                .iter()
                .enumerate()
                .map(|(index, artist)| {
                    search_artist_item(artist, format!("search-artist-{index}"), false)
                })
                .collect();
            if let Some(section) = list_section(Some("Artists"), None, artist_items) {
                sections.push(section);
            }
        }
        SearchScope::Albums | SearchScope::Playlists => {}
    }
    if sections.is_empty() {
        let (title, description) = match scope {
            SearchScope::Tracks => (
                format!("No tracks found for \"{query}\""),
                "Try another track name or press Tab to switch scope.".to_string(),
            ),
            SearchScope::Artists => (
                format!("No artists found for \"{query}\""),
                "Try another artist name or press Tab to switch scope.".to_string(),
            ),
            _ => (
                format!("No results for \"{query}\""),
                "Try a different search or press Tab to switch scope.".to_string(),
            ),
        };
        view = view.empty_state(search_results_empty_state(state, title, description));
    }
    for section in sections {
        view = view.section(section);
    }
    view
}

pub fn build_search_view(
    state: &LibraryState,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> View {
    if state.query.is_empty() {
        return View::List(build_search_home_view(state, playback, playing_context));
    }
    if state.search_effective_query.is_empty() {
        return View::List(build_search_prefix_prompt_view(state));
    }
    match state.search_scope {
        SearchScope::Albums => View::Grid(build_search_albums_grid(state)),
        SearchScope::Playlists => View::Grid(build_search_playlists_grid(state)),
        _ => View::List(build_search_results_list_view(state, playback)),
    }
}

fn empty_or_error_state(
    fallback_title: &str,
    fallback_description: &str,
    error: Option<&str>,
    icon: &str,
) -> EmptyState {
    match error {
        Some(error) => EmptyState {
            title: format!("Could not load {fallback_title}"),
            description: Some(error.to_string()),
            icon: Some(named_icon(icon)),
        },
        None => EmptyState {
            title: fallback_title.to_string(),
            description: Some(fallback_description.to_string()),
            icon: Some(named_icon(icon)),
        },
    }
}

fn active_first_order(item_count: usize, active_index: Option<usize>) -> Vec<usize> {
    active_index
        .into_iter()
        .chain((0..item_count).filter(|index| Some(*index) != active_index))
        .collect()
}

pub fn build_albums_view(
    page: Option<&Page<Album>>,
    error: Option<&str>,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> GridView {
    let mut view = GridView::new(VIEW_LIBRARY_ALBUMS, "Saved Albums")
        .placeholder("Filter saved albums...")
        .columns(5)
        .aspect(GridAspect::Square)
        .fit(ImageFit::Cover)
        .client_filtering(true)
        .filter(tab_filter(LibraryTab::Albums));
    let Some(page) = page.filter(|page| !page.items.is_empty()) else {
        return view.empty_state(empty_or_error_state(
            "No saved albums",
            "Save albums in Spotify and they will appear here.",
            error,
            "album",
        ));
    };
    view = view.pagination(page.has_more(), page.next_cursor());
    let active_index = page
        .items
        .iter()
        .position(|album| is_active_album(album, playback, playing_context));
    for (display_index, original_index) in active_first_order(page.items.len(), active_index)
        .into_iter()
        .enumerate()
    {
        let album = &page.items[original_index];
        let badge = if is_active_album(album, playback, playing_context) {
            playback_state_badge(playback, "Playing")
        } else {
            Accessory {
                text: Some(album.release_year()),
                tag: None,
                icon: None,
                tone: Tone::Muted,
                tooltip: Some(format!("{} - {}", album.type_label(), album.release_year())),
            }
        };
        let item = GridItem::new(
            format!("album-grid-{display_index}"),
            album.name.clone(),
            cover_icon(album.image_url.as_deref(), true),
        )
        .subtitle(album.artist_line())
        .badge(badge)
        .detail(album_detail_content(album))
        .actions(panel(album_actions(album)));
        view = view.item(item);
    }
    view
}

pub fn build_playlists_view(
    page: Option<&Page<Playlist>>,
    error: Option<&str>,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> GridView {
    let mut view = GridView::new(VIEW_LIBRARY_PLAYLISTS, "Playlists")
        .placeholder("Filter playlists...")
        .columns(5)
        .aspect(GridAspect::Square)
        .fit(ImageFit::Cover)
        .client_filtering(true)
        .filter(tab_filter(LibraryTab::Playlists));
    let Some(page) = page.filter(|page| !page.items.is_empty()) else {
        return view.empty_state(empty_or_error_state(
            "No playlists found",
            "Follow or create playlists in Spotify and they will appear here.",
            error,
            "playlist",
        ));
    };
    view = view.pagination(page.has_more(), page.next_cursor());
    let active_index = page
        .items
        .iter()
        .position(|playlist| is_active_playlist(playlist, playback, playing_context));
    for (display_index, original_index) in active_first_order(page.items.len(), active_index)
        .into_iter()
        .enumerate()
    {
        let playlist = &page.items[original_index];
        let badge = if is_active_playlist(playlist, playback, playing_context) {
            playback_state_badge(playback, "Playing")
        } else {
            Accessory {
                text: Some(format!("{} tracks", playlist.track_count)),
                tag: None,
                icon: None,
                tone: Tone::Muted,
                tooltip: Some(format!("Owned by {}", playlist.owner_line())),
            }
        };
        let item = GridItem::new(
            format!("playlist-grid-{display_index}"),
            playlist.name.clone(),
            cover_icon(playlist.image_url.as_deref(), true),
        )
        .subtitle(format!("By {}", playlist.owner_line()))
        .badge(badge)
        .detail(playlist_detail_content(playlist))
        .actions(panel(playlist_actions(playlist)));
        view = view.item(item);
    }
    view
}

pub fn build_liked_view(
    page: Option<&Page<Track>>,
    showing_detail: bool,
    error: Option<&str>,
) -> ListView {
    let mut view = ListView::new(VIEW_LIBRARY_LIKED, "Liked Songs")
        .placeholder("Filter liked songs...")
        .client_filtering(true)
        .showing_detail(showing_detail)
        .filter(tab_filter(LibraryTab::Liked));
    let Some(page) = page.filter(|page| !page.items.is_empty()) else {
        return view.empty_state(empty_or_error_state(
            "No liked songs yet",
            "Like songs in Spotify and they will appear here.",
            error,
            "heart",
        ));
    };
    view = view.pagination(page.has_more(), page.next_cursor());
    for (index, track) in page.items.iter().enumerate() {
        view = view.item(track_item(
            format!("liked-{index}"),
            track,
            None,
            search_track_actions(track, true),
        ));
    }
    view
}

pub fn build_library_view(
    state: &LibraryState,
    playback: Option<&Playback>,
    playing_context: Option<&PlayingContext>,
) -> View {
    match state.tab {
        LibraryTab::Search => build_search_view(state, playback, playing_context),
        LibraryTab::Albums => View::Grid(build_albums_view(
            state.albums.as_ref(),
            state.albums_error.as_deref(),
            playback,
            playing_context,
        )),
        LibraryTab::Playlists => View::Grid(build_playlists_view(
            state.playlists.as_ref(),
            state.playlists_error.as_deref(),
            playback,
            playing_context,
        )),
        LibraryTab::Liked => View::List(build_liked_view(
            state.liked.as_ref(),
            state.showing_detail,
            state.liked_error.as_deref(),
        )),
    }
}

pub fn build_now_playing_view(
    playback: Option<&Playback>,
    devices: &[Device],
    error: Option<&str>,
) -> DetailView {
    let Some(playback) = playback.filter(|playback| playback.item.is_some()) else {
        return build_idle_now_playing_view(devices, error);
    };
    let track = playback
        .item
        .as_ref()
        .expect("playback was checked to contain an item");
    let progress = format_progress_bar(playback.progress_ms, track.duration_ms, 20);
    let device_name = playback
        .device
        .as_ref()
        .map(|device| escape_markdown(&device.name))
        .unwrap_or_else(|| "Spotify Connect".to_string());
    let mut markdown = format!(
        "### {}\n\n**{}**",
        escape_markdown(&track.name),
        escape_markdown(&track.artist_line())
    );
    if let Some(album) = track.album_line() {
        markdown.push_str(&format!("\n\n*{}*", escape_markdown(album)));
    }
    markdown.push_str(&format!(
        "\n\n`{}` **{} / {}**\n\n{} on **{}**",
        progress,
        format_duration(playback.progress_ms),
        format_duration(track.duration_ms),
        if playback.is_playing {
            "Playing"
        } else {
            "Paused"
        },
        device_name
    ));

    let mut metadata = vec![
        MetadataItem::Label {
            title: "Artist".to_string(),
            value: track.artist_line(),
            tone: Tone::Neutral,
        },
        MetadataItem::Label {
            title: "Album".to_string(),
            value: track.album_line().unwrap_or("Single").to_string(),
            tone: Tone::Neutral,
        },
    ];
    if let Some(device) = playback.device.as_ref() {
        metadata.push(MetadataItem::Label {
            title: "Device".to_string(),
            value: format_device_rail(device),
            tone: if is_spotifast_name(&device.name) {
                Tone::Accent
            } else {
                Tone::Neutral
            },
        });
        metadata.push(MetadataItem::Label {
            title: "Volume".to_string(),
            value: device.volume_label(),
            tone: Tone::Muted,
        });
    } else {
        metadata.push(MetadataItem::Label {
            title: "Device".to_string(),
            value: "No active device".to_string(),
            tone: Tone::Warning,
        });
    }
    metadata.extend([
        MetadataItem::Label {
            title: "Shuffle".to_string(),
            value: if playback.shuffle_state { "On" } else { "Off" }.to_string(),
            tone: Tone::Muted,
        },
        MetadataItem::Label {
            title: "Repeat".to_string(),
            value: playback.repeat_label().to_string(),
            tone: Tone::Muted,
        },
        MetadataItem::Label {
            title: "Explicit".to_string(),
            value: if track.explicit { "Explicit" } else { "Clean" }.to_string(),
            tone: if track.explicit {
                Tone::Warning
            } else {
                Tone::Muted
            },
        },
        MetadataItem::Label {
            title: "Context".to_string(),
            value: playback.context_label(),
            tone: Tone::Muted,
        },
        MetadataItem::Link {
            title: "Web Player".to_string(),
            text: "Open in Spotify".to_string(),
            url: track.web_url(),
        },
    ]);

    let mut actions = vec![
        toggle_playback_action(playback),
        Action::callback("next-track", "Next Track", json!({}))
            .icon(named_icon("next"))
            .tone(Tone::Neutral),
        Action::callback("prev-track", "Previous Track", json!({}))
            .icon(named_icon("previous"))
            .tone(Tone::Neutral),
    ];
    if let Some(like) = toggle_like_action(track) {
        actions.push(like);
    }
    actions.push(switch_device_action());
    if let Some(album_id) = track.album_id.as_deref().filter(|id| !id.is_empty()) {
        actions.push(
            Action::callback(
                "open-album",
                "View Album",
                json!({
                    "id": album_id,
                    "title": track.album_line().unwrap_or("Album"),
                    "uri": format!("spotify:album:{album_id}"),
                    "image_url": track.image_url,
                }),
            )
            .icon(named_icon("album")),
        );
    }
    actions.push(
        Action::callback("refresh-now-playing", "Refresh", json!({})).icon(named_icon("refresh")),
    );
    actions.push(web_action(track.web_url()));
    if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(track.web_url()));

    DetailView::new(VIEW_NOW_PLAYING, track.name.clone())
        .image(cover_icon(track.image_url.as_deref(), true))
        .markdown(markdown)
        .metadata(metadata)
        .actions(panel(actions))
}

fn build_idle_now_playing_view(devices: &[Device], error: Option<&str>) -> DetailView {
    let mut markdown = if let Some(error) = error {
        format!(
            "## Could not load Spotify playback\n\n{}",
            escape_markdown(error)
        )
    } else {
        "## Nothing is playing right now\n\nStart playback from Spotifast / Soloist, Spotify, or choose an online Connect device below.".to_string()
    };
    if error.is_none() {
        markdown.push_str("\n\n### Online devices\n");
        if devices.is_empty() {
            markdown.push_str(
                "\nNo Spotify Connect devices are online. Open Spotifast / Soloist or Spotify, then choose Refresh.",
            );
        } else {
            for device in devices {
                markdown.push_str(&format!("\n\n- **{}**", escape_markdown(&device.name)));
                if is_spotifast_name(&device.name) {
                    markdown.push_str(" - **Spotifast / Soloist**");
                }
                let mut details = vec![device.kind_label(), device.volume_label()];
                if device.is_active {
                    details.push("Active".to_string());
                }
                if device.is_restricted {
                    details.push("Restricted".to_string());
                }
                markdown.push_str(&format!(" ({})", escape_markdown(&details.join(", "))));
            }
        }
    }

    let tags: Vec<Accessory> = devices
        .iter()
        .map(|device| Accessory {
            text: Some(device.name.clone()),
            tag: if is_spotifast_name(&device.name) {
                Some("Spotifast / Soloist".to_string())
            } else {
                None
            },
            icon: Some(named_icon(device_icon_name(&device.kind))),
            tone: if is_spotifast_name(&device.name) {
                Tone::Accent
            } else {
                Tone::Neutral
            },
            tooltip: Some(format!(
                "{} - {}{}",
                device.kind_label(),
                device.volume_label(),
                if device.is_active { " - Active" } else { "" }
            )),
        })
        .collect();

    let mut metadata = vec![MetadataItem::Label {
        title: "Playback".to_string(),
        value: "Nothing playing".to_string(),
        tone: Tone::Muted,
    }];
    if let Some(error) = error {
        metadata.push(MetadataItem::Label {
            title: "Error".to_string(),
            value: error.to_string(),
            tone: Tone::Warning,
        });
    } else {
        metadata.push(MetadataItem::TagList {
            title: "Online Connect Devices".to_string(),
            tags,
        });
    }
    metadata.push(MetadataItem::Link {
        title: "Web Player".to_string(),
        text: "Open Spotify Web Player".to_string(),
        url: "https://open.spotify.com/".to_string(),
    });

    DetailView::new(VIEW_NOW_PLAYING, "Now Playing")
        .image(cover_icon(None, true))
        .markdown(markdown)
        .metadata(metadata)
        .actions(panel(vec![
            switch_device_action(),
            Action::callback("refresh-now-playing", "Refresh", json!({}))
                .icon(named_icon("refresh")),
            web_action("https://open.spotify.com/".to_string()),
        ]))
}

pub fn build_devices_view(
    devices: &[Device],
    preferred_device: &str,
    error: Option<&str>,
) -> ListView {
    let mut view = ListView::new(VIEW_DEVICES, "Connect Devices")
        .placeholder("Filter devices...")
        .client_filtering(true)
        .root_actions(panel(vec![
            Action::callback("refresh-devices", "Refresh Devices", json!({}))
                .icon(named_icon("refresh")),
        ]));

    if devices.is_empty() {
        return view.empty_state(empty_or_error_state(
            "No Spotify Connect devices online",
            "Open Spotifast / Soloist or Spotify on a device, then choose Refresh Devices.",
            error,
            "devices",
        ));
    }

    for (index, device) in devices.iter().enumerate() {
        let mut accessories = Vec::new();
        if device.is_active {
            accessories.push(Accessory {
                text: None,
                tag: Some("Active".to_string()),
                icon: None,
                tone: Tone::Success,
                tooltip: Some("Playback is currently on this device".to_string()),
            });
        }
        let preferred = device_matches_preference(device, preferred_device);
        if preferred {
            accessories.push(Accessory {
                text: None,
                tag: Some("Preferred".to_string()),
                icon: None,
                tone: Tone::Accent,
                tooltip: Some("Matched by your Preferred Playback Device setting".to_string()),
            });
        }
        if is_spotifast_name(&device.name) {
            accessories.push(Accessory {
                text: None,
                tag: Some("Spotifast / Soloist".to_string()),
                icon: None,
                tone: Tone::Accent,
                tooltip: Some("Spotifast / Soloist Connect player".to_string()),
            });
        }
        if device.is_restricted {
            accessories.push(Accessory {
                text: None,
                tag: Some("Restricted".to_string()),
                icon: None,
                tone: Tone::Danger,
                tooltip: Some("Spotify does not allow playback control on this device".to_string()),
            });
        }
        accessories.push(Accessory {
            text: Some(device.volume_label()),
            tag: None,
            icon: None,
            tone: Tone::Muted,
            tooltip: Some("Volume".to_string()),
        });

        let mut actions = Vec::new();
        if let Some(device_id) = device.target_id() {
            actions.push(
                Action::callback(
                    "transfer-device",
                    "Transfer Playback",
                    json!({ "id": device_id, "name": device.name }),
                )
                .icon(named_icon("play"))
                .tone(Tone::Accent),
            );
        }
        actions.push(
            Action::callback(
                "set-preferred-device",
                "Set as Preferred Device",
                json!({ "name": device.name }),
            )
            .shortcut("Ctrl+Enter")
            .icon(named_icon("pin")),
        );
        actions.push(
            Action::callback("refresh-devices", "Refresh Devices", json!({}))
                .icon(named_icon("refresh")),
        );
        if let Some(device_id) = device.target_id() {
            actions.push(
                Action::copy_text("copy-device-id", "Copy Device ID", device_id, false)
                    .icon(named_icon("link")),
            );
        }

        let detail = DetailContent {
            markdown: Some(format!(
                "### {}\n\n{} - {}{}{}",
                escape_markdown(&device.name),
                escape_markdown(&device.kind_label()),
                device.volume_label(),
                if device.is_active { " - Active" } else { "" },
                if device.is_restricted {
                    " - Restricted"
                } else {
                    ""
                }
            )),
            image: Some(named_icon(device_icon_name(&device.kind))),
            metadata: vec![
                MetadataItem::Label {
                    title: "Type".to_string(),
                    value: device.kind_label(),
                    tone: Tone::Neutral,
                },
                MetadataItem::Label {
                    title: "Volume".to_string(),
                    value: device.volume_label(),
                    tone: Tone::Muted,
                },
                MetadataItem::Label {
                    title: "Status".to_string(),
                    value: if device.is_active {
                        "Active"
                    } else if device.is_restricted {
                        "Restricted"
                    } else {
                        "Available"
                    }
                    .to_string(),
                    tone: if device.is_active {
                        Tone::Success
                    } else {
                        Tone::Muted
                    },
                },
            ],
            ..DetailContent::default()
        };

        let item_id = format!("device-{index}-{}", device.target_id().unwrap_or("unknown"));
        let mut item = ListItem::new(item_id, device.name.clone())
            .subtitle(format!(
                "{} - {}",
                device.kind_label(),
                device.volume_label()
            ))
            .icon(named_icon(device_icon_name(&device.kind)))
            .detail(detail)
            .actions(panel(actions));
        for accessory in accessories {
            item = item.accessory(accessory);
        }
        view = view.item(item);
    }
    view
}

pub fn build_album_tracks_view(detail: &AlbumDetail, playback: Option<&Playback>) -> ListView {
    let album = &detail.album;
    let view_id = album_view_id(&album.id);
    let mut view = ListView::new(view_id.clone(), album.name.clone())
        .placeholder("Filter tracks...")
        .client_filtering(true)
        .showing_detail(true)
        .pagination(
            detail.next_offset.is_some(),
            detail.next_offset.map(|offset| offset.to_string()),
        );

    let album_uri = album.spotify_uri();
    let album_extra_actions = [
        play_full_album_action(album),
        album_details_action(
            &album.id,
            &album.name,
            &album_uri,
            album.image_url.as_deref(),
        ),
    ];
    let mut items = Vec::new();
    for (index, track) in detail.tracks.iter().enumerate() {
        let number = if track.track_number > 0 {
            track.track_number
        } else {
            index as u32 + 1
        };
        let mut actions = context_track_actions(track, &album_uri, index, false);
        actions.extend(album_extra_actions.iter().cloned());
        let mut item = track_item(
            format!("{view_id}-track-{index}"),
            track,
            Some(number),
            actions,
        );
        if is_active_track(track, playback) {
            item = item.accessory(playback_state_badge(playback, "Playing"));
        }
        items.push(item);
    }

    if let Some(section) = list_section(
        None,
        Some(format!(
            "{} - {} - {} tracks",
            album.artist_line(),
            album.release_year(),
            detail.tracks.len()
        )),
        items,
    ) {
        view = view.section(section);
    } else {
        view = view.empty_state(EmptyState {
            title: "No tracks in this album".to_string(),
            description: Some(
                "Spotify did not return any playable tracks for this album.".to_string(),
            ),
            icon: Some(named_icon("album")),
        });
    }

    let mut root_actions = vec![
        play_full_album_action(album),
        Action::callback(
            "album-details",
            "View Album Details",
            json!({
                "id": album.id,
                "title": album.name,
                "uri": album_uri,
                "image_url": album.image_url,
            }),
        )
        .icon(named_icon("album")),
        switch_device_action(),
        web_action(album.web_url()),
    ];
    if let Some(uri) = spotify_uri_action(album_uri) {
        root_actions.push(uri);
    }
    root_actions.push(copy_link_action(album.web_url()));
    view.root_actions(panel(root_actions))
}

pub fn build_album_detail_view(detail: &AlbumDetail) -> DetailView {
    let album = &detail.album;
    let mut markdown = format!(
        "### {}\n\n**{}**\n\n{} - {} - {} tracks",
        escape_markdown(&album.name),
        escape_markdown(&album.artist_line()),
        album.type_label(),
        escape_markdown(&album.release_year()),
        album.total_tracks
    );
    if let Some(label) = detail.label.as_deref() {
        markdown.push_str(&format!("\n\n**Label:** {}", escape_markdown(label)));
    }
    if !detail.genres.is_empty() {
        markdown.push_str(&format!(
            "\n\n**Genres:** {}",
            escape_markdown(&detail.genres.join(", "))
        ));
    }
    if !detail.tracks.is_empty() {
        markdown.push_str("\n\n#### Tracklist\n");
        for (index, track) in detail.tracks.iter().enumerate() {
            let number = if track.track_number > 0 {
                track.track_number
            } else {
                index as u32 + 1
            };
            markdown.push_str(&format!(
                "\n{}. {} - {}",
                number,
                escape_markdown(&track.name),
                track.duration_text()
            ));
        }
    }
    for copyright in &detail.copyrights {
        markdown.push_str(&format!("\n\n{}", escape_markdown(copyright)));
    }

    let mut metadata = vec![
        MetadataItem::Label {
            title: "Artist".to_string(),
            value: album.artist_line(),
            tone: Tone::Neutral,
        },
        MetadataItem::Label {
            title: "Release Date".to_string(),
            value: album.release_date.clone(),
            tone: Tone::Muted,
        },
        MetadataItem::Label {
            title: "Type".to_string(),
            value: album.type_label(),
            tone: Tone::Muted,
        },
        MetadataItem::Label {
            title: "Tracks".to_string(),
            value: album.total_tracks.to_string(),
            tone: Tone::Muted,
        },
    ];
    if let Some(label) = detail.label.as_deref() {
        metadata.push(MetadataItem::Label {
            title: "Label".to_string(),
            value: label.to_string(),
            tone: Tone::Muted,
        });
    }
    if !detail.genres.is_empty() {
        metadata.push(MetadataItem::TagList {
            title: "Genres".to_string(),
            tags: detail
                .genres
                .iter()
                .map(|genre| Accessory {
                    text: Some(genre.clone()),
                    tag: None,
                    icon: None,
                    tone: Tone::Neutral,
                    tooltip: None,
                })
                .collect(),
        });
    }
    metadata.push(MetadataItem::Link {
        title: "Web Player".to_string(),
        text: album.name.clone(),
        url: album.web_url(),
    });

    let album_uri = album.spotify_uri();
    let mut actions = vec![
        play_album_action(album),
        Action::callback(
            "open-album",
            "Open Tracklist",
            json!({
                "id": album.id,
                "title": album.name,
                "uri": album_uri,
                "image_url": album.image_url,
            }),
        )
        .icon(named_icon("album")),
        switch_device_action(),
        Action::callback(
            "refresh-album-details",
            "Refresh",
            json!({
                "id": album.id,
                "title": album.name,
                "uri": album_uri,
                "image_url": album.image_url,
            }),
        )
        .icon(named_icon("refresh")),
        web_action(album.web_url()),
    ];
    if let Some(uri) = spotify_uri_action(album_uri) {
        actions.push(uri);
    }
    actions.push(copy_link_action(album.web_url()));

    DetailView::new(album_detail_view_id(&album.id), album.name.clone())
        .image(cover_icon(album.image_url.as_deref(), true))
        .markdown(markdown)
        .metadata(metadata)
        .actions(panel(actions))
}

#[allow(clippy::too_many_arguments)]
pub fn build_playlist_view(
    playlist_id: &str,
    title: &str,
    uri: &str,
    image_url: &str,
    tracks: &[Track],
    has_more: bool,
    next_offset: Option<usize>,
    playback: Option<&Playback>,
) -> ListView {
    let view_id = playlist_view_id(playlist_id);
    let playlist_uri = if uri.trim().is_empty() {
        format!("spotify:playlist:{playlist_id}")
    } else {
        uri.to_string()
    };
    let web_url = uri_to_web(&playlist_uri)
        .unwrap_or_else(|| format!("https://open.spotify.com/playlist/{playlist_id}"));
    let playlist_title = display_title(title, "Playlist");
    let mut view = ListView::new(view_id.clone(), playlist_title.clone())
        .placeholder("Filter loaded playlist tracks...")
        .client_filtering(true)
        .showing_detail(true)
        .pagination(has_more, next_offset.map(|offset| offset.to_string()));

    let play_payload = json!({
        "id": playlist_id,
        "title": playlist_title,
        "uri": playlist_uri,
        "image_url": image_url,
    });
    let play_full_action =
        Action::callback("play-playlist", "Play Full Playlist", play_payload.clone())
            .icon(named_icon("play"))
            .tone(Tone::Accent);

    let mut items = Vec::new();
    for (index, track) in tracks.iter().enumerate() {
        let slot = track.playlist_position.unwrap_or(index);
        let mut actions = context_track_actions(track, &playlist_uri, slot, true);
        actions.push(play_full_action.clone());
        let mut item = track_item(
            format!("{view_id}-track-{index}"),
            track,
            Some(index as u32 + 1),
            actions,
        );
        if is_active_track(track, playback) {
            item = item.accessory(playback_state_badge(playback, "Playing"));
        }
        items.push(item);
    }
    if let Some(section) = list_section(None, Some(format!("{} tracks", tracks.len())), items) {
        view = view.section(section);
    } else {
        view = view.empty_state(EmptyState {
            title: "This playlist is empty".to_string(),
            description: Some("Add tracks to this playlist in Spotify, then refresh.".to_string()),
            icon: Some(named_icon("playlist")),
        });
    }

    let mut root_actions = vec![
        play_full_action,
        switch_device_action(),
        web_action(web_url.clone()),
    ];
    if let Some(action) = spotify_uri_action(playlist_uri) {
        root_actions.push(action);
    }
    root_actions.push(copy_link_action(web_url));
    view.root_actions(panel(root_actions))
}

pub fn build_artist_view(artist: &Artist, top_tracks: &[Track], albums: &[Album]) -> ListView {
    let view_id = artist_view_id(&artist.id);
    let mut view = ListView::new(view_id.clone(), artist.name.clone())
        .placeholder("Filter top tracks and albums...")
        .client_filtering(true)
        .showing_detail(true);
    let artist_uri = artist.spotify_uri();
    let mut sections = Vec::new();

    let mut track_items = Vec::new();
    for (index, track) in top_tracks.iter().enumerate() {
        track_items.push(track_item(
            format!("{view_id}-track-{index}"),
            track,
            Some(index as u32 + 1),
            single_track_actions(track, false),
        ));
    }
    if let Some(section) = list_section(
        Some("Top Tracks"),
        Some(format!("Popular tracks by {}", artist.name)),
        track_items,
    ) {
        sections.push(section);
    }

    let album_items: Vec<ListItem> = albums
        .iter()
        .enumerate()
        .map(|(index, album)| {
            ListItem::new(format!("{view_id}-album-{index}"), album.name.clone())
                .subtitle(format!("{} - {}", album.type_label(), album.release_year()))
                .icon(cover_icon(album.image_url.as_deref(), true))
                .detail(album_detail_content(album))
                .actions(panel(album_actions(album)))
                .accessory(Accessory {
                    text: Some(album.artist_line()),
                    tag: None,
                    icon: None,
                    tone: Tone::Neutral,
                    tooltip: Some("Artist".to_string()),
                })
        })
        .collect();
    if let Some(section) = list_section(Some("Albums"), None, album_items) {
        sections.push(section);
    }

    if sections.is_empty() {
        view = view.empty_state(EmptyState {
            title: "No top tracks or albums found".to_string(),
            description: Some(
                "Spotify did not return top tracks or albums for this artist.".to_string(),
            ),
            icon: Some(named_icon("artist")),
        });
    }
    for section in sections {
        view = view.section(section);
    }

    let mut root_actions = vec![
        switch_device_action(),
        Action::callback(
            "refresh-artist",
            "Refresh Artist",
            json!({
                "id": artist.id,
                "title": artist.name,
                "uri": artist_uri,
                "image_url": artist.image_url,
            }),
        )
        .icon(named_icon("refresh")),
        web_action(artist.web_url()),
    ];
    if let Some(action) = spotify_uri_action(artist_uri) {
        root_actions.push(action);
    }
    root_actions.push(copy_link_action(artist.web_url()));
    view.root_actions(panel(root_actions))
}

pub fn build_track_detail_view(track: &Track) -> DetailView {
    let mut actions = vec![
        play_track_action(track, None, None),
        queue_track_action(track),
    ];
    if let Some(like) = toggle_like_action(track) {
        actions.push(like);
    }
    if let Some(album_id) = track.album_id.as_deref().filter(|id| !id.is_empty()) {
        actions.push(open_album_action(
            album_id,
            track.album_line().unwrap_or("Album"),
            &format!("spotify:album:{album_id}"),
            track.image_url.as_deref(),
        ));
    }
    actions.push(switch_device_action());
    actions.push(web_action(track.web_url()));
    if let Some(uri) = spotify_uri_action(track.spotify_uri()) {
        actions.push(uri);
    }
    actions.push(copy_link_action(track.web_url()));

    DetailView::new(track_view_id(track), track.name.clone())
        .image(cover_icon(track.image_url.as_deref(), true))
        .markdown(track_markdown(track))
        .metadata(vec![
            MetadataItem::Label {
                title: "Artist".to_string(),
                value: track.artist_line(),
                tone: Tone::Neutral,
            },
            MetadataItem::Label {
                title: "Album".to_string(),
                value: track
                    .album_line()
                    .unwrap_or(if track.is_episode {
                        "Podcast"
                    } else {
                        "Single"
                    })
                    .to_string(),
                tone: Tone::Neutral,
            },
            MetadataItem::Label {
                title: "Duration".to_string(),
                value: track.duration_text(),
                tone: Tone::Muted,
            },
            MetadataItem::Label {
                title: "Explicit".to_string(),
                value: if track.explicit { "Explicit" } else { "Clean" }.to_string(),
                tone: if track.explicit {
                    Tone::Warning
                } else {
                    Tone::Muted
                },
            },
            MetadataItem::Link {
                title: "Web Player".to_string(),
                text: "Open in Spotify".to_string(),
                url: track.web_url(),
            },
        ])
        .actions(panel(actions))
}
