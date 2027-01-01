use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use runecall_plugin_sdk::proto::rpc::{
    CacheDeleteParams, CacheGetParams, CacheSetParams, ClipboardCopyParams, ERR_HOST_SERVICE,
    ERR_METHOD_NOT_FOUND, HttpFetchParams, IndexEntry, IndexReplaceParams, OAuthDeleteParams,
    OAuthTokenParams, OpenUriParams, RpcError, RpcId, RpcMessage, RpcRequest, SecretsGetParams,
    SecretsSetParams, decode_line, encode_line, methods,
};
use runecall_plugin_sdk::{SdkError, run_io};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::*;
use crate::api::{CACHE_KEYS, CACHE_LIKED, CACHE_TTL_SECS};
use crate::views::{
    SETUP_DASHBOARD_URL, SETUP_REDIRECT_URI, SearchScope, VIEW_LIBRARY_ALBUMS, VIEW_LIBRARY_LIKED,
    VIEW_LIBRARY_PLAYLISTS, VIEW_LIBRARY_SEARCH, VIEW_SETUP_CREATE_APP, VIEW_SETUP_REDIRECT_URI,
};

const TEST_CLIENT_ID: &str = "0123456789abcdef0123456789abcdef";

#[derive(Default)]
struct ChannelState {
    data: VecDeque<u8>,
    closed: bool,
}

struct Channel {
    state: Arc<Mutex<ChannelState>>,
    ready: Arc<Condvar>,
}

impl Channel {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ChannelState::default())),
            ready: Arc::new(Condvar::new()),
        }
    }

    fn push(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.data.extend(bytes);
        self.ready.notify_all();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        self.ready.notify_all();
    }

    fn reader(&self) -> ChannelReader {
        ChannelReader {
            channel: self.clone(),
        }
    }

    fn writer(&self) -> ChannelWriter {
        ChannelWriter {
            channel: self.clone(),
        }
    }
}

impl Clone for Channel {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            ready: Arc::clone(&self.ready),
        }
    }
}

struct ChannelReader {
    channel: Channel,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.channel.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if !state.data.is_empty() {
                break;
            }
            if state.closed {
                return Ok(0);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "channel read timed out",
                ));
            }
            let (guard, _) = self
                .channel
                .ready
                .wait_timeout(state, deadline - now)
                .unwrap();
            state = guard;
        }
        let count = state.data.len().min(buf.len());
        for slot in buf.iter_mut().take(count) {
            *slot = state.data.pop_front().expect("queue is non-empty");
        }
        Ok(count)
    }
}

struct ChannelWriter {
    channel: Channel,
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.channel.push(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct FakeHttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

struct FakeHost {
    secrets: BTreeMap<String, String>,
    secret_sets: Vec<SecretsSetParams>,
    token: Option<String>,
    refreshed_token: String,
    fail_oauth_authorize: bool,
    fail_oauth_delete: bool,
    oauth_token_error: Option<String>,
    oauth_authorize_calls: Vec<OAuthAuthorizeParams>,
    oauth_token_calls: Vec<OAuthTokenParams>,
    oauth_deleted: Vec<String>,
    http_responses: BTreeMap<String, VecDeque<FakeHttpResponse>>,
    http_requests: Vec<HttpFetchParams>,
    cache: BTreeMap<String, String>,
    cache_writes: Vec<CacheSetParams>,
    cache_deletes: Vec<String>,
    index_entries: Vec<Vec<IndexEntry>>,
    index_replace_calls: usize,
    opened_uris: Vec<String>,
    clipboard: Vec<String>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            secrets: BTreeMap::new(),
            secret_sets: Vec::new(),
            token: None,
            refreshed_token: "refreshed-token".to_string(),
            fail_oauth_authorize: false,
            fail_oauth_delete: false,
            oauth_token_error: None,
            oauth_authorize_calls: Vec::new(),
            oauth_token_calls: Vec::new(),
            oauth_deleted: Vec::new(),
            http_responses: BTreeMap::new(),
            http_requests: Vec::new(),
            cache: BTreeMap::new(),
            cache_writes: Vec::new(),
            cache_deletes: Vec::new(),
            index_entries: Vec::new(),
            index_replace_calls: 0,
            opened_uris: Vec::new(),
            clipboard: Vec::new(),
        }
    }
}

fn http_key(method: &str, url: &str) -> String {
    format!("{} {url}", method.to_ascii_uppercase())
}

fn spotify_url(path: &str) -> String {
    format!("https://api.spotify.com{path}")
}

impl FakeHost {
    fn seed_connected(&mut self) {
        self.secrets
            .insert("client_id".to_string(), "client-123".to_string());
        self.token = Some("access-token".to_string());
    }

    fn set_http(
        &mut self,
        method: &str,
        url: &str,
        status: u16,
        headers: BTreeMap<String, String>,
        body: String,
    ) {
        let queue = self
            .http_responses
            .entry(http_key(method, url))
            .or_default();
        queue.clear();
        queue.push_back(FakeHttpResponse {
            status,
            headers,
            body,
        });
    }

    fn push_http(
        &mut self,
        method: &str,
        url: &str,
        status: u16,
        headers: BTreeMap<String, String>,
        body: String,
    ) {
        self.http_responses
            .entry(http_key(method, url))
            .or_default()
            .push_back(FakeHttpResponse {
                status,
                headers,
                body,
            });
    }

    fn respond_json_path(&mut self, method: &str, path: &str, value: Value) {
        let url = spotify_url(path);
        self.set_http(method, &url, 200, BTreeMap::new(), value.to_string());
    }

    fn respond_status_path(&mut self, method: &str, path: &str, status: u16) {
        let url = spotify_url(path);
        self.set_http(method, &url, status, BTreeMap::new(), String::new());
    }

    fn respond_error_path(
        &mut self,
        method: &str,
        path: &str,
        status: u16,
        reason: &str,
        message: &str,
    ) {
        let url = spotify_url(path);
        let body = json!({
            "error": { "status": status, "message": message, "reason": reason }
        })
        .to_string();
        self.set_http(method, &url, status, BTreeMap::new(), body);
    }

    fn seed_home(&mut self, playing: bool) {
        self.respond_json_path("GET", "/v1/me/player", playback_value(playing));
        self.respond_json_path(
            "GET",
            "/v1/me/player/recently-played?limit=10",
            json!({
                "items": [
                    { "track": track_1() },
                    { "track": track_2() }
                ]
            }),
        );
        self.respond_json_path(
            "GET",
            "/v1/me/top/tracks?limit=10&time_range=medium_term",
            json!({ "items": [track_3(), track_1()] }),
        );
    }

    fn token_value(&self) -> Value {
        match self.token.as_deref() {
            Some(token) => json!({
                "access_token": token,
                "expires_at_unix": 4_102_444_800_i64,
                "scope": SCOPES.join(" "),
                "token_type": "Bearer"
            }),
            None => Value::Null,
        }
    }

    fn serve_request(&mut self, request: &RpcRequest) -> RpcMessage {
        match self.handle_request(request) {
            Ok(result) => RpcMessage::result(request.id.clone(), result),
            Err(error) => RpcMessage::error(request.id.clone(), error),
        }
    }

    fn handle_request(&mut self, request: &RpcRequest) -> Result<Value, RpcError> {
        match request.method.as_str() {
            methods::HOST_OAUTH_AUTHORIZE => {
                let params: OAuthAuthorizeParams = parse_host_params(request)?;
                self.oauth_authorize_calls.push(params);
                if self.fail_oauth_authorize {
                    return Err(RpcError::new(ERR_HOST_SERVICE, "authorization cancelled"));
                }
                self.token = Some("access-token".to_string());
                Ok(json!({
                    "access_token": "access-token",
                    "expires_at_unix": 4_102_444_800_i64,
                    "scope": SCOPES.join(" "),
                    "token_type": "Bearer"
                }))
            }
            methods::HOST_OAUTH_TOKEN => {
                let params: OAuthTokenParams = parse_host_params(request)?;
                self.oauth_token_calls.push(params.clone());
                if let Some(message) = self.oauth_token_error.clone() {
                    return Err(RpcError::new(ERR_HOST_SERVICE, message));
                }
                if params.force_refresh && self.token.is_some() {
                    self.token = Some(self.refreshed_token.clone());
                }
                Ok(self.token_value())
            }
            methods::HOST_OAUTH_DELETE => {
                let params: OAuthDeleteParams = parse_host_params(request)?;
                if self.fail_oauth_delete {
                    return Err(RpcError::new(
                        ERR_HOST_SERVICE,
                        "secure store is temporarily unavailable",
                    ));
                }
                self.oauth_deleted.push(params.provider);
                self.token = None;
                Ok(json!({ "ok": true }))
            }
            methods::HOST_SECRETS_GET => {
                let params: SecretsGetParams = parse_host_params(request)?;
                Ok(json!({ "value": self.secrets.get(&params.key).cloned() }))
            }
            methods::HOST_SECRETS_SET => {
                let params: SecretsSetParams = parse_host_params(request)?;
                self.secrets
                    .insert(params.key.clone(), params.value.clone());
                self.secret_sets.push(params);
                Ok(json!({ "ok": true }))
            }
            methods::HOST_HTTP_FETCH => {
                let params: HttpFetchParams = parse_host_params(request)?;
                let key = http_key(&params.method, &params.url);
                self.http_requests.push(params);
                let Some(queue) = self.http_responses.get_mut(&key) else {
                    return Err(RpcError::new(
                        ERR_HOST_SERVICE,
                        format!("unexpected HTTP request: {key}"),
                    ));
                };
                let response = if queue.len() > 1 {
                    queue.pop_front()
                } else {
                    queue.front().cloned()
                };
                match response {
                    Some(response) => Ok(json!({
                        "status": response.status,
                        "headers": response.headers,
                        "body": response.body
                    })),
                    None => Err(RpcError::new(
                        ERR_HOST_SERVICE,
                        format!("no fake HTTP response for {key}"),
                    )),
                }
            }
            methods::HOST_CACHE_GET => {
                let params: CacheGetParams = parse_host_params(request)?;
                Ok(json!({ "value": self.cache.get(&params.key).cloned() }))
            }
            methods::HOST_CACHE_SET => {
                let params: CacheSetParams = parse_host_params(request)?;
                self.cache.insert(params.key.clone(), params.value.clone());
                self.cache_writes.push(params);
                Ok(json!({ "ok": true }))
            }
            methods::HOST_CACHE_DELETE => {
                let params: CacheDeleteParams = parse_host_params(request)?;
                self.cache_deletes.push(params.key.clone());
                self.cache.remove(&params.key);
                Ok(json!({ "ok": true }))
            }
            methods::HOST_INDEX_REPLACE => {
                let params: IndexReplaceParams = parse_host_params(request)?;
                self.index_replace_calls += 1;
                let count = params.entries.len();
                self.index_entries.push(params.entries);
                Ok(json!({ "count": count }))
            }
            methods::HOST_OPEN_URI => {
                let params: OpenUriParams = parse_host_params(request)?;
                self.opened_uris.push(params.uri);
                Ok(json!({ "ok": true }))
            }
            methods::HOST_CLIPBOARD_COPY => {
                let params: ClipboardCopyParams = parse_host_params(request)?;
                self.clipboard.push(params.text);
                Ok(json!({ "ok": true }))
            }
            methods::HOST_HUD_SHOW => Ok(json!({ "ok": true })),
            other => Err(RpcError::new(
                ERR_METHOD_NOT_FOUND,
                format!("unexpected host method in test: {other}"),
            )),
        }
    }
}

fn parse_host_params<T: DeserializeOwned>(request: &RpcRequest) -> Result<T, RpcError> {
    serde_json::from_value(request.params.clone()).map_err(|error| {
        RpcError::new(
            ERR_INVALID_PARAMS,
            format!("bad test host params for {}: {error}", request.method),
        )
    })
}

type PluginThread = JoinHandle<(SpotifyPlugin, Result<(), SdkError>)>;

struct Harness {
    host_writer: ChannelWriter,
    plugin_reader: BufReader<ChannelReader>,
    to_plugin: Channel,
    fake: FakeHost,
    next_id: i64,
    handle: PluginThread,
    notifications: Vec<(String, Value)>,
}

impl Harness {
    fn spawn(fake: FakeHost) -> Self {
        let to_plugin = Channel::new();
        let from_plugin = Channel::new();
        let plugin_reader = BufReader::new(to_plugin.reader());
        let plugin_writer = from_plugin.writer();
        let host_writer = to_plugin.writer();
        let handle = thread::spawn(move || {
            let mut plugin = SpotifyPlugin::default();
            let result = run_io(&mut plugin, plugin_reader, plugin_writer);
            (plugin, result)
        });
        Self {
            host_writer,
            plugin_reader: BufReader::new(from_plugin.reader()),
            to_plugin,
            fake,
            next_id: 0,
            handle,
            notifications: Vec::new(),
        }
    }

    fn write_message(&mut self, message: &RpcMessage) {
        let line = encode_line(message).expect("encode test message");
        self.host_writer
            .write_all(line.as_bytes())
            .expect("write test message");
        self.host_writer.flush().expect("flush test message");
    }

    fn read_message(&mut self) -> RpcMessage {
        let mut line = String::new();
        let count = self
            .plugin_reader
            .read_line(&mut line)
            .expect("read plugin line");
        assert!(count > 0, "unexpected EOF from plugin");
        decode_line(&line).expect("decode plugin line")
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = self.next_id;
        self.write_message(&RpcMessage::request(id, method, params));
        loop {
            match self.read_message() {
                RpcMessage::Response(response) if response.id == RpcId::Int(id) => {
                    if let Some(error) = response.error {
                        return Err(error);
                    }
                    return Ok(response.result.unwrap_or(Value::Null));
                }
                RpcMessage::Response(response) => {
                    panic!("unexpected response id {}", response.id);
                }
                RpcMessage::Request(request) => {
                    let reply = self.fake.serve_request(&request);
                    self.write_message(&reply);
                }
                RpcMessage::Notification(notification) => {
                    self.notifications
                        .push((notification.method, notification.params));
                }
            }
        }
    }

    fn call_ok(&mut self, method: &str, params: Value) -> Value {
        self.call(method, params)
            .unwrap_or_else(|error| panic!("{method} failed: {error}"))
    }

    fn initialize(&mut self) -> InitializeResult {
        self.initialize_with(json!({}))
    }

    fn initialize_with(&mut self, preferences: Value) -> InitializeResult {
        let value = self.call_ok(
            methods::INITIALIZE,
            json!({
                "protocol_version": PROTOCOL_VERSION,
                "host_version": "0.12.0",
                "platform": "windows",
                "capabilities": [
                    "list", "grid", "detail", "form", "action_panel", "http_fetch", "oauth_pkce",
                    "secrets", "cache", "index_sync", "hud", "clipboard", "open_uri",
                    "client_filtering", "load_more", "confirm_action"
                ],
                "preferences": preferences,
                "plugin_dir": "C:/dev/runecall-spotify",
                "cache_dir": "C:/cache/spotify"
            }),
        );
        serde_json::from_value(value).expect("initialize result")
    }

    fn decoded_frame(value: Value) -> RenderFrame {
        serde_json::from_value(value).expect("render frame")
    }

    fn rendered(&self) -> Vec<RenderFrame> {
        self.notifications
            .iter()
            .filter(|(method, _)| method == methods::UI_RENDER)
            .map(|(_, params)| Self::decoded_frame(params.clone()))
            .collect()
    }

    fn clear_captures(&mut self) {
        self.notifications.clear();
        self.fake.http_requests.clear();
    }

    fn open(&mut self, command_id: &str, query: &str, arguments: Value) -> RenderFrame {
        let value = self.call_ok(
            methods::COMMAND_OPEN,
            json!({
                "command_id": command_id,
                "query": query,
                "arguments": arguments
            }),
        );
        Self::decoded_frame(value)
    }

    fn action(
        &mut self,
        command_id: &str,
        view_id: &str,
        item_id: &str,
        action_id: &str,
        payload: Value,
    ) -> RenderFrame {
        let value = self.call_ok(
            methods::EVENT_ACTION_INVOKED,
            json!({
                "command_id": command_id,
                "view_id": view_id,
                "item_id": item_id,
                "action_id": action_id,
                "payload": payload
            }),
        );
        Self::decoded_frame(value)
    }

    fn search_changed(
        &mut self,
        command_id: &str,
        view_id: &str,
        query: &str,
        filter_id: Option<&str>,
    ) -> RenderFrame {
        let value = self.call_ok(
            methods::EVENT_SEARCH_CHANGED,
            json!({
                "command_id": command_id,
                "view_id": view_id,
                "query": query,
                "filter_id": filter_id
            }),
        );
        Self::decoded_frame(value)
    }

    fn load_more(&mut self, command_id: &str, view_id: &str, cursor: Option<&str>) -> RenderFrame {
        let value = self.call_ok(
            methods::EVENT_LOAD_MORE,
            json!({
                "command_id": command_id,
                "view_id": view_id,
                "cursor": cursor
            }),
        );
        Self::decoded_frame(value)
    }

    fn form_submitted(&mut self, command_id: &str, view_id: &str, values: Value) -> RenderFrame {
        let value = self.call_ok(
            methods::EVENT_FORM_SUBMITTED,
            json!({
                "command_id": command_id,
                "view_id": view_id,
                "values": values
            }),
        );
        Self::decoded_frame(value)
    }

    fn nav_popped(
        &mut self,
        command_id: &str,
        popped_view_id: &str,
        active_view_id: &str,
    ) -> Option<RenderFrame> {
        let value = self.call_ok(
            methods::EVENT_NAV_POPPED,
            json!({
                "command_id": command_id,
                "popped_view_id": popped_view_id,
                "active_view_id": active_view_id
            }),
        );
        serde_json::from_value::<Option<RenderFrame>>(value).expect("nav_popped result")
    }

    fn reopened(&mut self, command_id: &str, active_view_id: &str) -> Option<RenderFrame> {
        let value = self.call_ok(
            methods::EVENT_REOPENED,
            json!({
                "command_id": command_id,
                "active_view_id": active_view_id
            }),
        );
        serde_json::from_value::<Option<RenderFrame>>(value).expect("reopened result")
    }

    fn no_view(&mut self, command_id: &str) -> CommandOutcome {
        let value = self.call_ok(
            methods::COMMAND_NO_VIEW,
            json!({ "command_id": command_id, "arguments": null }),
        );
        serde_json::from_value(value).expect("command outcome")
    }

    fn index_sync(&mut self, command_id: &str) -> IndexSyncResult {
        let value = self.call_ok(
            methods::COMMAND_INDEX_SYNC,
            json!({ "command_id": command_id }),
        );
        serde_json::from_value(value).expect("index sync result")
    }

    fn shutdown(&mut self) {
        self.call_ok(methods::SHUTDOWN, Value::Null);
    }

    fn finish(self) -> (SpotifyPlugin, Result<(), SdkError>, FakeHost) {
        let Harness {
            to_plugin,
            fake,
            handle,
            ..
        } = self;
        to_plugin.close();
        let (plugin, result) = handle.join().expect("plugin thread panicked");
        (plugin, result, fake)
    }
}

fn initialized(fake: FakeHost) -> Harness {
    let mut harness = Harness::spawn(fake);
    harness.initialize();
    harness
}

fn expect_list(frame: &RenderFrame) -> &ListView {
    match frame.view.as_ref() {
        Some(View::List(view)) => view,
        other => panic!("expected list view, got {other:?}"),
    }
}

fn expect_grid(frame: &RenderFrame) -> &GridView {
    match frame.view.as_ref() {
        Some(View::Grid(view)) => view,
        other => panic!("expected grid view, got {other:?}"),
    }
}

fn expect_detail(frame: &RenderFrame) -> &DetailView {
    match frame.view.as_ref() {
        Some(View::Detail(view)) => view,
        other => panic!("expected detail view, got {other:?}"),
    }
}

fn expect_form(frame: &RenderFrame) -> &FormView {
    match frame.view.as_ref() {
        Some(View::Form(view)) => view,
        other => panic!("expected form view, got {other:?}"),
    }
}

fn section_titles(list: &ListView) -> Vec<&str> {
    list.sections
        .iter()
        .filter_map(|section| section.title.as_deref())
        .collect()
}

fn item_actions(item: &ListItem) -> Vec<&Action> {
    item.actions
        .as_ref()
        .map(|panel| {
            panel
                .sections
                .iter()
                .flat_map(|section| section.actions.iter())
                .collect()
        })
        .unwrap_or_default()
}

fn panel_actions(panel: &ActionPanel) -> Vec<&Action> {
    panel
        .sections
        .iter()
        .flat_map(|section| section.actions.iter())
        .collect()
}

fn action_by_id<'a>(actions: &'a [&'a Action], id: &str) -> &'a Action {
    actions
        .iter()
        .copied()
        .find(|action| action.id == id)
        .unwrap_or_else(|| panic!("missing action {id}"))
}

fn find_list_item<'a>(list: &'a ListView, item_id: &str) -> &'a ListItem {
    list.sections
        .iter()
        .flat_map(|section| section.items.iter())
        .find(|item| item.id == item_id)
        .unwrap_or_else(|| panic!("missing list item {item_id}"))
}

fn callback_payload(action: &Action) -> Value {
    match &action.kind {
        ActionKind::Callback { payload } => payload.clone(),
        other => panic!("expected callback action, got {other:?}"),
    }
}

fn accessory_has_tag(accessories: &[Accessory], tag: &str) -> bool {
    accessories
        .iter()
        .any(|accessory| accessory.tag.as_deref() == Some(tag))
}

fn accessory_has_text(accessories: &[Accessory], text: &str) -> bool {
    accessories
        .iter()
        .any(|accessory| accessory.text.as_deref() == Some(text))
}

fn accessory_with_text<'a>(accessories: &'a [Accessory], text: &str) -> Option<&'a Accessory> {
    accessories
        .iter()
        .find(|accessory| accessory.text.as_deref() == Some(text))
}

fn request_pairs(fake: &FakeHost) -> Vec<(String, String)> {
    fake.http_requests
        .iter()
        .map(|request| (request.method.clone(), request.url.clone()))
        .collect()
}

fn json_body(request: &HttpFetchParams) -> Value {
    serde_json::from_str(request.body.as_deref().expect("request body")).expect("JSON request body")
}

fn image(url: &str, width: u32, height: u32) -> Value {
    json!({ "url": url, "width": width, "height": height })
}

fn track_1() -> Value {
    json!({
        "id": "track-1",
        "name": "Midnight City",
        "uri": "spotify:track:track-1",
        "duration_ms": 234000,
        "explicit": false,
        "track_number": 1,
        "artists": [{ "name": "M83" }],
        "album": {
            "id": "album-1",
            "name": "Hurry Up, We're Dreaming",
            "images": [image("https://i.scdn.co/image/track-1.jpg", 640, 640)]
        },
        "external_urls": { "spotify": "https://open.spotify.com/track/track-1" }
    })
}

fn track_2() -> Value {
    json!({
        "id": "track-2",
        "name": "Outro",
        "uri": "spotify:track:track-2",
        "duration_ms": 256000,
        "explicit": false,
        "track_number": 2,
        "artists": [{ "name": "M83" }],
        "album": {
            "id": "album-1",
            "name": "Hurry Up, We're Dreaming",
            "images": [image("https://i.scdn.co/image/track-1.jpg", 640, 640)]
        },
        "external_urls": { "spotify": "https://open.spotify.com/track/track-2" }
    })
}

fn track_3() -> Value {
    json!({
        "id": "track-3",
        "name": "Instant Crush",
        "uri": "spotify:track:track-3",
        "duration_ms": 337000,
        "explicit": true,
        "track_number": 1,
        "artists": [{ "name": "Daft Punk" }],
        "album": {
            "id": "album-2",
            "name": "Random Access Memories",
            "images": [image("https://i.scdn.co/image/track-3.jpg", 640, 640)]
        },
        "external_urls": { "spotify": "https://open.spotify.com/track/track-3" }
    })
}

fn other_artist_track() -> Value {
    let mut track = track_1();
    track["id"] = json!("track-other");
    track["name"] = json!("Not Daft Punk");
    track["uri"] = json!("spotify:track:track-other");
    track["artists"] = json!([{ "name": "Other Artist" }]);
    track
}

fn album_1() -> Value {
    json!({
        "id": "album-1",
        "name": "Hurry Up, We're Dreaming",
        "uri": "spotify:album:album-1",
        "album_type": "album",
        "total_tracks": 2,
        "release_date": "2011-10-18",
        "images": [image("https://i.scdn.co/image/album-1.jpg", 640, 640)],
        "artists": [{ "name": "M83" }],
        "external_urls": { "spotify": "https://open.spotify.com/album/album-1" }
    })
}

fn album_2() -> Value {
    json!({
        "id": "album-2",
        "name": "Random Access Memories",
        "uri": "spotify:album:album-2",
        "album_type": "album",
        "total_tracks": 2,
        "release_date": "2013-05-17",
        "images": [image("https://i.scdn.co/image/album-2.jpg", 640, 640)],
        "artists": [{ "name": "Daft Punk" }],
        "external_urls": { "spotify": "https://open.spotify.com/album/album-2" }
    })
}

fn playlist_1() -> Value {
    json!({
        "id": "playlist-1",
        "name": "Focus Flow",
        "uri": "spotify:playlist:playlist-1",
        "owner": { "display_name": "Runecall" },
        "images": [image("https://i.scdn.co/image/playlist-1.jpg", 300, 300)],
        "tracks": { "total": 2 },
        "external_urls": { "spotify": "https://open.spotify.com/playlist/playlist-1" }
    })
}

fn playlist_2() -> Value {
    json!({
        "id": "playlist-2",
        "name": "Night Drive",
        "uri": "spotify:playlist:playlist-2",
        "owner": { "display_name": "Runecall" },
        "images": [image("https://i.scdn.co/image/playlist-2.jpg", 300, 300)],
        "tracks": { "total": 5 }
    })
}

fn artist_1() -> Value {
    json!({
        "id": "artist-1",
        "name": "Daft Punk",
        "uri": "spotify:artist:artist-1",
        "images": [image("https://i.scdn.co/image/artist-1.jpg", 640, 640)],
        "genres": ["electronic", "french house"],
        "followers": { "total": 5_000_000 },
        "external_urls": { "spotify": "https://open.spotify.com/artist/artist-1" }
    })
}

fn album_detail(album: Value, tracks: Vec<Value>) -> Value {
    let mut value = album;
    let track_count = tracks.len();
    value["tracks"] = json!({
        "items": tracks,
        "total": track_count,
        "next": null
    });
    value["label"] = json!("Mute");
    value["genres"] = json!(["electronic"]);
    value["copyrights"] = json!([{ "text": "2011 M83" }]);
    value
}

fn soloist_device(active: bool) -> Value {
    json!({
        "id": "soloist-id",
        "is_active": active,
        "is_restricted": false,
        "name": "Spotifast (Soloist)",
        "type": "Computer",
        "volume_percent": 65
    })
}

fn phone_device(active: bool) -> Value {
    json!({
        "id": "phone-id",
        "is_active": active,
        "is_restricted": false,
        "name": "Pixel 9",
        "type": "Smartphone",
        "volume_percent": 42
    })
}

fn devices_body(devices: Vec<Value>) -> Value {
    json!({ "devices": devices })
}

fn playback_value(playing: bool) -> Value {
    json!({
        "is_playing": playing,
        "progress_ms": 102000,
        "shuffle_state": false,
        "repeat_state": "off",
        "device": soloist_device(true),
        "context": { "type": "playlist" },
        "item": track_1()
    })
}

fn playback_with_context(playing: bool, context_type: &str, context_uri: &str) -> Value {
    let mut playback = playback_value(playing);
    playback["context"] = json!({ "type": context_type, "uri": context_uri });
    playback
}

fn seed_context_cache(
    fake: &mut FakeHost,
    context_uri: &str,
    context_type: &str,
    tracks: Vec<Track>,
    total: usize,
) {
    let entry = crate::model::CachedContextTracks::from_page(
        context_uri,
        context_type,
        &Page {
            items: tracks,
            next_offset: None,
            total,
        },
    );
    let mut cache = crate::model::ContextTrackCache::default();
    cache.entries.insert(entry.context_uri.clone(), entry);
    fake.cache.insert(
        api::CACHE_CONTEXT_TRACKS.to_string(),
        serde_json::to_string(&cache).unwrap(),
    );
}

