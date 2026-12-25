use serde_json::{Value, json};

use crate::api::{ApiError, SpotifyApi};
use crate::model::Device;
use crate::util::{is_spotifast_name, percent_encode};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaybackResult {
    pub device_name: Option<String>,
    pub recovered: bool,
}

pub fn device_matches_preference(device: &Device, preferred_device: &str) -> bool {
    let preferred = preferred_device.trim();
    if preferred.is_empty() {
        return false;
    }
    if device.id.as_deref() == Some(preferred) {
        return true;
    }
    device
        .name
        .to_lowercase()
        .contains(&preferred.to_lowercase())
}

pub fn select_target_device(devices: &[Device], preferred_device: &str) -> Option<Device> {
    fn available(devices: &[Device]) -> impl Iterator<Item = &Device> {
        devices.iter().filter(|device| !device.is_restricted)
    }

    if let Some(device) = available(devices).find(|device| device.is_active) {
        return Some(device.clone());
    }

    let preferred = preferred_device.trim();
    if !preferred.is_empty() {
        if let Some(device) =
            available(devices).find(|device| device.id.as_deref() == Some(preferred))
        {
            return Some(device.clone());
        }
        let preferred_lower = preferred.to_lowercase();
        if let Some(device) =
            available(devices).find(|device| device.name.to_lowercase().contains(&preferred_lower))
        {
            return Some(device.clone());
        }
    }

    if let Some(device) = available(devices).find(|device| is_spotifast_name(&device.name)) {
        return Some(device.clone());
    }

    if let Some(device) =
        available(devices).find(|device| device.kind.eq_ignore_ascii_case("computer"))
    {
        return Some(device.clone());
    }

    available(devices).next().cloned()
}

fn pick_device(api: &mut SpotifyApi<'_, '_>, preferred_device: &str) -> Result<Device, ApiError> {
    let devices = api.get_devices()?;
    select_target_device(&devices, preferred_device).ok_or_else(ApiError::no_device)
}

fn target_id(device: &Device) -> Result<String, ApiError> {
    device
        .target_id()
        .map(str::to_string)
        .ok_or_else(ApiError::no_device)
}

pub fn transfer_playback(api: &mut SpotifyApi<'_, '_>, device_id: &str) -> Result<(), ApiError> {
    api.send(
        "PUT",
        "/v1/me/player",
        Some(json!({ "device_ids": [device_id], "play": true })),
    )
    .map(|_| ())
}

fn play_path(device_id: &str) -> String {
    format!("/v1/me/player/play?device_id={}", percent_encode(device_id))
}

fn recover_play(
    api: &mut SpotifyApi<'_, '_>,
    body: Option<Value>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let device = pick_device(api, preferred_device)?;
    let device_id = target_id(&device)?;
    let path = play_path(&device_id);
    match api.send("PUT", &path, body.clone()) {
        Ok(_) => Ok(PlaybackResult {
            device_name: Some(device.name),
            recovered: true,
        }),
        Err(error) if error.is_no_active_device() => {
            transfer_playback(api, &device_id)?;
            api.send("PUT", &path, body)?;
            Ok(PlaybackResult {
                device_name: Some(device.name),
                recovered: true,
            })
        }
        Err(error) => Err(error),
    }
}

pub fn play_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    body: Option<Value>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    match api.send("PUT", "/v1/me/player/play", body.clone()) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_no_active_device() => recover_play(api, body, preferred_device),
        Err(error) => Err(error),
    }
}

pub fn queue_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    uri: &str,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/queue?uri={}", percent_encode(uri));
    match api.send("POST", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_no_active_device() => {
            let device = pick_device(api, preferred_device)?;
            let device_id = target_id(&device)?;
            let path = format!("{base_path}&device_id={}", percent_encode(&device_id));
            api.send("POST", &path, None)?;
            Ok(PlaybackResult {
                device_name: Some(device.name),
                recovered: true,
            })
        }
        Err(error) => Err(error),
    }
}

pub fn pause_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    match api.send("PUT", "/v1/me/player/pause", None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_no_active_device() => {
            let device = pick_device(api, preferred_device)?;
            let device_id = target_id(&device)?;
            transfer_playback(api, &device_id)?;
            let path = format!(
                "/v1/me/player/pause?device_id={}",
                percent_encode(&device_id)
            );
            api.send("PUT", &path, None)?;
            Ok(PlaybackResult {
                device_name: Some(device.name),
                recovered: true,
            })
        }
        Err(error) => Err(error),
    }
}

