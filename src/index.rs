use runecall_plugin_sdk::proto::rpc::IndexEntry;
use runecall_plugin_sdk::proto::ui::{ActionKind, IconRef, IconSource};
use serde_json::json;

use crate::model::{Album, Playlist};

pub const MAX_INDEX_ENTRIES: usize = 50;

fn artwork_icon(image_url: Option<&str>, fallback: &str) -> Option<IconRef> {
    match image_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => Some(IconRef {
            source: IconSource::Url(url.to_string()),
            tint: None,
            rounded: true,
        }),
        None => Some(IconRef {
            source: IconSource::Named(fallback.to_string()),
            tint: None,
            rounded: true,
        }),
    }
}

fn open_context_payload(
    kind: &str,
    id: &str,
    uri: &str,
    title: &str,
    image_url: Option<&str>,
) -> serde_json::Value {
    let arguments = json!({
        "action": "open-context",
        "kind": kind,
        "id": id,
        "uri": uri,
        "title": title,
        "image_url": image_url,
    });
    json!({
        "command_id": "library",
        "action": "open-context",
        "kind": kind,
        "id": id,
        "uri": uri,
        "title": title,
        "image_url": image_url,
        "arguments": arguments,
    })
}

pub fn build_index_entries(albums: &[Album], playlists: &[Playlist]) -> Vec<IndexEntry> {
    let mut entries = Vec::new();

    for playlist in playlists {
        if entries.len() >= MAX_INDEX_ENTRIES {
            break;
        }
        let uri = playlist.spotify_uri();
        entries.push(IndexEntry {
            id: format!("spotify:playlist:{}", playlist.id),
            title: playlist.name.clone(),
            subtitle: Some(format!("Spotify playlist - by {}", playlist.owner_line())),
            keywords: vec![
                "spotify".to_string(),
                "spotifast".to_string(),
                "soloist".to_string(),
                "playlist".to_string(),
                "music".to_string(),
            ],
            icon: artwork_icon(playlist.image_url.as_deref(), "playlist"),
            action: ActionKind::Callback {
                payload: open_context_payload(
                    "playlist",
                    &playlist.id,
                    &uri,
                    &playlist.name,
                    playlist.image_url.as_deref(),
                ),
            },
        });
    }

    for album in albums {
        if entries.len() >= MAX_INDEX_ENTRIES {
            break;
        }
        let uri = album.spotify_uri();
        entries.push(IndexEntry {
            id: format!("spotify:album:{}", album.id),
            title: album.name.clone(),
            subtitle: Some(format!("Spotify album - {}", album.artist_line())),
            keywords: vec![
                "spotify".to_string(),
                "spotifast".to_string(),
                "soloist".to_string(),
                "album".to_string(),
                "music".to_string(),
            ],
            icon: artwork_icon(album.image_url.as_deref(), "album"),
            action: ActionKind::Callback {
                payload: open_context_payload(
                    "album",
                    &album.id,
                    &uri,
                    &album.name,
                    album.image_url.as_deref(),
                ),
            },
        });
    }

    entries.truncate(MAX_INDEX_ENTRIES);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Page;

    fn playlist(index: usize) -> Playlist {
        Playlist {
            id: format!("playlist-{index}"),
            name: format!("Playlist {index}"),
            uri: format!("spotify:playlist:playlist-{index}"),
            owner: "Runecall".to_string(),
            image_url: None,
            track_count: 10,
            external_url: None,
        }
    }

    fn album(index: usize) -> Album {
        Album {
            id: format!("album-{index}"),
            name: format!("Album {index}"),
            uri: format!("spotify:album:album-{index}"),
            album_type: "album".to_string(),
            artists: vec!["Artist".to_string()],
            image_url: Some("https://i.scdn.co/image/album.jpg".to_string()),
            release_date: "2024-01-01".to_string(),
            total_tracks: 10,
            external_url: None,
        }
    }

    #[test]
    fn index_entries_use_library_callbacks_for_connect_playback() {
        let entries = build_index_entries(&[album(1)], &[playlist(1)]);
        assert_eq!(entries.len(), 2);

        let playlist_entry = &entries[0];
        assert_eq!(playlist_entry.id, "spotify:playlist:playlist-1");
        let ActionKind::Callback { payload } = &playlist_entry.action else {
            panic!("playlist entry must be a callback action");
        };
        assert_eq!(payload["command_id"], "library");
        assert_eq!(payload["action"], "open-context");
        assert_eq!(payload["kind"], "playlist");
        assert_eq!(payload["arguments"]["command_id"], serde_json::Value::Null);
        assert_eq!(payload["arguments"]["kind"], "playlist");
        assert_eq!(payload["arguments"]["id"], "playlist-1");
        assert_eq!(payload["arguments"]["uri"], "spotify:playlist:playlist-1");
        assert_eq!(payload["arguments"]["title"], "Playlist 1");

        let album_entry = &entries[1];
        let ActionKind::Callback { payload } = &album_entry.action else {
            panic!("album entry must be a callback action");
        };
        assert_eq!(payload["kind"], "album");
        assert_eq!(payload["arguments"]["id"], "album-1");
    }

    #[test]
    fn index_entries_are_capped_at_fifty() {
        let albums: Vec<Album> = (0..40).map(album).collect();
        let playlists: Vec<Playlist> = (0..40).map(playlist).collect();
        let entries = build_index_entries(&albums, &playlists);
        assert_eq!(entries.len(), MAX_INDEX_ENTRIES);
        assert!(
            entries
                .iter()
                .any(|entry| entry.id.starts_with("spotify:playlist:"))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.id.starts_with("spotify:album:"))
        );
    }

    #[test]
    fn playlist_and_album_pages_serialize_for_cache() {
        let page = Page {
            items: vec![album(1)],
            next_offset: Some(1),
            total: 2,
        };
        let raw = serde_json::to_string(&page).unwrap();
        let decoded: Page<Album> = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded.items.len(), 1);
        assert_eq!(decoded.next_offset, Some(1));
    }
}