fn respond_home_lists(fake: &mut FakeHost, recent: Vec<Value>, top: Vec<Value>) {
    let recent_items: Vec<Value> = recent
        .into_iter()
        .map(|track| json!({ "track": track }))
        .collect();
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": recent_items }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": top }),
    );
}

fn search_results_fixture() -> Value {
    let tracks: Vec<Value> = ["Track One", "Track Two", "Track Three", "Track Four"]
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut track = track_1();
            track["id"] = json!(format!("search-track-{index}"));
            track["name"] = json!(name);
            track["uri"] = json!(format!("spotify:track:search-track-{index}"));
            track
        })
        .collect();
    let albums: Vec<Value> = ["First Album", "Blue Album", "Third Album", "Fourth Album"]
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let mut album = album_1();
            album["id"] = json!(format!("search-album-{index}"));
            album["name"] = json!(name);
            album["uri"] = json!(format!("spotify:album:search-album-{index}"));
            album
        })
        .collect();
    let artists: Vec<Value> = [
        "Opening Act",
        "Hail The Sun",
        "Hail The Sun Tribute",
        "Fourth Artist",
    ]
    .iter()
    .enumerate()
    .map(|(index, name)| {
        let mut artist = artist_1();
        artist["id"] = json!(format!("search-artist-{index}"));
        artist["name"] = json!(name);
        artist["uri"] = json!(format!("spotify:artist:search-artist-{index}"));
        artist
    })
    .collect();
    let playlists: Vec<Value> = [
        "Playlist One",
        "Playlist Two",
        "Playlist Three",
        "Playlist Four",
    ]
    .iter()
    .enumerate()
    .map(|(index, name)| {
        let mut playlist = playlist_1();
        playlist["id"] = json!(format!("search-playlist-{index}"));
        playlist["name"] = json!(name);
        playlist["uri"] = json!(format!("spotify:playlist:search-playlist-{index}"));
        playlist
    })
    .collect();
    json!({
        "tracks": { "items": tracks },
        "albums": { "items": albums },
        "artists": { "items": artists },
        "playlists": { "items": playlists }
    })
}

fn search_path(encoded_query: &str) -> String {
    format!("/v1/search?q={encoded_query}&type=track,album,artist,playlist&limit=8")
}

const SEARCH_DAFT_PUNK_PATH: &str =
    "/v1/search?q=daft%20punk&type=track,album,artist,playlist&limit=8&market=US";

fn no_active_device_error_queues(fake: &mut FakeHost) {
    fake.respond_error_path(
        "PUT",
        "/v1/me/player/play",
        404,
        "NO_ACTIVE_DEVICE",
        "Player command failed: No active device found",
    );
}

#[test]
fn setup_form_submit_runs_oauth_pkce_and_transitions_to_library() {
    let mut fake = FakeHost::default();
    fake.seed_home(true);
    let mut harness = Harness::spawn(fake);
    let init = harness.initialize();
    assert_eq!(init.protocol_version, PROTOCOL_VERSION);
    for capability in [
        capabilities::FORM,
        capabilities::LIST,
        capabilities::GRID,
        capabilities::DETAIL,
        capabilities::HTTP_FETCH,
        capabilities::OAUTH_PKCE,
        capabilities::CLIENT_FILTERING,
        capabilities::LOAD_MORE,
        capabilities::CONFIRM_ACTION,
        capabilities::INDEX_SYNC,
    ] {
        assert!(init.capabilities.iter().any(|value| value == capability));
    }

    let frame = harness.open("library", "", json!({}));
    assert_eq!(frame.nav, NavDirective::Replace);
    let step_one = expect_form(&frame);
    assert_eq!(step_one.id, VIEW_SETUP_CREATE_APP);
    assert_eq!(step_one.title, "Step 1 of 3: Create a Spotify App");
    assert_eq!(step_one.submit_label, "Open Spotify Developer Dashboard");
    assert!(!step_one.is_loading);
    assert_eq!(step_one.fields.len(), 1);
    assert_eq!(step_one.fields[0].id, "dashboard_url");
    assert!(harness.fake.oauth_authorize_calls.is_empty());
    assert!(harness.fake.http_requests.is_empty());

    let opened = harness.form_submitted("library", VIEW_SETUP_CREATE_APP, json!({}));
    assert_eq!(opened.nav, NavDirective::Replace);
    assert_eq!(harness.fake.opened_uris, vec![SETUP_DASHBOARD_URL]);
    let step_two = expect_form(&opened);
    assert_eq!(step_two.id, VIEW_SETUP_REDIRECT_URI);
    assert_eq!(step_two.title, "Step 2 of 3: Add Redirect URI");
    assert_eq!(step_two.submit_label, "Copy Redirect URI");
    assert_eq!(
        opened.toast.as_ref().unwrap().title,
        "Spotify Developer Dashboard opened"
    );
    assert_eq!(step_two.fields.len(), 1);
    let redirect = &step_two.fields[0];
    assert_eq!(redirect.id, "redirect_uri");
    match &redirect.kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, SETUP_REDIRECT_URI),
        other => panic!("unexpected redirect field: {other:?}"),
    }
    assert!(
        redirect
            .description
            .as_deref()
            .unwrap_or("")
            .contains("Redirect URIs")
    );
    let actions = step_two.actions.as_ref().expect("step two quick actions");
    let action_ids: Vec<&str> = panel_actions(actions)
        .iter()
        .map(|action| action.id.as_str())
        .collect();
    assert_eq!(
        action_ids,
        vec!["back-to-step-1", "setup-connect", "open-dashboard"]
    );

    let copied = harness.form_submitted("library", VIEW_SETUP_REDIRECT_URI, json!({}));
    assert_eq!(copied.nav, NavDirective::Replace);
    assert_eq!(copied.toast.as_ref().unwrap().title, "Redirect URI copied");
    assert_eq!(harness.fake.clipboard, vec![SETUP_REDIRECT_URI]);
    assert_eq!(expect_form(&copied).id, VIEW_SETUP_REDIRECT_URI);

    let advanced = harness.action(
        "library",
        VIEW_SETUP_REDIRECT_URI,
        "",
        "setup-connect",
        json!({}),
    );
    assert_eq!(advanced.nav, NavDirective::Replace);
    let form = expect_form(&advanced);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");
    assert_eq!(form.submit_label, "Connect Spotify");
    assert_eq!(form.fields.len(), 1);
    let client = &form.fields[0];
    assert_eq!(client.id, "client_id");
    assert_eq!(client.label, "Spotify Client ID");
    assert!(client.required);
    assert!(
        !client
            .description
            .as_deref()
            .unwrap_or("")
            .contains("Setup Guide")
    );
    let actions = form.actions.as_ref().expect("setup quick actions");
    let action_ids: Vec<&str> = panel_actions(actions)
        .iter()
        .map(|action| action.id.as_str())
        .collect();
    assert_eq!(action_ids, vec!["back-to-step-2", "open-dashboard"]);
    assert!(harness.fake.oauth_authorize_calls.is_empty());
    assert!(harness.fake.http_requests.is_empty());

    harness.notifications.clear();
    let submitted = harness.form_submitted(
        "library",
        VIEW_ACCOUNT,
        json!({
            "client_id": format!("  {TEST_CLIENT_ID}  ")
        }),
    );
    assert_eq!(submitted.nav, NavDirective::Replace);
    let list = expect_list(&submitted);
    assert_eq!(list.id, VIEW_LIBRARY_SEARCH);
    assert!(!list.is_loading);
    assert_eq!(submitted.toast.as_ref().unwrap().title, "Spotify connected");
    assert_eq!(submitted.toast.as_ref().unwrap().style, ToastStyle::Success);
    assert_eq!(
        section_titles(list),
        vec!["Now Playing", "Recently Played", "Top Tracks"]
    );

    let loading_frames = harness.rendered();
    assert!(loading_frames.iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::List(view)) if view.id == VIEW_LIBRARY_SEARCH && view.is_loading
        )
    }));

    let auth = &harness.fake.oauth_authorize_calls[0];
    assert_eq!(auth.provider, "spotify");
    assert_eq!(auth.auth_url, AUTH_URL);
    assert_eq!(auth.token_url, TOKEN_URL);
    assert_eq!(auth.client_id, TEST_CLIENT_ID);
    assert_eq!(auth.redirect_ports, vec![43821, 43822, 43823]);
    assert_eq!(auth.callback_path.as_deref(), Some("/callback"));
    assert!(auth.extra_params.is_empty());
    assert_eq!(
        auth.scopes,
        SCOPES
            .iter()
            .map(|scope| (*scope).to_string())
            .collect::<Vec<_>>()
    );

    assert_eq!(
        harness.fake.secrets.get("client_id").map(String::as_str),
        Some(TEST_CLIENT_ID)
    );
    assert_eq!(
        harness
            .fake
            .secrets
            .get("preferred_device")
            .map(String::as_str),
        Some("")
    );
    assert_eq!(
        harness.fake.secrets.get("market").map(String::as_str),
        Some("")
    );
    let written_keys: Vec<&str> = harness
        .fake
        .secret_sets
        .iter()
        .map(|entry| entry.key.as_str())
        .collect();
    assert_eq!(
        written_keys,
        vec!["client_id", "market", "preferred_device"]
    );

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.root, RootKind::Library);
}

#[test]
fn invalid_spotify_client_id_is_rejected_before_oauth() {
    let fake = FakeHost::default();
    let mut harness = Harness::spawn(fake);
    harness.initialize();
    let opened = harness.open("library", "", json!({}));
    assert_eq!(expect_form(&opened).id, VIEW_SETUP_CREATE_APP);
    let advanced = harness.action(
        "library",
        VIEW_SETUP_CREATE_APP,
        "",
        "already-have-client-id",
        json!({}),
    );
    assert_eq!(expect_form(&advanced).id, VIEW_ACCOUNT);
    harness.notifications.clear();

    let rejected = harness.form_submitted(
        "library",
        VIEW_ACCOUNT,
        json!({ "client_id": "fake-account-id" }),
    );
    assert_eq!(rejected.nav, NavDirective::Replace);
    let form = expect_form(&rejected);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");
    assert_eq!(form.fields.len(), 1);
    assert_eq!(form.fields[0].id, "client_id");
    assert!(
        form.fields[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("32-character")
    );
    let toast = rejected.toast.as_ref().expect("invalid client ID toast");
    assert_eq!(toast.title, "Invalid Spotify Client ID");
    assert_eq!(toast.style, ToastStyle::Error);
    assert!(harness.fake.oauth_authorize_calls.is_empty());
    assert!(harness.fake.secret_sets.is_empty());
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn connected_account_rejects_invalid_client_id_without_overwriting_saved_id() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let mut harness = initialized(fake);
    let opened = harness.open("account", "", json!({}));
    assert_eq!(expect_form(&opened).title, "Spotify Account");
    harness.notifications.clear();

    let rejected = harness.form_submitted(
        "account",
        VIEW_ACCOUNT,
        json!({ "client_id": "fake-account-id" }),
    );
    assert_eq!(rejected.nav, NavDirective::Replace);
    let form = expect_form(&rejected);
    assert_eq!(form.title, "Spotify Account");
    assert_eq!(form.submit_label, "Save & Reconnect");
    assert_eq!(form.fields.len(), 3);
    match &form.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "client-123"),
        other => panic!("unexpected client field: {other:?}"),
    }
    assert!(form.fields[0].error.is_some());
    let toast = rejected.toast.as_ref().expect("invalid client ID toast");
    assert_eq!(toast.title, "Invalid Spotify Client ID");
    assert_eq!(
        harness.fake.secrets.get("client_id").map(String::as_str),
        Some("client-123")
    );
    assert!(harness.fake.oauth_authorize_calls.is_empty());
    assert!(harness.fake.secret_sets.is_empty());
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn setup_views_expose_guided_actions_and_keep_disconnect_confirmed() {
    let config = PluginConfig::default();

    let step_one = views::build_setup_step_one_view();
    assert_eq!(step_one.id, VIEW_SETUP_CREATE_APP);
    assert_eq!(step_one.title, "Step 1 of 3: Create a Spotify App");
    assert_eq!(step_one.submit_label, "Open Spotify Developer Dashboard");
    assert_eq!(step_one.fields.len(), 1);
    assert_eq!(step_one.fields[0].id, "dashboard_url");
    match &step_one.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, SETUP_DASHBOARD_URL),
        other => panic!("unexpected dashboard field: {other:?}"),
    }
    let flattened = panel_actions(step_one.actions.as_ref().expect("step one actions"));
    let ids: Vec<&str> = flattened.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(ids, vec!["setup-next", "already-have-client-id"]);
    assert_eq!(flattened[0].title, "Next: Copy Redirect URI");
    assert_eq!(flattened[0].tone, Tone::Accent);
    assert!(matches!(
        &flattened[0].kind,
        ActionKind::Callback { payload } if payload == &json!({})
    ));
    assert_eq!(flattened[1].title, "I already have a Client ID");
    assert_eq!(flattened[1].tone, Tone::Muted);
    assert!(matches!(
        &flattened[1].kind,
        ActionKind::Callback { payload } if payload == &json!({})
    ));
    assert!(flattened.iter().all(|action| action.confirm.is_none()));

    let step_two = views::build_setup_step_two_view();
    assert_eq!(step_two.id, VIEW_SETUP_REDIRECT_URI);
    assert_eq!(step_two.title, "Step 2 of 3: Add Redirect URI");
    assert_eq!(step_two.submit_label, "Copy Redirect URI");
    assert_eq!(step_two.fields.len(), 1);
    assert_eq!(step_two.fields[0].id, "redirect_uri");
    assert!(!step_two.fields[0].required);
    match &step_two.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, SETUP_REDIRECT_URI),
        other => panic!("unexpected redirect field: {other:?}"),
    }
    let description = step_two.fields[0]
        .description
        .as_deref()
        .expect("redirect URI instructions");
    for instruction in [
        "Edit settings",
        "Redirect URIs",
        "Add",
        "Save",
        "43822",
        "43823",
    ] {
        assert!(
            description.contains(instruction),
            "redirect URI instructions are missing: {instruction}"
        );
    }
    let flattened = panel_actions(step_two.actions.as_ref().expect("step two actions"));
    let ids: Vec<&str> = flattened.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["back-to-step-1", "setup-connect", "open-dashboard"]
    );
    assert_eq!(flattened[0].title, "Back to Step 1");
    assert!(matches!(
        &flattened[0].kind,
        ActionKind::Callback { payload } if payload == &json!({})
    ));
    assert_eq!(flattened[1].title, "Next: Enter Client ID");
    assert_eq!(flattened[1].tone, Tone::Accent);
    assert!(matches!(
        &flattened[1].kind,
        ActionKind::Callback { payload } if payload == &json!({})
    ));
    assert_eq!(flattened[2].title, "Open Dashboard");
    match &flattened[2].kind {
        ActionKind::OpenUri { uri } => assert_eq!(uri, SETUP_DASHBOARD_URL),
        other => panic!("unexpected Open Dashboard action: {other:?}"),
    }
    assert!(flattened.iter().all(|action| action.confirm.is_none()));

    let form = views::build_connect_form(&config, None);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");
    assert_eq!(form.submit_label, "Connect Spotify");
    assert_eq!(form.fields.len(), 1);
    assert_eq!(form.fields[0].id, "client_id");
    assert!(form.fields[0].required);
    assert!(
        !form.fields[0]
            .description
            .as_deref()
            .unwrap_or("")
            .contains("Setup Guide")
    );
    let flattened = panel_actions(form.actions.as_ref().expect("step three actions"));
    let ids: Vec<&str> = flattened.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(ids, vec!["back-to-step-2", "open-dashboard"]);
    assert_eq!(flattened[0].title, "Back to Step 2");
    match &flattened[0].kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected Back to Step 2 action: {other:?}"),
    }
    assert_eq!(flattened[1].title, "Open Dashboard");
    match &flattened[1].kind {
        ActionKind::OpenUri { uri } => assert_eq!(uri, SETUP_DASHBOARD_URL),
        other => panic!("unexpected Open Dashboard action: {other:?}"),
    }
    assert!(flattened.iter().all(|action| action.confirm.is_none()));

    let account = views::build_account_form(&config, None);
    assert_eq!(account.id, VIEW_ACCOUNT);
    assert_eq!(account.title, "Spotify Account");
    assert_eq!(account.submit_label, "Save & Reconnect");
    assert_eq!(account.fields.len(), 3);
    let field_ids: Vec<&str> = account
        .fields
        .iter()
        .map(|field| field.id.as_str())
        .collect();
    assert_eq!(field_ids, vec!["client_id", "preferred_device", "market"]);
    let account_actions = account.actions.as_ref().expect("account actions");
    let flattened = panel_actions(account_actions);
    assert_eq!(flattened.len(), 2);
    let ids: Vec<&str> = flattened.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(ids, vec!["open-dashboard", "disconnect"]);
    assert!(flattened[0].confirm.is_none());
    assert_eq!(flattened[0].title, "Open Dashboard");
    match &flattened[0].kind {
        ActionKind::OpenUri { uri } => assert_eq!(uri, SETUP_DASHBOARD_URL),
        other => panic!("unexpected Open Dashboard action: {other:?}"),
    }
    let disconnect = flattened[1];
    assert_eq!(disconnect.title, "Disconnect Spotify");
    assert_eq!(disconnect.tone, Tone::Danger);
    assert!(matches!(disconnect.kind, ActionKind::Callback { .. }));
    let confirm = disconnect.confirm.as_ref().expect("disconnect confirm");
    assert!(confirm.destructive);
    assert_eq!(confirm.confirm_label, "Disconnect");
}

#[test]
fn setup_steps_navigate_cleanly_without_orphaned_nav_stack() {
    let fake = FakeHost::default();
    let mut harness = Harness::spawn(fake);
    harness.initialize();

    let opened = harness.open("library", "", json!({}));
    let step_one = expect_form(&opened);
    assert_eq!(step_one.id, VIEW_SETUP_CREATE_APP);
    harness.notifications.clear();

    let next = harness.action(
        "library",
        VIEW_SETUP_CREATE_APP,
        "",
        "setup-next",
        json!({}),
    );
    assert_eq!(next.nav, NavDirective::Replace);
    let form = expect_form(&next);
    assert_eq!(form.id, VIEW_SETUP_REDIRECT_URI);
    assert_eq!(form.title, "Step 2 of 3: Add Redirect URI");
    assert_eq!(form.fields.len(), 1);

    let back = harness.action(
        "library",
        VIEW_SETUP_REDIRECT_URI,
        "",
        "back-to-step-1",
        json!({}),
    );
    assert_eq!(back.nav, NavDirective::Replace);
    let step_one = expect_form(&back);
    assert_eq!(step_one.id, VIEW_SETUP_CREATE_APP);

    let next = harness.action(
        "library",
        VIEW_SETUP_CREATE_APP,
        "",
        "setup-next",
        json!({}),
    );
    assert_eq!(expect_form(&next).id, VIEW_SETUP_REDIRECT_URI);

    let connect = harness.action(
        "library",
        VIEW_SETUP_REDIRECT_URI,
        "",
        "setup-connect",
        json!({}),
    );
    assert_eq!(connect.nav, NavDirective::Replace);
    let form = expect_form(&connect);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");

    let back = harness.action("library", VIEW_ACCOUNT, "", "back-to-step-2", json!({}));
    assert_eq!(back.nav, NavDirective::Replace);
    assert_eq!(expect_form(&back).id, VIEW_SETUP_REDIRECT_URI);

    let already_have = harness.action(
        "library",
        VIEW_SETUP_REDIRECT_URI,
        "",
        "already-have-client-id",
        json!({}),
    );
    assert_eq!(already_have.nav, NavDirective::Replace);
    let form = expect_form(&already_have);
    assert_eq!(form.id, VIEW_ACCOUNT);

    let already_have_from_step_one =
        harness.action("library", VIEW_ACCOUNT, "", "back-to-step-2", json!({}));
    assert_eq!(
        expect_form(&already_have_from_step_one).id,
        VIEW_SETUP_REDIRECT_URI
    );
    let already_have_from_step_one = harness.action(
        "library",
        VIEW_SETUP_REDIRECT_URI,
        "",
        "back-to-step-1",
        json!({}),
    );
    assert_eq!(
        expect_form(&already_have_from_step_one).id,
        VIEW_SETUP_CREATE_APP
    );
    let already_have_from_step_one = harness.action(
        "library",
        VIEW_SETUP_CREATE_APP,
        "",
        "already-have-client-id",
        json!({}),
    );
    assert_eq!(expect_form(&already_have_from_step_one).id, VIEW_ACCOUNT);

    assert!(
        harness
            .rendered()
            .iter()
            .all(|frame| frame.nav == NavDirective::Replace)
    );
    assert!(harness.fake.http_requests.is_empty());
    assert!(harness.fake.oauth_authorize_calls.is_empty());
    assert_eq!(
        harness.nav_popped("library", VIEW_ACCOUNT, VIEW_ACCOUNT),
        None
    );

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.nav_stack.len(), 1);
    assert_eq!(plugin.root_view_id(), VIEW_ACCOUNT);
    assert!(matches!(
        plugin.nav_stack[0],
        ViewContext::Root(RootContext {
            kind: RootKind::Account
        })
    ));
}

#[test]
fn connected_account_form_saves_market_and_preferred_device() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.secrets
        .insert("preferred_device".to_string(), "Spotifast".to_string());
    fake.secrets.insert("market".to_string(), "US".to_string());
    fake.seed_home(true);
    let mut harness = initialized(fake);

    let opened = harness.open("account", "", json!({}));
    let form = expect_form(&opened);
    assert_eq!(form.title, "Spotify Account");
    assert_eq!(form.submit_label, "Save & Reconnect");
    assert_eq!(form.fields.len(), 3);
    match &form.fields[1].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "Spotifast"),
        other => panic!("unexpected preferred device field: {other:?}"),
    }
    match &form.fields[2].kind {
        FormFieldKind::Dropdown { value, .. } => assert_eq!(value.as_deref(), Some("US")),
        other => panic!("unexpected market field: {other:?}"),
    }
    harness.notifications.clear();

    let submitted = harness.form_submitted(
        "account",
        VIEW_ACCOUNT,
        json!({
            "client_id": TEST_CLIENT_ID,
            "preferred_device": "Soloist",
            "market": "gb"
        }),
    );
    assert_eq!(submitted.nav, NavDirective::Replace);
    let library = expect_list(&submitted);
    assert_eq!(library.id, VIEW_LIBRARY_SEARCH);
    assert_eq!(submitted.toast.as_ref().unwrap().title, "Spotify connected");
    assert_eq!(
        harness
            .fake
            .secrets
            .get("preferred_device")
            .map(String::as_str),
        Some("Soloist")
    );
    assert_eq!(
        harness.fake.secrets.get("market").map(String::as_str),
        Some("GB")
    );
    assert_eq!(harness.fake.oauth_authorize_calls.len(), 1);
    assert_eq!(
        harness.fake.oauth_authorize_calls[0].client_id,
        TEST_CLIENT_ID
    );

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.root, RootKind::Library);
}

#[test]
fn home_view_and_server_side_search_with_market() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.secrets.insert("market".to_string(), "US".to_string());
    fake.seed_home(true);
    fake.respond_json_path(
        "GET",
        SEARCH_DAFT_PUNK_PATH,
        json!({
            "tracks": { "items": [track_3()] },
            "albums": { "items": [album_2()] },
            "artists": { "items": [artist_1()] },
            "playlists": { "items": [playlist_1()] }
        }),
    );
    let mut harness = initialized(fake);
    harness.notifications.clear();

    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    assert_eq!(list.id, VIEW_LIBRARY_SEARCH);
    assert!(!list.client_filtering);
    assert!(list.showing_detail);
    assert!(!list.is_loading);
    let filter = list.filter_dropdown.as_ref().expect("tab filter");
    assert_eq!(filter.id, "tab");
    assert_eq!(filter.value.as_deref(), Some("search"));
    let filter_values: Vec<&str> = filter
        .options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    assert_eq!(
        filter_values,
        vec!["search", "albums", "playlists", "liked"]
    );
    assert_eq!(
        section_titles(list),
        vec!["Now Playing", "Recently Played", "Top Tracks"]
    );
    assert!(
        list.sections[0]
            .subtitle
            .as_deref()
            .unwrap()
            .contains("Spotifast")
    );
    let now_playing = &list.sections[0].items[0];
    assert_eq!(now_playing.id, "home-now-playing");
    assert_eq!(now_playing.title, "Midnight City");
    assert!(
        now_playing
            .subtitle
            .as_deref()
            .unwrap()
            .contains("Playing on Spotifast")
    );
    let now_actions = item_actions(now_playing);
    assert_eq!(now_actions[0].id, "toggle-playback");
    assert_eq!(now_actions[0].title, "Pause");
    assert!(
        now_actions
            .iter()
            .any(|action| action.id == "open-spotify-uri")
    );
    assert!(
        now_actions
            .iter()
            .any(|action| action.shortcut.as_deref() == Some("Ctrl+D"))
    );
    // Current playback track is excluded from Recently Played to avoid duplication.
    assert_eq!(list.sections[1].items.len(), 1);
    assert_eq!(list.sections[2].items.len(), 2);

    let loading_notifications = harness.rendered();
    assert!(loading_notifications.iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::List(view)) if view.id == VIEW_LIBRARY_SEARCH && view.is_loading
        )
    }));
    assert!(harness.fake.http_requests.iter().any(|request| {
        request
            .url
            .ends_with("/v1/me/player/recently-played?limit=10")
    }));
    assert!(harness.fake.http_requests.iter().any(|request| {
        request
            .url
            .ends_with("/v1/me/top/tracks?limit=10&time_range=medium_term")
    }));

    harness.clear_captures();
    let searched = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "daft punk", None);
    let list = expect_list(&searched);
    assert!(!list.client_filtering);
    assert!(list.showing_detail);
    assert_eq!(
        section_titles(list),
        vec!["Top Result", "Tracks", "Albums", "Playlists"]
    );
    let filter = list.filter_dropdown.as_ref().expect("search scope filter");
    assert_eq!(filter.value.as_deref(), Some("all"));
    let scope_ids: Vec<&str> = filter
        .options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    assert_eq!(
        scope_ids,
        vec!["all", "tracks", "albums", "artists", "playlists"]
    );
    let scope_labels: Vec<&str> = filter
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(
        scope_labels,
        vec!["All", "Tracks", "Albums", "Artists", "Playlists"]
    );
    let top_result = &list.sections[0].items[0];
    assert_eq!(top_result.title, "Daft Punk");
    let top_actions = item_actions(top_result);
    assert_eq!(top_actions[0].id, "open-artist");
    let track_item = &list.sections[1].items[0];
    assert_eq!(track_item.title, "Instant Crush");
    assert!(accessory_has_tag(&track_item.accessories, "Explicit"));
    assert!(accessory_has_text(&track_item.accessories, "05:37"));
    let track_actions = item_actions(track_item);
    assert_eq!(track_actions[0].id, "play-track");
    let toggle = track_actions
        .iter()
        .find(|action| action.shortcut.as_deref() == Some("Ctrl+D"))
        .expect("Ctrl+D toggle detail action");
    assert_eq!(toggle.id, "toggle-detail");
    assert!(matches!(toggle.kind, ActionKind::ToggleDetail));
    let queue = action_by_id(&track_actions, "queue-track");
    assert_eq!(queue.shortcut.as_deref(), Some("Ctrl+Q"));
    let copy = action_by_id(&track_actions, "copy-link");
    assert_eq!(copy.shortcut.as_deref(), Some("Ctrl+Shift+C"));
    assert!(matches!(copy.kind, ActionKind::CopyText { .. }));
    let album_actions = item_actions(&list.sections[2].items[0]);
    assert_eq!(album_actions[0].id, "open-album");
    assert_eq!(album_actions[1].id, "play-album");
    let playlist_actions = item_actions(&list.sections[3].items[0]);
    assert_eq!(playlist_actions[0].id, "open-playlist");
    assert_eq!(playlist_actions[1].id, "play-playlist");

    assert_eq!(harness.fake.http_requests.len(), 1);
    assert_eq!(
        harness.fake.http_requests[0].url,
        spotify_url(SEARCH_DAFT_PUNK_PATH)
    );
    assert_eq!(harness.fake.http_requests[0].method, "GET");

    harness.clear_captures();
    let home_again = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", None);
    let list = expect_list(&home_again);
    assert_eq!(
        section_titles(list),
        vec!["Now Playing", "Recently Played", "Top Tracks"]
    );
    assert!(
        harness.fake.http_requests.is_empty(),
        "home data cached in memory should not refetch"
    );
}

