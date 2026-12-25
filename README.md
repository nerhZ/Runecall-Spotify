# Runecall Spotify Plugin

A standalone Runecall plugin for searching, browsing, and controlling Spotify playback, with first-class support for **Spotifast + Spotify Soloist** as well as official Spotify Desktop, Web, and Mobile Connect devices.

The plugin uses Runecall's host RPCs for HTTP, OAuth PKCE, encrypted secrets, caching, clipboard access, and URI opening. It depends only on `runecall-plugin-sdk`, `serde`, and `serde_json`.

## Features

- **Account setup guide**: the setup form includes inline **Setup Guide**, **Copy Redirect URI**, and **Open Spotify Dashboard** buttons. The guide keeps your form saved in Runecall while you create the Spotify app, then returns you to setup.
- **Spotify (`sp`) library hub** with filter tabs:
  - **Search**: home view with Now Playing (including the active device), Recently Played, and Top Tracks, then debounced server-side search across tracks, albums, artists, and playlists.
  - **Saved Albums** and **Playlists**: 5-column square cover grids with pagination.
  - **Liked Songs**: paginated track list with play, open album, queue, remove with confirmation, switch device, web player, and copy link actions.
- **Spotifast + Soloist Connect support**:
  - Automatically selects the active device, then your preferred device, then any device named Spotifast or Soloist, then a Computer, then the first available device. Restricted devices are always skipped.
  - Recovers from `404` / `NO_ACTIVE_DEVICE` playback errors by discovering an idle Spotifast or Soloist receiver, targeting it with `device_id`, and transferring playback when needed.
  - Shows a clear toast when no Connect device is online.
  - Never requires the official Spotify desktop app. Every playable item offers both **Open in Web Player** and **Open Spotify URI**.
- **Now Playing**: album art, text progress bar, elapsed and total time, artist, album, device, volume, shuffle, repeat, context, explicit badge, and full playback actions. When Spotify returns `204 No Content`, the idle view lists online Connect devices and highlights Spotifast / Soloist.
- **Connect Devices view**: device name, type, volume, active and preferred pills, Spotifast / Soloist tag, transfer playback on Enter, set preferred device with `Ctrl+Enter`, refresh, and copy device ID.
- **Drill-down navigation**: album tracklists, playlist tracklists with pagination beyond 50 tracks, artist top tracks and albums, album details, and track details using `NavDirective::Push` and `event.nav_popped`.
- **Playback actions** with shortcuts: Add to Queue (`Ctrl+Q`), Like / Unlike (`Ctrl+L`), Copy Link (`Ctrl+Shift+C`), Switch Device (`Ctrl+Shift+D`), and Toggle Detail (`Ctrl+D`).
- **No-view commands** for play/pause, next track, previous track, and like/unlike current track.
- **Root search index**: saved playlists and albums are indexed as Connect-backed `library` callbacks, rebuilt by `sync-library` and refreshed best-effort when browsing saved collections.
- **Resilience**: one transparent `401` refresh and retry, clean `204` handling, no-active-device recovery, `429` messages using `Retry-After`, and 60 second host caching for saved collections, recent tracks, and top tracks.

## Spotify app setup

1. Open the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard) and create an app.
2. Add this Redirect URI exactly: `http://127.0.0.1:43821/callback`.
   - Optional fallback ports: `http://127.0.0.1:43822/callback` and `http://127.0.0.1:43823/callback`.
3. Copy the app's **Client ID**.
4. In Runecall, open **Spotify Account**, paste the Client ID, optionally choose a market and preferred device, and select **Connect Spotify**.
5. On first launch, use `sp` (or `spotify`, `spotifast`, or `soloist`) to open the library hub.

The requested scopes are:

- `user-read-playback-state`
- `user-modify-playback-state`
- `user-read-currently-playing`
- `user-library-read`
- `user-library-modify`
- `playlist-read-private`
- `playlist-read-collaborative`
- `user-read-recently-played`
- `user-top-read`

## Spotifast and Soloist

