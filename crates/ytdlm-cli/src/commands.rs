use std::{
    error::Error,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, stdout};
use ytdlm_rs::{
    AudioFormat, AudioProgress, ClientConfig, SearchResult, SpeedMode, StreamOptions, TrackInfo,
    YtdlmClient, YtdlmError, normalize_speed, parse_speed_checked, sanitize_filename,
};

use crate::args::{AuthCommand, Cli, Commands, SpeedModeArg};

pub type CliResult<T = ExitCode> = Result<T, Box<dyn Error + Send + Sync>>;

pub async fn run(cli: Cli) -> CliResult {
    if cli.show_version {
        println!("ytdlm {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    let options = stream_options(&cli)?;
    let mut config = ClientConfig::default();
    config.default_itag = options.format.itag().unwrap_or(0);
    config.default_speed = options.speed.unwrap_or(1.0);
    config.force_guest = cli.guest && !cli.no_guest;
    let client = YtdlmClient::from_config(config)?;

    match &cli.command {
        Some(Commands::Stream { target }) => run_stream(&client, target, &cli, options).await,
        Some(Commands::Download { target }) => run_download(&client, target, &cli, options).await,
        Some(Commands::Info { target }) => run_info(&client, target, options).await,
        Some(Commands::Search { query }) => {
            let query = query.join(" ");
            run_search(&client, &query, &cli).await
        }
        Some(Commands::Serve) => {
            let mut config = ytdlm_rs::ServerConfig::default();
            config.host.clone_from(&cli.host);
            config.port = cli.port;
            let server = ytdlm_rs::start_server(client.clone(), config).await?;
            if !cli.quiet {
                eprintln!("Listening on http://{}", server.local_addr());
            }
            let quiet = cli.quiet;
            let warmup = tokio::spawn(async move {
                let prewarmed = matches!(
                    tokio::time::timeout(Duration::from_secs(3), client.prewarm()).await,
                    Ok(Ok(()))
                );
                if !prewarmed && !quiet {
                    eprintln!("Audio engine warmup skipped; the first request may initialize it.");
                }
            });
            tokio::signal::ctrl_c().await?;
            warmup.abort();
            server.shutdown().await?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Commands::Auth { command }) => {
            run_auth(&client, command.unwrap_or(AuthCommand::Status)).await
        }
        None => match cli.target.as_deref() {
            Some(target) if cli.json => run_info(&client, target, options).await,
            Some(target) if cli.output.as_deref() == Some("-") => {
                run_stream(&client, target, &cli, options).await
            }
            Some(target) => run_download(&client, target, &cli, options).await,
            None => Err(cli_error("provide a target or a command")),
        },
    }
}

pub fn stream_options(cli: &Cli) -> CliResult<StreamOptions> {
    let format = match cli.format.to_ascii_lowercase().as_str() {
        "251" => AudioFormat::Itag251,
        "250" => AudioFormat::Itag250,
        "249" => AudioFormat::Itag249,
        "774" => AudioFormat::Itag774,
        "bestaudio" | "auto" => AudioFormat::BestAudio,
        _ => return Err(cli_error("format must be 249, 250, 251, 774, or bestaudio")),
    };
    let speed = parse_speed_checked(&cli.speed)?;
    let speed_mode = match cli.speed_mode {
        SpeedModeArg::Auto => SpeedMode::Auto,
        SpeedModeArg::Ffmpeg => SpeedMode::Ffmpeg,
        SpeedModeArg::Container => SpeedMode::Container,
    };
    Ok(StreamOptions {
        format,
        guest: cli.guest && !cli.no_guest,
        strict_hq: cli.strict_hq,
        start_time_ms: cli.start,
        speed: Some(normalize_speed(speed)),
        preserve_pitch: !cli.tape,
        speed_mode,
        loop_track: cli.loop_track,
        ffmpeg_path: cli.ffmpeg_path.clone(),
        ..StreamOptions::default()
    })
}

async fn run_stream(
    client: &YtdlmClient,
    target: &str,
    cli: &Cli,
    options: StreamOptions,
) -> CliResult {
    let mut audio = client
        .stream_audio_with_progress(target, options, progress_callback(!cli.quiet))
        .await?;
    if !cli.quiet {
        eprintln!("Streaming {} — {}", audio.info.title, audio.info.author);
    }
    match cli.output.as_deref() {
        None | Some("-") => {
            let mut output = stdout();
            while let Some(item) = audio.next().await {
                let bytes = item?;
                if let Err(error) = output.write_all(&bytes).await {
                    if error.kind() == ErrorKind::BrokenPipe {
                        return Ok(ExitCode::SUCCESS);
                    }
                    return Err(error.into());
                }
            }
            output.flush().await?;
        }
        Some(path) => {
            let path = Path::new(path);
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mut output = tokio::fs::File::create(path).await?;
            while let Some(item) = audio.next().await {
                output.write_all(&item?).await?;
            }
            output.flush().await?;
        }
    }
    if !cli.quiet {
        eprintln!();
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_download(
    client: &YtdlmClient,
    target: &str,
    cli: &Cli,
    options: StreamOptions,
) -> CliResult {
    let output = cli.output.as_deref().map(PathBuf::from);
    if output.as_deref().is_some_and(|path| path == Path::new("-")) {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("download.webm");
        let info = client
            .download_audio_with_progress(target, &path, options, progress_callback(!cli.quiet))
            .await?;
        let mut source = tokio::fs::File::open(&info.path).await?;
        let mut destination = stdout();
        if let Err(error) = tokio::io::copy(&mut source, &mut destination).await {
            if error.kind() == ErrorKind::BrokenPipe {
                return Ok(ExitCode::SUCCESS);
            }
            return Err(error.into());
        }
        destination.flush().await?;
        if !cli.quiet {
            eprintln!(
                "\nSaved {} clusters ({} bytes) to stdout",
                info.cluster_count, info.bytes_written
            );
        }
        return Ok(ExitCode::SUCCESS);
    }
    let info = match output {
        Some(path)
            if path.to_string_lossy().ends_with('/')
                || path.to_string_lossy().ends_with('\\')
                || path.is_dir() =>
        {
            client
                .download_audio_default_with_progress(
                    target,
                    &path,
                    options,
                    progress_callback(!cli.quiet),
                )
                .await?
        }
        Some(path) if path.as_os_str() != "-" => {
            client
                .download_audio_with_progress(target, &path, options, progress_callback(!cli.quiet))
                .await?
        }
        Some(_) => unreachable!("stdout download was handled above"),
        None => {
            client
                .download_audio_default_with_progress(
                    target,
                    Path::new("."),
                    options,
                    progress_callback(!cli.quiet),
                )
                .await?
        }
    };
    if !cli.quiet {
        eprintln!();
        eprintln!(
            "Saved {} clusters ({} bytes) to {}",
            info.cluster_count,
            info.bytes_written,
            info.path.display()
        );
    }
    println!("{}", info.path.display());
    Ok(ExitCode::SUCCESS)
}

fn progress_callback(show: bool) -> impl Fn(AudioProgress) + Send + Sync + 'static {
    move |progress| {
        if show {
            eprint!(
                "\rProgress {:>3}% ({}/{} ms)",
                progress.percent, progress.buffered_ms, progress.duration_ms
            );
        }
    }
}

async fn run_info(client: &YtdlmClient, target: &str, options: StreamOptions) -> CliResult {
    let track = client.get_info_with_options(target, options).await?;
    println!("{}", serde_json::to_string_pretty(&info_json(&track))?);
    Ok(ExitCode::SUCCESS)
}

async fn run_search(client: &YtdlmClient, query: &str, cli: &Cli) -> CliResult {
    let results = client.search_videos(query, cli.limit.min(20)).await?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&search_json(&results))?);
    } else {
        for result in results {
            println!("{}\t{} — {}", result.video_id, result.title, result.author);
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_auth(client: &YtdlmClient, command: AuthCommand) -> CliResult {
    match command {
        AuthCommand::Login => {
            let device = client.innertube_client().request_device_code().await?;
            println!(
                "Open {} and enter code {}",
                device.verification_url, device.user_code
            );
            client
                .innertube_client()
                .poll_device_token(&device, Duration::from_secs(device.expires_in_sec))
                .await?;
            println!("TV authorization saved");
        }
        AuthCommand::Status => {
            let has_token = client
                .innertube_client()
                .get_valid_tv_access_token()
                .await?
                .is_some();
            println!(
                "{}",
                if has_token {
                    "authorized"
                } else {
                    "not authorized"
                }
            );
        }
        AuthCommand::Logout => {
            client.innertube_client().logout().await?;
            println!("TV authorization removed");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn info_json(track: &TrackInfo) -> Value {
    let extension = if matches!(track.itag, 139 | 140 | 141) {
        "m4a"
    } else {
        "opus"
    };
    let codec = if track.mime_type.to_ascii_lowercase().contains("opus") {
        "opus"
    } else if track.mime_type.to_ascii_lowercase().contains("aac") {
        "aac"
    } else {
        "unknown"
    };
    json!({
        "id": track.video_id,
        "videoId": track.video_id,
        "title": track.title,
        "uploader": track.author,
        "author": track.author,
        "duration": track.duration_sec,
        "durationMs": track.duration_ms,
        "effectiveDurationMs": track.effective_duration_ms,
        "webpage_url": track.url,
        "thumbnail": track.thumbnail,
        "format_id": track.itag.to_string(),
        "itag": track.itag,
        "mimeType": track.mime_type,
        "ext": extension,
        "acodec": codec,
        "abr": track.bitrate.saturating_add(500) / 1000,
        "asr": track.sample_rate,
        "audio_channels": track.channels,
        "isGuest": track.is_guest,
        "mode": track.mode,
        "speed": track.speed,
        "preservePitch": track.preserve_pitch,
        "atempoFilter": track.atempo_filter,
        "filename": if track.filename.is_empty() { sanitize_filename(&track.title, &track.author, track.itag) } else { track.filename.clone() },
    })
}

pub fn search_json(results: &[SearchResult]) -> Value {
    json!(results)
}

pub fn safe_cli_error(error: &YtdlmError) -> String {
    match error {
        YtdlmError::Input(_) => "invalid input".into(),
        YtdlmError::Network(_) => "network request failed".into(),
        YtdlmError::Authentication(_) => "authentication failed".into(),
        YtdlmError::Protocol(_) => "protocol response was invalid".into(),
        YtdlmError::Decipher(message) => format!("player decipher failed: {message}"),
        YtdlmError::Media(message) => format!("media processing failed: {message}"),
        YtdlmError::Filesystem(_) => "filesystem operation failed".into(),
        YtdlmError::Json(_) => "response data was invalid".into(),
        YtdlmError::Url(_) => "URL was invalid".into(),
        YtdlmError::Server(_) => "HTTP server failed".into(),
    }
}

fn cli_error(message: &'static str) -> Box<dyn Error + Send + Sync> {
    std::io::Error::new(ErrorKind::InvalidInput, message).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decipher_errors_include_safe_actionable_detail() {
        let error = YtdlmError::Decipher("player JavaScript request returned HTTP 404".into());

        assert_eq!(
            safe_cli_error(&error),
            "player decipher failed: player JavaScript request returned HTTP 404"
        );
    }

    #[test]
    fn media_errors_include_actionable_detail() {
        let error = YtdlmError::Media("WebM Cluster is truncated".into());

        assert_eq!(
            safe_cli_error(&error),
            "media processing failed: WebM Cluster is truncated"
        );
    }
}