#[test]
fn warm_home_reopen_paints_cached_frame_without_loading_or_extra_fetches() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(true);
    let mut harness = initialized(fake);
    let first = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&first).id, VIEW_LIBRARY_SEARCH);
    harness.clear_captures();

    let reopened = harness.open("library", "", json!({}));
    assert_eq!(reopened.nav, NavDirective::Noop);
    assert!(reopened.view.is_none());

    let rendered = harness.rendered();
    assert_eq!(
        rendered.len(),
        1,
        "unchanged warm refresh should emit only the cached frame"
    );
    let cached = rendered
        .first()
        .and_then(|frame| match frame.view.as_ref() {
            Some(View::List(list)) => Some(list),
            _ => None,
        })
        .expect("cached list frame");
    assert_eq!(cached.id, VIEW_LIBRARY_SEARCH);
    assert!(!cached.is_loading);
    assert_eq!(
        section_titles(cached),
        vec!["Now Playing", "Recently Played", "Top Tracks"]
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("GET".to_string(), spotify_url("/v1/me/player"))]
    );
}

#[test]
fn failed_cold_home_open_does_not_reuse_blank_warm_snapshot() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_error_path("GET", "/v1/me/player", 500, "UNKNOWN", "Player failed");
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    let failed = harness.open("library", "", json!({}));
    assert_eq!(
        failed.toast.as_ref().map(|toast| toast.style),
        Some(ToastStyle::Error)
    );
    harness.clear_captures();

    let reopened = harness.open("library", "", json!({}));
    assert_eq!(reopened.nav, NavDirective::Replace);
    assert!(
        reopened
            .toast
            .as_ref()
            .is_some_and(|toast| toast.style == ToastStyle::Error)
    );
    assert!(
        harness.rendered().iter().any(|frame| {
            matches!(
                frame.view.as_ref(),
                Some(View::List(view)) if view.id == VIEW_LIBRARY_SEARCH && view.is_loading
            )
        }),
        "failed cold snapshot must take the cold loading path"
    );
}

#[test]
fn warm_home_refresh_preserves_row_order_when_server_order_changes() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    respond_home_lists(
        &mut fake,
        vec![track_2(), track_3()],
        vec![track_2(), track_3()],
    );
    let mut harness = initialized(fake);
    let first = harness.open("library", "", json!({}));
    let first_list = expect_list(&first);
    let first_recent = first_list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recent section");
    assert_eq!(
        first_recent
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-track-2", "recent-track-3"]
    );

    harness.clear_captures();
    harness.fake.cache.remove(api::CACHE_RECENT);
    harness.fake.cache.remove(api::CACHE_TOP_TRACKS);
    let mut progressed = playback_value(true);
    progressed["progress_ms"] = json!(112_000);
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", progressed);
    respond_home_lists(
        &mut harness.fake,
        vec![track_3(), track_2()],
        vec![track_3(), track_2()],
    );

    let reopened = harness.open("library", "", json!({}));
    let list = expect_list(&reopened);
    let recent = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recent section");
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Outro", "Instant Crush"]
    );
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-track-2", "recent-track-3"]
    );
    let top = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Top Tracks"))
        .expect("top section");
    assert_eq!(
        top.items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Outro", "Instant Crush"]
    );
    assert_eq!(
        top.items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["top-track-2", "top-track-3"]
    );
    let rendered = harness.rendered();
    assert!(rendered.iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::List(view)) if view.id == VIEW_LIBRARY_SEARCH && !view.is_loading
        )
    }));
}

#[test]
fn warm_home_refresh_prepends_new_recent_track_without_reshuffling() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    respond_home_lists(&mut fake, vec![track_2(), track_3()], vec![track_3()]);
    let mut harness = initialized(fake);
    let first = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&first).id, VIEW_LIBRARY_SEARCH);

    harness.clear_captures();
    harness.fake.cache.remove(api::CACHE_RECENT);
    let mut progressed = playback_value(true);
    progressed["progress_ms"] = json!(120_000);
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", progressed);
    respond_home_lists(
        &mut harness.fake,
        vec![other_artist_track(), track_2(), track_3()],
        vec![track_3()],
    );

    let reopened = harness.open("library", "", json!({}));
    let list = expect_list(&reopened);
    let recent = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recent section");
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Not Daft Punk", "Outro", "Instant Crush"]
    );
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-track-other", "recent-track-2", "recent-track-3"]
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "GET".to_string(),
                spotify_url("/v1/me/player/recently-played?limit=10")
            ),
        ]
    );
}

#[test]
fn warm_home_refresh_keeps_cached_recent_section_when_refresh_fails() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    respond_home_lists(&mut fake, vec![track_2(), track_3()], vec![track_3()]);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.clear_captures();
    harness.fake.cache.remove(api::CACHE_RECENT);
    harness.fake.respond_error_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        500,
        "UNKNOWN",
        "Recent failed",
    );

    let reopened = harness.open("library", "", json!({}));
    let list = expect_list(&reopened);
    assert_eq!(
        section_titles(list),
        vec!["Now Playing", "Recently Played", "Top Tracks"]
    );
    let recent = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recent section");
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Outro", "Instant Crush"]
    );
    assert_eq!(
        recent
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-track-2", "recent-track-3"]
    );
    let toast = reopened.toast.as_ref().expect("partial failure toast");
    assert_eq!(toast.style, ToastStyle::Error);
}

#[test]
fn load_more_paginates_saved_albums_and_liked_songs() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_1() }],
            "next": "https://api.spotify.com/v1/me/albums?offset=1&limit=50",
            "total": 2
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=1",
        json!({
            "items": [{ "album": album_2() }],
            "next": null,
            "total": 2
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=0",
        json!({
            "items": [{ "track": track_1() }, { "track": track_2() }],
            "next": "https://api.spotify.com/v1/me/tracks?offset=2&limit=50",
            "total": 4
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=2",
        json!({
            "items": [{ "track": track_3() }, { "track": track_1() }],
            "next": null,
            "total": 4
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(section_titles(expect_list(&home)).len(), 3);

    let albums = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("albums"));
    let grid = expect_grid(&albums);
    assert_eq!(grid.id, VIEW_LIBRARY_ALBUMS);
    assert_eq!(grid.columns, 5);
    assert_eq!(grid.aspect, GridAspect::Square);
    assert_eq!(grid.fit, ImageFit::Cover);
    assert!(grid.client_filtering);
    assert_eq!(grid.items_len_for_test(), 1);
    assert!(grid.has_more);
    assert_eq!(grid.next_cursor.as_deref(), Some("1"));
    let album_item = &grid.sections[0].items[0];
    assert_eq!(album_item.title, "Hurry Up, We're Dreaming");
    let active_badge = album_item.badge.as_ref().unwrap();
    // Playing a playlist must not badge an album in Saved Albums as active.
    assert_eq!(active_badge.text.as_deref(), Some("2011"));
    assert_eq!(active_badge.tone, Tone::Muted);
    let album_actions = panel_actions(album_item.actions.as_ref().unwrap());
    assert_eq!(album_actions[0].id, "open-album");
    assert_eq!(album_actions[1].id, "play-album");
    assert_eq!(album_actions[2].id, "album-details");
    let switch = action_by_id(&album_actions, "switch-device");
    assert_eq!(switch.shortcut.as_deref(), Some("Ctrl+Shift+D"));
    let copy = action_by_id(&album_actions, "copy-link");
    assert_eq!(copy.shortcut.as_deref(), Some("Ctrl+Shift+C"));
    assert!(album_actions.iter().any(|action| action.id == "open-web"));
    assert!(
        album_actions
            .iter()
            .any(|action| action.id == "open-spotify-uri")
    );

    let automatic_index = harness
        .fake
        .index_entries
        .last()
        .expect("automatic index sync");
    assert_eq!(harness.fake.index_replace_calls, 1);
    assert_eq!(automatic_index.len(), 1);
    assert_eq!(automatic_index[0].id, "spotify:album:album-1");

    harness.fake.http_requests.clear();
    let more_albums = harness.load_more("library", VIEW_LIBRARY_ALBUMS, Some("1"));
    let grid = expect_grid(&more_albums);
    assert_eq!(grid.items_len_for_test(), 2);
    assert!(!grid.has_more);
    assert!(grid.next_cursor.is_none());
    assert_eq!(grid.sections[0].items[1].title, "Random Access Memories");
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/me/albums?limit=50&offset=1")
        )]
    );
    let cached_albums = harness
        .fake
        .cache_writes
        .iter()
        .rev()
        .find(|write| write.key == CACHE_ALBUMS)
        .expect("albums cache write");
    assert_eq!(cached_albums.ttl_secs, CACHE_TTL_SECS);
    let decoded_albums: Page<Album> = serde_json::from_str(&cached_albums.value).unwrap();
    assert_eq!(decoded_albums.items.len(), 2);
    assert!(decoded_albums.next_offset.is_none());

    let liked = harness.search_changed("library", VIEW_LIBRARY_ALBUMS, "", Some("liked"));
    let list = expect_list(&liked);
    assert_eq!(list.id, VIEW_LIBRARY_LIKED);
    assert!(list.client_filtering);
    assert!(list.showing_detail);
    assert_eq!(list.sections[0].items.len(), 2);
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("2"));
    let first_liked = &list.sections[0].items[0];
    let liked_actions = item_actions(first_liked);
    assert_eq!(liked_actions[0].id, "play-track");
    assert_eq!(liked_actions[1].id, "open-album");
    let queue = action_by_id(&liked_actions, "queue-track");
    assert_eq!(queue.shortcut.as_deref(), Some("Ctrl+Q"));
    let remove = action_by_id(&liked_actions, "remove-liked");
    assert_eq!(remove.shortcut.as_deref(), Some("Ctrl+L"));
    assert_eq!(remove.tone, Tone::Danger);
    let confirm = remove.confirm.as_ref().expect("destructive confirmation");
    assert!(confirm.destructive);
    assert_eq!(confirm.confirm_label, "Remove");
    let switch = action_by_id(&liked_actions, "switch-device");
    assert_eq!(switch.shortcut.as_deref(), Some("Ctrl+Shift+D"));
    let copy = action_by_id(&liked_actions, "copy-link");
    assert_eq!(copy.shortcut.as_deref(), Some("Ctrl+Shift+C"));
    assert!(liked_actions.iter().any(|action| action.id == "open-web"));
    assert!(
        liked_actions
            .iter()
            .any(|action| action.id == "open-spotify-uri")
    );

    harness.fake.http_requests.clear();
    let more_liked = harness.load_more("library", VIEW_LIBRARY_LIKED, Some("2"));
    let list = expect_list(&more_liked);
    assert_eq!(list.sections[0].items.len(), 4);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/me/tracks?limit=50&offset=2")
        )]
    );
    let cached_liked = harness
        .fake
        .cache_writes
        .iter()
        .rev()
        .find(|write| write.key == CACHE_LIKED)
        .expect("liked cache write");
    assert_eq!(cached_liked.ttl_secs, 60);
    let decoded_liked: Page<Track> = serde_json::from_str(&cached_liked.value).unwrap();
    assert_eq!(decoded_liked.items.len(), 4);
}

#[test]
fn album_drilldown_emits_push_final_frame_and_nav_popped_syncs_stack() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_1(), track_2()]),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();

    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_ALBUMS,
        "album-grid-0",
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);
    let list = expect_list(&pushed);
    assert_eq!(list.id, "album-album-1");
    assert_eq!(list.title, "Hurry Up, We're Dreaming");
    assert!(!list.is_loading);
    assert_eq!(list.sections[0].items.len(), 2);
    let first = &list.sections[0].items[0];
    assert_eq!(first.title, "Midnight City");
    assert!(accessory_has_text(&first.accessories, "1"));
    assert!(accessory_has_text(&first.accessories, "03:54"));
    let track_actions = item_actions(first);
    assert_eq!(track_actions[0].id, "play-track");
    let play_payload = match &track_actions[0].kind {
        ActionKind::Callback { payload } => payload,
        other => panic!("expected callback play action, got {other:?}"),
    };
    assert_eq!(play_payload["context_uri"], "spotify:album:album-1");
    assert_eq!(play_payload["position"], 0);
    assert_eq!(play_payload["uri"], "spotify:track:track-1");

    let root_actions = panel_actions(list.root_actions.as_ref().expect("album root actions"));
    assert_eq!(root_actions[0].id, "play-album");
    assert!(
        root_actions
            .iter()
            .any(|action| action.id == "album-details")
    );
    assert!(root_actions.iter().any(|action| action.id == "open-web"));
    assert!(
        root_actions
            .iter()
            .any(|action| action.id == "open-spotify-uri")
    );
    let copy = action_by_id(&root_actions, "copy-link");
    assert_eq!(copy.shortcut.as_deref(), Some("Ctrl+Shift+C"));

    let loading_pushes = harness.rendered();
    let loading_push = loading_pushes
        .iter()
        .find(|frame| {
            frame.nav == NavDirective::Push
                && matches!(
                    frame.view.as_ref(),
                    Some(View::List(view)) if view.id == "album-album-1" && view.is_loading
                )
        })
        .expect("loading push notification");
    assert!(loading_push.toast.is_none());

    let popped = harness
        .nav_popped("library", "album-album-1", VIEW_LIBRARY_SEARCH)
        .expect("popped parent refresh");
    assert_eq!(popped.nav, NavDirective::Retain);
    assert_eq!(expect_list(&popped).id, VIEW_LIBRARY_SEARCH);

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.nav_stack.len(), 1);
    assert!(matches!(plugin.nav_stack[0], ViewContext::Root(_)));
    assert_eq!(plugin.root_view_id(), VIEW_LIBRARY_SEARCH);
}

#[test]
fn play_pause_recovers_to_idle_spotifast_soloist_device() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    no_active_device_error_queues(&mut fake);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(false)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play?device_id=soloist-id", 204);
    let mut harness = initialized(fake);

    let outcome = harness.no_view("play-pause");
    assert!(!outcome.close_overlay);
    let toast = outcome.toast.expect("play-pause toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(
        toast.message.as_deref(),
        Some("Playing on Spotifast (Soloist)")
    );
    assert_eq!(toast.style, ToastStyle::Success);

    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-id")
            ),
        ]
    );
    let initial_play = &harness.fake.http_requests[1];
    assert!(initial_play.body.is_none());
    assert_eq!(
        initial_play
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer access-token")
    );
    let retry_play = &harness.fake.http_requests[3];
    assert!(retry_play.body.is_none());
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("phone-id"))
    );
}

#[test]
fn play_pause_recovers_from_restriction_violated_by_targeting_inactive_soloist() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_error_path(
        "PUT",
        "/v1/me/player/play",
        403,
        "CHECK_SKIPPED",
        "Player command failed: Restriction violated",
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![
            json!({
                "id": "spotifast-active",
                "is_active": true,
                "is_restricted": false,
                "name": "Spotifast",
                "type": "Computer",
                "volume_percent": 70
            }),
            json!({
                "id": "soloist-live",
                "is_active": false,
                "is_restricted": false,
                "name": "Spotifast Soloist (58c712a3)",
                "type": "Speaker",
                "volume_percent": 80
            }),
        ]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play?device_id=soloist-live", 204);
    let mut harness = initialized(fake);

    let outcome = harness.no_view("play-pause");
    assert!(!outcome.close_overlay);
    let toast = outcome.toast.expect("play-pause toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(
        toast.message.as_deref(),
        Some("Playing on Spotifast Soloist (58c712a3)")
    );
    assert_eq!(toast.style, ToastStyle::Success);

    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-live")
            ),
        ]
    );
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("spotifast-active"))
    );
}

#[test]
fn play_pause_reports_missing_connect_device_clearly() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    no_active_device_error_queues(&mut fake);
    fake.respond_json_path("GET", "/v1/me/player/devices", devices_body(Vec::new()));
    let mut harness = initialized(fake);

    let outcome = harness.no_view("play-pause");
    let toast = outcome.toast.expect("no-device toast");
    assert_eq!(toast.title, NO_DEVICE_MESSAGE);
    assert_eq!(toast.message, None);
    assert_eq!(toast.style, ToastStyle::Error);
    assert!(!outcome.close_overlay);
}

#[test]
fn play_recovers_after_idle_device_retry_still_returns_not_found() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    no_active_device_error_queues(&mut fake);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(false)]),
    );
    fake.respond_error_path(
        "PUT",
        "/v1/me/player/play?device_id=soloist-id",
        404,
        "NO_ACTIVE_DEVICE",
        "Player command failed: No active device found",
    );
    fake.push_http(
        "PUT",
        &spotify_url("/v1/me/player/play?device_id=soloist-id"),
        204,
        BTreeMap::new(),
        String::new(),
    );
    fake.respond_status_path("PUT", "/v1/me/player", 204);
    let mut harness = initialized(fake);

    let outcome = harness.no_view("play-pause");
    let toast = outcome.toast.expect("play toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(
        toast.message.as_deref(),
        Some("Playing on Spotifast (Soloist)")
    );

    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-id")
            ),
            ("PUT".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-id")
            ),
        ]
    );
    let transfer = &harness.fake.http_requests[4];
    assert_eq!(
        json_body(transfer),
        json!({ "device_ids": ["soloist-id"], "play": false })
    );
    let final_play = &harness.fake.http_requests[5];
    assert!(final_play.body.is_none());
}

#[test]
fn devices_view_lists_transfers_playback_and_saves_preferred_device() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(true)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player", 204);
    let mut harness = initialized(fake);
    harness.notifications.clear();

    let opened = harness.open("devices", "", json!({}));
    let list = expect_list(&opened);
    assert_eq!(list.id, VIEW_DEVICES);
    assert_eq!(list.title, "Connect Devices");
    assert!(!list.is_loading);
    assert_eq!(list.sections[0].items.len(), 2);
    let soloist = &list.sections[0].items[0];
    let phone = &list.sections[0].items[1];
    assert_eq!(soloist.title, "Spotifast (Soloist)");
    assert!(soloist.subtitle.as_deref().unwrap().contains("Computer"));
    assert!(soloist.subtitle.as_deref().unwrap().contains("65%"));
    assert!(accessory_has_tag(
        &soloist.accessories,
        "Spotifast / Soloist"
    ));
    assert!(!accessory_has_tag(&soloist.accessories, "Preferred"));
    assert!(!accessory_has_tag(&soloist.accessories, "Active"));
    assert!(accessory_has_text(&soloist.accessories, "65%"));
    assert!(accessory_has_tag(&phone.accessories, "Active"));
    assert!(!accessory_has_tag(
        &phone.accessories,
        "Spotifast / Soloist"
    ));
    let soloist_actions = item_actions(soloist);
    let ids: Vec<&str> = soloist_actions
        .iter()
        .map(|action| action.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "transfer-device",
            "set-preferred-device",
            "refresh-devices",
            "copy-device-id"
        ]
    );
    assert_eq!(soloist_actions[1].shortcut.as_deref(), Some("Ctrl+Enter"));
    assert_eq!(soloist_actions[1].title, "Set as Preferred Device");
    assert_eq!(soloist_actions[2].title, "Refresh Devices");
    assert!(harness.rendered().iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::List(view)) if view.id == VIEW_DEVICES && view.is_loading
        )
    }));

    harness.fake.http_requests.clear();
    let transferred = harness.action(
        "devices",
        VIEW_DEVICES,
        "device-0-soloist-id",
        "transfer-device",
        json!({ "id": "soloist-id", "name": "Spotifast (Soloist)" }),
    );
    let list = expect_list(&transferred);
    assert_eq!(
        transferred.toast.as_ref().unwrap().title,
        "Switched playback to Spotifast (Soloist)"
    );
    assert_eq!(
        transferred.toast.as_ref().unwrap().style,
        ToastStyle::Success
    );
    assert!(accessory_has_tag(
        &list.sections[0].items[0].accessories,
        "Active"
    ));
    assert!(!accessory_has_tag(
        &list.sections[0].items[1].accessories,
        "Active"
    ));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("PUT".to_string(), spotify_url("/v1/me/player"))]
    );
    let transfer = &harness.fake.http_requests[0];
    assert_eq!(
        json_body(transfer),
        json!({ "device_ids": ["soloist-id"], "play": true })
    );
    assert_eq!(
        transfer.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );

    let preferred = harness.action(
        "devices",
        VIEW_DEVICES,
        "device-0-soloist-id",
        "set-preferred-device",
        json!({ "name": "Spotifast (Soloist)" }),
    );
    let list = expect_list(&preferred);
    assert_eq!(
        preferred.toast.as_ref().unwrap().title,
        "Preferred device saved"
    );
    assert!(accessory_has_tag(
        &list.sections[0].items[0].accessories,
        "Preferred"
    ));
    assert_eq!(
        harness
            .fake
            .secrets
            .get("preferred_device")
            .map(String::as_str),
        Some("Spotifast (Soloist)")
    );
    let (plugin, result, fake) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.config.preferred_device, "Spotifast (Soloist)");
    assert_eq!(fake.secret_sets.last().unwrap().key, "preferred_device");
}

#[test]
fn transparent_401_retry_refreshes_token_once() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let url = spotify_url("/v1/me/player");
    fake.set_http(
        "GET",
        &url,
        401,
        BTreeMap::new(),
        json!({ "error": { "status": 401, "message": "The access token expired" } }).to_string(),
    );
    fake.push_http(
        "GET",
        &url,
        200,
        BTreeMap::new(),
        playback_value(true).to_string(),
    );
    let mut harness = initialized(fake);

    let frame = harness.open("now-playing", "", json!({}));
    assert_eq!(frame.nav, NavDirective::Replace);
    let detail = expect_detail(&frame);
    assert_eq!(detail.id, VIEW_NOW_PLAYING);
    assert_eq!(detail.title, "Midnight City");
    assert!(!detail.is_loading);
    assert!(frame.toast.is_none());
    assert_eq!(detail.content.metadata.len(), 9);

    let forced: Vec<_> = harness
        .fake
        .oauth_token_calls
        .iter()
        .filter(|call| call.force_refresh)
        .collect();
    assert_eq!(forced.len(), 1);
    assert_eq!(forced[0].provider, "spotify");
    assert_eq!(harness.fake.http_requests.len(), 2);
    assert_eq!(
        harness.fake.http_requests[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer access-token")
    );
    assert_eq!(
        harness.fake.http_requests[1]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer refreshed-token")
    );
    assert!(harness.rendered().iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::Detail(view)) if view.id == VIEW_NOW_PLAYING && view.is_loading
        )
    }));
}

#[test]
fn second_401_returns_reconnect_form_with_error_toast() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let url = spotify_url("/v1/me/player");
    let expired =
        json!({ "error": { "status": 401, "message": "The access token expired" } }).to_string();
    fake.set_http("GET", &url, 401, BTreeMap::new(), expired.clone());
    fake.push_http("GET", &url, 401, BTreeMap::new(), expired);
    let mut harness = initialized(fake);

    let frame = harness.open("now-playing", "", json!({}));
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.fields[0].id, "client_id");
    match &form.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "client-123"),
        other => panic!("unexpected field: {other:?}"),
    }
    let toast = frame.toast.as_ref().expect("reconnect toast");
    assert_eq!(toast.title, "Spotify session expired");
    assert_eq!(toast.style, ToastStyle::Error);
    assert_eq!(harness.fake.http_requests.len(), 2);
    assert_eq!(
        harness
            .fake
            .oauth_token_calls
            .iter()
            .filter(|call| call.force_refresh)
            .count(),
        1
    );
}

fn push_frame_is_loading(frame: &RenderFrame) -> bool {
    if frame.nav != NavDirective::Push {
        return false;
    }
    match frame.view.as_ref() {
        Some(View::List(view)) => view.is_loading,
        Some(View::Grid(view)) => view.is_loading,
        Some(View::Detail(view)) => view.is_loading,
        Some(View::Form(view)) => view.is_loading,
        None => false,
    }
}

fn assert_push_unauthorized_pops_to_root(action_id: &str, payload: Value, failing_path: &str) {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let url = spotify_url(failing_path);
    let expired =
        json!({ "error": { "status": 401, "message": "The access token expired" } }).to_string();
    fake.set_http("GET", &url, 401, BTreeMap::new(), expired.clone());
    fake.push_http("GET", &url, 401, BTreeMap::new(), expired);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();

    let frame = harness.action("library", VIEW_LIBRARY_SEARCH, "item-0", action_id, payload);
    assert_eq!(frame.nav, NavDirective::Replace);
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    let toast = frame.toast.as_ref().expect("reconnect toast");
    assert_eq!(toast.title, "Spotify session expired");
    assert_eq!(toast.style, ToastStyle::Error);

    let rendered = harness.rendered();
    let loading_index = rendered
        .iter()
        .position(push_frame_is_loading)
        .unwrap_or_else(|| panic!("{action_id}: missing loading push frame"));
    let pop_index = rendered
        .iter()
        .position(|frame| frame.nav == NavDirective::PopToRoot && frame.view.is_none())
        .unwrap_or_else(|| panic!("{action_id}: missing pop_to_root frame"));
    assert!(
        loading_index < pop_index,
        "{action_id}: pop_to_root must be emitted after the loading push"
    );
    assert_eq!(
        harness
            .fake
            .http_requests
            .iter()
            .filter(|request| request.url == url)
            .count(),
        2,
        "{action_id}: expected one transparent 401 retry"
    );

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.nav_stack.len(), 1);
    assert_eq!(plugin.root_view_id(), VIEW_ACCOUNT);
    assert!(matches!(
        plugin.nav_stack[0],
        ViewContext::Root(RootContext {
            kind: RootKind::Account
        })
    ));
}

#[test]
fn pushed_view_unauthorized_pops_to_root_before_reconnect_form() {
    assert_push_unauthorized_pops_to_root(
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
        "/v1/albums/album-1",
    );
    assert_push_unauthorized_pops_to_root(
        "album-details",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
        "/v1/albums/album-1",
    );
    assert_push_unauthorized_pops_to_root(
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
    );
    assert_push_unauthorized_pops_to_root(
        "open-artist",
        json!({
            "id": "artist-1",
            "title": "Daft Punk",
            "uri": "spotify:artist:artist-1",
            "image_url": "https://i.scdn.co/image/artist-1.jpg"
        }),
        "/v1/artists/artist-1",
    );
    assert_push_unauthorized_pops_to_root("switch-device", json!({}), "/v1/me/player/devices");
}

#[test]
fn idle_now_playing_lists_spotifast_soloist_devices_on_204() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(false)]),
    );
    let mut harness = initialized(fake);
    harness.notifications.clear();

    let frame = harness.open("now-playing", "", json!({}));
    assert_eq!(frame.nav, NavDirective::Replace);
    let detail = expect_detail(&frame);
    assert_eq!(detail.id, VIEW_NOW_PLAYING);
    assert_eq!(detail.title, "Now Playing");
    assert!(!detail.is_loading);
    let markdown = detail.content.markdown.as_deref().unwrap();
    assert!(markdown.contains("Nothing is playing right now"));
    assert!(markdown.contains("Spotifast (Soloist)"));
    assert!(markdown.contains("Spotifast / Soloist"));
    let tags = detail
        .content
        .metadata
        .iter()
        .find_map(|item| match item {
            MetadataItem::TagList { title, tags } => {
                (title == "Online Connect Devices").then_some(tags)
            }
            _ => None,
        })
        .expect("online device tags");
    assert_eq!(tags.len(), 2);
    assert_eq!(tags[0].text.as_deref(), Some("Spotifast (Soloist)"));
    assert_eq!(tags[0].tag.as_deref(), Some("Spotifast / Soloist"));
    let actions = panel_actions(detail.actions.as_ref().unwrap());
    let ids: Vec<&str> = actions.iter().map(|action| action.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["switch-device", "refresh-now-playing", "open-web"]
    );
    assert_eq!(actions[0].shortcut.as_deref(), Some("Ctrl+Shift+D"));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
        ]
    );
    let notifications = harness.rendered();
    assert!(notifications.iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::Detail(view)) if view.id == VIEW_NOW_PLAYING && view.is_loading
        )
    }));
}

