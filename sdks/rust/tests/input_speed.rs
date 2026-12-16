use ytdlm_rs::{
    AudioFormat, StreamOptions, build_atempo_filter, build_speed_filter, extract_video_id,
    normalize_speed, parse_speed, parse_speed_checked, sanitize_filename,
};

const VIDEO_ID: &str = "aqz-KE-bpKQ";

#[test]
fn extracts_supported_youtube_id_forms() {
    for input in [
        VIDEO_ID,
        "https://www.youtube.com/watch?v=aqz-KE-bpKQ&t=12",
        "https://youtu.be/aqz-KE-bpKQ?t=12",
        "https://youtube.com/shorts/aqz-KE-bpKQ",
        "https://m.youtube.com/live/aqz-KE-bpKQ",
        "https://www.youtube.com/embed/aqz-KE-bpKQ",
    ] {
        assert_eq!(
            extract_video_id(input).expect("valid YouTube form"),
            VIDEO_ID
        );
    }
}

#[test]
fn rejects_untrusted_hosts_and_bad_ids() {
    assert!(extract_video_id("https://evil.example/watch?v=aqz-KE-bpKQ").is_err());
    assert!(extract_video_id("https://youtube.com.evil.example/watch?v=aqz-KE-bpKQ").is_err());
    assert!(extract_video_id("too-short").is_err());
}

#[test]
fn sanitizes_file_names_and_windows_reserved_names() {
    let name = sanitize_filename("../CON: song?", "Artist", 251);
    assert!(!name.contains('/') && !name.contains('\\'));
    assert!(name.ends_with(".opus"));

    let reserved = sanitize_filename("CON", "", 251);
    assert!(reserved.to_ascii_uppercase().starts_with("_CON."));
}

#[test]
fn matches_javascript_filename_suffix_and_extension_rules() {
    assert_eq!(
        sanitize_filename("Song-YouTubeMusic", "Artist-Topic", 251),
        "Artist - Song.opus"
    );
    assert_eq!(sanitize_filename("Song.m4a", "", 251), "Song.m4a.opus");
    assert_eq!(sanitize_filename("Song.opus", "", 140), "Song.opus.m4a");
    assert_eq!(
        sanitize_filename("", "Artist", 251),
        "Artist - Audio Track.opus"
    );
}

#[test]
fn truncates_unicode_filenames_by_character_count() {
    let name = sanitize_filename(&"é".repeat(151), "", 251);
    let stem = name.strip_suffix(".opus").expect("Opus extension");
    assert_eq!(stem.chars().count(), 150);
}

#[test]
fn parses_comma_decimal_speed_and_keeps_compatibility_helper() {
    assert_eq!(parse_speed_checked("0,85").expect("valid speed"), 0.85);
    assert_eq!(parse_speed("0,85"), 0.85);
    assert!(parse_speed_checked("fast").is_err());
}

#[test]
fn normalizes_speed_bounds_to_two_places() {
    assert_eq!(normalize_speed(0.104), 0.10);
    assert_eq!(normalize_speed(4.2), 4.0);
    assert_eq!(normalize_speed(f64::NAN), 1.0);
}

#[test]
fn builds_speed_filter_for_pitch_modes() {
    assert_eq!(build_atempo_filter(1.25), "atempo=1.25");
    assert_eq!(
        build_speed_filter(1.5, false),
        "asetrate=72000,aresample=48000"
    );
    assert!(build_speed_filter(0.1, true).starts_with("atempo=0.5,"));
}

#[test]
fn stream_options_defer_format_selection_to_the_client() {
    let options = StreamOptions::default();
    assert_eq!(options.format, AudioFormat::ClientDefault);
    assert!(!options.guest);
    assert_eq!(options.start_time_ms, 0);
    assert_eq!(options.speed, None);
}
