use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use bytes::Bytes;
use futures_util::StreamExt;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{AudioStream, Result, YtdlmError, build_speed_filter, normalize_speed};

const FFMPEG_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const FFMPEG_FILE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const IO_CHUNK_BYTES: usize = 64 * 1024;
static FFMPEG_VALIDATION_CACHE: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();

/// Finds and validates FFmpeg, returning `None` when it is not installed.
pub async fn resolve_ffmpeg(custom_path: Option<&Path>) -> Result<Option<PathBuf>> {
    let configured = custom_path.map(Path::to_path_buf).or_else(|| {
        std::env::var_os("YTDLM_FFMPEG")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("FFMPEG_PATH").filter(|value| !value.is_empty()))
            .map(PathBuf::from)
    });
    let Some(candidate) = configured.or_else(find_ffmpeg_on_path) else {
        return Ok(None);
    };
    validate_executable_path(&candidate)?;
    let cache = FFMPEG_VALIDATION_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(valid) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&candidate)
        .copied()
    {
        return Ok(valid.then_some(candidate));
    }
    let mut command = Command::new(&candidate);
    command
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        YtdlmError::Media(format!("could not start FFmpeg executable: {error}"))
    })?;
    let status = timeout(FFMPEG_CHECK_TIMEOUT, child.wait())
        .await
        .map_err(|_| YtdlmError::Media("FFmpeg version check timed out".into()))??;
    let valid = status.success();
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(candidate.clone(), valid);
    Ok(valid.then_some(candidate))
}

/// Transcodes a live audio stream through FFmpeg without a shell or full-stream buffering.
pub async fn transcode_stream(
    input: AudioStream,
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
) -> Result<AudioStream> {
    transcode_stream_with_capacity(input, speed, preserve_pitch, ffmpeg, 512 * 1024).await
}