#[test]
fn no_view_commands_use_bodyless_mutations_and_invalidate_liked_cache() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let mut harness = initialized(fake);

    fake_pause_responses(&mut harness.fake);
    harness.fake.http_requests.clear();
    let paused = harness.no_view("play-pause");
    let toast = paused.toast.expect("pause toast");
    assert_eq!(toast.title, "Paused");
    assert_eq!(toast.message.as_deref(), Some("Playback paused"));
    assert_eq!(toast.style, ToastStyle::Success);
    let pause_request = harness
        .fake
        .http_requests
        .iter()
        .find(|request| request.method == "PUT")
        .expect("pause PUT");
    assert_eq!(pause_request.url, spotify_url("/v1/me/player/pause"));
    assert!(pause_request.body.is_none());
    assert!(!pause_request.headers.contains_key("Content-Type"));

    fake_play_responses(&mut harness.fake);
    harness.fake.http_requests.clear();
    let played = harness.no_view("play-pause");
    let toast = played.toast.expect("play toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(toast.message.as_deref(), Some("Playback started"));
    let play_request = harness
        .fake
        .http_requests
        .iter()
        .find(|request| request.method == "PUT")
        .expect("play PUT");
    assert_eq!(play_request.url, spotify_url("/v1/me/player/play"));
    assert!(play_request.body.is_none());

    harness
        .fake
        .respond_status_path("POST", "/v1/me/player/next", 204);
    harness.fake.http_requests.clear();
    let next = harness.no_view("next-track");
    assert_eq!(next.toast.as_ref().unwrap().title, "Next Track");
    assert_eq!(
        next.toast.as_ref().unwrap().message.as_deref(),
        Some("Skipped to the next track")
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("POST".to_string(), spotify_url("/v1/me/player/next"))]
    );
    assert!(harness.fake.http_requests[0].body.is_none());

    harness
        .fake
        .respond_status_path("POST", "/v1/me/player/previous", 204);
    harness.fake.http_requests.clear();
    let previous = harness.no_view("prev-track");
    assert_eq!(previous.toast.as_ref().unwrap().title, "Previous Track");
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("POST".to_string(), spotify_url("/v1/me/player/previous"))]
    );
    assert!(harness.fake.http_requests[0].body.is_none());

    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", playback_value(true));
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/library/contains?uris=spotify%3Atrack%3Atrack-1",
        json!([false]),
    );
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/library?uris=spotify%3Atrack%3Atrack-1", 204);
    harness.fake.http_requests.clear();
    harness.fake.cache_deletes.clear();
    let liked = harness.no_view("like-current");
    let toast = liked.toast.expect("like toast");
    assert_eq!(toast.title, "Added to Liked Songs");
    assert_eq!(toast.message.as_deref(), Some("Midnight City"));
    assert_eq!(toast.style, ToastStyle::Success);
    let save_request = harness
        .fake
        .http_requests
        .iter()
        .find(|request| request.method == "PUT")
        .expect("save PUT");
    assert_eq!(
        save_request.url,
        spotify_url("/v1/me/library?uris=spotify%3Atrack%3Atrack-1")
    );
    assert!(save_request.body.is_none());
    assert!(
        harness
            .fake
            .cache_deletes
            .iter()
            .any(|key| key == CACHE_LIKED)
    );

    harness.fake.respond_json_path(
        "GET",
        "/v1/me/library/contains?uris=spotify%3Atrack%3Atrack-1",
        json!([true]),
    );
    harness.fake.respond_status_path(
        "DELETE",
        "/v1/me/library?uris=spotify%3Atrack%3Atrack-1",
        204,
    );
    harness.fake.http_requests.clear();
    harness.fake.cache_deletes.clear();
    let unliked = harness.no_view("like-current");
    let toast = unliked.toast.expect("unlike toast");
    assert_eq!(toast.title, "Removed from Liked Songs");
    let delete_request = harness
        .fake
        .http_requests
        .iter()
        .find(|request| request.method == "DELETE")
        .expect("unsave DELETE");
    assert_eq!(
        delete_request.url,
        spotify_url("/v1/me/library?uris=spotify%3Atrack%3Atrack-1")
    );
    assert!(delete_request.body.is_none());
    assert!(
        harness
            .fake
            .cache_deletes
            .iter()
            .any(|key| key == CACHE_LIKED)
    );
}

fn fake_pause_responses(fake: &mut FakeHost) {
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_status_path("PUT", "/v1/me/player/pause", 204);
}

fn fake_play_responses(fake: &mut FakeHost) {
    fake.respond_json_path("GET", "/v1/me/player", playback_value(false));
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
}

#[test]
fn disconnect_deletes_tokens_clears_cache_and_refreshes_form() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    for key in CACHE_KEYS {
        fake.cache.insert(key.to_string(), "[]".to_string());
    }
    let mut harness = initialized(fake);

    let opened = harness.open("account", "", json!({}));
    let form = expect_form(&opened);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.submit_label, "Save & Reconnect");
    let actions = form.actions.as_ref().expect("account actions");
    let flattened = panel_actions(actions);
    assert_eq!(flattened.len(), 2);
    assert_eq!(flattened[0].id, "open-dashboard");
    assert_eq!(flattened[1].id, "disconnect");
    assert_eq!(flattened[1].title, "Disconnect Spotify");
    assert_eq!(flattened[1].tone, Tone::Danger);
    let confirm = flattened[1].confirm.as_ref().expect("disconnect confirm");
    assert!(confirm.destructive);
    assert_eq!(confirm.confirm_label, "Disconnect");

    harness.notifications.clear();
    let disconnected = harness.action("account", VIEW_ACCOUNT, "", "disconnect", json!({}));
    let form = expect_form(&disconnected);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");
    assert_eq!(form.submit_label, "Connect Spotify");
    assert_eq!(form.fields.len(), 1);
    let remaining_actions = form.actions.as_ref().expect("quick actions remain");
    let remaining_ids: Vec<&str> = panel_actions(remaining_actions)
        .iter()
        .map(|action| action.id.as_str())
        .collect();
    assert_eq!(remaining_ids, vec!["back-to-step-2", "open-dashboard"]);
    let toast = disconnected.toast.as_ref().expect("disconnect toast");
    assert_eq!(toast.title, "Disconnected from Spotify");
    assert_eq!(toast.style, ToastStyle::Success);
    assert_eq!(disconnected.status_bar, Some(StatusBarUpdate::Clear));
    match &form.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "client-123"),
        other => panic!("unexpected client field: {other:?}"),
    }
    assert_eq!(harness.fake.oauth_deleted, vec!["spotify"]);
    assert!(harness.fake.token.is_none());
    assert!(harness.fake.cache.is_empty());
    let deleted: Vec<&str> = harness
        .fake
        .cache_deletes
        .iter()
        .map(String::as_str)
        .collect();
    for key in CACHE_KEYS {
        assert!(deleted.contains(&key), "cache key {key} was not deleted");
    }
    assert!(harness.fake.http_requests.is_empty());

    let reopened = harness.open("library", "", json!({}));
    let form = expect_form(&reopened);
    assert_eq!(form.title, "Step 3 of 3: Connect Spotify");
    assert_eq!(form.submit_label, "Connect Spotify");
    assert_eq!(form.fields.len(), 1);
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn disconnect_failure_keeps_tokens_and_reports_error() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    for key in CACHE_KEYS {
        fake.cache.insert(key.to_string(), "[]".to_string());
    }
    fake.fail_oauth_delete = true;
    let mut harness = initialized(fake);
    let opened = harness.open("account", "", json!({}));
    assert_eq!(expect_form(&opened).submit_label, "Save & Reconnect");

    let failed = harness.action("account", VIEW_ACCOUNT, "", "disconnect", json!({}));
    let form = expect_form(&failed);
    assert_eq!(form.submit_label, "Save & Reconnect");
    assert!(form.actions.is_some());
    let toast = failed.toast.as_ref().expect("disconnect error toast");
    assert_eq!(toast.title, "Could not disconnect Spotify");
    assert_eq!(toast.style, ToastStyle::Error);
    assert!(harness.fake.token.is_some());
    assert!(harness.fake.oauth_deleted.is_empty());
    assert!(harness.fake.cache_deletes.is_empty());
    assert_eq!(harness.fake.cache.len(), CACHE_KEYS.len());
}

#[test]
fn sync_library_indexes_connect_callbacks_and_open_context_pushes_album() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_1() }, { "album": album_2() }],
            "next": null,
            "total": 2
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        json!({
            "items": [playlist_1(), playlist_2()],
            "next": null,
            "total": 2
        }),
    );
    let mut harness = initialized(fake);

    let result = harness.index_sync("sync-library");
    assert_eq!(result.count, 4);
    assert_eq!(harness.fake.index_replace_calls, 1);
    let entries = harness
        .fake
        .index_entries
        .last()
        .expect("index entries")
        .clone();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].id, "spotify:playlist:playlist-1");
    assert_eq!(entries[1].id, "spotify:playlist:playlist-2");
    assert_eq!(entries[2].id, "spotify:album:album-1");
    assert_eq!(entries[3].id, "spotify:album:album-2");
    assert_eq!(
        entries[0].subtitle.as_deref(),
        Some("Spotify playlist - by Runecall")
    );
    for entry in &entries {
        assert!(entry.keywords.iter().any(|keyword| keyword == "spotifast"));
        assert!(entry.keywords.iter().any(|keyword| keyword == "soloist"));
        let ActionKind::Callback { payload } = &entry.action else {
            panic!("index entry {} must use a callback", entry.id);
        };
        assert_eq!(payload["command_id"], "library");
        assert_eq!(payload["action"], "open-context");
        assert_eq!(payload["arguments"]["action"], "open-context");
        assert_eq!(payload["arguments"]["kind"], payload["kind"]);
        assert_eq!(payload["arguments"]["id"], payload["id"]);
        assert_eq!(payload["arguments"]["uri"], payload["uri"]);
        assert_eq!(payload["arguments"]["title"], entry.title);
    }
    assert!(entries[0].icon.is_some());

    let album_entry = entries
        .iter()
        .find(|entry| entry.id == "spotify:album:album-1")
        .expect("album index entry");
    let ActionKind::Callback { payload } = &album_entry.action else {
        unreachable!("checked above");
    };
    let arguments = payload["arguments"].clone();

    let mut fake = harness.fake;
    fake.http_responses.clear();
    fake.http_requests.clear();
    fake.seed_home(true);
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_1(), track_2()]),
    );
    harness.fake = fake;
    harness.notifications.clear();

    let opened = harness.open("library", "", arguments);
    assert_eq!(opened.nav, NavDirective::Replace);
    let album = expect_list(&opened);
    assert_eq!(album.id, "album-album-1");
    assert_eq!(album.sections[0].items.len(), 2);
    let rendered = harness.rendered();
    assert!(rendered.iter().any(|frame| {
        frame.nav == NavDirective::Replace
            && matches!(
                frame.view.as_ref(),
                Some(View::List(view)) if view.id == VIEW_LIBRARY_SEARCH && !view.is_loading
            )
    }));
    assert!(rendered.iter().any(|frame| {
        frame.nav == NavDirective::Push
            && matches!(
                frame.view.as_ref(),
                Some(View::List(view)) if view.id == "album-album-1" && view.is_loading
            )
    }));

    let mut fake = harness.fake;
    fake.http_responses.clear();
    fake.http_requests.clear();
    no_active_device_error_queues(&mut fake);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(false)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play?device_id=soloist-id", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "album", "spotify:album:album-1"),
    );
    harness.fake = fake;
    harness.notifications.clear();

    let played = harness.action(
        "library",
        "album-album-1",
        "album-album-1-track-0",
        "play-track",
        json!({
            "id": "track-1",
            "uri": "spotify:track:track-1",
            "title": "Midnight City",
            "context_uri": "spotify:album:album-1",
            "position": 0
        }),
    );
    assert_eq!(played.nav, NavDirective::Replace);
    let album = expect_list(&played);
    let playing_badge = accessory_with_text(&album.sections[0].items[0].accessories, "Playing")
        .expect("playing album row badge");
    assert_eq!(playing_badge.tone, Tone::Success);
    let toast = played.toast.as_ref().expect("play toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(
        toast.message.as_deref(),
        Some("Playing on Spotifast (Soloist)")
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-id")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
        ]
    );
    assert_eq!(
        json_body(&harness.fake.http_requests[2]),
        json!({
            "context_uri": "spotify:album:album-1",
            "offset": { "uri": "spotify:track:track-1" }
        })
    );
}

#[test]
fn artist_view_loads_top_tracks_and_albums() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path("GET", "/v1/artists/artist-1", artist_1());
    fake.respond_json_path(
        "GET",
        "/v1/artists/artist-1/top-tracks?market=US",
        json!({ "tracks": [track_3(), track_1()] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/artists/artist-1/albums?include_groups=album,single&limit=20",
        json!({ "items": [album_2(), album_1()], "next": null, "total": 2 }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();

    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-artist-0",
        "open-artist",
        json!({
            "id": "artist-1",
            "title": "Daft Punk",
            "uri": "spotify:artist:artist-1",
            "image_url": "https://i.scdn.co/image/artist-1.jpg"
        }),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);
    let list = expect_list(&pushed);
    assert_eq!(list.id, "artist-artist-1");
    assert_eq!(list.title, "Daft Punk");
    assert_eq!(section_titles(list), vec!["Top Tracks", "Albums"]);
    assert_eq!(list.sections[0].items.len(), 2);
    assert_eq!(list.sections[1].items.len(), 2);
    let first_track_actions = item_actions(&list.sections[0].items[0]);
    assert_eq!(first_track_actions[0].id, "play-track");
    let play_payload = match &first_track_actions[0].kind {
        ActionKind::Callback { payload } => payload.clone(),
        other => panic!("unexpected artist track action: {other:?}"),
    };
    assert_eq!(play_payload["uri"], "spotify:track:track-3");
    assert!(play_payload.get("context_uri").is_none());
    assert!(play_payload.get("offset").is_none());
    let first_album_actions = item_actions(&list.sections[1].items[0]);
    assert_eq!(first_album_actions[0].id, "open-album");
    assert_eq!(first_album_actions[1].id, "play-album");
    assert!(harness.rendered().iter().any(|frame| {
        frame.nav == NavDirective::Push
            && matches!(
                frame.view.as_ref(),
                Some(View::List(view)) if view.id == "artist-artist-1" && view.is_loading
            )
    }));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/artists/artist-1")),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/top-tracks?market=US")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/albums?include_groups=album,single&limit=20")
            ),
        ]
    );

    harness.fake.http_requests.clear();
    no_active_device_error_queues(&mut harness.fake);
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(false)]),
    );
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/play?device_id=soloist-id", 204);
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 0,
            "item": track_3()
        }),
    );
    let played = harness.action(
        "library",
        "artist-artist-1",
        "artist-artist-1-track-0",
        "play-track",
        play_payload,
    );
    assert_eq!(played.nav, NavDirective::Noop);
    let toast = played.toast.as_ref().expect("artist top track play toast");
    assert_eq!(toast.title, "Playing");
    assert_eq!(
        toast.message.as_deref(),
        Some("Playing on Spotifast (Soloist)")
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
            ("GET".to_string(), spotify_url("/v1/me/player/devices")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/play?device_id=soloist-id")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
        ]
    );
    for index in [0, 2] {
        let body = json_body(&harness.fake.http_requests[index]);
        assert_eq!(body, json!({ "uris": ["spotify:track:track-3"] }));
        assert!(
            body.get("context_uri").is_none(),
            "artist top tracks must not send an artist context_uri"
        );
        assert!(
            body.get("offset").is_none(),
            "artist top tracks must not send an offset"
        );
    }
}

#[test]
fn sync_library_fills_capacity_across_pages() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let album_page = |start: usize, count: usize, next: Option<&str>| {
        let items: Vec<Value> = (start..start + count)
            .map(|index| {
                let mut album = album_1();
                album["id"] = json!(format!("album-{index}"));
                album["name"] = json!(format!("Album {index}"));
                album["uri"] = json!(format!("spotify:album:album-{index}"));
                json!({ "album": album })
            })
            .collect();
        json!({
            "items": items,
            "next": next,
            "total": 30
        })
    };
    let playlist_page = |start: usize, count: usize, next: Option<&str>| {
        let items: Vec<Value> = (start..start + count)
            .map(|index| {
                let mut playlist = playlist_1();
                playlist["id"] = json!(format!("playlist-{index}"));
                playlist["name"] = json!(format!("Playlist {index}"));
                playlist["uri"] = json!(format!("spotify:playlist:playlist-{index}"));
                playlist
            })
            .collect();
        json!({
            "items": items,
            "next": next,
            "total": 40
        })
    };
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        album_page(
            0,
            10,
            Some("https://api.spotify.com/v1/me/albums?offset=10&limit=50"),
        ),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=10",
        album_page(
            10,
            10,
            Some("https://api.spotify.com/v1/me/albums?offset=20&limit=50"),
        ),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=20",
        album_page(20, 10, None),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        playlist_page(
            0,
            25,
            Some("https://api.spotify.com/v1/me/playlists?offset=25&limit=50"),
        ),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=25",
        playlist_page(25, 15, None),
    );
    let mut harness = initialized(fake);

    let result = harness.index_sync("sync-library");
    assert_eq!(result.count, 50);
    assert_eq!(harness.fake.index_replace_calls, 1);
    let entries = harness.fake.index_entries.last().expect("index entries");
    assert_eq!(entries.len(), 50);
    assert_eq!(entries[0].id, "spotify:playlist:playlist-0");
    assert_eq!(entries[39].id, "spotify:playlist:playlist-39");
    assert_eq!(entries[40].id, "spotify:album:album-0");
    assert_eq!(entries[49].id, "spotify:album:album-9");
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            (
                "GET".to_string(),
                spotify_url("/v1/me/albums?limit=50&offset=0")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=0")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=25")
            ),
        ]
    );
}

#[test]
fn sync_library_preserves_existing_index_when_a_collection_fails() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_1() }],
            "next": null,
            "total": 1
        }),
    );
    fake.respond_error_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        500,
        "SERVER_ERROR",
        "Spotify is temporarily unavailable",
    );
    let mut harness = initialized(fake);

    let result = harness.index_sync("sync-library");
    assert_eq!(result.count, 0);
    assert_eq!(harness.fake.index_replace_calls, 0);
    assert!(harness.fake.index_entries.is_empty());
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            (
                "GET".to_string(),
                spotify_url("/v1/me/albums?limit=50&offset=0")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=0")
            ),
        ]
    );
}

#[test]
fn playlist_tracklist_paginates_after_fifty_tracks() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let first_page: Vec<Value> = (0..50)
        .map(|index| {
            if index % 2 == 0 {
                json!({ "item": track_1() })
            } else {
                json!({ "track": track_1() })
            }
        })
        .collect();
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
        json!({
            "items": first_page,
            "next": "https://api.spotify.com/v1/playlists/playlist-1/items?offset=50&limit=50",
            "total": 52
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=50",
        json!({
            "items": [{ "item": track_2() }, { "track": track_3() }],
            "next": null,
            "total": 52
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();

    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-playlist-0",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);
    let list = expect_list(&pushed);
    assert_eq!(list.id, "playlist-playlist-1");
    assert_eq!(list.title, "Focus Flow");
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("50"));
    assert_eq!(list.sections[0].items.len(), 50);
    let first_actions = item_actions(&list.sections[0].items[0]);
    assert_eq!(first_actions[0].id, "play-track");
    let first_payload = match &first_actions[0].kind {
        ActionKind::Callback { payload } => payload,
        other => panic!("unexpected play action: {other:?}"),
    };
    assert_eq!(first_payload["context_uri"], "spotify:playlist:playlist-1");
    assert_eq!(first_payload["position"], 0);
    let root_actions = panel_actions(list.root_actions.as_ref().expect("playlist root actions"));
    assert_eq!(root_actions[0].id, "play-playlist");
    assert!(harness.rendered().iter().any(|frame| {
        frame.nav == NavDirective::Push
            && matches!(
                frame.view.as_ref(),
                Some(View::List(view)) if view.id == "playlist-playlist-1" && view.is_loading
            )
    }));

    harness.fake.http_requests.clear();
    let more = harness.load_more("library", "playlist-playlist-1", Some("50"));
    let list = expect_list(&more);
    assert_eq!(list.sections[0].items.len(), 52);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(list.sections[0].items[51].title, "Instant Crush");
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/playlists/playlist-1/items?limit=50&offset=50")
        )]
    );
}

#[test]
fn remove_liked_action_deletes_track_and_adjusts_cursor() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=0",
        json!({
            "items": [{ "track": track_1() }, { "track": track_2() }],
            "next": "https://api.spotify.com/v1/me/tracks?offset=2&limit=50",
            "total": 3
        }),
    );
    fake.respond_status_path(
        "DELETE",
        "/v1/me/library?uris=spotify%3Atrack%3Atrack-1",
        204,
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let liked = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("liked"));
    let list = expect_list(&liked);
    assert_eq!(list.sections[0].items.len(), 2);
    assert_eq!(list.next_cursor.as_deref(), Some("2"));

    harness.fake.http_requests.clear();
    harness.fake.cache_deletes.clear();
    let removed = harness.action(
        "library",
        VIEW_LIBRARY_LIKED,
        "liked-0",
        "remove-liked",
        json!({
            "id": "track-1",
            "uri": "spotify:track:track-1",
            "title": "Midnight City"
        }),
    );
    assert_eq!(removed.nav, NavDirective::Replace);
    let list = expect_list(&removed);
    assert_eq!(list.id, VIEW_LIBRARY_LIKED);
    assert_eq!(list.sections[0].items.len(), 1);
    assert_eq!(list.sections[0].items[0].title, "Outro");
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("1"));
    let toast = removed.toast.as_ref().expect("remove toast");
    assert_eq!(toast.title, "Removed from Liked Songs");
    assert_eq!(toast.style, ToastStyle::Success);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "DELETE".to_string(),
            spotify_url("/v1/me/library?uris=spotify%3Atrack%3Atrack-1")
        )]
    );
    assert!(harness.fake.http_requests[0].body.is_none());
    assert!(
        harness
            .fake
            .cache_deletes
            .iter()
            .any(|key| key == CACHE_LIKED)
    );

    harness.fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=1",
        json!({
            "items": [{ "track": track_3() }],
            "next": null,
            "total": 2
        }),
    );
    harness.fake.http_requests.clear();
    let more = harness.load_more("library", VIEW_LIBRARY_LIKED, Some("2"));
    let list = expect_list(&more);
    assert_eq!(list.sections[0].items.len(), 2);
    assert_eq!(list.sections[0].items[0].title, "Outro");
    assert_eq!(list.sections[0].items[1].title, "Instant Crush");
    assert!(!list.has_more);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/me/tracks?limit=50&offset=1")
        )]
    );
}

#[test]
fn playlist_items_forbidden_explains_developer_mode_restriction() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_error_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
        403,
        "FORBIDDEN",
        "Forbidden",
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();

    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-playlist-0",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);
    let list = expect_list(&pushed);
    assert_eq!(list.id, "playlist-playlist-1");
    let empty = list.empty_state.as_ref().expect("playlist error state");
    let description = empty
        .description
        .as_deref()
        .expect("friendly error message");
    assert!(description.contains("Developer Mode"));
    assert!(description.contains("other users"));
    assert!(description.contains("playlist you own"));
    let toast = pushed.toast.as_ref().expect("playlist error toast");
    assert_eq!(toast.title, "Spotify request failed");
    assert_eq!(toast.message.as_deref(), Some(description));
    assert_eq!(toast.style, ToastStyle::Error);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/playlists/playlist-1/items?limit=50&offset=0")
        )]
    );
}

fn assert_artist_top_tracks_search_fallback(top_status: u16, reason: &str) {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path("GET", "/v1/artists/artist-1", artist_1());
    fake.respond_error_path(
        "GET",
        "/v1/artists/artist-1/top-tracks?market=US",
        top_status,
        reason,
        "Top tracks are unavailable in Developer Mode",
    );
    fake.respond_json_path(
        "GET",
        "/v1/search?q=artist%3A%22Daft%20Punk%22&type=track&limit=10",
        json!({
            "tracks": {
                "items": [other_artist_track(), track_3(), track_1()]
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/artists/artist-1/albums?include_groups=album,single&limit=20",
        json!({ "items": [album_2()], "next": null, "total": 1 }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();

    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-artist-0",
        "open-artist",
        json!({
            "id": "artist-1",
            "title": "Daft Punk",
            "uri": "spotify:artist:artist-1",
            "image_url": "https://i.scdn.co/image/artist-1.jpg"
        }),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);
    let list = expect_list(&pushed);
    assert_eq!(list.id, "artist-artist-1");
    assert_eq!(section_titles(list), vec!["Top Tracks", "Albums"]);
    assert_eq!(list.sections[0].items.len(), 1);
    assert_eq!(list.sections[0].items[0].title, "Instant Crush");
    assert_eq!(list.sections[1].items.len(), 1);
    assert_eq!(list.sections[1].items[0].title, "Random Access Memories");
    let top_actions = item_actions(&list.sections[0].items[0]);
    let play_payload = match &top_actions[0].kind {
        ActionKind::Callback { payload } => payload,
        other => panic!("unexpected fallback top track action: {other:?}"),
    };
    assert_eq!(play_payload["uri"], "spotify:track:track-3");
    assert!(play_payload.get("context_uri").is_none());
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/artists/artist-1")),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/top-tracks?market=US")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/search?q=artist%3A%22Daft%20Punk%22&type=track&limit=10")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/albums?include_groups=album,single&limit=20")
            ),
        ]
    );
}

#[test]
fn artist_view_falls_back_to_search_for_top_tracks_403_and_404() {
    assert_artist_top_tracks_search_fallback(403, "FORBIDDEN");
    assert_artist_top_tracks_search_fallback(404, "NOT_FOUND");
}

#[test]
fn artist_top_tracks_unauthorized_does_not_fall_back_to_search() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path("GET", "/v1/artists/artist-1", artist_1());
    let top_tracks_url = spotify_url("/v1/artists/artist-1/top-tracks?market=US");
    let expired =
        json!({ "error": { "status": 401, "message": "The access token expired" } }).to_string();
    fake.set_http(
        "GET",
        &top_tracks_url,
        401,
        BTreeMap::new(),
        expired.clone(),
    );
    fake.push_http("GET", &top_tracks_url, 401, BTreeMap::new(), expired);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-artist-0",
        "open-artist",
        json!({
            "id": "artist-1",
            "title": "Daft Punk",
            "uri": "spotify:artist:artist-1",
            "image_url": "https://i.scdn.co/image/artist-1.jpg"
        }),
    );
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    let toast = frame.toast.as_ref().expect("reconnect toast");
    assert_eq!(toast.title, "Spotify session expired");
    assert_eq!(toast.style, ToastStyle::Error);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/artists/artist-1")),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/top-tracks?market=US")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/artists/artist-1/top-tracks?market=US")
            ),
        ]
    );
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("/v1/search"))
    );
}

#[test]
fn launch_refresh_failure_clears_token_and_shows_expired_toast_on_setup_form() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.oauth_token_error = Some("OAuth refresh failed: invalid_grant (HTTP 400)".to_string());
    let mut harness = initialized(fake);

    let frame = harness.open("library", "", json!({}));
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.submit_label, "Connect Spotify");
    match &form.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "client-123"),
        other => panic!("unexpected client field: {other:?}"),
    }
    let toast = frame.toast.as_ref().expect("expired-session toast");
    assert_eq!(
        toast.title,
        "Spotify session expired - press Enter to reconnect"
    );
    assert_eq!(toast.style, ToastStyle::Error);
    assert_eq!(frame.status_bar, Some(StatusBarUpdate::Clear));
    assert!(harness.fake.token.is_none());
    assert_eq!(harness.fake.oauth_deleted, vec!["spotify"]);
    assert!(harness.fake.http_requests.is_empty());

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(!plugin.connected);
    assert_eq!(plugin.root_view_id(), VIEW_ACCOUNT);
    assert_eq!(plugin.nav_stack.len(), 1);
}