fn skip_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    endpoint: &str,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/{endpoint}");
    match api.send("POST", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_no_active_device() => {
            let device = pick_device(api, preferred_device)?;
            let device_id = target_id(&device)?;
            transfer_playback(api, &device_id)?;
            let path = format!("{base_path}?device_id={}", percent_encode(&device_id));
            api.send("POST", &path, None)?;
            Ok(PlaybackResult {
                device_name: Some(device.name),
                recovered: true,
            })
        }
        Err(error) => Err(error),
    }
}

pub fn next_track_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    skip_with_recovery(api, "next", preferred_device)
}

pub fn previous_track_with_recovery(
    api: &mut SpotifyApi<'_, '_>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    skip_with_recovery(api, "previous", preferred_device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, kind: &str, active: bool, restricted: bool) -> Device {
        Device {
            id: Some(id.to_string()),
            name: name.to_string(),
            kind: kind.to_string(),
            is_active: active,
            is_restricted: restricted,
            volume_percent: Some(50),
        }
    }

    #[test]
    fn target_priority_prefers_active_over_everything_else() {
        let devices = vec![
            device("soloist", "Spotifast (Soloist)", "Computer", false, false),
            device("preferred", "Studio Monitors", "Speaker", false, false),
            device("active", "Phone", "Smartphone", true, false),
        ];
        let selected = select_target_device(&devices, "preferred").unwrap();
        assert_eq!(selected.id.as_deref(), Some("active"));
    }

    #[test]
    fn target_priority_prefers_exact_id_then_name_substring() {
        let devices = vec![
            device("soloist", "Spotifast (Soloist)", "Computer", false, false),
            device("kitchen", "Kitchen Soloist", "Speaker", false, false),
            device("office", "Office Speakers", "Speaker", false, false),
        ];
        let selected = select_target_device(&devices, "office").unwrap();
        assert_eq!(selected.id.as_deref(), Some("office"));

        let by_id = select_target_device(&devices, "kitchen").unwrap();
        assert_eq!(by_id.id.as_deref(), Some("kitchen"));

        let by_name = select_target_device(&devices, "OFFICE").unwrap();
        assert_eq!(by_name.id.as_deref(), Some("office"));
    }

    #[test]
    fn target_priority_detects_spotifast_and_soloist_before_computers() {
        let devices = vec![
            device("desktop", "Desktop", "Computer", false, false),
            device("phone", "Phone", "Smartphone", false, false),
            device("soloist", "Spotifast (Soloist)", "Speaker", false, false),
        ];
        let selected = select_target_device(&devices, "").unwrap();
        assert_eq!(selected.id.as_deref(), Some("soloist"));

        let no_spotifast = vec![
            device("phone", "Phone", "Smartphone", false, false),
            device("desktop", "Desktop", "COMPUTER", false, false),
        ];
        let selected = select_target_device(&no_spotifast, "").unwrap();
        assert_eq!(selected.id.as_deref(), Some("desktop"));
    }

    #[test]
    fn target_priority_falls_back_to_first_available_device() {
        let devices = vec![
            device("speaker", "Living Room", "Speaker", false, false),
            device("tv", "Television", "TV", false, false),
        ];
        let selected = select_target_device(&devices, "").unwrap();
        assert_eq!(selected.id.as_deref(), Some("speaker"));
        assert_eq!(select_target_device(&[], ""), None);
    }

    #[test]
    fn target_selection_skips_restricted_devices_at_every_priority() {
        let devices = vec![
            device("restricted-active", "Phone", "Smartphone", true, true),
            device(
                "restricted-soloist",
                "Spotifast (Soloist)",
                "Computer",
                false,
                true,
            ),
            device("restricted-preferred", "Office", "Speaker", false, true),
            device("available-desktop", "Desktop", "Computer", false, false),
        ];
        let selected = select_target_device(&devices, "Office").unwrap();
        assert_eq!(selected.id.as_deref(), Some("available-desktop"));

        let all_restricted = vec![device("only", "Phone", "Smartphone", true, true)];
        assert_eq!(select_target_device(&all_restricted, "only"), None);
    }

    #[test]
    fn preference_matching_supports_ids_and_case_insensitive_substrings() {
        let soloist = device(
            "soloist-id",
            "Spotifast (Soloist)",
            "Computer",
            false,
            false,
        );
        assert!(device_matches_preference(&soloist, "soloist-id"));
        assert!(device_matches_preference(&soloist, "spotifast"));
        assert!(device_matches_preference(&soloist, "SOLOIST"));
        assert!(!device_matches_preference(&soloist, ""));
        assert!(!device_matches_preference(&soloist, "kitchen"));
    }
}