pub(crate) async fn transcode_stream_with_capacity(
    input: AudioStream,
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
    buffer_bytes: usize,
) -> Result<AudioStream> {
    validate_executable_path(ffmpeg)?;
    let speed = normalize_speed(speed);
    let mut info = input.info.clone();
    let itag = info.itag;
    let filter = build_speed_filter(speed, preserve_pitch);
    info.speed = speed;
    info.preserve_pitch = preserve_pitch;
    info.effective_duration_ms = (info.duration_ms as f64 / speed).round() as u64;
    info.atempo_filter.clone_from(&filter);
    let signals = input.signal_receivers();
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-vn",
            "-af",
            &filter,
            "-c:a",
            "libopus",
            "-b:a",
            opus_bitrate(itag),
            "-vbr",
            "on",
            "-application",
            "audio",
            "-f",
            "webm",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| YtdlmError::Media(format!("could not start FFmpeg: {error}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| YtdlmError::Media("FFmpeg stdin was unavailable".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| YtdlmError::Media("FFmpeg stdout was unavailable".into()))?;
    let (sender, receiver) =
        mpsc::channel::<Result<Bytes>>(buffer_bytes.div_ceil(IO_CHUNK_BYTES).clamp(1, 32));
    let error_sender = sender.clone();
    let (cancel, _cancel_receiver) = oneshot::channel();
    let worker = tokio::spawn(async move {
        let mut input = Box::pin(input);
        let mut stdin = stdin;
        let mut stdout = stdout;
        let write_input = async {
            while let Some(item) = input.next().await {
                let bytes =
                    item.map_err(|_| std::io::Error::other("upstream audio stream failed"))?;
                stdin.write_all(&bytes).await?;
            }
            stdin.shutdown().await
        };
        let read_output = async {
            let mut buffer = vec![0; IO_CHUNK_BYTES];
            loop {
                let count = stdout.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<(), std::io::Error>(());
                }
                sender
                    .send(Ok(Bytes::copy_from_slice(&buffer[..count])))
                    .await
                    .map_err(|_| std::io::Error::other("transcode consumer closed"))?;
            }
        };
        if let Err(error) = tokio::try_join!(write_input, read_output) {
            let _ = child.kill().await;
            let _ = error_sender
                .send(Err(YtdlmError::Media(format!(
                    "FFmpeg stream I/O failed: {error}"
                ))))
                .await;
            return;
        }
        match child.wait().await {
            Ok(status) if status.success() => {}
            Ok(_) => {
                let _ = error_sender
                    .send(Err(YtdlmError::Media("FFmpeg exited with an error".into())))
                    .await;
            }
            Err(_) => {
                let _ = error_sender
                    .send(Err(YtdlmError::Media("could not wait for FFmpeg".into())))
                    .await;
            }
        }
    });
    Ok(AudioStream::from_parts(
        info, receiver, cancel, worker, signals,
    ))
}

/// Transcodes a seekable WebM audio file through a temporary output file.
pub async fn transcode_file(
    input: &Path,
    output: &Path,
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
) -> Result<()> {
    transcode_file_with_itag(input, output, speed, preserve_pitch, ffmpeg, 0).await
}

pub(crate) async fn transcode_file_with_itag(
    input: &Path,
    output: &Path,
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
    itag: u32,
) -> Result<()> {
    validate_executable_path(ffmpeg)?;
    if !input.is_file() {
        return Err(YtdlmError::Input(
            "transcode input file does not exist".into(),
        ));
    }
    if tokio::fs::try_exists(output).await.unwrap_or(false) {
        return Err(YtdlmError::Input(
            "transcode output file already exists".into(),
        ));
    }
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    let temporary = tempfile::NamedTempFile::new_in(parent)?;
    let temporary_path = temporary.into_temp_path();
    let filter = build_speed_filter(normalize_speed(speed), preserve_pitch);
    let mut command = Command::new(ffmpeg);
    command
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args([
            "-vn",
            "-af",
            &filter,
            "-c:a",
            "libopus",
            "-b:a",
            opus_bitrate(itag),
            "-vbr",
            "on",
            "-application",
            "audio",
            "-f",
            "webm",
        ])
        .arg(&temporary_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| YtdlmError::Media(format!("could not start FFmpeg: {error}")))?;
    let status = timeout(FFMPEG_FILE_TIMEOUT, child.wait())
        .await
        .map_err(|_| YtdlmError::Media("FFmpeg file transcode timed out".into()))??;
    if !status.success() {
        return Err(YtdlmError::Media("FFmpeg file transcode failed".into()));
    }
    temporary_path
        .persist_noclobber(output)
        .map_err(|error| YtdlmError::Filesystem(error.error))?;
    Ok(())
}

/// Transcodes an in-memory WebM buffer and returns the resulting WebM bytes.
pub async fn transcode_buffer(
    input: &[u8],
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
) -> Result<Bytes> {
    transcode_buffer_with_itag(input, speed, preserve_pitch, ffmpeg, 0).await
}

pub async fn transcode_buffer_with_itag(
    input: &[u8],
    speed: f64,
    preserve_pitch: bool,
    ffmpeg: &Path,
    itag: u32,
) -> Result<Bytes> {
    validate_executable_path(ffmpeg)?;
    let filter = build_speed_filter(normalize_speed(speed), preserve_pitch);
    let mut child = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-vn",
            "-af",
            &filter,
            "-c:a",
            "libopus",
            "-b:a",
            opus_bitrate(itag),
            "-vbr",
            "on",
            "-application",
            "audio",
            "-f",
            "webm",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| YtdlmError::Media(format!("could not start FFmpeg: {error}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| YtdlmError::Media("FFmpeg stdin was unavailable".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| YtdlmError::Media("FFmpeg stdout was unavailable".into()))?;
    let io = async {
        let write_input = async {
            stdin.write_all(input).await?;
            stdin.shutdown().await
        };
        let read_output = async {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).await?;
            Ok::<_, std::io::Error>(output)
        };
        tokio::try_join!(write_input, read_output)
    };
    let (_, output) = timeout(FFMPEG_FILE_TIMEOUT, io)
        .await
        .map_err(|_| YtdlmError::Media("FFmpeg buffer transcode timed out".into()))?
        .map_err(|error| YtdlmError::Media(format!("FFmpeg buffer I/O failed: {error}")))?;
    let status = timeout(FFMPEG_FILE_TIMEOUT, child.wait())
        .await
        .map_err(|_| YtdlmError::Media("FFmpeg buffer transcode timed out".into()))??;
    if !status.success() {
        return Err(YtdlmError::Media("FFmpeg exited with an error".into()));
    }
    Ok(Bytes::from(output))
}

const fn opus_bitrate(itag: u32) -> &'static str {
    if itag == 774 { "256k" } else { "160k" }
}

pub(crate) fn should_transcode(speed: f64, mode: crate::SpeedMode, ffmpeg_found: bool) -> bool {
    normalize_speed(speed) != 1.0
        && match mode {
            crate::SpeedMode::Auto => ffmpeg_found,
            crate::SpeedMode::Ffmpeg => true,
            crate::SpeedMode::Container => false,
        }
}

fn validate_executable_path(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    if text.is_empty()
        || text.chars().any(|character| {
            matches!(
                character,
                ';' | '&' | '|' | '>' | '<' | '$' | '`' | '\n' | '\r'
            )
        })
    {
        return Err(YtdlmError::Input(
            "FFmpeg path contains unsupported characters".into(),
        ));
    }
    Ok(())
}

fn find_ffmpeg_on_path() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shell_metacharacters_in_ffmpeg_path() {
        assert!(validate_executable_path(Path::new("C:/safe/ffmpeg.exe")).is_ok());
        assert!(validate_executable_path(Path::new("C:/unsafe & run/ffmpeg.exe")).is_err());
    }

    #[test]
    fn uses_pitch_preserving_and_tape_filters() {
        assert_eq!(build_speed_filter(1.5, true), "atempo=1.5");
        assert_eq!(
            build_speed_filter(1.5, false),
            "asetrate=72000,aresample=48000"
        );
    }

    #[tokio::test]
    async fn buffer_transcode_rejects_unsafe_executable_paths() {
        let result = transcode_buffer(
            b"fixture webm",
            1.5,
            true,
            Path::new("C:/unsafe & run/ffmpeg.exe"),
        )
        .await;
        assert!(matches!(result, Err(YtdlmError::Input(_))));
    }

    #[test]
    fn container_speed_does_not_spawn_ffmpeg() {
        assert!(!should_transcode(1.5, crate::SpeedMode::Container, true));
        assert!(!should_transcode(1.5, crate::SpeedMode::Auto, false));
        assert!(should_transcode(1.5, crate::SpeedMode::Auto, true));
    }
}
