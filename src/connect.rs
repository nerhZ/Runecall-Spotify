use std::collections::HashSet;

use serde_json::{Value, json};

use crate::api::{ApiError, ApiErrorKind, ApiResponse, SpotifyApi};
use crate::model::Device;
use crate::util::percent_encode;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaybackResult {
    pub device_name: Option<String>,
    pub recovered: bool,
}

pub trait PlaybackApi {
    fn send(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<ApiResponse, ApiError>;

    fn devices(&mut self) -> Result<Vec<Device>, ApiError>;
}

impl PlaybackApi for SpotifyApi<'_, '_> {
    fn send(
        &mut self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<ApiResponse, ApiError> {
        SpotifyApi::send(self, method, path, body)
    }

    fn devices(&mut self) -> Result<Vec<Device>, ApiError> {
        SpotifyApi::get_devices(self)
    }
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

pub fn rank_target_devices(
    devices: &[Device],
    preferred_device: &str,
    deprioritize_active: bool,
) -> Vec<Device> {
    let preferred = preferred_device.trim();
    let preferred_lower = preferred.to_lowercase();
    let mut seen_ids = HashSet::new();
    let mut tiers: [Vec<&Device>; 8] = std::array::from_fn(|_| Vec::new());

    for device in devices {
        if device.is_restricted {
            continue;
        }
        let Some(device_id) = device.target_id() else {
            continue;
        };
        if !seen_ids.insert(device_id.to_string()) {
            continue;
        }

        let tier = if !preferred.is_empty() && device_id == preferred {
            0
        } else if !preferred.is_empty() && device.name.to_lowercase().contains(&preferred_lower) {
            1
        } else if deprioritize_active && device.is_active {
            7
        } else if !deprioritize_active && device.is_active {
            2
        } else {
            let lower_name = device.name.to_ascii_lowercase();
            if lower_name.contains("soloist") {
                3
            } else if lower_name.contains("spotifast") {
                4
            } else if device.kind.eq_ignore_ascii_case("computer") {
                5
            } else {
                6
            }
        };
        tiers[tier].push(device);
    }

    tiers.into_iter().flatten().cloned().collect()
}

#[allow(dead_code)]
pub fn select_target_device(devices: &[Device], preferred_device: &str) -> Option<Device> {
    rank_target_devices(devices, preferred_device, false)
        .into_iter()
        .next()
}

fn should_stop_retrying(error: &ApiError) -> bool {
    error.is_unauthorized() || matches!(error.kind, ApiErrorKind::RateLimited { .. })
}

pub fn transfer_playback_with_play<A: PlaybackApi>(
    api: &mut A,
    device_id: &str,
    play: bool,
) -> Result<(), ApiError> {
    api.send(
        "PUT",
        "/v1/me/player",
        Some(json!({ "device_ids": [device_id], "play": play })),
    )
    .map(|_| ())
}

pub fn transfer_playback<A: PlaybackApi>(api: &mut A, device_id: &str) -> Result<(), ApiError> {
    match transfer_playback_with_play(api, device_id, true) {
        Ok(()) => Ok(()),
        Err(error) if error.is_server_error() || error.is_restriction_violated() => {
            transfer_playback_with_play(api, device_id, false)
        }
        Err(error) => Err(error),
    }
}

fn with_device_id(path: &str, device_id: &str) -> String {
    let separator = if path.contains('?') { '&' } else { '?' };
    format!("{path}{separator}device_id={}", percent_encode(device_id))
}

fn play_path(device_id: &str) -> String {
    with_device_id("/v1/me/player/play", device_id)
}

fn recover_play<A: PlaybackApi>(
    api: &mut A,
    body: Option<Value>,
    preferred_device: &str,
    deprioritize_active: bool,
) -> Result<PlaybackResult, ApiError> {
    let devices = api.devices()?;
    let candidates = rank_target_devices(&devices, preferred_device, deprioritize_active);
    if candidates.is_empty() {
        return Err(ApiError::no_device());
    }

    let mut last_error = None;
    for device in candidates.into_iter().take(4) {
        let Some(device_id) = device.target_id().map(str::to_string) else {
            continue;
        };
        let path = play_path(&device_id);

        match api.send("PUT", &path, body.clone()) {
            Ok(_) => {
                return Ok(PlaybackResult {
                    device_name: Some(device.name.clone()),
                    recovered: true,
                });
            }
            Err(error) if should_stop_retrying(&error) => return Err(error),
            Err(error) if error.is_no_active_device() || error.is_restriction_violated() => {
                match transfer_playback_with_play(api, &device_id, false) {
                    Ok(()) => {}
                    Err(transfer_error) if should_stop_retrying(&transfer_error) => {
                        return Err(transfer_error);
                    }
                    Err(transfer_error) => {
                        last_error = Some(transfer_error);
                        continue;
                    }
                }

                match api.send("PUT", &path, body.clone()) {
                    Ok(_) => {
                        return Ok(PlaybackResult {
                            device_name: Some(device.name.clone()),
                            recovered: true,
                        });
                    }
                    Err(retry_error) if should_stop_retrying(&retry_error) => {
                        return Err(retry_error);
                    }
                    Err(retry_error)
                        if retry_error.is_recoverable_playback_error()
                            || retry_error.is_server_error() =>
                    {
                        last_error = Some(retry_error);
                    }
                    Err(retry_error) => return Err(retry_error),
                }
            }
            Err(error) if error.is_server_error() => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_error.unwrap_or_else(ApiError::no_device))
}

pub fn play_with_recovery<A: PlaybackApi>(
    api: &mut A,
    body: Option<Value>,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    if !preferred_device.trim().is_empty() {
        return recover_play(api, body, preferred_device, false);
    }

    match api.send("PUT", "/v1/me/player/play", body.clone()) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_play(api, body, preferred_device, deprioritize_active)
        }
        Err(error) => Err(error),
    }
}

fn recover_command<A, F>(
    api: &mut A,
    method: &str,
    preferred_device: &str,
    deprioritize_active: bool,
    target_path: F,
) -> Result<PlaybackResult, ApiError>
where
    A: PlaybackApi,
    F: Fn(&str) -> String,
{
    let devices = api.devices()?;
    let candidates = rank_target_devices(&devices, preferred_device, deprioritize_active);
    if candidates.is_empty() {
        return Err(ApiError::no_device());
    }

    let mut last_error = None;
    for device in candidates.into_iter().take(4) {
        let Some(device_id) = device.target_id().map(str::to_string) else {
            continue;
        };

        match transfer_playback_with_play(api, &device_id, false) {
            Ok(()) => {}
            Err(error) if should_stop_retrying(&error) => return Err(error),
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        }

        match api.send(method, &target_path(&device_id), None) {
            Ok(_) => {
                return Ok(PlaybackResult {
                    device_name: Some(device.name.clone()),
                    recovered: true,
                });
            }
            Err(error) if should_stop_retrying(&error) => return Err(error),
            Err(error) if error.is_recoverable_playback_error() || error.is_server_error() => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_error.unwrap_or_else(ApiError::no_device))
}

pub fn queue_with_recovery<A: PlaybackApi>(
    api: &mut A,
    uri: &str,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/queue?uri={}", percent_encode(uri));
    match api.send("POST", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "POST",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

pub fn pause_with_recovery<A: PlaybackApi>(
    api: &mut A,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    match api.send("PUT", "/v1/me/player/pause", None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "PUT",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id("/v1/me/player/pause", device_id),
            )
        }
        Err(error) => Err(error),
    }
}

fn skip_with_recovery<A: PlaybackApi>(
    api: &mut A,
    endpoint: &str,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/{endpoint}");
    match api.send("POST", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "POST",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

pub fn next_track_with_recovery<A: PlaybackApi>(
    api: &mut A,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    skip_with_recovery(api, "next", preferred_device)
}

pub fn previous_track_with_recovery<A: PlaybackApi>(
    api: &mut A,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    skip_with_recovery(api, "previous", preferred_device)
}

pub fn seek_with_recovery<A: PlaybackApi>(
    api: &mut A,
    position_ms: u64,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/seek?position_ms={position_ms}");
    match api.send("PUT", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "PUT",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

pub fn volume_with_recovery<A: PlaybackApi>(
    api: &mut A,
    volume_percent: u32,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let clamped = volume_percent.min(100);
    let base_path = format!("/v1/me/player/volume?volume_percent={clamped}");
    match api.send("PUT", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "PUT",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

pub fn repeat_with_recovery<A: PlaybackApi>(
    api: &mut A,
    state: &str,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let state = match state {
        "context" | "track" => state,
        _ => "off",
    };
    let base_path = format!("/v1/me/player/repeat?state={state}");
    match api.send("PUT", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "PUT",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

pub fn shuffle_with_recovery<A: PlaybackApi>(
    api: &mut A,
    shuffle: bool,
    preferred_device: &str,
) -> Result<PlaybackResult, ApiError> {
    let base_path = format!("/v1/me/player/shuffle?state={shuffle}");
    match api.send("PUT", &base_path, None) {
        Ok(_) => Ok(PlaybackResult::default()),
        Err(error) if error.is_recoverable_playback_error() => {
            let deprioritize_active = error.is_restriction_violated();
            recover_command(
                api,
                "PUT",
                preferred_device,
                deprioritize_active,
                |device_id| with_device_id(&base_path, device_id),
            )
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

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

    fn spotifast_active() -> Device {
        device("spotifast-active", "Spotifast", "Computer", true, false)
    }

    fn soloist_inactive() -> Device {
        Device {
            id: Some("soloist-id".to_string()),
            name: "Spotifast Soloist (58c712a3)".to_string(),
            kind: "Speaker".to_string(),
            is_active: false,
            is_restricted: false,
            volume_percent: Some(80),
        }
    }

    fn ranked_ids(ranked: &[Device]) -> Vec<&str> {
        ranked
            .iter()
            .filter_map(Device::target_id)
            .collect::<Vec<_>>()
    }

    fn call(method: &str, path: &str, body: Option<Value>) -> (String, String, Option<Value>) {
        (method.to_string(), path.to_string(), body)
    }

    fn ok(status: u16) -> Result<ApiResponse, ApiError> {
        Ok(ApiResponse {
            status,
            body: String::new(),
        })
    }

    fn restriction_violated() -> ApiError {
        ApiError::new(
            ApiErrorKind::ClientError(403),
            "Player command failed: Restriction violated",
        )
    }

    fn no_active_device() -> ApiError {
        ApiError::new(
            ApiErrorKind::NotFound {
                no_active_device: true,
            },
            "No active device",
        )
    }

    fn server_error() -> ApiError {
        ApiError::new(ApiErrorKind::ServerError(500), "Server error.")
    }

    struct FakePlaybackApi {
        devices: Vec<Device>,
        responses: VecDeque<Result<ApiResponse, ApiError>>,
        calls: Vec<(String, String, Option<Value>)>,
    }

    impl FakePlaybackApi {
        fn new(
            devices: Vec<Device>,
            responses: impl IntoIterator<Item = Result<ApiResponse, ApiError>>,
        ) -> Self {
            Self {
                devices,
                responses: responses.into_iter().collect(),
                calls: Vec::new(),
            }
        }
    }

    impl PlaybackApi for FakePlaybackApi {
        fn send(
            &mut self,
            method: &str,
            path: &str,
            body: Option<Value>,
        ) -> Result<ApiResponse, ApiError> {
            self.calls.push(call(method, path, body));
            self.responses
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected request: {method} {path}"))
        }

        fn devices(&mut self) -> Result<Vec<Device>, ApiError> {
            self.calls.push(call("GET", "/v1/me/player/devices", None));
            Ok(self.devices.clone())
        }
    }

    #[test]
    fn target_priority_prefers_preferred_over_active() {
        let devices = vec![
            device("soloist", "Spotifast Soloist", "Speaker", false, false),
            device("preferred", "Studio Monitors", "Speaker", false, false),
            device("active", "Phone", "Smartphone", true, false),
        ];
        let selected = select_target_device(&devices, "preferred").unwrap();
        assert_eq!(selected.id.as_deref(), Some("preferred"));
    }

    #[test]
    fn target_priority_prefers_exact_id_then_name_substring() {
        let devices = vec![
            device("soloist", "Spotifast Soloist", "Speaker", false, false),
            device("kitchen", "Kitchen Speaker", "Speaker", false, false),
            device("office", "Office Speakers", "Speaker", false, false),
            device("active", "Phone", "Smartphone", true, false),
        ];
        let by_name = select_target_device(&devices, "OFFICE").unwrap();
        assert_eq!(by_name.id.as_deref(), Some("office"));

        let by_id = select_target_device(&devices, "kitchen").unwrap();
        assert_eq!(by_id.id.as_deref(), Some("kitchen"));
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
                "Spotifast Soloist",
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
        let soloist = soloist_inactive();
        assert!(device_matches_preference(&soloist, "soloist-id"));
        assert!(device_matches_preference(&soloist, "spotifast"));
        assert!(device_matches_preference(&soloist, "SOLOIST"));
        assert!(!device_matches_preference(&soloist, ""));
        assert!(!device_matches_preference(&soloist, "kitchen"));
    }

    #[test]
    fn rank_target_devices_deprioritizes_active_spotifast_after_soloist() {
        let devices = vec![spotifast_active(), soloist_inactive()];

        let deprioritized = rank_target_devices(&devices, "", true);
        assert_eq!(
            ranked_ids(&deprioritized),
            vec!["soloist-id", "spotifast-active"]
        );

        let active_first = rank_target_devices(&devices, "", false);
        assert_eq!(
            ranked_ids(&active_first),
            vec!["spotifast-active", "soloist-id"]
        );
        let selected = select_target_device(&devices, "").unwrap();
        assert_eq!(selected.target_id(), Some("spotifast-active"));
    }

    #[test]
    fn rank_target_devices_prefers_preferred_soloist_over_active_spotifast() {
        let devices = vec![spotifast_active(), soloist_inactive()];

        for deprioritize_active in [false, true] {
            let ranked = rank_target_devices(&devices, "Soloist", deprioritize_active);
            assert_eq!(ranked_ids(&ranked), vec!["soloist-id", "spotifast-active"]);
        }

        let by_id = rank_target_devices(&devices, "soloist-id", false);
        assert_eq!(ranked_ids(&by_id), vec!["soloist-id", "spotifast-active"]);

        let selected = select_target_device(&devices, "Soloist").unwrap();
        assert_eq!(selected.target_id(), Some("soloist-id"));
    }

    #[test]
    fn rank_target_devices_soloist_outranks_plain_spotifast_when_none_active() {
        let devices = vec![
            device("plain", "Spotifast", "Computer", false, false),
            device("desktop", "Desktop", "Computer", false, false),
            device(
                "soloist",
                "Spotifast Soloist (58c712a3)",
                "Speaker",
                false,
                false,
            ),
            device("phone", "Pixel", "Smartphone", false, false),
        ];

        let ranked = rank_target_devices(&devices, "", false);
        assert_eq!(
            ranked_ids(&ranked),
            vec!["soloist", "plain", "desktop", "phone"]
        );
    }

    #[test]
    fn rank_target_devices_dedupes_and_skips_restricted_or_idless_devices() {
        let mut no_id = device("unused", "Spotifast Soloist No ID", "Speaker", false, false);
        no_id.id = None;
        let devices = vec![
            device(
                "restricted",
                "Spotifast Soloist Restricted",
                "Speaker",
                true,
                true,
            ),
            no_id,
            device("soloist", "Kitchen Speaker", "Speaker", false, false),
            device("soloist", "Soloist Duplicate", "Speaker", false, false),
            device("name-match", "Home Soloist", "Speaker", false, false),
            device("plain", "Spotifast", "Computer", false, false),
        ];

        let ranked = rank_target_devices(&devices, "soloist", false);
        assert_eq!(ranked_ids(&ranked), vec!["soloist", "name-match", "plain"]);
    }

    #[test]
    fn rank_target_devices_moves_nonpreferred_active_devices_to_the_end() {
        let devices = vec![
            device(
                "active-soloist",
                "Spotifast Soloist Active",
                "Speaker",
                true,
                false,
            ),
            device(
                "inactive-soloist",
                "Spotifast Soloist Idle",
                "Speaker",
                false,
                false,
            ),
            device("phone", "Pixel", "Smartphone", false, false),
        ];

        let ranked = rank_target_devices(&devices, "", true);
        assert_eq!(
            ranked_ids(&ranked),
            vec!["inactive-soloist", "phone", "active-soloist"]
        );

        let preferred = rank_target_devices(&devices, "Active", true);
        assert_eq!(
            ranked_ids(&preferred),
            vec!["active-soloist", "inactive-soloist", "phone"]
        );
    }

    #[test]
    fn transfer_playback_falls_back_from_play_true_to_play_false_on_server_error() {
        let mut api = FakePlaybackApi::new(Vec::new(), [Err(server_error()), ok(204)]);

        let result = transfer_playback(&mut api, "device-1");
        assert!(result.is_ok());
        assert_eq!(
            api.calls,
            vec![
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["device-1"], "play": true }))
                ),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["device-1"], "play": false }))
                ),
            ]
        );
    }

    #[test]
    fn transfer_playback_falls_back_from_play_true_to_play_false_on_restriction_violated() {
        let mut api = FakePlaybackApi::new(Vec::new(), [Err(restriction_violated()), ok(204)]);

        let result = transfer_playback(&mut api, "device-1");
        assert!(result.is_ok());
        assert_eq!(
            api.calls,
            vec![
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["device-1"], "play": true }))
                ),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["device-1"], "play": false }))
                ),
            ]
        );
    }

    #[test]
    fn play_with_recovery_recovers_from_restriction_violated_on_active_spotifast() {
        let body = json!({ "context_uri": "spotify:album:album-1" });
        let mut api = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204)],
        );

        let result = play_with_recovery(&mut api, Some(body.clone()), "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            api.calls,
            vec![
                call("PUT", "/v1/me/player/play", Some(body.clone())),
                call("GET", "/v1/me/player/devices", None),
                call("PUT", "/v1/me/player/play?device_id=soloist-id", Some(body)),
            ]
        );
    }

    #[test]
    fn play_with_recovery_prefers_preferred_device_and_transfers_without_play() {
        let body = json!({ "uris": ["spotify:track:track-1"] });
        let mut api = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(no_active_device()), ok(204), ok(204)],
        );

        let result = play_with_recovery(&mut api, Some(body.clone()), "Soloist").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            api.calls,
            vec![
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player/play?device_id=soloist-id",
                    Some(body.clone())
                ),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call("PUT", "/v1/me/player/play?device_id=soloist-id", Some(body)),
            ]
        );
    }

    #[test]
    fn play_with_recovery_tries_next_candidate_after_server_error() {
        let devices = vec![
            spotifast_active(),
            soloist_inactive(),
            device("speaker", "Living Room", "Speaker", false, false),
        ];
        let mut api = FakePlaybackApi::new(
            devices,
            [
                Err(restriction_violated()),
                Err(server_error()),
                Err(server_error()),
                ok(204),
            ],
        );

        let result = play_with_recovery(&mut api, None, "").unwrap();
        assert_eq!(result.device_name.as_deref(), Some("Spotifast"));
        assert!(result.recovered);
        assert_eq!(
            api.calls,
            vec![
                call("PUT", "/v1/me/player/play", None),
                call("GET", "/v1/me/player/devices", None),
                call("PUT", "/v1/me/player/play?device_id=soloist-id", None),
                call("PUT", "/v1/me/player/play?device_id=speaker", None),
                call("PUT", "/v1/me/player/play?device_id=spotifast-active", None),
            ]
        );
    }

    #[test]
    fn queue_with_recovery_transfers_to_inactive_soloist_without_play() {
        let mut api = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );

        let result = queue_with_recovery(&mut api, "spotify:track:track-1", "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            api.calls,
            vec![
                call(
                    "POST",
                    "/v1/me/player/queue?uri=spotify%3Atrack%3Atrack-1",
                    None
                ),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call(
                    "POST",
                    "/v1/me/player/queue?uri=spotify%3Atrack%3Atrack-1&device_id=soloist-id",
                    None
                ),
            ]
        );
    }

    #[test]
    fn pause_with_recovery_transfers_to_inactive_soloist_without_play() {
        let mut api = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );

        let result = pause_with_recovery(&mut api, "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            api.calls,
            vec![
                call("PUT", "/v1/me/player/pause", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call("PUT", "/v1/me/player/pause?device_id=soloist-id", None),
            ]
        );
    }

    #[test]
    fn skip_with_recovery_transfers_to_inactive_soloist_without_play() {
        let mut api = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );

        let result = next_track_with_recovery(&mut api, "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            api.calls,
            vec![
                call("POST", "/v1/me/player/next", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call("POST", "/v1/me/player/next?device_id=soloist-id", None),
            ]
        );
    }

    #[test]
    fn seek_with_recovery_direct_and_recovers_from_restriction_violated() {
        let mut direct = FakePlaybackApi::new(vec![], [ok(204)]);
        let result = seek_with_recovery(&mut direct, 0, "").unwrap();
        assert_eq!(result, PlaybackResult::default());
        assert_eq!(
            direct.calls,
            vec![call("PUT", "/v1/me/player/seek?position_ms=0", None)]
        );

        let mut recovered = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );
        let result = seek_with_recovery(&mut recovered, 0, "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            recovered.calls,
            vec![
                call("PUT", "/v1/me/player/seek?position_ms=0", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call(
                    "PUT",
                    "/v1/me/player/seek?position_ms=0&device_id=soloist-id",
                    None
                ),
            ]
        );
    }

    #[test]
    fn repeat_with_recovery_normalizes_states_and_recovers() {
        let mut direct = FakePlaybackApi::new(vec![], [ok(204)]);
        let result = repeat_with_recovery(&mut direct, "context", "").unwrap();
        assert_eq!(result, PlaybackResult::default());
        assert_eq!(
            direct.calls,
            vec![call("PUT", "/v1/me/player/repeat?state=context", None)]
        );

        let mut unknown = FakePlaybackApi::new(vec![], [ok(204)]);
        repeat_with_recovery(&mut unknown, "bogus", "").unwrap();
        assert_eq!(
            unknown.calls,
            vec![call("PUT", "/v1/me/player/repeat?state=off", None)]
        );

        let mut recovered = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );
        let result = repeat_with_recovery(&mut recovered, "track", "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            recovered.calls,
            vec![
                call("PUT", "/v1/me/player/repeat?state=track", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call(
                    "PUT",
                    "/v1/me/player/repeat?state=track&device_id=soloist-id",
                    None
                ),
            ]
        );
    }

    #[test]
    fn shuffle_with_recovery_sends_boolean_state_and_recovers() {
        let mut direct = FakePlaybackApi::new(vec![], [ok(204)]);
        let result = shuffle_with_recovery(&mut direct, true, "").unwrap();
        assert_eq!(result, PlaybackResult::default());
        assert_eq!(
            direct.calls,
            vec![call("PUT", "/v1/me/player/shuffle?state=true", None)]
        );

        let mut off = FakePlaybackApi::new(vec![], [ok(204)]);
        shuffle_with_recovery(&mut off, false, "").unwrap();
        assert_eq!(
            off.calls,
            vec![call("PUT", "/v1/me/player/shuffle?state=false", None)]
        );

        let mut recovered = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );
        let result = shuffle_with_recovery(&mut recovered, true, "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            recovered.calls,
            vec![
                call("PUT", "/v1/me/player/shuffle?state=true", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call(
                    "PUT",
                    "/v1/me/player/shuffle?state=true&device_id=soloist-id",
                    None
                ),
            ]
        );
    }

    #[test]
    fn volume_with_recovery_clamps_and_recovers_from_restriction_violated() {
        let mut direct = FakePlaybackApi::new(vec![], [ok(204)]);
        let result = volume_with_recovery(&mut direct, 140, "").unwrap();
        assert_eq!(result, PlaybackResult::default());
        assert_eq!(
            direct.calls,
            vec![call("PUT", "/v1/me/player/volume?volume_percent=100", None)]
        );

        let mut recovered = FakePlaybackApi::new(
            vec![spotifast_active(), soloist_inactive()],
            [Err(restriction_violated()), ok(204), ok(204)],
        );
        let result = volume_with_recovery(&mut recovered, 45, "").unwrap();
        assert_eq!(
            result,
            PlaybackResult {
                device_name: Some("Spotifast Soloist (58c712a3)".to_string()),
                recovered: true,
            }
        );
        assert_eq!(
            recovered.calls,
            vec![
                call("PUT", "/v1/me/player/volume?volume_percent=45", None),
                call("GET", "/v1/me/player/devices", None),
                call(
                    "PUT",
                    "/v1/me/player",
                    Some(json!({ "device_ids": ["soloist-id"], "play": false }))
                ),
                call(
                    "PUT",
                    "/v1/me/player/volume?volume_percent=45&device_id=soloist-id",
                    None
                ),
            ]
        );
    }
}