#[test]
fn mid_session_refresh_failure_clears_token_and_routes_action_to_prefilled_form() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(true);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.notifications.clear();
    harness.fake.http_requests.clear();
    harness.fake.oauth_deleted.clear();
    harness.fake.oauth_token_error =
        Some("OAuth refresh failed: invalid_grant (HTTP 401)".to_string());

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-track-0",
        "play-track",
        json!({
            "id": "track-1",
            "uri": "spotify:track:track-1",
            "title": "Midnight City"
        }),
    );
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.submit_label, "Connect Spotify");
    match &form.fields[0].kind {
        FormFieldKind::Text { value, .. } => assert_eq!(value, "client-123"),
        other => panic!("unexpected client field: {other:?}"),
    }
    let toast = frame.toast.as_ref().expect("expired-session toast");
    assert_eq!(toast.title, "Spotify session expired");
    assert_eq!(
        toast.message.as_deref(),
        Some("Spotify session expired. Reconnect your account.")
    );
    assert_eq!(toast.style, ToastStyle::Error);
    assert_eq!(frame.status_bar, Some(StatusBarUpdate::Clear));
    assert!(harness.fake.token.is_none());
    assert_eq!(harness.fake.oauth_deleted, vec!["spotify"]);
    assert!(harness.fake.http_requests.is_empty());

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(!plugin.connected);
    assert_eq!(plugin.root_view_id(), VIEW_ACCOUNT);
    assert_eq!(plugin.nav_stack.len(), 1);
}

#[test]
fn shutdown_returns_clean_result() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(true);
    let mut harness = initialized(fake);
    let frame = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&frame).id, VIEW_LIBRARY_SEARCH);
    harness.shutdown();
    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(plugin.nav_stack.is_empty());
}

fn status_playback(
    playing: bool,
    duration_ms: u64,
    progress_ms: u64,
    image_url: Option<&str>,
) -> Playback {
    Playback {
        is_playing: playing,
        progress_ms,
        shuffle_state: false,
        repeat_state: "off".to_string(),
        device: None,
        item: Some(Track {
            id: "track-1".to_string(),
            name: "Midnight City".to_string(),
            uri: "spotify:track:track-1".to_string(),
            duration_ms,
            explicit: false,
            artists: vec!["M83".to_string()],
            album_id: Some("album-1".to_string()),
            album_name: Some("Hurry Up, We're Dreaming".to_string()),
            image_url: image_url.map(str::to_string),
            external_url: None,
            is_episode: false,
            track_number: 1,
            playlist_position: None,
            context_uri: None,
        }),
        context_type: None,
        context_uri: None,
    }
}

#[test]
fn status_bar_builds_playing_paused_and_none_states() {
    let playing = status_playback(
        true,
        234_000,
        102_000,
        Some("https://i.scdn.co/image/track-1.jpg"),
    );
    let bar = views::build_now_playing_status_bar(Some(&playing)).expect("playing status bar");
    assert_eq!(bar.title, "Midnight City");
    assert_eq!(bar.subtitle.as_deref(), Some("M83"));
    assert_eq!(bar.elapsed_secs, Some(102));
    assert_eq!(bar.total_secs, Some(234));
    assert_eq!(
        bar.icon.as_ref().unwrap().source,
        IconSource::Url("https://i.scdn.co/image/track-1.jpg".to_string())
    );
    let progress = bar.progress.expect("progress");
    assert!((progress - (102_000.0_f32 / 234_000.0)).abs() < 0.0001);
    let rate = bar.progress_per_sec.expect("progress rate");
    assert!((rate - (1000.0_f32 / 234_000.0)).abs() < 0.0001);
    assert_eq!(
        bar.activity,
        Some(StatusActivity::Equalizer { active: true })
    );
    assert_eq!(bar.actions.len(), 9);

    let toggle = &bar.actions[0];
    assert_eq!(toggle.id, "status-toggle-playback");
    assert_eq!(toggle.title, "Pause");
    assert_eq!(toggle.shortcut.as_deref(), Some("Alt+1"));
    assert_eq!(
        toggle.icon.as_ref().unwrap().source,
        IconSource::Named("pause".to_string())
    );
    match &toggle.kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected status toggle action: {other:?}"),
    }

    let previous = &bar.actions[1];
    assert_eq!(previous.id, "status-prev-track");
    assert_eq!(previous.title, "Previous");
    assert_eq!(previous.shortcut.as_deref(), Some("Alt+2"));
    assert_eq!(
        previous.icon.as_ref().unwrap().source,
        IconSource::Named("skip-back".to_string())
    );
    match &previous.kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected status previous action: {other:?}"),
    }

    let next = &bar.actions[2];
    assert_eq!(next.id, "status-next-track");
    assert_eq!(next.title, "Next");
    assert_eq!(next.shortcut.as_deref(), Some("Alt+3"));
    assert_eq!(
        next.icon.as_ref().unwrap().source,
        IconSource::Named("skip-forward".to_string())
    );
    match &next.kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected status next action: {other:?}"),
    }

    let shuffle = &bar.actions[7];
    assert_eq!(shuffle.id, "status-toggle-shuffle");
    assert_eq!(shuffle.title, "Shuffle Off");
    assert_eq!(shuffle.shortcut.as_deref(), Some("Alt+H"));
    assert_eq!(shuffle.tone, Tone::Muted);
    assert_eq!(
        shuffle.icon.as_ref().unwrap().source,
        IconSource::Named("shuffle".to_string())
    );
    match &shuffle.kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected status shuffle action: {other:?}"),
    }

    let mut shuffle_on = playing.clone();
    shuffle_on.shuffle_state = true;
    let shuffle = &bar_from(&shuffle_on).actions[7];
    assert_eq!(shuffle.title, "Shuffle");
    assert_eq!(shuffle.tone, Tone::Success);
    assert_eq!(
        shuffle.icon.as_ref().unwrap().source,
        IconSource::Named("shuffle".to_string())
    );

    let repeat = &bar.actions[8];
    assert_eq!(repeat.id, "status-cycle-repeat");
    assert_eq!(repeat.title, "Repeat Off");
    assert_eq!(repeat.shortcut.as_deref(), Some("Alt+R"));
    assert_eq!(repeat.tone, Tone::Muted);
    assert_eq!(
        repeat.icon.as_ref().unwrap().source,
        IconSource::Named("repeat-off".to_string())
    );
    match &repeat.kind {
        ActionKind::Callback { payload } => assert_eq!(payload, &json!({})),
        other => panic!("unexpected status repeat action: {other:?}"),
    }

    let mut repeat_context = playing.clone();
    repeat_context.repeat_state = "context".to_string();
    let context_repeat = &bar_from(&repeat_context).actions[8];
    assert_eq!(context_repeat.title, "Repeat");
    assert_eq!(context_repeat.tone, Tone::Success);
    assert_eq!(
        context_repeat.icon.as_ref().unwrap().source,
        IconSource::Named("repeat".to_string())
    );

    let mut repeat_track = playing.clone();
    repeat_track.repeat_state = "track".to_string();
    let track_repeat = &bar_from(&repeat_track).actions[8];
    assert_eq!(track_repeat.title, "Repeat One");
    assert_eq!(track_repeat.tone, Tone::Success);
    assert_eq!(
        track_repeat.icon.as_ref().unwrap().source,
        IconSource::Named("repeat-one".to_string())
    );

    let paused = status_playback(false, 234_000, 102_000, None);
    let bar = views::build_now_playing_status_bar(Some(&paused)).expect("paused status bar");
    assert_eq!(bar.progress_per_sec, None);
    assert!(bar.progress.is_some());
    assert_eq!(
        bar.activity,
        Some(StatusActivity::Equalizer { active: false })
    );
    assert_eq!(
        bar.icon.as_ref().unwrap().source,
        IconSource::Named("music".to_string())
    );
    assert_eq!(bar.actions[0].title, "Play");
    assert_eq!(
        bar.actions[0].icon.as_ref().unwrap().source,
        IconSource::Named("play".to_string())
    );

    let no_duration = status_playback(true, 0, 5000, None);
    let bar = views::build_now_playing_status_bar(Some(&no_duration)).expect("zero duration bar");
    assert_eq!(bar.subtitle.as_deref(), Some("M83"));
    assert_eq!(bar.progress, None);
    assert_eq!(bar.progress_per_sec, None);

    assert!(views::build_now_playing_status_bar(None).is_none());
    let mut without_item = status_playback(true, 234_000, 0, None);
    without_item.item = None;
    assert!(views::build_now_playing_status_bar(Some(&without_item)).is_none());

    let frame = views::apply_status_bar(RenderFrame::noop(), Some(&playing));
    assert_eq!(
        frame.status_bar,
        Some(StatusBarUpdate::Set(bar_from(&playing)))
    );
    let cleared = views::apply_status_bar(frame, None);
    assert_eq!(cleared.status_bar, Some(StatusBarUpdate::Clear));
}

fn bar_from(playback: &Playback) -> StatusBar {
    views::build_now_playing_status_bar(Some(playback)).expect("status bar")
}

#[test]
fn status_bar_actions_route_and_refresh_status() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(true);
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "album", "spotify:album:album-1"),
    );
    fake.respond_status_path("PUT", "/v1/me/player/pause", 204);
    fake.respond_status_path("POST", "/v1/me/player/next", 204);
    fake.respond_status_path("POST", "/v1/me/player/previous", 204);
    fake.respond_status_path("PUT", "/v1/me/player/seek?position_ms=0", 204);
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let Some(StatusBarUpdate::Set(home_bar)) = home.status_bar.as_ref() else {
        panic!("home frame should set the status bar");
    };
    assert_eq!(home_bar.title, "Midnight City");
    assert_eq!(home_bar.actions.len(), 9);
    assert_eq!(home_bar.actions[0].shortcut.as_deref(), Some("Alt+1"));
    harness.clear_captures();

    let paused = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-playback",
        json!({}),
    );
    assert_eq!(paused.nav, NavDirective::Replace);
    assert_eq!(paused.toast.as_ref().unwrap().title, "Paused");
    match paused.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[0].title, "Play");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: false })
            );
        }
        other => panic!("unexpected status bar update: {other:?}"),
    }
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("PUT".to_string(), spotify_url("/v1/me/player/pause")),
        ]
    );

    harness.fake.http_requests.clear();
    let next = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-next-track",
        json!({}),
    );
    assert_eq!(next.toast.as_ref().unwrap().title, "Next Track");
    assert!(matches!(next.status_bar, Some(StatusBarUpdate::Set(_))));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("POST".to_string(), spotify_url("/v1/me/player/next")),
            ("GET".to_string(), spotify_url("/v1/me/player")),
        ]
    );

    harness.fake.http_requests.clear();
    let previous = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-prev-track",
        json!({}),
    );
    assert_eq!(previous.toast.as_ref().unwrap().title, "Previous Track");
    assert!(matches!(previous.status_bar, Some(StatusBarUpdate::Set(_))));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("POST".to_string(), spotify_url("/v1/me/player/previous")),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("POST".to_string(), spotify_url("/v1/me/player/previous")),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("PUT".to_string(), spotify_url("/v1/me/player/play")),
        ]
    );
}

#[test]
fn home_now_playing_shows_playing_playlist_row_and_caches_metadata() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "playlist", "spotify:playlist:playlist-1"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1?fields=id,name,uri,images,owner(display_name)",
        playlist_1(),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    assert_eq!(section_titles(list), vec!["Now Playing"]);
    let now = &list.sections[0].items;
    assert_eq!(now.len(), 2);

    let context_item = &now[0];
    assert_eq!(context_item.id, "home-now-playing-context");
    assert_eq!(context_item.title, "Focus Flow");
    assert_eq!(
        context_item.icon.as_ref().unwrap().source,
        IconSource::Url("https://i.scdn.co/image/playlist-1.jpg".to_string())
    );
    let badge = accessory_with_text(&context_item.accessories, "Playing Playlist")
        .expect("playing playlist badge");
    assert_eq!(badge.tone, Tone::Success);
    let context_actions = item_actions(context_item);
    assert_eq!(context_actions[0].id, "open-playlist");
    match &context_actions[0].kind {
        ActionKind::Callback { payload } => {
            assert_eq!(payload["id"], "playlist-1");
            assert_eq!(payload["title"], "Focus Flow");
            assert_eq!(payload["uri"], "spotify:playlist:playlist-1");
            assert_eq!(
                payload["image_url"],
                "https://i.scdn.co/image/playlist-1.jpg"
            );
        }
        other => panic!("unexpected playing playlist action: {other:?}"),
    }

    let track_item = &now[1];
    assert_eq!(track_item.id, "home-now-playing");
    let track_actions = item_actions(track_item);
    assert_eq!(track_actions[0].id, "toggle-playback");
    assert_eq!(track_actions[1].id, "open-playlist");
    match &track_actions[1].kind {
        ActionKind::Callback { payload } => assert_eq!(payload["id"], "playlist-1"),
        other => panic!("unexpected track secondary action: {other:?}"),
    }
    assert_eq!(track_actions[2].id, "open-album");
    assert_eq!(
        harness
            .fake
            .http_requests
            .iter()
            .filter(|request| request.url.contains("/v1/playlists/playlist-1?fields="))
            .count(),
        1
    );

    harness.clear_captures();
    let reopened = harness.open("library", "", json!({}));
    assert_eq!(reopened.nav, NavDirective::Noop);
    assert!(reopened.view.is_none());
    let cached = harness
        .rendered()
        .into_iter()
        .find_map(|frame| match frame.view {
            Some(View::List(list)) => Some(list),
            _ => None,
        })
        .expect("cached home frame");
    assert!(!cached.is_loading);
    assert_eq!(cached.sections[0].items[0].title, "Focus Flow");
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| { !request.url.contains("/v1/playlists/playlist-1?fields=") })
    );
}

#[test]
fn home_now_playing_shows_album_context_without_extra_api_calls() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    seed_context_cache(&mut fake, "spotify:album:album-1", "album", Vec::new(), 0);
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(false, "album", "spotify:album:album-1"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    let now = &list.sections[0].items;
    assert_eq!(now.len(), 2);

    let context_item = &now[0];
    assert_eq!(context_item.id, "home-now-playing-context");
    assert_eq!(context_item.title, "Hurry Up, We're Dreaming");
    let badge =
        accessory_with_text(&context_item.accessories, "Paused").expect("paused album badge");
    assert_eq!(badge.tone, Tone::Muted);
    let context_actions = item_actions(context_item);
    assert_eq!(context_actions[0].id, "open-album");
    match &context_actions[0].kind {
        ActionKind::Callback { payload } => assert_eq!(payload["id"], "album-1"),
        other => panic!("unexpected playing album action: {other:?}"),
    }
    let track_actions = item_actions(&now[1]);
    assert_eq!(track_actions[0].id, "toggle-playback");
    assert_eq!(track_actions[1].id, "open-album");
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("/v1/playlists/")
                && !request.url.contains("/v1/albums/"))
    );
}

#[test]
fn playlist_and_saved_album_grids_promote_active_items_with_badges() {
    let mut playlist_fake = FakeHost::default();
    playlist_fake.seed_connected();
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "playlist", "spotify:playlist:playlist-1"),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1?fields=id,name,uri,images,owner(display_name)",
        playlist_1(),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        json!({
            "items": [playlist_2(), playlist_1()],
            "next": null,
            "total": 2
        }),
    );
    let mut playlists = initialized(playlist_fake);
    let home = playlists.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let grid_frame =
        playlists.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("playlists"));
    let grid = expect_grid(&grid_frame);
    assert_eq!(grid.sections[0].items.len(), 2);
    let first = &grid.sections[0].items[0];
    let second = &grid.sections[0].items[1];
    assert_eq!(first.title, "Focus Flow");
    assert_eq!(second.title, "Night Drive");
    let badge = first.badge.as_ref().expect("playing badge");
    assert_eq!(badge.text.as_deref(), Some("Playing"));
    assert_eq!(badge.tone, Tone::Success);
    assert_eq!(
        panel_actions(first.actions.as_ref().unwrap())[0].id,
        "open-playlist"
    );
    assert_eq!(
        second.badge.as_ref().unwrap().text.as_deref(),
        Some("5 tracks")
    );

    let mut album_fake = FakeHost::default();
    album_fake.seed_connected();
    album_fake.seed_home(false);
    album_fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_2() }, { "album": album_1() }],
            "next": null,
            "total": 2
        }),
    );
    let mut albums = initialized(album_fake);
    let home = albums.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let grid_frame = albums.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("albums"));
    let grid = expect_grid(&grid_frame);
    let first = &grid.sections[0].items[0];
    let second = &grid.sections[0].items[1];
    // Playing a playlist must not promote or badge an album in Saved Albums.
    assert_eq!(first.title, "Random Access Memories");
    assert_eq!(second.title, "Hurry Up, We're Dreaming");
    assert_eq!(first.badge.as_ref().unwrap().text.as_deref(), Some("2013"));
    assert_eq!(
        panel_actions(first.actions.as_ref().unwrap())[0].id,
        "open-album"
    );
    assert_eq!(second.badge.as_ref().unwrap().text.as_deref(), Some("2011"));
}

#[test]
fn active_track_rows_show_playing_or_paused_badge_in_playlist_and_album_views() {
    let mut playlist_fake = FakeHost::default();
    playlist_fake.seed_connected();
    let mut playing_playlist =
        playback_with_context(true, "playlist", "spotify:playlist:playlist-1");
    playing_playlist["item"] = track_2();
    playlist_fake.respond_json_path("GET", "/v1/me/player", playing_playlist);
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1?fields=id,name,uri,images,owner(display_name)",
        playlist_1(),
    );
    playlist_fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
        json!({
            "items": [{ "item": track_1() }, { "item": track_2() }],
            "next": null,
            "total": 2
        }),
    );
    let mut harness = initialized(playlist_fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing-context",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    let list = expect_list(&pushed);
    assert_eq!(list.id, "playlist-playlist-1");
    assert!(!accessory_has_text(
        &list.sections[0].items[0].accessories,
        "Playing"
    ));
    let playing_badge = accessory_with_text(&list.sections[0].items[1].accessories, "Playing")
        .expect("playing row badge");
    assert_eq!(playing_badge.tone, Tone::Success);

    let mut album_fake = FakeHost::default();
    album_fake.seed_connected();
    let mut paused_album = playback_with_context(false, "album", "spotify:album:album-1");
    paused_album["item"] = track_2();
    album_fake.respond_json_path("GET", "/v1/me/player", paused_album);
    album_fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    album_fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    album_fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_1(), track_2()]),
    );
    let mut harness = initialized(album_fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing-context",
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    let list = expect_list(&pushed);
    assert_eq!(list.id, "album-album-1");
    assert!(!accessory_has_text(
        &list.sections[0].items[0].accessories,
        "Paused"
    ));
    let paused_badge = accessory_with_text(&list.sections[0].items[1].accessories, "Paused")
        .expect("paused row badge");
    assert_eq!(paused_badge.tone, Tone::Muted);
}

#[test]
fn compact_all_search_promotes_top_result_and_limits_each_section() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        &search_path("Hail%20The%20Sun"),
        search_results_fixture(),
    );
    fake.respond_json_path(
        "GET",
        &search_path("Blue%20Album"),
        search_results_fixture(),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let home_list = expect_list(&home);
    let home_filter = home_list.filter_dropdown.as_ref().expect("home tabs");
    let home_labels: Vec<&str> = home_filter
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(
        home_labels,
        vec!["Home", "Saved Albums", "Playlists", "Liked Songs"]
    );
    harness.clear_captures();

    let searched = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "Hail The Sun", None);
    let list = expect_list(&searched);
    assert_eq!(list.id, "library-search-all");
    assert_eq!(
        section_titles(list),
        vec!["Top Result", "Tracks", "Albums", "Artists", "Playlists"]
    );
    let top = &list.sections[0].items[0];
    assert_eq!(top.title, "Hail The Sun");
    assert!(accessory_has_tag(&top.accessories, "Top Result"));
    let top_actions = item_actions(top);
    assert_eq!(top_actions[0].id, "open-artist");
    assert_eq!(list.sections[1].items.len(), 3);
    assert_eq!(list.sections[2].items.len(), 3);
    assert_eq!(list.sections[3].items.len(), 3);
    assert_eq!(list.sections[4].items.len(), 3);
    assert!(
        list.sections[3]
            .items
            .iter()
            .all(|item| item.title != "Hail The Sun")
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url(&search_path("Hail%20The%20Sun"))
        )]
    );

    harness.fake.http_requests.clear();
    let searched = harness.search_changed("library", "library-search-all", "Blue Album", None);
    let list = expect_list(&searched);
    assert_eq!(section_titles(list)[0], "Top Result");
    let top = &list.sections[0].items[0];
    assert_eq!(top.title, "Blue Album");
    assert!(accessory_has_tag(&top.accessories, "Top Result"));
    assert_eq!(item_actions(top)[0].id, "open-album");
    let albums_section = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Albums"))
        .expect("albums section");
    assert_eq!(albums_section.items.len(), 3);
    assert!(
        albums_section
            .items
            .iter()
            .all(|item| item.title != "Blue Album")
    );
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("GET".to_string(), spotify_url(&search_path("Blue%20Album")))]
    );
}

#[test]
fn dynamic_search_scope_tabs_reuse_cached_results_and_render_grids() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        &search_path("Hail%20The%20Sun"),
        search_results_fixture(),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let searched = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "Hail The Sun", None);
    assert_eq!(expect_list(&searched).id, "library-search-all");
    harness.fake.http_requests.clear();

    let tracks_frame = harness.search_changed(
        "library",
        "library-search-all",
        "Hail The Sun",
        Some("tracks"),
    );
    let tracks = expect_list(&tracks_frame);
    assert_eq!(tracks.id, "library-search-tracks");
    assert_eq!(
        tracks.filter_dropdown.as_ref().unwrap().value.as_deref(),
        Some("tracks")
    );
    assert_eq!(section_titles(tracks), vec!["Tracks"]);
    assert_eq!(tracks.sections[0].items.len(), 4);
    assert_eq!(tracks.sections[0].items[0].title, "Track One");

    let artists_frame = harness.search_changed(
        "library",
        "library-search-tracks",
        "Hail The Sun",
        Some("artists"),
    );
    let artists = expect_list(&artists_frame);
    assert_eq!(artists.id, "library-search-artists");
    assert_eq!(section_titles(artists), vec!["Artists"]);
    assert_eq!(artists.sections[0].items.len(), 4);
    assert!(
        artists.sections[0]
            .items
            .iter()
            .any(|item| item.title == "Hail The Sun")
    );

    let albums_frame = harness.search_changed(
        "library",
        "library-search-artists",
        "Hail The Sun",
        Some("albums"),
    );
    let albums = expect_grid(&albums_frame);
    assert_eq!(albums.id, "library-search-albums");
    assert_eq!(albums.columns, 5);
    assert_eq!(albums.aspect, GridAspect::Square);
    assert_eq!(albums.fit, ImageFit::Cover);
    assert!(!albums.client_filtering);
    assert_eq!(
        albums.filter_dropdown.as_ref().unwrap().value.as_deref(),
        Some("albums")
    );
    assert_eq!(albums.items_len_for_test(), 4);
    let first_album_actions = panel_actions(albums.sections[0].items[0].actions.as_ref().unwrap());
    assert_eq!(first_album_actions[0].id, "open-album");
    assert_eq!(first_album_actions[1].id, "play-album");

    let playlists_frame = harness.search_changed(
        "library",
        "library-search-albums",
        "Hail The Sun",
        Some("playlists"),
    );
    let playlists = expect_grid(&playlists_frame);
    assert_eq!(playlists.id, "library-search-playlists");
    assert!(!playlists.client_filtering);
    assert_eq!(playlists.items_len_for_test(), 4);
    let first_playlist_actions =
        panel_actions(playlists.sections[0].items[0].actions.as_ref().unwrap());
    assert_eq!(first_playlist_actions[0].id, "open-playlist");
    assert_eq!(first_playlist_actions[1].id, "play-playlist");

    let all_frame = harness.search_changed(
        "library",
        "library-search-playlists",
        "Hail The Sun",
        Some("all"),
    );
    let all = expect_list(&all_frame);
    assert_eq!(all.id, "library-search-all");
    assert_eq!(section_titles(all)[0], "Top Result");

    assert!(
        harness.fake.http_requests.is_empty(),
        "switching scopes must reuse cached SearchResults"
    );
}

#[test]
fn inline_prefixes_prompt_and_switch_scopes_without_extra_api_calls() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        &search_path("Hail%20The%20Sun"),
        search_results_fixture(),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.fake.http_requests.clear();

    let prompt_cases = [
        ("a", "albums", "Keep typing to search albums..."),
        ("album", "albums", "Keep typing to search albums..."),
        ("ar", "artists", "Keep typing to search artists..."),
        ("artist", "artists", "Keep typing to search artists..."),
        ("p", "playlists", "Keep typing to search playlists..."),
        (
            "playlist",
            "playlists",
            "Keep typing to search playlists...",
        ),
        ("t", "tracks", "Keep typing to search tracks..."),
        ("track", "tracks", "Keep typing to search tracks..."),
    ];
    let mut current_view = "library-search".to_string();
    for (raw, scope_id, title) in prompt_cases {
        let frame = harness.search_changed("library", &current_view, raw, None);
        let list = expect_list(&frame);
        assert_eq!(list.id, format!("library-search-{scope_id}"));
        assert_eq!(
            list.filter_dropdown.as_ref().unwrap().value.as_deref(),
            Some(scope_id)
        );
        let empty = list.empty_state.as_ref().expect("prefix prompt");
        assert_eq!(empty.title, title);
        assert_eq!(frame.search_text.as_deref(), Some(raw));
        current_view = list.id.clone();
    }
    assert!(
        harness.fake.http_requests.is_empty(),
        "prefix-only prompts must not call Spotify"
    );

    let albums_frame = harness.search_changed("library", &current_view, "a Hail The Sun", None);
    let albums = expect_grid(&albums_frame);
    assert_eq!(albums.id, "library-search-albums");
    assert_eq!(albums.items_len_for_test(), 4);
    assert_eq!(albums_frame.search_text.as_deref(), Some("a Hail The Sun"));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url(&search_path("Hail%20The%20Sun"))
        )]
    );

    harness.fake.http_requests.clear();
    let artists_frame =
        harness.search_changed("library", "library-search-albums", "ar Hail The Sun", None);
    let artists = expect_list(&artists_frame);
    assert_eq!(artists.id, "library-search-artists");
    assert_eq!(artists.sections[0].items.len(), 4);
    assert_eq!(
        artists_frame.search_text.as_deref(),
        Some("ar Hail The Sun")
    );

    let playlists_frame =
        harness.search_changed("library", "library-search-artists", "p Hail The Sun", None);
    let playlists = expect_grid(&playlists_frame);
    assert_eq!(playlists.id, "library-search-playlists");
    assert_eq!(playlists.items_len_for_test(), 4);

    let tracks_frame = harness.search_changed(
        "library",
        "library-search-playlists",
        "t Hail The Sun",
        None,
    );
    let tracks = expect_list(&tracks_frame);
    assert_eq!(tracks.id, "library-search-tracks");
    assert_eq!(tracks.sections[0].items.len(), 4);
    assert!(
        harness.fake.http_requests.is_empty(),
        "inline scope changes for the same stripped query must reuse cached results"
    );

    let cleared = harness.search_changed("library", "library-search-tracks", "", None);
    let home = expect_list(&cleared);
    assert_eq!(home.id, VIEW_LIBRARY_SEARCH);
    assert_eq!(
        home.filter_dropdown.as_ref().unwrap().value.as_deref(),
        Some("search")
    );
    let labels: Vec<&str> = home
        .filter_dropdown
        .as_ref()
        .unwrap()
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["Home", "Saved Albums", "Playlists", "Liked Songs"]
    );
    assert_eq!(cleared.search_text.as_deref(), Some(""));
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn manual_scope_override_survives_editing_prefixed_query() {
    let mut state = views::LibraryState::fresh("");
    state.apply_search_query("a foo");
    assert_eq!(state.search_scope, SearchScope::Albums);
    assert_eq!(state.search_effective_query, "foo");

    state.set_search_scope(SearchScope::Tracks);
    assert_eq!(state.search_scope, SearchScope::Tracks);
    state.apply_search_query("a foo2");
    assert_eq!(state.search_scope, SearchScope::Tracks);
    assert_eq!(state.search_effective_query, "foo2");

    state.apply_search_query("p bar");
    assert_eq!(state.search_scope, SearchScope::Playlists);
    assert_eq!(state.search_effective_query, "bar");

    state.apply_search_query("");
    assert_eq!(state.search_scope, SearchScope::All);
    assert!(state.search_effective_query.is_empty());
}

