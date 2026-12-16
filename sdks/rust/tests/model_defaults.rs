use secrecy::SecretString;
use ytdlm_rs::{AudioFormat, ClientConfig, SearchResult, StreamOptions, TrackInfo};

#[test]
fn client_config_defaults_to_automatic_format_speed_one_and_bounded_buffer() {
    let config = ClientConfig::default();

    assert_eq!(config.default_itag, 0);
    assert_eq!(config.default_audio_format(), AudioFormat::BestAudio);
    assert_eq!(config.default_speed, 1.0);
    assert!(!config.force_guest);
    assert!(config.stream_buffer_bytes > 0);
    assert!(config.stream_buffer_bytes <= 1024 * 1024);
}

#[test]
fn client_config_maps_supported_default_itags_to_typed_formats() {
    for (itag, expected) in [
        (249, AudioFormat::Itag249),
        (250, AudioFormat::Itag250),
        (251, AudioFormat::Itag251),
        (774, AudioFormat::Itag774),
    ] {
        let config = ClientConfig {
            default_itag: itag,
            ..ClientConfig::default()
        };
        assert_eq!(config.default_audio_format(), expected);
    }
}

#[test]
fn legacy_audio_itags_and_per_call_overrides_are_available() {
    let options = StreamOptions::default();

    assert_eq!(options.format, AudioFormat::ClientDefault);
    assert!(!options.guest);
    assert_eq!(AudioFormat::Itag249.itag(), Some(249));
    assert_eq!(AudioFormat::Itag250.itag(), Some(250));
    assert!(options.access_token.is_none());
    assert!(options.ffmpeg_path.is_none());
}

#[test]
fn stream_url_preserves_automatic_format_selection() {
    let client = ytdlm_rs::YtdlmClient::from_config(ClientConfig::default()).unwrap();
    let url = client.get_stream_url_with_options("abcdefghijk", &StreamOptions::default());

    assert!(url.contains("format=bestaudio"));
    assert!(!url.contains("itag=251"));
}

#[test]
fn convenience_stream_url_uses_automatic_format_by_default() {
    let client = ytdlm_rs::YtdlmClient::default();
    let url = client.get_stream_url("abcdefghijk", 0);

    assert!(url.contains("format=bestaudio"));
    assert!(!url.contains("itag=251"));
}

#[test]
fn convenience_stream_url_keeps_an_explicit_configured_itag() {
    let client = ytdlm_rs::YtdlmClient::from_config(ClientConfig {
        default_itag: 774,
        ..ClientConfig::default()
    })
    .unwrap();
    let url = client.get_stream_url("abcdefghijk", 0);

    assert!(url.contains("itag=774"));
}

#[test]
fn search_result_serializes_its_canonical_watch_url() {
    let result = SearchResult {
        video_id: "abcdefghijk".into(),
        url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
        title: "Song".into(),
        author: "Artist".into(),
        duration_text: Some("0:12".into()),
        duration_sec: 12,
        thumbnail: None,
        description: None,
    };

    let value = serde_json::to_value(result).unwrap();
    assert_eq!(value["url"], "https://www.youtube.com/watch?v=abcdefghijk");
}

#[test]
fn secret_debug_output_is_redacted() {
    let config = ClientConfig {
        tv_access_token: Some(SecretString::new("private-tv-token".to_owned().into())),
        ..ClientConfig::default()
    };

    assert!(!format!("{config:?}").contains("private-tv-token"));
}

#[test]
fn track_info_serializes_the_full_legacy_metadata_shape() {
    let track = TrackInfo {
        video_id: "abcdefghijk".into(),
        url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
        title: "Song".into(),
        author: "Artist".into(),
        duration_sec: 12,
        duration_ms: 12_000,
        effective_duration_ms: 8_000,
        itag: 251,
        mime_type: "audio/webm; codecs=opus".into(),
        bitrate: 135_000,
        sample_rate: 48_000,
        channels: 2,
        is_guest: true,
        mode: "TV_GUEST_SABR_251".into(),
        speed: 1.5,
        preserve_pitch: false,
        atempo_filter: "asetrate=72000,aresample=48000".into(),
        filename: "Artist - Song.opus".into(),
        thumbnail: Some("https://example.test/thumb.jpg".into()),
    };
    let value = serde_json::to_value(track).unwrap();
    assert_eq!(value["url"], "https://www.youtube.com/watch?v=abcdefghijk");
    assert_eq!(value["durationSec"], 12);
    assert_eq!(value["mimeType"], "audio/webm; codecs=opus");
    assert_eq!(value["bitrate"], 135_000);
    assert_eq!(value["sampleRate"], 48_000);
    assert_eq!(value["channels"], 2);
    assert_eq!(value["preservePitch"], false);
    assert_eq!(value["atempoFilter"], "asetrate=72000,aresample=48000");
    assert_eq!(value["filename"], "Artist - Song.opus");
}

#[test]
fn track_info_deserializes_older_rust_json_with_metadata_defaults() {
    let track: TrackInfo = serde_json::from_value(serde_json::json!({
        "videoId":"abcdefghijk",
        "title":"Song",
        "author":"Artist",
        "durationMs":12000,
        "effectiveDurationMs":12000,
        "itag":251,
        "isGuest":true,
        "mode":"TV_GUEST_SABR_251"
    }))
    .unwrap();
    assert_eq!(track.url, "");
    assert_eq!(track.duration_sec, 0);
    assert_eq!(track.bitrate, 0);
    assert!(track.preserve_pitch);
    assert_eq!(track.speed, 1.0);
}
