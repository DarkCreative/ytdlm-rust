use ytdlm_cli::commands::{info_json, search_json};
use ytdlm_rs::{SearchResult, TrackInfo};

fn track() -> TrackInfo {
    TrackInfo {
        video_id: "abcdefghijk".into(),
        url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
        title: "Test Song".into(),
        author: "Example Artist".into(),
        duration_sec: 120,
        duration_ms: 120_000,
        effective_duration_ms: 80_000,
        itag: 774,
        is_guest: false,
        mode: "TV_PREMIUM_SABR_774".into(),
        mime_type: "audio/webm; codecs=opus".into(),
        bitrate: 256_000,
        sample_rate: 48_000,
        channels: 2,
        speed: 1.5,
        preserve_pitch: true,
        atempo_filter: "atempo=1.5".into(),
        filename: "Example Artist - Test Song.opus".into(),
        thumbnail: None,
    }
}

#[test]
fn info_json_contains_ytdlp_fields() {
    let value = info_json(&track());
    assert_eq!(value["id"], "abcdefghijk");
    assert_eq!(value["videoId"], "abcdefghijk");
    assert_eq!(value["uploader"], "Example Artist");
    assert_eq!(value["durationMs"], 120_000);
    assert_eq!(value["format_id"], "774");
    assert_eq!(value["abr"], 256);
    assert_eq!(value["filename"], "Example Artist - Test Song.opus");
}

#[test]
fn info_json_rounds_bitrate_like_the_javascript_cli() {
    let mut track = track();
    track.bitrate = 135_499;
    assert_eq!(info_json(&track)["abr"], 135);

    track.bitrate = 135_500;
    assert_eq!(info_json(&track)["abr"], 136);
}

#[test]
fn search_json_is_stable() {
    let result = SearchResult {
        video_id: "abcdefghijk".into(),
        url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
        title: "Test Song".into(),
        author: "Example Artist".into(),
        duration_text: Some("2:00".into()),
        duration_sec: 120,
        thumbnail: None,
        description: None,
    };
    let json = search_json(&[result]);
    assert_eq!(json[0]["videoId"], "abcdefghijk");
    assert_eq!(json[0]["durationSec"], 120);
}

#[test]
fn media_progress_is_not_part_of_stdout_formatters() {
    let json = info_json(&track()).to_string();
    assert!(!json.contains("progress"));
    assert!(!json.contains("bytes_written"));
}
