use url::Url;

use crate::{Result, YtdlmError};

const VIDEO_ID_LEN: usize = 11;

fn valid_video_id(value: &str) -> bool {
    value.len() == VIDEO_ID_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Extracts an ID from a YouTube video ID or supported YouTube URL.
pub fn extract_video_id(input: &str) -> Result<String> {
    let value = input.trim();
    if valid_video_id(value) {
        return Ok(value.to_owned());
    }
    if value.is_empty() {
        return Err(YtdlmError::Input("video URL or ID is empty".to_owned()));
    }

    let url_text = if value.starts_with("https://") || value.starts_with("http://") {
        value.to_owned()
    } else {
        format!("https://{value}")
    };
    let url = Url::parse(&url_text)
        .map_err(|_| YtdlmError::Input("video URL is malformed".to_owned()))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(YtdlmError::Input(
            "video URL must use HTTP or HTTPS".to_owned(),
        ));
    }

    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !is_youtube_host(&host) {
        return Err(YtdlmError::Input("URL host is not YouTube".to_owned()));
    }

    if let Some(id) = url
        .query_pairs()
        .find_map(|(key, value)| (key == "v" && valid_video_id(&value)).then(|| value.into_owned()))
    {
        return Ok(id);
    }

    let segments = url
        .path_segments()
        .map(|parts| parts.filter(|part| !part.is_empty()).collect::<Vec<_>>())
        .unwrap_or_default();
    let candidate = if host == "youtu.be" || host.ends_with(".youtu.be") {
        segments.first().copied()
    } else if segments
        .first()
        .is_some_and(|segment| matches!(*segment, "shorts" | "live" | "embed" | "v"))
    {
        segments.get(1).copied()
    } else {
        None
    };

    candidate
        .filter(|id| valid_video_id(id))
        .map(str::to_owned)
        .ok_or_else(|| YtdlmError::Input("URL does not contain a valid video ID".to_owned()))
}

fn is_youtube_host(host: &str) -> bool {
    ["youtube.com", "youtu.be", "youtube-nocookie.com"]
        .into_iter()
        .any(|domain| host == domain || host.ends_with(&format!(".{domain}")))
}

/// Creates a portable output filename from track metadata.
pub fn sanitize_filename(title: &str, author: &str, itag: u32) -> String {
    let title = if title.is_empty() {
        "Audio Track"
    } else {
        title
    };
    let title = strip_metadata_suffix(title.trim(), "youtube", true);
    let author = strip_metadata_suffix(author.trim(), "topic", false);
    let title = normalize_filename_text(&title);
    let author = normalize_filename_text(&author);

    let mut name = if !author.is_empty() && !title.to_lowercase().contains(&author.to_lowercase()) {
        format!("{author} - {title}")
    } else {
        title
    };

    let mut safe = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            safe.push('_');
        } else {
            safe.push(ch);
        }
    }
    name = collapse_whitespace(&safe);
    name = name
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-'))
        .to_owned();

    let extension = if matches!(itag, 140 | 141) {
        ".m4a"
    } else {
        ".opus"
    };
    let reserved_stem = name.split('.').next().unwrap_or_default();
    if is_windows_reserved_name(reserved_stem) {
        name.insert(0, '_');
    }
    if name.chars().count() > 150 {
        name = name.chars().take(150).collect();
        name = name
            .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-'))
            .to_owned();
    }
    if name.is_empty() {
        name.push_str("Audio Track");
    }

    let lower = name.to_ascii_lowercase();
    let lower_extension = extension.to_ascii_lowercase();
    if lower.ends_with(&lower_extension) {
        name.truncate(name.len().saturating_sub(extension.len()));
        name = name
            .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '_' | '-'))
            .to_owned();
    }
    if name.is_empty() {
        name.push_str("Audio Track");
    }
    format!("{name}{extension}")
}

fn strip_metadata_suffix(value: &str, marker: &str, allow_music: bool) -> String {
    let lowercase = value.to_ascii_lowercase();
    let mut marker_start = lowercase.len();
    if allow_music && lowercase.ends_with("music") {
        let before_music = lowercase[..lowercase.len() - "music".len()].trim_end();
        if before_music.ends_with(marker) {
            marker_start = before_music.len() - marker.len();
        }
    }
    if marker_start == lowercase.len() && lowercase.ends_with(marker) {
        marker_start = lowercase.len() - marker.len();
    }
    if marker_start == lowercase.len() {
        return value.to_owned();
    }

    let before_marker = value[..marker_start].trim_end();
    before_marker
        .strip_suffix('-')
        .map(str::trim_end)
        .unwrap_or(value)
        .to_owned()
}

fn normalize_filename_text(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    for ch in value.chars() {
        if is_invisible_or_control(ch) {
            continue;
        }
        if ch.is_whitespace() || is_unicode_space(ch) {
            normalized.push(' ');
        } else {
            normalized.push(ch);
        }
    }
    collapse_whitespace(&normalized)
}

fn collapse_whitespace(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut was_space = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !was_space {
                output.push(' ');
            }
            was_space = true;
        } else {
            output.push(ch);
            was_space = false;
        }
    }
    output
}

fn is_unicode_space(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00A0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000
    )
}

fn is_invisible_or_control(ch: char) -> bool {
    let code = ch as u32;
    ch.is_control()
        || matches!(code, 0x061C | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0xFEFF)
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].into_iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
            })
        })
}