#[test]
fn inline_prefix_parser_handles_aliases_and_case_insensitively() {
    let parsed = views::parse_search_query("A Hail The Sun");
    assert!(parsed.has_prefix);
    assert_eq!(parsed.scope, SearchScope::Albums);
    assert_eq!(parsed.query, "Hail The Sun");
    for (raw, scope, query) in [
        ("album blue", SearchScope::Albums, "blue"),
        ("AR hail", SearchScope::Artists, "hail"),
        ("Artist hail", SearchScope::Artists, "hail"),
        ("P focus", SearchScope::Playlists, "focus"),
        ("playlist focus", SearchScope::Playlists, "focus"),
        ("T night", SearchScope::Tracks, "night"),
        ("track night", SearchScope::Tracks, "night"),
        ("night", SearchScope::All, "night"),
    ] {
        let parsed = views::parse_search_query(raw);
        assert_eq!(parsed.scope, scope, "{raw}");
        assert_eq!(parsed.query, query, "{raw}");
    }
    let prefix_only = views::parse_search_query("ar");
    assert!(prefix_only.has_prefix);
    assert_eq!(prefix_only.scope, SearchScope::Artists);
    assert!(prefix_only.query.is_empty());
}

#[test]
fn searching_in_playlist_auto_loads_remaining_pages() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let first_page: Vec<Value> = (0..50).map(|_| json!({ "item": track_1() })).collect();
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
        json!({
            "items": first_page,
            "next": "https://api.spotify.com/v1/playlists/playlist-1/items?offset=50&limit=50",
            "total": 51
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=50",
        json!({
            "items": [{ "item": track_3() }],
            "next": null,
            "total": 51
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-playlist-0",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    let list = expect_list(&pushed);
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("50"));
    assert_eq!(list.sections[0].items.len(), 50);
    harness.fake.http_requests.clear();

    let full = harness.search_changed("library", "playlist-playlist-1", "needle", None);
    assert_eq!(full.nav, NavDirective::Replace);
    let list = expect_list(&full);
    assert_eq!(list.id, "playlist-playlist-1");
    assert!(list.client_filtering);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(list.sections[0].items.len(), 51);
    assert_eq!(list.sections[0].items[50].title, "Instant Crush");
    assert_eq!(
        request_pairs(&harness.fake),
        vec![(
            "GET".to_string(),
            spotify_url("/v1/playlists/playlist-1/items?limit=50&offset=50")
        )]
    );
    let cache: crate::model::ContextTrackCache = serde_json::from_str(
        harness
            .fake
            .cache
            .get(api::CACHE_CONTEXT_TRACKS)
            .expect("context track cache"),
    )
    .unwrap();
    let cached = cache
        .entries
        .get("spotify:playlist:playlist-1")
        .expect("cached playlist");
    assert!(cached.complete);
    assert_eq!(cached.tracks.len(), 51);
}

#[test]
fn searching_in_large_playlist_loads_all_pages_beyond_previous_cap() {
    let total = 501usize;
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    for offset in (0..total).step_by(50) {
        let count = (total - offset).min(50);
        let items: Vec<Value> = (offset..offset + count)
            .map(|index| {
                let mut track = track_1();
                track["id"] = json!(format!("track-{index}"));
                track["name"] = json!(format!("Track {index}"));
                track["uri"] = json!(format!("spotify:track:track-{index}"));
                json!({ "item": track })
            })
            .collect();
        let next_offset = offset + count;
        let next = (next_offset < total).then(|| {
            format!(
                "https://api.spotify.com/v1/playlists/playlist-1/items?offset={next_offset}&limit=50"
            )
        });
        fake.respond_json_path(
            "GET",
            &format!("/v1/playlists/playlist-1/items?limit=50&offset={offset}"),
            json!({
                "items": items,
                "next": next,
                "total": total
            }),
        );
    }
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-playlist-0",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    let list = expect_list(&pushed);
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("50"));
    assert_eq!(list.sections[0].items.len(), 50);
    harness.clear_captures();

    let full = harness.search_changed("library", "playlist-playlist-1", "Track 500", None);
    assert_eq!(full.nav, NavDirective::Replace);
    let list = expect_list(&full);
    assert_eq!(list.id, "playlist-playlist-1");
    assert!(list.client_filtering);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(list.sections[0].items.len(), total);
    assert_eq!(list.sections[0].items[total - 1].title, "Track 500");
    let progress = harness.rendered();
    let progress_lists: Vec<&ListView> = progress
        .iter()
        .filter_map(|frame| match frame.view.as_ref() {
            Some(View::List(view)) if view.id == "playlist-playlist-1" => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(progress_lists.len(), 9);
    assert_eq!(
        progress_lists
            .iter()
            .map(|view| view.sections[0].items.len())
            .collect::<Vec<_>>(),
        vec![100, 150, 200, 250, 300, 350, 400, 450, 500]
    );
    assert!(
        progress_lists
            .iter()
            .all(|view| view.is_loading && !view.has_more && view.next_cursor.is_none())
    );
    let requests = request_pairs(&harness.fake);
    assert_eq!(requests.len(), 10);
    assert_eq!(
        requests[0].1,
        spotify_url("/v1/playlists/playlist-1/items?limit=50&offset=50")
    );
    assert_eq!(
        requests[9].1,
        spotify_url("/v1/playlists/playlist-1/items?limit=50&offset=500")
    );

    harness.fake.http_requests.clear();
    let cleared = harness.search_changed("library", "playlist-playlist-1", "", None);
    assert_eq!(cleared.nav, NavDirective::Noop);
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn switching_library_tabs_with_active_query_auto_loads_all_pages() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_1() }],
            "next": null,
            "total": 1
        }),
    );
    let mut third_playlist = playlist_1();
    third_playlist["id"] = json!("playlist-3");
    third_playlist["name"] = json!("Third Playlist");
    third_playlist["uri"] = json!("spotify:playlist:playlist-3");
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        json!({
            "items": [playlist_1()],
            "next": "https://api.spotify.com/v1/me/playlists?offset=1&limit=50",
            "total": 3
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=1",
        json!({
            "items": [playlist_2()],
            "next": "https://api.spotify.com/v1/me/playlists?offset=2&limit=50",
            "total": 3
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=2",
        json!({
            "items": [third_playlist],
            "next": null,
            "total": 3
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let albums = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("albums"));
    assert_eq!(expect_grid(&albums).id, VIEW_LIBRARY_ALBUMS);
    harness.clear_captures();

    let playlists =
        harness.search_changed("library", VIEW_LIBRARY_ALBUMS, "night", Some("playlists"));
    let grid = expect_grid(&playlists);
    assert_eq!(grid.id, VIEW_LIBRARY_PLAYLISTS);
    assert!(!grid.has_more);
    assert!(grid.next_cursor.is_none());
    assert_eq!(grid.sections[0].items.len(), 3);
    let progress = harness.rendered();
    let progress_grids: Vec<&GridView> = progress
        .iter()
        .filter_map(|frame| match frame.view.as_ref() {
            Some(View::Grid(view)) if view.id == VIEW_LIBRARY_PLAYLISTS => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(progress_grids.len(), 1);
    assert!(progress_grids[0].is_loading);
    assert!(!progress_grids[0].has_more);
    assert_eq!(progress_grids[0].sections[0].items.len(), 2);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=0")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=1")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/playlists?limit=50&offset=2")
            ),
        ]
    );
}

#[test]
fn auto_load_page_stops_when_next_offset_does_not_advance() {
    let mut page = Page {
        items: vec![1],
        next_offset: Some(1),
        total: 1,
    };
    append_auto_load_page(
        &mut page,
        1,
        Page {
            items: vec![2],
            next_offset: Some(1),
            total: 2,
        },
    );
    assert_eq!(page.items, vec![1, 2]);
    assert_eq!(page.next_offset, None);
    assert_eq!(page.total, 2);
}

#[test]
fn searching_in_album_auto_loads_remaining_tracks_and_inherits_metadata() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let mut album = album_1();
    album["id"] = json!("album-big");
    album["name"] = json!("Big Album");
    album["uri"] = json!("spotify:album:album-big");
    album["total_tracks"] = json!(52);
    album["images"] = json!([image("https://i.scdn.co/image/big-parent.jpg", 640, 640)]);
    let first_tracks: Vec<Value> = (0..50)
        .map(|index| {
            json!({
                "id": format!("big-{index}"),
                "name": format!("Big Track {index}"),
                "duration_ms": 60000,
                "track_number": index + 1
            })
        })
        .collect();
    album["tracks"] = json!({
        "items": first_tracks,
        "next": "https://api.spotify.com/v1/albums/album-big/tracks?offset=50&limit=50",
        "total": 52,
        "offset": 0
    });
    fake.respond_json_path("GET", "/v1/albums/album-big", album);
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-big/tracks?limit=50&offset=50",
        json!({
            "items": [
                { "id": "big-50", "name": "Big Track 50", "duration_ms": 61000, "track_number": 51 }
            ],
            "next": "https://api.spotify.com/v1/albums/album-big/tracks?offset=51&limit=50",
            "total": 52
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-big/tracks?limit=50&offset=51",
        json!({
            "items": [
                { "id": "big-51", "name": "Big Track 51", "duration_ms": 62000, "track_number": 52 }
            ],
            "next": null,
            "total": 52
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "search-album-0",
        "open-album",
        json!({
            "id": "album-big",
            "title": "Big Album",
            "uri": "spotify:album:album-big",
            "image_url": "https://i.scdn.co/image/big-parent.jpg"
        }),
    );
    let list = expect_list(&pushed);
    assert_eq!(list.id, "album-album-big");
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("50"));
    assert_eq!(list.sections[0].items.len(), 50);
    harness.clear_captures();

    let full = harness.search_changed("library", "album-album-big", "big 50", None);
    assert_eq!(full.nav, NavDirective::Replace);
    let list = expect_list(&full);
    assert_eq!(list.id, "album-album-big");
    assert!(list.client_filtering);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(list.sections[0].items.len(), 52);
    let progress = harness.rendered();
    let progress_lists: Vec<&ListView> = progress
        .iter()
        .filter_map(|frame| match frame.view.as_ref() {
            Some(View::List(view)) if view.id == "album-album-big" => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(progress_lists.len(), 1);
    assert!(progress_lists[0].is_loading);
    assert!(!progress_lists[0].has_more);
    assert_eq!(progress_lists[0].sections[0].items.len(), 51);
    let last = &list.sections[0].items[51];
    assert_eq!(last.title, "Big Track 51");
    assert_eq!(
        last.icon.as_ref().unwrap().source,
        IconSource::Url("https://i.scdn.co/image/big-parent.jpg".to_string())
    );
    let album_label = last
        .detail
        .as_ref()
        .expect("track detail")
        .metadata
        .iter()
        .find_map(|item| match item {
            MetadataItem::Label { title, value, .. } if title == "Album" => Some(value.as_str()),
            _ => None,
        });
    assert_eq!(album_label, Some("Big Album"));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            (
                "GET".to_string(),
                spotify_url("/v1/albums/album-big/tracks?limit=50&offset=50")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/albums/album-big/tracks?limit=50&offset=51")
            ),
        ]
    );
}

#[test]
fn searching_in_liked_songs_auto_loads_remaining_pages() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=0",
        json!({
            "items": [{ "track": track_1() }, { "track": track_2() }],
            "next": "https://api.spotify.com/v1/me/tracks?offset=2&limit=50",
            "total": 4
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=2",
        json!({
            "items": [{ "track": track_3() }],
            "next": "https://api.spotify.com/v1/me/tracks?offset=3&limit=50",
            "total": 4
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/tracks?limit=50&offset=3",
        json!({
            "items": [{ "track": track_1() }],
            "next": null,
            "total": 4
        }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let liked = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("liked"));
    let list = expect_list(&liked);
    assert!(list.has_more);
    assert_eq!(list.next_cursor.as_deref(), Some("2"));
    harness.clear_captures();

    let full = harness.search_changed("library", VIEW_LIBRARY_LIKED, "instant", Some("liked"));
    let list = expect_list(&full);
    assert_eq!(list.id, VIEW_LIBRARY_LIKED);
    assert!(list.client_filtering);
    assert!(!list.has_more);
    assert!(list.next_cursor.is_none());
    assert_eq!(list.sections[0].items.len(), 4);
    let progress = harness.rendered();
    let progress_lists: Vec<&ListView> = progress
        .iter()
        .filter_map(|frame| match frame.view.as_ref() {
            Some(View::List(view)) if view.id == VIEW_LIBRARY_LIKED => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(progress_lists.len(), 1);
    assert!(progress_lists[0].is_loading);
    assert!(!progress_lists[0].has_more);
    assert_eq!(progress_lists[0].sections[0].items.len(), 3);
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            (
                "GET".to_string(),
                spotify_url("/v1/me/tracks?limit=50&offset=2")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/tracks?limit=50&offset=3")
            ),
        ]
    );
}

#[test]
fn offline_token_lookup_preserves_stored_token_on_launch() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.oauth_token_error = Some("network unreachable while reading stored token".to_string());
    let mut harness = initialized(fake);

    let frame = harness.open("library", "", json!({}));
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(form.submit_label, "Connect Spotify");
    assert!(
        frame.toast.is_none(),
        "transient offline errors must not show the expired-session toast"
    );
    assert_eq!(
        harness.fake.token.as_deref(),
        Some("access-token"),
        "stored token must remain intact on transient errors"
    );
    assert!(harness.fake.oauth_deleted.is_empty());
    assert!(harness.fake.http_requests.is_empty());

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert_eq!(plugin.root_view_id(), VIEW_ACCOUNT);
}

#[test]
fn standalone_next_track_falls_back_to_related_artist_tracks() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 15_000,
            "shuffle_state": false,
            "repeat_state": "off",
            "device": {
                "id": "soloist-id",
                "name": "Spotifast Soloist",
                "type": "Speaker",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 50
            },
            "item": {
                "id": "t-current",
                "name": "Solo Song",
                "uri": "spotify:track:t-current",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Hail The Sun" }],
                "album": { "id": "al1", "name": "Album One", "images": [] },
                "type": "track"
            },
            "context": null
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("POST", "/v1/me/player/next", 204);
    fake.respond_json_path(
        "GET",
        "/v1/search?q=artist%3A%22Hail%20The%20Sun%22&type=track&limit=10",
        json!({
            "tracks": {
                "items": [
                    {
                        "id": "t-current",
                        "name": "Solo Song",
                        "uri": "spotify:track:t-current",
                        "duration_ms": 180_000,
                        "artists": [{ "id": "a1", "name": "Hail The Sun" }],
                        "type": "track"
                    },
                    {
                        "id": "t-next",
                        "name": "Next Related",
                        "uri": "spotify:track:t-next",
                        "duration_ms": 200_000,
                        "artists": [{ "id": "a1", "name": "Hail The Sun" }],
                        "type": "track"
                    }
                ]
            }
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.fake.http_requests.clear();

    let skipped = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-next-track",
        json!({}),
    );
    assert_eq!(skipped.toast.as_ref().unwrap().title, "Next Track");
    assert_eq!(
        skipped.toast.as_ref().unwrap().message.as_deref(),
        Some("Playing Next Related")
    );
    match skipped.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Next Related");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let play_req = harness
        .fake
        .http_requests
        .iter()
        .find(|req| req.method == "PUT" && req.url.ends_with("/v1/me/player/play"))
        .expect("fallback play request");
    let body: Value = serde_json::from_str(play_req.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["uris"], json!(["spotify:track:t-next"]));
}

#[test]
fn standalone_next_track_with_repeat_track_replays_current_track() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 90_000,
            "shuffle_state": false,
            "repeat_state": "track",
            "item": {
                "id": "t-loop",
                "name": "Loop Me",
                "uri": "spotify:track:t-loop",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Artist" }],
                "type": "track"
            },
            "context": null
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("POST", "/v1/me/player/next", 204);
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.fake.http_requests.clear();

    let skipped = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-next-track",
        json!({}),
    );
    assert_eq!(skipped.toast.as_ref().unwrap().title, "Replaying track");
    let play_req = harness
        .fake
        .http_requests
        .iter()
        .find(|req| req.method == "PUT" && req.url.ends_with("/v1/me/player/play"))
        .expect("replay play request");
    let body: Value = serde_json::from_str(play_req.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["uris"], json!(["spotify:track:t-loop"]));
}

#[test]
fn playlists_tab_loads_playlist_with_null_images() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/playlists?limit=50&offset=0",
        json!({
            "items": [
                {
                    "id": "p-empty",
                    "name": "Coverless Playlist",
                    "uri": "spotify:playlist:p-empty",
                    "images": null,
                    "owner": null,
                    "items": null,
                    "tracks": { "total": 0 },
                    "external_urls": null
                }
            ],
            "next": null,
            "total": 1,
            "offset": 0
        }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let frame = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("playlists"));
    let grid = expect_grid(&frame);
    assert_eq!(grid.items_len_for_test(), 1);
    assert_eq!(grid.sections[0].items[0].title, "Coverless Playlist");
}

#[test]
fn previous_track_retries_previous_when_first_call_only_rewinds() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 45_000,
            "shuffle_state": false,
            "repeat_state": "off",
            "item": {
                "id": "t-rewind",
                "name": "Rewind Me",
                "uri": "spotify:track:t-rewind",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Artist" }],
                "type": "track"
            },
            "context": null
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("POST", "/v1/me/player/previous", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.fake.http_requests.clear();

    let rewound = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-prev-track",
        json!({}),
    );
    assert_eq!(rewound.toast.as_ref().unwrap().title, "Restarted Track");
    match rewound.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Rewind Me");
            assert_eq!(bar.progress, Some(0.0));
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("POST".to_string(), spotify_url("/v1/me/player/previous")),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            ("POST".to_string(), spotify_url("/v1/me/player/previous")),
            ("GET".to_string(), spotify_url("/v1/me/player")),
        ]
    );
}

#[test]
fn previous_track_falls_back_to_played_history_on_restriction_violated() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 1_000,
            "shuffle_state": false,
            "repeat_state": "off",
            "item": {
                "id": "t-a",
                "name": "Track A",
                "uri": "spotify:track:t-a",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Band" }],
                "type": "track"
            },
            "context": null
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("POST", "/v1/me/player/next", 204);
    fake.respond_json_path(
        "GET",
        "/v1/search?q=artist%3A%22Band%22&type=track&limit=10",
        json!({
            "tracks": {
                "items": [{
                    "id": "t-b",
                    "name": "Track B",
                    "uri": "spotify:track:t-b",
                    "duration_ms": 180_000,
                    "artists": [{ "id": "a1", "name": "Band" }],
                    "type": "track"
                }]
            }
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        json!({
            "devices": [{
                "id": "soloist-id",
                "name": "Spotifast Soloist",
                "type": "Speaker",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 50
            }]
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/seek?position_ms=0", 204);
    fake.respond_status_path("PUT", "/v1/me/player", 204);
    fake.respond_error_path(
        "POST",
        "/v1/me/player/previous",
        403,
        "RESTRICTION_VIOLATED",
        "Player command failed: Restriction violated",
    );
    fake.respond_error_path(
        "POST",
        "/v1/me/player/previous?device_id=soloist-id",
        403,
        "RESTRICTION_VIOLATED",
        "Player command failed: Restriction violated",
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    // Skip standalone Track A -> Track B (records Track A in played_history).
    let next = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-next-track",
        json!({}),
    );
    assert_eq!(next.toast.as_ref().unwrap().title, "Next Track");

    // Now Alt+2 at 0ms hits 403 Restriction violated and replays Track A from history.
    harness.fake.http_requests.clear();
    let prev = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-prev-track",
        json!({}),
    );
    assert_eq!(prev.toast.as_ref().unwrap().title, "Previous Track");
    assert_eq!(
        prev.toast.as_ref().unwrap().message.as_deref(),
        Some("Playing Track A")
    );
    match prev.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.title, "Track A"),
        other => panic!("unexpected status bar: {other:?}"),
    }
    let play_req = harness
        .fake
        .http_requests
        .iter()
        .find(|req| req.method == "PUT" && req.url.ends_with("/v1/me/player/play"))
        .expect("history play request");
    let body: Value = serde_json::from_str(play_req.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["uris"], json!(["spotify:track:t-a"]));
}

#[test]
fn previous_track_auto_retries_after_first_press_error_and_succeeds() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 40_000,
            "shuffle_state": false,
            "repeat_state": "off",
            "item": {
                "id": "t-cur",
                "name": "Current Song",
                "uri": "spotify:track:t-cur",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Band" }],
                "type": "track"
            },
            "context": { "type": "playlist", "uri": "spotify:playlist:p-1" }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/p-1?fields=id,name,uri,images,owner(display_name)",
        json!({ "id": "p-1", "name": "Roadtrip", "uri": "spotify:playlist:p-1", "images": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        json!({
            "devices": [{
                "id": "soloist-id",
                "name": "Spotifast Soloist",
                "type": "Speaker",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 50
            }]
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player", 204);
    fake.respond_error_path(
        "POST",
        "/v1/me/player/previous",
        500,
        "SERVER_ERROR",
        "Server error.",
    );
    fake.respond_status_path("POST", "/v1/me/player/previous", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    // After the retry succeeds, GET /v1/me/player reports the previous track.
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 0,
            "shuffle_state": false,
            "repeat_state": "off",
            "item": {
                "id": "t-prev",
                "name": "Previous Song",
                "uri": "spotify:track:t-prev",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Band" }],
                "type": "track"
            },
            "context": { "type": "playlist", "uri": "spotify:playlist:p-1" }
        }),
    );
    harness.fake.http_requests.clear();

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-prev-track",
        json!({}),
    );
    assert_eq!(frame.toast.as_ref().unwrap().title, "Previous Track");
    match frame.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.title, "Previous Song"),
        other => panic!("unexpected status bar: {other:?}"),
    }
}

#[test]
fn launch_probes_currently_playing_and_online_soloist_for_paused_song() {
    // 1. /v1/me/player returns 204, but /v1/me/player/currently-playing returns a paused track.
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/currently-playing",
        json!({
            "is_playing": false,
            "progress_ms": 62_000,
            "item": {
                "id": "t-paused",
                "name": "Paused Track",
                "uri": "spotify:track:t-paused",
                "duration_ms": 180_000,
                "artists": [{ "id": "a1", "name": "Band" }],
                "type": "track"
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    match home.status_bar.as_ref().expect("paused status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Paused Track");
            assert_eq!(bar.subtitle.as_deref(), Some("Band"));
            assert_eq!(bar.elapsed_secs, Some(62));
            assert_eq!(bar.total_secs, Some(180));
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: false })
            );
            assert_eq!(bar.actions[0].title, "Play");
        }
        other => panic!("unexpected status bar: {other:?}"),
    }

    // 2. Both player endpoints return 204, but Spotifast Soloist is online -> do not fabricate a
    // track from recently played; clear the status bar and show an honest idle resume row.
    let mut fake2 = FakeHost::default();
    fake2.seed_connected();
    fake2.respond_status_path("GET", "/v1/me/player", 204);
    fake2.respond_status_path("GET", "/v1/me/player/currently-playing", 204);
    fake2.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        json!({
            "devices": [{
                "id": "soloist-id",
                "name": "Spotifast Soloist",
                "type": "Speaker",
                "is_active": false,
                "is_restricted": false,
                "volume_percent": 50
            }]
        }),
    );
    fake2.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({
            "items": [{
                "track": {
                    "id": "t-recent",
                    "name": "Recent Track",
                    "uri": "spotify:track:t-recent",
                    "duration_ms": 200_000,
                    "artists": [{ "id": "a2", "name": "Recent Band" }],
                    "type": "track"
                }
            }]
        }),
    );
    fake2.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness2 = initialized(fake2);
    let home2 = harness2.open("library", "", json!({}));
    assert!(matches!(home2.status_bar, Some(StatusBarUpdate::Clear)));
    let list2 = expect_list(&home2);
    let idle_item = find_list_item(list2, "home-idle-device");
    assert_eq!(idle_item.title, "Resume playback");
    assert_eq!(
        idle_item.subtitle.as_deref(),
        Some("Idle on Spotifast Soloist - resume current queue")
    );
    let recent_item = find_list_item(list2, "recent-t-recent");
    assert_eq!(recent_item.title, "Recent Track");
}

#[test]
fn first_play_from_launch_paused_probe_stays_playing_when_player_reports_204() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    let mut paused = playback_value(false);
    paused["progress_ms"] = json!(169_000);
    fake.respond_json_path("GET", "/v1/me/player/currently-playing", paused);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    match home.status_bar.as_ref().expect("initial status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Midnight City");
            assert_eq!(bar.elapsed_secs, Some(169));
            assert_eq!(bar.actions[0].title, "Play");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: false })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let initial_list = expect_list(&home);
    let initial_track = find_list_item(initial_list, "home-now-playing");
    let paused_badge = accessory_with_text(&initial_track.accessories, "Paused")
        .expect("initial paused home badge");
    assert_eq!(paused_badge.tone, Tone::Muted);
    harness.clear_captures();

    let resumed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-playback",
        json!({}),
    );
    assert_eq!(resumed.nav, NavDirective::Replace);
    assert_eq!(resumed.toast.as_ref().unwrap().title, "Playing");
    match resumed.status_bar.as_ref().expect("resumed status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Midnight City");
            assert_eq!(bar.elapsed_secs, Some(169));
            assert_eq!(bar.actions[0].title, "Pause");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let resumed_list = expect_list(&resumed);
    let resumed_track = find_list_item(resumed_list, "home-now-playing");
    assert!(
        resumed_track
            .subtitle
            .as_deref()
            .unwrap_or("")
            .contains("Playing on")
    );
    let playing_badge =
        accessory_with_text(&resumed_track.accessories, "Playing").expect("playing home badge");
    assert_eq!(playing_badge.tone, Tone::Success);
    assert_eq!(item_actions(resumed_track)[0].title, "Pause");
    let requests = request_pairs(&harness.fake);
    assert_eq!(
        requests
            .iter()
            .filter(|(method, url)| {
                method == "PUT" && url == &spotify_url("/v1/me/player/play")
            })
            .count(),
        1
    );
    assert!(
        requests
            .iter()
            .filter(|(method, url)| { method == "GET" && url == &spotify_url("/v1/me/player") })
            .count()
            >= 2
    );

    let refreshed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "__status_bar_elapsed_end",
        json!({}),
    );
    match refreshed.status_bar.as_ref().expect("resynced status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Midnight City");
            assert_eq!(bar.actions[0].title, "Pause");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    let playback = plugin.playback.expect("optimistic playback retained");
    assert!(playback.is_playing);
    assert_eq!(
        playback.item.as_ref().map(|track| track.id.as_str()),
        Some("track-1")
    );
}

#[test]
fn play_track_from_home_retries_stale_paused_refresh_and_updates_status_bar() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_status_path("GET", "/v1/me/player/currently-playing", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [{ "track": track_1() }, { "track": track_2() }] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    let recent_track = find_list_item(list, "recent-track-2");
    assert_eq!(recent_track.title, "Outro");
    let play_payload = callback_payload(item_actions(recent_track)[0]);
    harness.clear_captures();

    let player_url = spotify_url("/v1/me/player");
    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);
    harness.fake.push_http(
        "GET",
        &player_url,
        200,
        BTreeMap::new(),
        playback_value(false).to_string(),
    );
    let mut playing_track_2 = playback_value(true);
    playing_track_2["progress_ms"] = json!(700);
    playing_track_2["item"] = track_2();
    playing_track_2["context"] = Value::Null;
    harness.fake.push_http(
        "GET",
        &player_url,
        200,
        BTreeMap::new(),
        playing_track_2.to_string(),
    );

    let played = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "recent-track-2",
        "play-track",
        play_payload,
    );
    assert_eq!(played.nav, NavDirective::Replace);
    assert_eq!(played.toast.as_ref().unwrap().title, "Playing");
    match played.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Outro");
            assert_eq!(bar.actions[0].title, "Pause");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let played_list = expect_list(&played);
    let now_playing = find_list_item(played_list, "home-now-playing");
    assert_eq!(now_playing.title, "Outro");
    let playing_badge =
        accessory_with_text(&now_playing.accessories, "Playing").expect("playing home badge");
    assert_eq!(playing_badge.tone, Tone::Success);
    let get_player_requests = harness
        .fake
        .http_requests
        .iter()
        .filter(|request| request.method == "GET" && request.url == player_url)
        .count();
    assert_eq!(get_player_requests, 3);
}