Spotifast uses Spotify Soloist as its headless Spotify Connect player engine. Soloist appears in `GET /v1/me/player/devices` even while it is idle (`is_active == false`), and Spotifast users often do not have the official Electron Spotify desktop app installed.

When a playback command returns `404` or a `NO_ACTIVE_DEVICE` error, the plugin:

1. Calls `GET /v1/me/player/devices`.
2. Picks the best non-restricted device with this priority: active, preferred device ID or name substring, Spotifast / Soloist name match, Computer, first available.
3. Retries play and queue with `?device_id=<id>`.
4. If play still returns `404`, transfers playback with `PUT /v1/me/player` and `{"device_ids": [id], "play": true}`, then retries play.
5. For pause, next, and previous, transfers playback first and retries once.

If no device is online, the plugin shows: `No active Spotify Connect device - open Spotifast / Soloist or Spotify`.

## Project layout

```text
Cargo.toml
plugin.toml             Runecall manifest (protocol = 1)
assets/spotify.svg      Monochrome Spotify icon (24x24 SVG)
src/main.rs             Plugin trait, state, routing, actions, navigation
src/api.rs              Spotify Web API client, 401 retry, response classification, cache helpers
src/connect.rs          select_target_device and Connect recovery helpers
src/model.rs            Spotify response parsing and domain models
src/views.rs            List, Grid, Detail, Form, and ActionPanel builders
src/index.rs            Root search index entries using library callbacks
src/util.rs             Percent encoding, duration and progress formatting, display helpers
src/tests.rs            In-memory JSON-RPC end-to-end tests
```

## Commands

| Command | Mode | Keyword | Purpose |
|---|---|---|---|
| `library` | `view` | `sp` | Search and browse Spotify with Spotifast / Soloist Connect playback |
| `now-playing` | `view` | - | View and control current playback, or list online devices when idle |
| `devices` | `view` | - | List Connect devices, transfer playback, and set a preferred device |
| `play-pause` | `no-view` | - | Toggle playback with idle Spotifast / Soloist recovery |
| `next-track` | `no-view` | - | Skip to the next track |
| `prev-track` | `no-view` | - | Return to the previous track |
| `like-current` | `no-view` | - | Toggle the current track in Liked Songs |
| `sync-library` | `index` | - | Rebuild root search entries for saved playlists and albums |
| `account` | `view` | - | Connect, reconnect, or disconnect Spotify |

## Preferences

| Key | Kind | Purpose |
|---|---|---|
| `client_id` | `text` | Optional Spotify app Client ID override |
| `market` | `text` | Optional ISO 3166-1 alpha-2 market code such as `US`, `GB`, or `AU` |
| `preferred_device` | `text` | Optional Connect device name, substring, or ID such as `Spotifast` or `Soloist` |

The setup form stores these values as plugin secrets. Secret values take precedence over `InitializeParams.preferences`.

## Permissions

```toml
[permissions]
network = ["api.spotify.com", "accounts.spotify.com", "i.scdn.co", "*.scdn.co", "*.spotifycdn.com"]
oauth = ["spotify"]
open_uri = ["spotify", "https"]
clipboard = true
```

## Build

```powershell
cargo build --release
```

The manifest expects `target/release/runecall-spotify.exe` on Windows and `target/release/runecall-spotify` on Linux.

## Testing with Runecall

1. Build the release binary.
2. Add the repository directory to Runecall's `config.toml`:

   ```toml
   plugin_dev_paths = ["C:/bruh/Git/runecall-spotify"]
   ```

3. Restart or reload plugins in Runecall.
4. Open **Spotify Account** and connect with your Client ID.

## Verification

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --quiet
cargo build --release
```

`stdout` carries only newline-delimited JSON-RPC 2.0 messages. `stderr` is used for diagnostics only.

## Credits

Spotify and the Spotify logo are trademarks of Spotify AB. This project is not affiliated with or endorsed by Spotify. Spotifast and Soloist are independent Spotify Connect projects.
