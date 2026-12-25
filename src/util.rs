pub fn percent_encode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(*byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

pub fn id_from_spotify_uri(uri: &str) -> Option<String> {
    let mut parts = uri.split(':').filter(|part| !part.is_empty());
    if parts.next()? != "spotify" {
        return None;
    }
    let id = parts.next_back()?;
    Some(id.to_string())
}

pub fn uri_to_web(uri: &str) -> Option<String> {
    let parts: Vec<&str> = uri.split(':').filter(|part| !part.is_empty()).collect();
    if parts.first().copied() != Some("spotify") {
        return None;
    }
    let (kind, id) = match parts.as_slice() {
        ["spotify", kind, id] if is_web_kind(kind) => (*kind, *id),
        ["spotify", "user", _user, "playlist", id] => ("playlist", *id),
        _ => return None,
    };
    Some(format!("https://open.spotify.com/{kind}/{id}"))
}

fn is_web_kind(kind: &str) -> bool {
    matches!(
        kind,
        "album" | "artist" | "playlist" | "track" | "episode" | "show" | "audiobook" | "chapter"
    )
}

pub fn format_duration(duration_ms: u64) -> String {
    let total_seconds = duration_ms / 1000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{:02}:{seconds:02}", total_seconds / 60)
    }
}

pub fn format_progress_bar(progress_ms: u64, duration_ms: u64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let ratio = if duration_ms == 0 {
        0.0
    } else {
        (progress_ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
    };
    let filled = ((ratio * width as f64).round() as usize).min(width);
    let mut bar = String::with_capacity(width * 3);
    for index in 0..width {
        bar.push(if index < filled { '█' } else { '░' });
    }
    bar
}

pub fn escape_markdown(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        match character {
            '\n' | '\r' => escaped.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '~' => {
                escaped.push('\\');
                escaped.push(character);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

pub fn join_artists(artists: &[String]) -> String {
    if artists.is_empty() {
        "Unknown Artist".to_string()
    } else {
        artists.join(", ")
    }
}

pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

pub fn is_spotifast_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("spotifast") || lower.contains("soloist")
}

pub fn device_icon_name(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "computer" => "computer",
        "smartphone" => "phone",
        "speaker" => "speaker",
        "tv" => "tv",
        "castvideo" | "castaudio" => "cast",
        "automobile" => "car",
        "gameconsole" => "game",
        _ => "devices",
    }
}

pub fn format_device_rail(device: &crate::model::Device) -> String {
    let kind = if device.kind.trim().is_empty() {
        "Connect device"
    } else {
        device.kind.as_str()
    };
    if is_spotifast_name(&device.name) {
        let lower = device.name.to_ascii_lowercase();
        if lower.contains("spotifast") && lower.contains("soloist") {
            device.name.clone()
        } else {
            format!("{} (Spotifast / Soloist)", device.name)
        }
    } else {
        format!("{} ({kind})", device.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encoding_uses_rfc3986_unreserved_characters() {
        assert_eq!(
            percent_encode("Daft Punk & ART - 1+1=2/3?"),
            "Daft%20Punk%20%26%20ART%20-%201%2B1%3D2%2F3%3F"
        );
        assert_eq!(
            percent_encode("spotify:track:abc_123-X"),
            "spotify%3Atrack%3Aabc_123-X"
        );
        assert_eq!(percent_encode("caf\u{e9}"), "caf%C3%A9");
    }

    #[test]
    fn duration_formatting_handles_minutes_and_hours() {
        assert_eq!(format_duration(0), "00:00");
        assert_eq!(format_duration(102_000), "01:42");
        assert_eq!(format_duration(234_000), "03:54");
        assert_eq!(format_duration(3_723_000), "1:02:03");
    }

    #[test]
    fn progress_bar_clamps_and_rounds() {
        assert_eq!(format_progress_bar(102_000, 234_000, 10), "████░░░░░░");
        assert_eq!(format_progress_bar(0, 200_000, 8), "░░░░░░░░");
        assert_eq!(format_progress_bar(500_000, 200_000, 4), "████");
        assert_eq!(format_progress_bar(100_000, 0, 4), "░░░░");
        assert_eq!(format_progress_bar(100_000, 200_000, 0), "");
    }

    #[test]
    fn spotify_uri_to_web_maps_objects() {
        assert_eq!(
            uri_to_web("spotify:album:abc").as_deref(),
            Some("https://open.spotify.com/album/abc")
        );
        assert_eq!(
            uri_to_web("spotify:user:runecall:playlist:xyz").as_deref(),
            Some("https://open.spotify.com/playlist/xyz")
        );
        assert_eq!(uri_to_web("spotify:local:a:b:c:1"), None);
        assert_eq!(
            id_from_spotify_uri("spotify:playlist:xyz").as_deref(),
            Some("xyz")
        );
    }

    #[test]
    fn markdown_escaping_neutralizes_formatting_and_html() {
        assert_eq!(
            escape_markdown("Hurry Up, We're Dreaming"),
            "Hurry Up, We're Dreaming"
        );
        assert_eq!(
            escape_markdown("*A* [link](https://example.com) <img src=x>"),
            "\\*A\\* \\[link\\](https://example.com) \\<img src=x\\>"
        );
        assert_eq!(escape_markdown("Line one\nLine two"), "Line one Line two");
    }

    #[test]
    fn counts_and_device_helpers_are_readable() {
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_count(42), "42");
        assert!(is_spotifast_name("Spotifast (Soloist)"));
        assert!(is_spotifast_name("Kitchen SOLOIST"));
        assert!(!is_spotifast_name("Living Room Speaker"));
    }
}