#[test]
fn play_album_from_home_shows_playing_context_before_player_refresh_succeeds() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(false, "album", "spotify:album:album-1"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    let context_item = find_list_item(list, "home-now-playing-context");
    let paused_badge = accessory_with_text(&context_item.accessories, "Paused")
        .expect("paused album context badge");
    assert_eq!(paused_badge.tone, Tone::Muted);
    harness.clear_captures();

    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);
    let played = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing-context",
        "play-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    assert_eq!(played.nav, NavDirective::Replace);
    match played.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Midnight City");
            assert_eq!(bar.actions[0].title, "Pause");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let played_list = expect_list(&played);
    let context_item = find_list_item(played_list, "home-now-playing-context");
    let playing_context = accessory_with_text(&context_item.accessories, "Playing Album")
        .expect("playing album context badge");
    assert_eq!(playing_context.tone, Tone::Success);
    let now_playing = find_list_item(played_list, "home-now-playing");
    let playing_badge =
        accessory_with_text(&now_playing.accessories, "Playing").expect("playing home badge");
    assert_eq!(playing_badge.tone, Tone::Success);

    let play_request = harness
        .fake
        .http_requests
        .iter()
        .find(|request| request.method == "PUT" && request.url.ends_with("/v1/me/player/play"))
        .expect("play album request");
    assert_eq!(
        json_body(play_request)["context_uri"],
        json!("spotify:album:album-1")
    );
    let get_player_requests = harness
        .fake
        .http_requests
        .iter()
        .filter(|request| request.method == "GET" && request.url == spotify_url("/v1/me/player"))
        .count();
    assert!(get_player_requests >= 2);
}

#[test]
fn play_track_in_playlist_updates_active_row_while_player_reports_204() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1/items?limit=50&offset=0",
        json!({
            "items": [{ "item": track_1() }, { "item": track_2() }],
            "next": null,
            "total": 2
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "open-playlist",
        json!({
            "id": "playlist-1",
            "title": "Focus Flow",
            "uri": "spotify:playlist:playlist-1",
            "image_url": "https://i.scdn.co/image/playlist-1.jpg"
        }),
    );
    let playlist = expect_list(&pushed);
    assert_eq!(playlist.id, "playlist-playlist-1");
    let track_item = find_list_item(playlist, "playlist-playlist-1-track-1");
    let play_payload = callback_payload(item_actions(track_item)[0]);
    harness.clear_captures();

    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);
    let played = harness.action(
        "library",
        "playlist-playlist-1",
        "playlist-playlist-1-track-1",
        "play-track",
        play_payload,
    );
    assert_eq!(played.nav, NavDirective::Replace);
    match played.status_bar.as_ref().expect("updated status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Outro");
            assert_eq!(bar.actions[0].title, "Pause");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: true })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    let played_playlist = expect_list(&played);
    assert_eq!(played_playlist.id, "playlist-playlist-1");
    let first_row = find_list_item(played_playlist, "playlist-playlist-1-track-0");
    assert!(!accessory_has_text(&first_row.accessories, "Playing"));
    let second_row = find_list_item(played_playlist, "playlist-playlist-1-track-1");
    let playing_badge = accessory_with_text(&second_row.accessories, "Playing")
        .expect("playing playlist row badge");
    assert_eq!(playing_badge.tone, Tone::Success);
}

#[test]
fn failed_play_request_preserves_prior_playback_state() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_error_path(
        "PUT",
        "/v1/me/player/play",
        400,
        "INVALID",
        "Player command failed",
    );
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    harness.clear_captures();

    let failed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "recent-track-2",
        "play-track",
        json!({
            "id": "track-2",
            "uri": "spotify:track:track-2",
            "title": "Outro"
        }),
    );
    assert_eq!(
        failed.toast.as_ref().unwrap().title,
        "Spotify request failed"
    );
    match failed.status_bar.as_ref().expect("preserved status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Midnight City");
            assert_eq!(bar.actions[0].title, "Play");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: false })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    assert_eq!(
        request_pairs(&harness.fake),
        vec![("PUT".to_string(), spotify_url("/v1/me/player/play"))]
    );

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(plugin.pending_playback.is_none());
    let playback = plugin.playback.expect("prior playback preserved");
    assert!(!playback.is_playing);
    assert_eq!(
        playback.item.as_ref().map(|track| track.id.as_str()),
        Some("track-1")
    );
}

#[test]
fn play_album_rejects_stale_playlist_context_during_confirmation() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "playlist", "spotify:playlist:playlist-1"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-1?fields=id,name,uri,images,owner(display_name)",
        playlist_1(),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_2() }, { "album": album_1() }],
            "next": null,
            "total": 2
        }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert_eq!(expect_list(&home).id, VIEW_LIBRARY_SEARCH);
    let grid_frame = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("albums"));
    let grid = expect_grid(&grid_frame);
    assert_eq!(grid.sections[0].items[0].title, "Random Access Memories");
    harness.clear_captures();

    let played = harness.action(
        "library",
        VIEW_LIBRARY_ALBUMS,
        "album-grid-0",
        "play-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    let played_grid = expect_grid(&played);
    let active = &played_grid.sections[0].items[0];
    assert_eq!(active.title, "Hurry Up, We're Dreaming");
    let badge = active.badge.as_ref().expect("playing album badge");
    assert_eq!(badge.text.as_deref(), Some("Playing"));
    assert_eq!(badge.tone, Tone::Success);
    let get_player_requests = harness
        .fake
        .http_requests
        .iter()
        .filter(|request| request.method == "GET" && request.url == spotify_url("/v1/me/player"))
        .count();
    assert_eq!(get_player_requests, PLAYBACK_SYNC_ATTEMPTS);
}

#[test]
fn confirmed_playback_records_previous_track_without_leaking_optimistic_track() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let mut initial = playback_value(true);
    initial["item"] = track_3();
    initial["context"] = Value::Null;
    fake.respond_json_path("GET", "/v1/me/player", initial);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_2(), track_1()]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);

    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    harness.clear_captures();

    let mut confirmed = playback_with_context(true, "album", "spotify:album:album-1");
    confirmed["progress_ms"] = json!(0);
    confirmed["item"] = track_1();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", confirmed);
    let played = harness.action(
        "library",
        "album-album-1",
        "album-album-1-track-0",
        "play-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    match played.status_bar.as_ref().expect("confirmed status bar") {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.title, "Midnight City"),
        other => panic!("unexpected status bar: {other:?}"),
    }

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    let recent_ids: Vec<&str> = plugin
        .local_recent
        .iter()
        .map(|track| track.id.as_str())
        .collect();
    assert_eq!(recent_ids, vec!["track-3"]);
}

#[test]
fn play_track_confirmation_unauthorized_reconnects() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.clear_captures();

    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 401);
    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "recent-track-2",
        "play-track",
        json!({
            "id": "track-2",
            "uri": "spotify:track:track-2",
            "title": "Outro"
        }),
    );
    let form = expect_form(&frame);
    assert_eq!(form.id, VIEW_ACCOUNT);
    assert_eq!(
        frame.toast.as_ref().unwrap().title,
        "Spotify session expired"
    );
    assert_eq!(frame.status_bar, Some(StatusBarUpdate::Clear));

    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(plugin.pending_playback.is_none());
    assert!(plugin.playback.is_none());
}

#[test]
fn toggle_while_optimistic_keeps_new_track_over_stale_server_playback() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_status_path("GET", "/v1/me/player/currently-playing", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [{ "track": track_1() }, { "track": track_2() }] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false)]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    fake.respond_status_path("PUT", "/v1/me/player/pause", 204);

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    let list = expect_list(&home);
    let play_payload = callback_payload(item_actions(find_list_item(list, "recent-track-2"))[0]);
    harness.clear_captures();

    let played = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "recent-track-2",
        "play-track",
        play_payload,
    );
    match played.status_bar.as_ref().expect("optimistic status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Outro");
            assert_eq!(bar.actions[0].title, "Pause");
        }
        other => panic!("unexpected status bar: {other:?}"),
    }

    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", playback_value(false));
    let toggled = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-playback",
        json!({}),
    );
    assert_eq!(toggled.nav, NavDirective::Replace);
    match toggled.status_bar.as_ref().expect("paused status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Outro");
            assert_eq!(bar.actions[0].title, "Play");
            assert_eq!(
                bar.activity,
                Some(StatusActivity::Equalizer { active: false })
            );
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .any(|request| request.method == "PUT" && request.url.ends_with("/v1/me/player/pause"))
    );
    let list = expect_list(&toggled);
    assert_eq!(find_list_item(list, "home-now-playing").title, "Outro");
}

#[test]
fn top_result_does_not_promote_zero_follower_artist_over_exact_track_match() {
    use crate::model::{Album, Artist, SearchResults, Track};

    let mut state = LibraryState::fresh("last christmas");
    state.query = "last christmas".to_string();
    state.search_effective_query = "last christmas".to_string();
    state.search_scope = SearchScope::All;
    state.search_query = "last christmas".to_string();
    state.search = Some(SearchResults {
        tracks: vec![Track {
            id: "wham-lc".to_string(),
            name: "Last Christmas".to_string(),
            artists: vec!["Wham!".to_string()],
            album_name: Some("LAST CHRISTMAS".to_string()),
            duration_ms: 262_000,
            ..Track::default()
        }],
        artists: vec![Artist {
            id: "obscure".to_string(),
            name: "Last Christmas".to_string(),
            followers: 0,
            ..Artist::default()
        }],
        albums: vec![Album {
            id: "album-lc".to_string(),
            name: "Last Christmas".to_string(),
            ..Album::default()
        }],
        playlists: Vec::new(),
    });
    let view = views::build_search_view(&state, None, None);
    let View::List(list) = view else {
        panic!("expected All search list view");
    };
    assert_eq!(list.sections[0].title.as_deref(), Some("Tracks"));
    assert_eq!(list.sections[0].items[0].title, "Last Christmas");
    assert!(
        list.sections[0].items[0]
            .subtitle
            .as_deref()
            .unwrap_or("")
            .contains("Wham!")
    );

    // Searching an actual artist whose top track credits them still promotes the Artist.
    state.query = "hail the sun".to_string();
    state.search_effective_query = "hail the sun".to_string();
    state.search_query = "hail the sun".to_string();
    state.search = Some(SearchResults {
        tracks: vec![Track {
            id: "hts-t1".to_string(),
            name: "Hail The Sun".to_string(),
            artists: vec!["Hail The Sun".to_string()],
            ..Track::default()
        }],
        artists: vec![Artist {
            id: "hts".to_string(),
            name: "Hail The Sun".to_string(),
            followers: 0,
            ..Artist::default()
        }],
        albums: Vec::new(),
        playlists: Vec::new(),
    });
    let artist_view = views::build_search_view(&state, None, None);
    let View::List(artist_list) = artist_view else {
        panic!("expected All search list view");
    };
    assert_eq!(artist_list.sections[0].title.as_deref(), Some("Top Result"));
    assert_eq!(artist_list.sections[0].items[0].title, "Hail The Sun");
}

#[test]
fn status_bar_seek_and_volume_controls_clamp_and_update_state() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 10_000,
            "shuffle_state": false,
            "repeat_state": "off",
            "device": {
                "id": "soloist-id",
                "name": "Spotifast Soloist",
                "type": "Speaker",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 95
            },
            "item": {
                "id": "t-1",
                "name": "Seek Me",
                "uri": "spotify:track:t-1",
                "duration_ms": 20_000,
                "artists": [{ "id": "a1", "name": "Band" }],
                "type": "track"
            },
            "context": null
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/seek?position_ms=0", 204);
    fake.respond_status_path("PUT", "/v1/me/player/seek?position_ms=20000", 204);
    fake.respond_status_path("PUT", "/v1/me/player/volume?volume_percent=100", 204);
    // Live player still reports 95%, so -10% requests 85%.
    fake.respond_status_path("PUT", "/v1/me/player/volume?volume_percent=85", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    // Seek back 15s from 10s clamps to 0s.
    let rewound = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-seek-back",
        json!({}),
    );
    assert_eq!(rewound.toast.as_ref().unwrap().title, "Rewound 15s");
    match rewound.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.elapsed_secs, Some(0)),
        other => panic!("unexpected status bar: {other:?}"),
    }

    // Seek forward 15s from 10s clamps to 20s duration.
    let forward = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-seek-forward",
        json!({}),
    );
    assert_eq!(forward.toast.as_ref().unwrap().title, "Skipped +15s");
    match forward.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.elapsed_secs, Some(20)),
        other => panic!("unexpected status bar: {other:?}"),
    }

    // Volume up from 95% clamps to 100%, then down 10% goes to 90%.
    let vol_up = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-vol-up",
        json!({}),
    );
    assert_eq!(vol_up.toast.as_ref().unwrap().title, "Volume");
    assert_eq!(
        vol_up.toast.as_ref().unwrap().message.as_deref(),
        Some("100%")
    );

    let vol_down = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-vol-down",
        json!({}),
    );
    assert_eq!(
        vol_down.toast.as_ref().unwrap().message.as_deref(),
        Some("85%")
    );
}

#[test]
fn status_bar_repeat_cycles_and_preserves_state_on_error() {
    let live_playback = |repeat_state: &str| {
        let mut playback = playback_with_context(true, "album", "spotify:album:album-1");
        playback["repeat_state"] = json!(repeat_state);
        playback
    };
    let mut fake = FakeHost::default();
    fake.seed_connected();
    seed_context_cache(&mut fake, "spotify:album:album-1", "album", Vec::new(), 0);
    fake.respond_json_path("GET", "/v1/me/player", live_playback("off"));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/repeat?state=context", 204);
    fake.respond_status_path("PUT", "/v1/me/player/repeat?state=track", 204);
    fake.respond_status_path("PUT", "/v1/me/player/repeat?state=off", 204);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    match home.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.actions[8].title, "Repeat Off"),
        other => panic!("unexpected status bar: {other:?}"),
    }

    let next = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-cycle-repeat",
        json!({}),
    );
    assert_eq!(next.toast.as_ref().unwrap().title, "Repeat");
    match next.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[8].title, "Repeat");
            assert_eq!(bar.actions[8].tone, Tone::Success);
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_playback("context"));

    let next = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-cycle-repeat",
        json!({}),
    );
    assert_eq!(next.toast.as_ref().unwrap().title, "Repeat One");
    match next.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[8].title, "Repeat One");
            assert_eq!(bar.actions[8].tone, Tone::Success);
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_playback("track"));

    let next = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-cycle-repeat",
        json!({}),
    );
    assert_eq!(next.toast.as_ref().unwrap().title, "Repeat Off");
    match next.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[8].title, "Repeat Off");
            assert_eq!(bar.actions[8].tone, Tone::Muted);
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_playback("off"));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "GET".to_string(),
                spotify_url("/v1/me/player/recently-played?limit=10")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/top/tracks?limit=10&time_range=medium_term")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/repeat?state=context")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/repeat?state=track")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/repeat?state=off")
            ),
        ]
    );

    harness.fake.http_requests.clear();
    harness.fake.respond_error_path(
        "PUT",
        "/v1/me/player/repeat?state=context",
        500,
        "UNKNOWN",
        "Repeat failed",
    );
    let failed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-cycle-repeat",
        json!({}),
    );
    assert_eq!(failed.toast.as_ref().unwrap().style, ToastStyle::Error);
    match failed.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.actions[8].title, "Repeat Off"),
        other => panic!("unexpected status bar: {other:?}"),
    }
}

#[test]
fn status_bar_shuffle_toggles_and_preserves_state_on_error() {
    let live_playback = |shuffle: bool| {
        let mut playback = playback_with_context(true, "album", "spotify:album:album-1");
        playback["shuffle_state"] = json!(shuffle);
        playback
    };
    let mut fake = FakeHost::default();
    fake.seed_connected();
    seed_context_cache(&mut fake, "spotify:album:album-1", "album", Vec::new(), 0);
    fake.respond_json_path("GET", "/v1/me/player", live_playback(false));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/shuffle?state=true", 204);
    fake.respond_status_path("PUT", "/v1/me/player/shuffle?state=false", 204);
    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    match home.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[7].id, "status-toggle-shuffle");
            assert_eq!(bar.actions[7].title, "Shuffle Off");
            assert_eq!(bar.actions[7].tone, Tone::Muted);
            assert_eq!(bar.actions[7].shortcut.as_deref(), Some("Alt+H"));
        }
        other => panic!("unexpected status bar: {other:?}"),
    }

    let enabled = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-shuffle",
        json!({}),
    );
    assert_eq!(enabled.toast.as_ref().unwrap().title, "Shuffle");
    assert_eq!(
        enabled.toast.as_ref().unwrap().message.as_deref(),
        Some("On")
    );
    match enabled.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[7].title, "Shuffle");
            assert_eq!(bar.actions[7].tone, Tone::Success);
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_playback(true));

    let disabled = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-shuffle",
        json!({}),
    );
    assert_eq!(
        disabled.toast.as_ref().unwrap().message.as_deref(),
        Some("Off")
    );
    match disabled.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.actions[7].title, "Shuffle Off");
            assert_eq!(bar.actions[7].tone, Tone::Muted);
        }
        other => panic!("unexpected status bar: {other:?}"),
    }
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_playback(false));
    assert_eq!(
        request_pairs(&harness.fake),
        vec![
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "GET".to_string(),
                spotify_url("/v1/me/player/recently-played?limit=10")
            ),
            (
                "GET".to_string(),
                spotify_url("/v1/me/top/tracks?limit=10&time_range=medium_term")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/shuffle?state=true")
            ),
            ("GET".to_string(), spotify_url("/v1/me/player")),
            (
                "PUT".to_string(),
                spotify_url("/v1/me/player/shuffle?state=false")
            ),
        ]
    );

    harness.fake.http_requests.clear();
    harness.fake.respond_error_path(
        "PUT",
        "/v1/me/player/shuffle?state=true",
        500,
        "UNKNOWN",
        "Shuffle failed",
    );
    let failed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-shuffle",
        json!({}),
    );
    assert_eq!(failed.toast.as_ref().unwrap().style, ToastStyle::Error);
    match failed.status_bar.as_ref().unwrap() {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.actions[7].title, "Shuffle Off"),
        other => panic!("unexpected status bar: {other:?}"),
    }
}

#[test]
fn fetch_home_fetches_live_recent_and_merges_local_without_current_track() {
    let make_track = |id: &str, name: &str, artist: &str| Track {
        id: id.to_string(),
        name: name.to_string(),
        uri: format!("spotify:track:{id}"),
        artists: vec![artist.to_string()],
        ..Track::default()
    };
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let stale_recent = vec![make_track("stale-1", "Stale Song", "Old Artist")];
    fake.cache.insert(
        api::CACHE_RECENT.to_string(),
        serde_json::to_string(&stale_recent).unwrap(),
    );
    let local_recent = vec![
        make_track("current-1", "Current Song", "Now Artist"),
        make_track("local-1", "Local Song", "Recent Artist"),
    ];
    fake.cache.insert(
        api::CACHE_LOCAL_RECENT.to_string(),
        serde_json::to_string(&local_recent).unwrap(),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 10000,
            "item": {
                "id": "current-1",
                "name": "Current Song",
                "uri": "spotify:track:current-1",
                "duration_ms": 180000,
                "artists": [{ "id": "ar-1", "name": "Now Artist" }],
                "album": { "id": "al-1", "name": "Album", "images": [] }
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({
            "items": [
                {
                    "track": {
                        "id": "local-1",
                        "name": "Local Song",
                        "uri": "spotify:track:local-1",
                        "duration_ms": 180000,
                        "artists": [{ "id": "ar-2", "name": "Recent Artist" }],
                        "album": { "id": "al-2", "name": "Album", "images": [] }
                    }
                },
                {
                    "track": {
                        "id": "remote-2",
                        "name": "Remote Song",
                        "uri": "spotify:track:remote-2",
                        "duration_ms": 180000,
                        "artists": [{ "id": "ar-3", "name": "Remote Artist" }],
                        "album": { "id": "al-3", "name": "Album", "images": [] }
                    }
                }
            ]
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );

    let mut harness = initialized(fake);
    let frame = harness.open("library", "", json!({}));

    assert!(harness.fake.http_requests.iter().any(|request| {
        request.method == "GET"
            && request
                .url
                .ends_with("/v1/me/player/recently-played?limit=10")
    }));
    let list = match frame.view.unwrap() {
        View::List(list) => list,
        other => panic!("expected list view, got {other:?}"),
    };
    let recent_section = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recently played section");
    let titles: Vec<&str> = recent_section
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(titles, vec!["Local Song", "Remote Song"]);
}

#[test]
fn playback_track_transition_records_previous_track_and_refreshes_home() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 10000,
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 70
            },
            "item": {
                "id": "track-a",
                "name": "Song A",
                "uri": "spotify:track:track-a",
                "duration_ms": 180000,
                "artists": [{ "id": "ar-1", "name": "Artist A" }],
                "album": { "id": "al-1", "name": "Album A", "images": [] }
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("POST", "/v1/me/player/next", 204);

    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 1000,
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 70
            },
            "item": {
                "id": "track-b",
                "name": "Song B",
                "uri": "spotify:track:track-b",
                "duration_ms": 180000,
                "artists": [{ "id": "ar-2", "name": "Artist B" }],
                "album": { "id": "al-2", "name": "Album B", "images": [] }
            }
        }),
    );

    let skipped = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-next-track",
        json!({}),
    );
    assert_eq!(skipped.nav, NavDirective::Replace);
    let list = match skipped.view.expect("home view refreshed") {
        View::List(list) => list,
        other => panic!("expected list view, got {other:?}"),
    };
    let recent_section = list
        .sections
        .iter()
        .find(|section| section.title.as_deref() == Some("Recently Played"))
        .expect("recently played section");
    assert_eq!(recent_section.items[0].title, "Song A");
}

#[test]
fn disconnect_clears_local_recent_history_and_root_index() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    let local_recent = vec![Track {
        id: "old-1".to_string(),
        name: "Old Track".to_string(),
        uri: "spotify:track:old-1".to_string(),
        ..Track::default()
    }];
    fake.cache.insert(
        api::CACHE_LOCAL_RECENT.to_string(),
        serde_json::to_string(&local_recent).unwrap(),
    );
    fake.respond_json_path("GET", "/v1/me/player", json!({}));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    let disconnected = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "account",
        "disconnect",
        json!({}),
    );
    assert_eq!(
        disconnected.toast.as_ref().unwrap().title,
        "Disconnected from Spotify"
    );
    let (plugin, result, _) = harness.finish();
    assert!(result.is_ok());
    assert!(plugin.local_recent.is_empty());
    assert!(plugin.played_history.is_empty());
}

#[test]
fn unauthorized_on_pushed_view_emits_pop_to_root_before_setup() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", json!({}));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path("GET", "/v1/me/player/devices", json!({ "devices": [] }));
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "switch-device",
        json!({}),
    );
    assert_eq!(pushed.nav, NavDirective::Replace);

    harness
        .fake
        .respond_status_path("GET", "/v1/me/player/devices", 401);
    harness.clear_captures();

    let frame = harness.action(
        "library",
        VIEW_DEVICES,
        "refresh-devices",
        "refresh-devices",
        json!({}),
    );
    assert_eq!(frame.nav, NavDirective::Replace);
    assert_eq!(
        harness.rendered().first().map(|emitted| emitted.nav),
        Some(NavDirective::PopToRoot)
    );
}

#[test]
fn non_device_404_does_not_trigger_device_transfers() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("PUT", "/v1/me/player/play", 404);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        json!({
            "devices": [{
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "is_restricted": false,
                "volume_percent": 60
            }]
        }),
    );
    let mut harness = initialized(fake);
    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "item-1",
        "play-track",
        json!({ "uri": "spotify:track:missing", "name": "Missing" }),
    );
    assert_eq!(
        frame.toast.as_ref().unwrap().title,
        "Spotify item not found"
    );
    assert!(
        !harness
            .fake
            .http_requests
            .iter()
            .any(|req| { req.method == "PUT" && req.url.ends_with("/v1/me/player") })
    );
}

#[test]
fn adjust_volume_reads_live_device_volume_from_player() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 1000,
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 80
            },
            "item": {
                "id": "t-1",
                "name": "Track",
                "uri": "spotify:track:t-1",
                "duration_ms": 180000,
                "artists": [{ "id": "a-1", "name": "Artist" }],
                "album": { "id": "al-1", "name": "Album", "images": [] }
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_status_path("PUT", "/v1/me/player/volume?volume_percent=30", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    // Live player now reports 20% instead of the cached 80%; +10% must send 30%.
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 2000,
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 20
            },
            "item": {
                "id": "t-1",
                "name": "Track",
                "uri": "spotify:track:t-1",
                "duration_ms": 180000,
                "artists": [{ "id": "a-1", "name": "Artist" }],
                "album": { "id": "al-1", "name": "Album", "images": [] }
            }
        }),
    );

    let vol_up = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-vol-up",
        json!({}),
    );
    assert_eq!(
        vol_up.toast.as_ref().unwrap().message.as_deref(),
        Some("30%")
    );
}

#[test]
fn playlist_tracks_preserve_original_slot_position_after_null_entry() {
    let raw = json!({
        "offset": 10,
        "total": 13,
        "items": [
            null,
            { "item": { "id": "t-1", "name": "After Null", "uri": "spotify:track:t-1" } },
            { "track": { "id": "t-2", "name": "Third Slot", "uri": "spotify:track:t-2" } }
        ]
    });
    let parsed: model::RawPaging<Option<model::RawPlaylistTrack>> =
        serde_json::from_value(raw).unwrap();
    let page = model::parse_playlist_tracks(parsed, 10);
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].playlist_position, Some(11));
    assert_eq!(page.items[1].playlist_position, Some(12));
}

#[test]
fn status_bar_elapsed_end_refreshes_looped_track_silently() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 179000,
            "repeat_state": "track",
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 70
            },
            "item": {
                "id": "loop-1",
                "name": "Loop Song",
                "uri": "spotify:track:loop-1",
                "duration_ms": 180000,
                "artists": [{ "id": "a-1", "name": "Artist" }],
                "album": { "id": "al-1", "name": "Album", "images": [] }
            }
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player",
        json!({
            "is_playing": true,
            "progress_ms": 1200,
            "repeat_state": "track",
            "device": {
                "id": "dev-1",
                "name": "Spotifast",
                "type": "Computer",
                "is_active": true,
                "volume_percent": 70
            },
            "item": {
                "id": "loop-1",
                "name": "Loop Song",
                "uri": "spotify:track:loop-1",
                "duration_ms": 180000,
                "artists": [{ "id": "a-1", "name": "Artist" }],
                "album": { "id": "al-1", "name": "Album", "images": [] }
            }
        }),
    );

    let refreshed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "__status_bar_elapsed_end",
        json!({}),
    );
    assert!(refreshed.toast.is_none());
    match refreshed.status_bar.as_ref().expect("status bar") {
        StatusBarUpdate::Set(bar) => {
            assert_eq!(bar.title, "Loop Song");
            assert_eq!(bar.elapsed_secs, Some(1));
        }
        other => panic!("unexpected status bar update: {other:?}"),
    }
}

#[test]
fn play_track_in_playlist_uses_uri_offset_and_falls_back_for_local() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    fake.respond_json_path("GET", "/v1/me/player", json!({}));
    let mut harness = Harness::spawn(fake);

    harness.action(
        "library",
        "playlist-vibes",
        "playlist-vibes-track-42",
        "play-track",
        json!({
            "id": "bixby-1",
            "uri": "spotify:track:bixby-1",
            "title": "Bixby Track",
            "context_uri": "spotify:playlist:vibes",
            "position": 42
        }),
    );
    assert_eq!(
        json_body(&harness.fake.http_requests[0]),
        json!({
            "context_uri": "spotify:playlist:vibes",
            "offset": { "uri": "spotify:track:bixby-1" }
        })
    );

    harness.fake.http_requests.clear();
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/play", 204);
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", json!({}));
    harness.action(
        "library",
        "playlist-vibes",
        "playlist-vibes-track-7",
        "play-track",
        json!({
            "id": "local-7",
            "uri": "spotify:local:Artist:Album:Title:180",
            "title": "Local Track",
            "context_uri": "spotify:playlist:vibes",
            "position": 7
        }),
    );
    assert_eq!(
        json_body(&harness.fake.http_requests[0]),
        json!({
            "context_uri": "spotify:playlist:vibes",
            "offset": { "position": 7 }
        })
    );
}

