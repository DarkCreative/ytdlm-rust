use clap::Parser;
use ytdlm_cli::args::{Cli, Commands};
use ytdlm_cli::commands::stream_options;

#[test]
fn parses_all_documented_subcommands() {
    for args in [
        vec!["ytdlm", "stream", "abcdefghijk"],
        vec!["ytdlm", "download", "abcdefghijk"],
        vec!["ytdlm", "info", "abcdefghijk"],
        vec!["ytdlm", "search", "big", "buck", "bunny"],
        vec!["ytdlm", "serve", "--port", "9999"],
        vec!["ytdlm", "auth", "login"],
    ] {
        assert!(Cli::try_parse_from(args).is_ok());
    }
}

#[test]
fn serve_accepts_dns_hostnames() {
    for args in [
        vec!["ytdlm", "serve", "--host", "localhost", "--port", "9876"],
        vec!["ytdlm", "--host", "localhost", "--port", "9876", "serve"],
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(matches!(cli.command, Some(Commands::Serve)));
        assert_eq!(cli.host, "localhost");
        assert_eq!(cli.port, 9876);
    }
}

#[test]
fn defaults_plain_target_to_download_and_automatic_format() {
    let cli = Cli::try_parse_from(["ytdlm", "abcdefghijk"]).unwrap();
    assert!(cli.command.is_none());
    assert_eq!(cli.target.as_deref(), Some("abcdefghijk"));
    assert_eq!(cli.format, "bestaudio");
}

#[test]
fn parses_common_yt_dlp_aliases() {
    let cli = Cli::try_parse_from([
        "ytdlm",
        "stream",
        "abcdefghijk",
        "-f",
        "774",
        "-o",
        "song.webm",
        "-q",
        "-j",
        "-n",
        "3",
    ])
    .unwrap();
    assert!(matches!(cli.command, Some(Commands::Stream { .. })));
    assert_eq!(cli.format, "774");
    assert_eq!(cli.output.as_deref(), Some("song.webm"));
    assert!(cli.quiet);
    assert!(cli.json);
    assert_eq!(cli.limit, 3);
}

#[test]
fn rejects_invalid_speed_before_network_access() {
    let cli = Cli::try_parse_from(["ytdlm", "stream", "abcdefghijk", "--speed", "fast"]).unwrap();
    assert!(stream_options(&cli).is_err());
}