#[test]
fn opening_library_warms_all_playing_playlist_pages() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "playlist", "spotify:playlist:vibes"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/vibes?fields=id,name,uri,images,owner(display_name)",
        json!({
            "id": "vibes",
            "name": "vibes",
            "uri": "spotify:playlist:vibes",
            "images": []
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/vibes/items?limit=50&offset=0",
        json!({
            "items": [{ "item": track_1() }],
            "next": "https://api.spotify.com/v1/playlists/vibes/items?offset=1&limit=50",
            "total": 2
        }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/vibes/items?limit=50&offset=1",
        json!({
            "items": [{
                "item": {
                    "id": "bixby-1",
                    "name": "Bixby",
                    "uri": "spotify:track:bixby-1",
                    "artists": [{ "name": "Bixby" }],
                    "type": "track"
                }
            }],
            "next": null,
            "total": 2
        }),
    );

    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let cache: crate::model::ContextTrackCache = serde_json::from_str(
        harness
            .fake
            .cache
            .get(api::CACHE_CONTEXT_TRACKS)
            .expect("warm context cache"),
    )
    .unwrap();
    let cached = cache
        .entries
        .get("spotify:playlist:vibes")
        .expect("warmed vibes playlist");
    assert!(cached.complete);
    assert_eq!(cached.tracks.len(), 2);
    assert!(cached.tracks.iter().any(|track| track.name == "Bixby"));

    harness.clear_captures();
    harness.open("library", "", json!({}));
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("/v1/playlists/vibes/items"))
    );
}

#[test]
fn cached_playlist_reopen_and_search_avoid_tracklist_requests() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let bixby = Track {
        id: "bixby-1".to_string(),
        name: "Bixby".to_string(),
        uri: "spotify:track:bixby-1".to_string(),
        artists: vec!["Bixby".to_string()],
        ..Track::default()
    };
    let other = Track {
        id: "other-1".to_string(),
        name: "Other Song".to_string(),
        uri: "spotify:track:other-1".to_string(),
        ..Track::default()
    };
    let entry = crate::model::CachedContextTracks::from_page(
        "spotify:playlist:vibes",
        "playlist",
        &Page {
            items: vec![bixby, other],
            next_offset: None,
            total: 2,
        },
    );
    let mut cache = crate::model::ContextTrackCache::default();
    cache.entries.insert(entry.context_uri.clone(), entry);
    fake.cache.insert(
        api::CACHE_CONTEXT_TRACKS.to_string(),
        serde_json::to_string(&cache).unwrap(),
    );

    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.clear_captures();
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing-context",
        "open-playlist",
        json!({
            "id": "vibes",
            "title": "vibes",
            "uri": "spotify:playlist:vibes",
            "image_url": ""
        }),
    );
    let list = expect_list(&pushed);
    assert_eq!(list.sections[0].items.len(), 2);
    assert!(
        harness
            .fake
            .http_requests
            .iter()
            .all(|request| !request.url.contains("/v1/playlists/vibes/items"))
    );

    harness.clear_captures();
    let filtered = harness.search_changed("library", "playlist-vibes", "Bixby", None);
    assert_eq!(filtered.nav, NavDirective::Noop);
    assert!(harness.fake.http_requests.is_empty());
}

#[test]
fn global_search_renders_cached_tracks_before_remote_results() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(false));
    let cached_track = Track {
        id: "bixby-1".to_string(),
        name: "Bixby".to_string(),
        uri: "spotify:track:bixby-1".to_string(),
        artists: vec!["Bixby".to_string()],
        ..Track::default()
    };
    let entry = crate::model::CachedContextTracks::from_page(
        "spotify:playlist:vibes",
        "playlist",
        &Page {
            items: vec![cached_track],
            next_offset: None,
            total: 1,
        },
    );
    let mut cache = crate::model::ContextTrackCache::default();
    cache.entries.insert(entry.context_uri.clone(), entry);
    fake.cache.insert(
        api::CACHE_CONTEXT_TRACKS.to_string(),
        serde_json::to_string(&cache).unwrap(),
    );
    let bixby_remote = json!({
        "id": "bixby-1",
        "name": "Bixby",
        "uri": "spotify:track:bixby-1",
        "duration_ms": 180000,
        "artists": [{ "name": "Bixby" }],
        "type": "track"
    });
    fake.respond_json_path(
        "GET",
        "/v1/search?q=Bixby&type=track,album,artist,playlist&limit=8",
        json!({ "tracks": { "items": [bixby_remote, track_1()] } }),
    );

    let mut harness = initialized(fake);
    let frame = harness.open("library", "Bixby", json!({}));
    let cached_frame_visible = harness.rendered().iter().any(|frame| {
        matches!(
            frame.view.as_ref(),
            Some(View::List(list))
                if list.sections.iter().flat_map(|section| section.items.iter()).any(|item| {
                    item.title.as_str() == "Bixby"
                })
        )
    });
    assert!(cached_frame_visible);

    let list = expect_list(&frame);
    let titles: Vec<&str> = list
        .sections
        .iter()
        .flat_map(|section| section.items.iter())
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(titles.iter().filter(|title| **title == "Bixby").count(), 1);
    assert!(titles.contains(&"Midnight City"));
    let bixby_item = list
        .sections
        .iter()
        .flat_map(|section| section.items.iter())
        .find(|item| item.title.as_str() == "Bixby")
        .expect("cached Bixby item");
    let play_action = item_actions(bixby_item)
        .into_iter()
        .find(|action| action.id == "play-track")
        .expect("play cached track");
    let payload = callback_payload(play_action);
    assert_eq!(payload["context_uri"], json!("spotify:playlist:vibes"));
    assert_eq!(payload["uri"], json!("spotify:track:bixby-1"));
}

#[test]
fn live_playback_clears_legacy_playback_cache() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.cache.insert(
        api::CACHE_LAST_PLAYBACK.to_string(),
        serde_json::to_string(&status_playback(true, 234_000, 1000, None)).unwrap(),
    );

    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let (_, result, fake) = harness.finish();
    assert!(result.is_ok());
    assert!(!fake.cache.contains_key(api::CACHE_LAST_PLAYBACK));
}

#[test]
fn idle_library_reopen_ignores_and_deletes_stale_playback_cache() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_status_path("GET", "/v1/me/player", 204);
    fake.respond_status_path("GET", "/v1/me/player/currently-playing", 204);
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false)]),
    );
    let cached = status_playback(false, 234_000, 169_000, None);
    fake.cache.insert(
        api::CACHE_LAST_PLAYBACK.to_string(),
        serde_json::to_string(&cached).unwrap(),
    );

    let mut harness = initialized(fake);
    let home = harness.open("library", "", json!({}));
    assert!(matches!(home.status_bar, Some(StatusBarUpdate::Clear)));
    let (_, result, fake) = harness.finish();
    assert!(result.is_ok());
    assert!(!fake.cache.contains_key(api::CACHE_LAST_PLAYBACK));
}

#[test]
fn idle_now_playing_refresh_clears_confirmed_track_and_cache() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("now-playing", "", json!({}));

    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player/devices", json!({ "devices": [] }));
    let refreshed = harness.action(
        "now-playing",
        VIEW_NOW_PLAYING,
        "refresh-now-playing",
        "refresh-now-playing",
        json!({}),
    );
    assert!(matches!(refreshed.status_bar, Some(StatusBarUpdate::Clear)));

    let (_, result, fake) = harness.finish();
    assert!(result.is_ok());
    assert!(!fake.cache.contains_key(api::CACHE_LAST_PLAYBACK));
}

#[test]
fn playback_refresh_error_clears_stale_status_and_cache() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_error_path("GET", "/v1/me/player", 500, "SERVER_ERROR", "Server error.");

    let refreshed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "__status_bar_elapsed_end",
        json!({}),
    );
    assert!(matches!(refreshed.status_bar, Some(StatusBarUpdate::Clear)));
    let (_, result, fake) = harness.finish();
    assert!(result.is_ok());
    assert!(!fake.cache.contains_key(api::CACHE_LAST_PLAYBACK));
}

#[test]
fn expired_pending_playback_restores_previous_state() {
    let track = |id: &str| Track {
        id: id.to_string(),
        name: id.to_string(),
        uri: format!("spotify:track:{id}"),
        ..Track::default()
    };
    let previous = Playback {
        is_playing: false,
        item: Some(track("previous")),
        ..Playback::default()
    };
    let optimistic = Playback {
        is_playing: true,
        item: Some(track("optimistic")),
        ..Playback::default()
    };
    let previous_context = PlayingContext {
        kind: "playlist".to_string(),
        id: "previous-playlist".to_string(),
        uri: "spotify:playlist:previous-playlist".to_string(),
        ..PlayingContext::default()
    };
    let mut plugin = SpotifyPlugin {
        playback: Some(optimistic),
        confirmed_track: Some(track("optimistic")),
        playing_context: Some(PlayingContext::default()),
        pending_playback: Some(PendingPlayback {
            expectation: PlaybackExpectation::playing(Some(&previous)),
            expires_at: Instant::now() - Duration::from_secs(1),
            previous_playback: Some(previous.clone()),
            previous_playing_context: Some(previous_context.clone()),
        }),
        ..SpotifyPlugin::default()
    };

    assert!(plugin.active_playback_expectation().is_none());
    assert_eq!(plugin.playback, Some(previous));
    assert_eq!(plugin.confirmed_track, Some(track("previous")));
    assert_eq!(plugin.playing_context, Some(previous_context));
    assert!(plugin.pending_playback.is_none());
}

#[test]
fn reopened_library_home_refreshes_playing_track_and_playlist_context() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let mut harness = initialized(fake);
    let initial = harness.open("library", "", json!({}));
    let initial_list = expect_list(&initial);
    assert_eq!(
        find_list_item(initial_list, "home-now-playing").title,
        "Midnight City"
    );

    let mut new_playback = playback_value(true);
    new_playback["progress_ms"] = json!(32_000);
    new_playback["context"] = json!({
        "type": "playlist",
        "uri": "spotify:playlist:playlist-2"
    });
    new_playback["item"] = track_3();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", new_playback);
    harness.fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-2?fields=id,name,uri,images,owner(display_name)",
        json!({
            "id": "playlist-2",
            "name": "Night Drive",
            "uri": "spotify:playlist:playlist-2",
            "images": []
        }),
    );

    let reopened = harness.reopened("library", VIEW_LIBRARY_SEARCH).unwrap();
    assert_eq!(reopened.nav, NavDirective::Retain);
    let list = expect_list(&reopened);
    let context = find_list_item(list, "home-now-playing-context");
    assert_eq!(context.title, "Night Drive");
    let now_playing = find_list_item(list, "home-now-playing");
    assert_eq!(now_playing.title, "Instant Crush");
    assert!(
        now_playing
            .subtitle
            .as_deref()
            .unwrap_or("")
            .contains("Playing on Spotifast")
    );
    assert_eq!(list.sections[1].items[0].title, "Midnight City");
    match reopened.status_bar.as_ref().expect("status bar") {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.title, "Instant Crush"),
        other => panic!("unexpected status bar: {other:?}"),
    }

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn reopened_now_playing_root_refreshes_track_detail() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    let mut harness = initialized(fake);
    let initial = harness.open("now-playing", "", json!({}));
    assert_eq!(expect_detail(&initial).title, "Midnight City");

    let mut new_playback = playback_value(true);
    new_playback["progress_ms"] = json!(12_000);
    new_playback["item"] = track_3();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", new_playback);

    let reopened = harness.reopened("now-playing", VIEW_NOW_PLAYING).unwrap();
    assert_eq!(reopened.nav, NavDirective::Retain);
    assert_eq!(expect_detail(&reopened).title, "Instant Crush");
    match reopened.status_bar.as_ref().expect("status bar") {
        StatusBarUpdate::Set(bar) => assert_eq!(bar.title, "Instant Crush"),
        other => panic!("unexpected status bar: {other:?}"),
    }

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn reopened_playlist_stays_when_same_context_or_idle_and_resets_when_hijacked() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    let playlist_b = json!({
        "is_playing": true,
        "progress_ms": 10000,
        "device": { "id": "dev-1", "name": "Desktop", "is_active": true, "volume_percent": 60 },
        "context": { "type": "playlist", "uri": "spotify:playlist:playlist-b" },
        "item": {
            "id": "track-b",
            "name": "Song B",
            "uri": "spotify:track:track-b",
            "duration_ms": 180000,
            "artists": [{ "name": "Artist B" }],
            "album": { "id": "alb-b", "name": "Album B", "images": [] }
        }
    });
    fake.respond_json_path("GET", "/v1/me/player", playlist_b.clone());
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-b?fields=id,name,uri,images,owner(display_name)",
        json!({ "id": "playlist-b", "name": "Playlist B", "uri": "spotify:playlist:playlist-b", "images": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-b/items?limit=50&offset=0",
        json!({ "items": [], "total": 0, "next": null }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-a/items?limit=50&offset=0",
        json!({ "items": [], "total": 0, "next": null }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));

    // Push Playlist A while listening to Playlist B (bound_context_uri = playlist-b).
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "playlist-a",
        "open-playlist",
        json!({ "id": "playlist-a", "title": "Playlist A", "uri": "spotify:playlist:playlist-a" }),
    );
    assert!(matches!(
        pushed.nav,
        NavDirective::Push | NavDirective::Replace
    ));
    assert_eq!(
        pushed.view.as_ref().map(|v| match v {
            View::List(list) => list.id.as_str(),
            _ => "",
        }),
        Some("playlist-playlist-a")
    );

    // 1. Reopen while still playing Playlist B: stays on Playlist A and refreshes it in place.
    let stay = harness.reopened("library", "playlist-playlist-a").unwrap();
    assert_eq!(stay.nav, NavDirective::Retain);
    assert_eq!(expect_list(&stay).id, "playlist-playlist-a");
    assert!(matches!(stay.status_bar, Some(StatusBarUpdate::Set(_))));

    // 2. Reopen when player is 204 idle: treated as NOT hijacked, stays on Playlist A.
    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);
    let idle = harness.reopened("library", "playlist-playlist-a").unwrap();
    assert_eq!(idle.nav, NavDirective::Retain);
    assert_eq!(expect_list(&idle).id, "playlist-playlist-a");
    assert!(matches!(idle.status_bar, Some(StatusBarUpdate::Clear)));

    // 3. Reopen when playback was hijacked to Playlist C: resets to Home (Replace).
    let playlist_c = json!({
        "is_playing": true,
        "progress_ms": 5000,
        "device": { "id": "dev-1", "name": "Phone", "is_active": true, "volume_percent": 60 },
        "context": { "type": "playlist", "uri": "spotify:playlist:playlist-c" },
        "item": {
            "id": "track-c",
            "name": "Song C",
            "uri": "spotify:track:track-c",
            "duration_ms": 180000,
            "artists": [{ "name": "Artist C" }],
            "album": { "id": "alb-c", "name": "Album C", "images": [] }
        }
    });
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", playlist_c);
    harness.fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-c?fields=id,name,uri,images,owner(display_name)",
        json!({ "id": "playlist-c", "name": "Playlist C", "uri": "spotify:playlist:playlist-c", "images": [] }),
    );
    harness.fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-c/items?limit=50&offset=0",
        json!({ "items": [], "total": 0, "next": null }),
    );
    let reset = harness.reopened("library", "playlist-playlist-a").unwrap();
    assert_eq!(reset.nav, NavDirective::Replace);
    assert_eq!(
        reset.view.as_ref().map(|v| match v {
            View::List(list) => list.id.as_str(),
            _ => "",
        }),
        Some(VIEW_LIBRARY_SEARCH)
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn reopened_and_elapsed_end_refresh_saved_albums_active_badge() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path(
        "GET",
        "/v1/me/player",
        playback_with_context(true, "album", "spotify:album:album-1"),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/albums?limit=50&offset=0",
        json!({
            "items": [{ "album": album_2() }, { "album": album_1() }],
            "next": null,
            "total": 2
        }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let grid_frame = harness.search_changed("library", VIEW_LIBRARY_SEARCH, "", Some("albums"));
    let grid = expect_grid(&grid_frame);
    assert_eq!(grid.id, VIEW_LIBRARY_ALBUMS);
    assert_eq!(grid.sections[0].items[0].title, "Hurry Up, We're Dreaming");
    assert_eq!(grid.sections[0].items[1].title, "Random Access Memories");

    let mut live_album_2 = playback_with_context(true, "album", "spotify:album:album-2");
    live_album_2["item"] = track_3();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_album_2);
    let reopened = harness.reopened("library", VIEW_LIBRARY_ALBUMS).unwrap();
    assert_eq!(reopened.nav, NavDirective::Retain);
    let grid = expect_grid(&reopened);
    assert_eq!(grid.id, VIEW_LIBRARY_ALBUMS);
    assert_eq!(grid.sections[0].items[0].title, "Random Access Memories");
    let badge = grid.sections[0].items[0]
        .badge
        .as_ref()
        .expect("playing album badge");
    assert_eq!(badge.text.as_deref(), Some("Playing"));

    let mut live_album_1 = playback_with_context(true, "album", "spotify:album:album-1");
    live_album_1["item"] = track_1();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", live_album_1);
    let refreshed = harness.action(
        "library",
        VIEW_LIBRARY_ALBUMS,
        "album-grid-0",
        "__status_bar_elapsed_end",
        json!({}),
    );
    assert_eq!(refreshed.nav, NavDirective::Retain);
    let grid = expect_grid(&refreshed);
    assert_eq!(grid.sections[0].items[0].title, "Hurry Up, We're Dreaming");
    let badge = grid.sections[0].items[0]
        .badge
        .as_ref()
        .expect("playing album badge");
    assert_eq!(badge.text.as_deref(), Some("Playing"));

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn reopened_pushed_album_refreshes_playing_track_row() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_1(), track_2()]),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let pushed = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "album-grid-0",
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    assert_eq!(expect_list(&pushed).id, "album-album-1");

    let mut live = playback_with_context(true, "album", "spotify:album:album-1");
    live["item"] = track_2();
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    let reopened = harness.reopened("library", "album-album-1").unwrap();
    assert_eq!(reopened.nav, NavDirective::Retain);
    let list = expect_list(&reopened);
    assert_eq!(list.id, "album-album-1");
    assert!(!accessory_has_text(
        &list.sections[0].items[0].accessories,
        "Playing"
    ));
    assert!(accessory_has_text(
        &list.sections[0].items[1].accessories,
        "Playing"
    ));

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn nav_popped_refreshes_parent_after_playback_changes_in_album_view() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.seed_home(false);
    fake.respond_json_path(
        "GET",
        "/v1/albums/album-1",
        album_detail(album_1(), vec![track_1(), track_2()]),
    );
    fake.respond_status_path("PUT", "/v1/me/player/play", 204);
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "album-grid-0",
        "open-album",
        json!({
            "id": "album-1",
            "title": "Hurry Up, We're Dreaming",
            "uri": "spotify:album:album-1",
            "image_url": "https://i.scdn.co/image/album-1.jpg"
        }),
    );
    let mut live = playback_with_context(true, "album", "spotify:album:album-1");
    live["item"] = track_2();
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    harness.action(
        "library",
        "album-album-1",
        "album-album-1-track-1",
        "play-track",
        json!({
            "id": "track-2",
            "uri": "spotify:track:track-2",
            "title": "Outro",
            "context_uri": "spotify:album:album-1",
            "position": 1
        }),
    );

    let popped = harness
        .nav_popped("library", "album-album-1", VIEW_LIBRARY_SEARCH)
        .expect("popped parent refresh");
    assert_eq!(popped.nav, NavDirective::Retain);
    let list = expect_list(&popped);
    assert_eq!(list.id, VIEW_LIBRARY_SEARCH);
    assert_eq!(find_list_item(list, "home-now-playing").title, "Outro");
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Hurry Up, We're Dreaming"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

fn external_playlist_2_playback(progress_ms: u64) -> Value {
    let mut live = playback_with_context(true, "playlist", "spotify:playlist:playlist-2");
    live["progress_ms"] = json!(progress_ms);
    live["item"] = track_3();
    live
}

fn respond_playlist_2_metadata(fake: &mut FakeHost) {
    fake.respond_json_path(
        "GET",
        "/v1/playlists/playlist-2?fields=id,name,uri,images,owner(display_name)",
        json!({
            "id": "playlist-2",
            "name": "Night Drive",
            "uri": "spotify:playlist:playlist-2",
            "images": []
        }),
    );
}

#[test]
fn status_bar_seek_adopts_external_playback_and_context() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", external_playlist_2_playback(1000));
    respond_playlist_2_metadata(&mut harness.fake);
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/seek?position_ms=16000", 204);

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-seek-forward",
        json!({}),
    );
    let list = expect_list(&frame);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Night Drive"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn status_bar_volume_adopts_external_playback_and_context() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", external_playlist_2_playback(1000));
    respond_playlist_2_metadata(&mut harness.fake);
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/volume?volume_percent=75", 204);

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-vol-up",
        json!({}),
    );
    let list = expect_list(&frame);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Night Drive"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn status_bar_pause_adopts_external_playback_and_context() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", external_playlist_2_playback(1000));
    respond_playlist_2_metadata(&mut harness.fake);
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/pause", 204);

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-playback",
        json!({}),
    );
    assert_eq!(frame.toast.as_ref().unwrap().title, "Paused");
    let list = expect_list(&frame);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Night Drive"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn shuffle_and_repeat_follow_external_live_state() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let mut live = playback_value(true);
    live["shuffle_state"] = json!(true);
    live["repeat_state"] = json!("context");
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/shuffle?state=false", 204);
    harness
        .fake
        .respond_status_path("PUT", "/v1/me/player/repeat?state=track", 204);

    let shuffled = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-shuffle",
        json!({}),
    );
    assert_eq!(
        shuffled.toast.as_ref().unwrap().message.as_deref(),
        Some("Off")
    );
    let repeated = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-cycle-repeat",
        json!({}),
    );
    assert_eq!(repeated.toast.as_ref().unwrap().title, "Repeat One");
    assert_eq!(
        repeated.toast.as_ref().unwrap().message.as_deref(),
        Some("Track")
    );
    let puts: Vec<String> = request_pairs(&harness.fake)
        .into_iter()
        .filter(|(method, _)| method == "PUT")
        .map(|(_, url)| url)
        .collect();
    assert_eq!(
        puts,
        vec![
            spotify_url("/v1/me/player/shuffle?state=false"),
            spotify_url("/v1/me/player/repeat?state=track"),
        ]
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn pushed_devices_reopen_and_elapsed_end_refresh_active_device() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(true), phone_device(false)]),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let devices = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "switch-device",
        json!({}),
    );
    let list = expect_list(&devices);
    assert_eq!(list.id, VIEW_DEVICES);
    assert!(accessory_has_tag(
        &list.sections[0].items[0].accessories,
        "Active"
    ));
    assert!(!accessory_has_tag(
        &list.sections[0].items[1].accessories,
        "Active"
    ));

    let mut live = playback_value(true);
    live["device"] = phone_device(true);
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(false), phone_device(true)]),
    );
    let reopened = harness.reopened("library", VIEW_DEVICES).unwrap();
    assert_eq!(reopened.nav, NavDirective::Retain);
    let list = expect_list(&reopened);
    assert_eq!(list.id, VIEW_DEVICES);
    assert!(!accessory_has_tag(
        &list.sections[0].items[0].accessories,
        "Active"
    ));
    assert!(accessory_has_tag(
        &list.sections[0].items[1].accessories,
        "Active"
    ));

    let mut live = playback_value(true);
    live["device"] = soloist_device(true);
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    harness.fake.respond_json_path(
        "GET",
        "/v1/me/player/devices",
        devices_body(vec![soloist_device(true), phone_device(false)]),
    );
    let refreshed = harness.action(
        "library",
        VIEW_DEVICES,
        "device-0-soloist-id",
        "__status_bar_elapsed_end",
        json!({}),
    );
    assert_eq!(refreshed.nav, NavDirective::Retain);
    let list = expect_list(&refreshed);
    assert_eq!(list.id, VIEW_DEVICES);
    assert!(accessory_has_tag(
        &list.sections[0].items[0].accessories,
        "Active"
    ));

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn status_seek_error_after_external_change_refreshes_view() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", external_playlist_2_playback(1000));
    respond_playlist_2_metadata(&mut harness.fake);
    harness.fake.respond_error_path(
        "PUT",
        "/v1/me/player/seek?position_ms=16000",
        500,
        "UNKNOWN",
        "Seek failed",
    );

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-seek-forward",
        json!({}),
    );
    assert_eq!(frame.toast.as_ref().unwrap().style, ToastStyle::Error);
    assert_eq!(frame.nav, NavDirective::Retain);
    let list = expect_list(&frame);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Night Drive"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn status_volume_unavailable_after_external_change_refreshes_view() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    let mut live = external_playlist_2_playback(1000);
    live["device"]["volume_percent"] = Value::Null;
    harness.fake.respond_json_path("GET", "/v1/me/player", live);
    respond_playlist_2_metadata(&mut harness.fake);

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-vol-up",
        json!({}),
    );
    assert_eq!(frame.toast.as_ref().unwrap().title, "Volume Unavailable");
    assert_eq!(frame.nav, NavDirective::Retain);
    let list = expect_list(&frame);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    assert_eq!(
        find_list_item(list, "home-now-playing-context").title,
        "Night Drive"
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn shuffle_unavailable_after_live_idle_refreshes_view() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    harness.open("library", "", json!({}));
    harness
        .fake
        .respond_status_path("GET", "/v1/me/player", 204);

    let frame = harness.action(
        "library",
        VIEW_LIBRARY_SEARCH,
        "home-now-playing",
        "status-toggle-shuffle",
        json!({}),
    );
    assert_eq!(frame.toast.as_ref().unwrap().title, "Shuffle Unavailable");
    assert_eq!(frame.nav, NavDirective::Retain);
    assert!(matches!(frame.status_bar, Some(StatusBarUpdate::Clear)));
    let list = expect_list(&frame);
    assert!(
        !list
            .sections
            .iter()
            .flat_map(|section| section.items.iter())
            .any(|item| item.id == "home-now-playing")
    );

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

#[test]
fn warm_library_reopen_records_previous_track_when_live_playback_changed() {
    let mut fake = FakeHost::default();
    fake.seed_connected();
    fake.respond_json_path("GET", "/v1/me/player", playback_value(true));
    fake.respond_json_path(
        "GET",
        "/v1/me/player/recently-played?limit=10",
        json!({ "items": [{ "track": track_2() }] }),
    );
    fake.respond_json_path(
        "GET",
        "/v1/me/top/tracks?limit=10&time_range=medium_term",
        json!({ "items": [] }),
    );
    let mut harness = initialized(fake);
    let first = harness.open("library", "", json!({}));
    let first_list = expect_list(&first);
    let first_recent: Vec<&str> = first_list.sections[1]
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(first_recent, vec!["Outro"]);

    let mut new_playback = playback_value(true);
    new_playback["progress_ms"] = json!(1000);
    new_playback["item"] = track_3();
    harness
        .fake
        .respond_json_path("GET", "/v1/me/player", new_playback);
    let reopened = harness.open("library", "", json!({}));
    let list = expect_list(&reopened);
    assert_eq!(
        find_list_item(list, "home-now-playing").title,
        "Instant Crush"
    );
    let recent: Vec<&str> = list.sections[1]
        .items
        .iter()
        .map(|item| item.title.as_str())
        .collect();
    assert_eq!(recent, vec!["Midnight City", "Outro"]);

    let (_, result, _) = harness.finish();
    assert!(result.is_ok());
}

trait GridViewTestExt {
    fn items_len_for_test(&self) -> usize;
}

impl GridViewTestExt for GridView {
    fn items_len_for_test(&self) -> usize {
        self.sections
            .iter()
            .map(|section| section.items.len())
            .sum()
    }
}
