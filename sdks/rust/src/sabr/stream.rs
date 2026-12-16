use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::Stream;
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    AudioLoopEvent, AudioProgress, InnertubeClient, PlayerDecipher, Result, SabrContext,
    StreamOptions, TrackInfo, webm::WebmEvent,
};

use super::SabrSession;

const AUDIO_CHUNK_BYTES: usize = 64 * 1024;
const MAX_REFRESHES: usize = 5;

/// A bounded, cancellable stream of WebM/Opus bytes with resolved track metadata.
pub struct AudioStream {
    pub info: TrackInfo,
    receiver: mpsc::Receiver<Result<Bytes>>,
    signals: StreamSignalReceivers,
    cancel: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    callback_worker: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub(crate) struct StreamSignalReceivers {
    progress: watch::Receiver<Option<AudioProgress>>,
    loops: watch::Receiver<AudioLoopEvent>,
    loop_notifications: broadcast::Sender<AudioLoopEvent>,
}

impl AudioStream {
    pub(crate) fn from_parts(
        info: TrackInfo,
        receiver: mpsc::Receiver<Result<Bytes>>,
        cancel: oneshot::Sender<()>,
        worker: JoinHandle<()>,
        signals: StreamSignalReceivers,
    ) -> Self {
        Self {
            info,
            receiver,
            signals,
            cancel: Some(cancel),
            worker: Some(worker),
            callback_worker: None,
        }
    }

    /// Subscribes to coalesced per-cluster source progress updates.
    #[must_use]
    pub fn subscribe_progress(&self) -> watch::Receiver<Option<AudioProgress>> {
        self.signals.progress.clone()
    }

    /// Subscribes to loop completion state; slow receivers always retain the latest iteration.
    #[must_use]
    pub fn subscribe_loop_events(&self) -> watch::Receiver<AudioLoopEvent> {
        self.signals.loops.clone()
    }

    /// Subscribes to every completed loop as a notification stream.
    /// Slow receivers get a `Lagged` error instead of silent event coalescing.
    #[must_use]
    pub fn subscribe_loop_notifications(&self) -> broadcast::Receiver<AudioLoopEvent> {
        self.signals.loop_notifications.subscribe()
    }

    pub(crate) fn signal_receivers(&self) -> StreamSignalReceivers {
        self.signals.clone()
    }

    pub(crate) fn with_progress_callback<F>(&mut self, callback: F)
    where
        F: Fn(AudioProgress) + Send + Sync + 'static,
    {
        self.callback_worker = Some(spawn_progress_callback(self.subscribe_progress(), callback));
    }
}

impl std::fmt::Debug for AudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioStream")
            .field("info", &self.info)
            .field("queued_chunks", &self.receiver.len())
            .field("callback_worker", &self.callback_worker.is_some())
            .finish_non_exhaustive()
    }
}

impl Stream for AudioStream {
    type Item = Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
        if let Some(worker) = self.callback_worker.take() {
            worker.abort();
        }
    }
}

/// Inputs needed to resolve a fresh SABR URL after a session expires.
pub(crate) struct RefreshSpec {
    pub innertube: Arc<InnertubeClient>,
    pub target: String,
    pub http: reqwest::Client,
    pub decipher: PlayerDecipher,
    pub options: StreamOptions,
}

pub(crate) fn spawn_audio_stream(
    session: SabrSession,
    info: TrackInfo,
    stream_buffer_bytes: usize,
    refresh: Option<RefreshSpec>,
) -> AudioStream {
    let capacity = stream_buffer_bytes.div_ceil(AUDIO_CHUNK_BYTES).clamp(1, 32);
    let (sender, receiver) = mpsc::channel(capacity);
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let (progress_sender, progress_receiver) = watch::channel(None);
    let (loop_sender, loop_receiver) = watch::channel(AudioLoopEvent {
        iteration: 0,
        info: info.clone(),
    });
    let (loop_notifications, _) = broadcast::channel(32);
    let signals = StreamSignalReceivers {
        progress: progress_receiver,
        loops: loop_receiver,
        loop_notifications: loop_notifications.clone(),
    };
    let progress_info = info.clone();
    let worker = tokio::spawn(async move {
        let mut session = session;
        let mut refreshes = 0;
        let mut completed_loops = 0_u64;
        let mut emitted_bytes = 0_u64;
        let mut sent_init = false;
        let mut last_emitted_ms = refresh
            .as_ref()
            .and_then(|spec| spec.options.start_time_ms.checked_sub(1));

        loop {
            let next = tokio::select! {
                _ = &mut cancel_rx => break,
                result = session.next_events() => result,
            };
            match next {
                Ok(events) => {
                    for event in events {
                        let (bytes, cluster) = match event {
                            WebmEvent::Init(bytes) => {
                                if sent_init {
                                    continue;
                                }
                                sent_init = true;
                                (bytes, None)
                            }
                            WebmEvent::Cluster {
                                timecode_ms,
                                duration_ms,
                                bytes,
                            } => {
                                if last_emitted_ms.is_some_and(|last| timecode_ms <= last) {
                                    continue;
                                }
                                last_emitted_ms = Some(timecode_ms);
                                (bytes, Some((timecode_ms, duration_ms)))
                            }
                        };
                        emitted_bytes = emitted_bytes.saturating_add(bytes.len() as u64);
                        if !send_chunked(&sender, &mut cancel_rx, bytes).await {
                            return;
                        }
                        if let Some((timecode_ms, duration_ms)) = cluster {
                            publish_progress(
                                &progress_sender,
                                cluster_progress(
                                    &progress_info,
                                    timecode_ms,
                                    duration_ms,
                                    emitted_bytes,
                                ),
                            );
                        }
                    }
                    if session.is_finished() {
                        let Some(spec) = refresh.as_ref().filter(|spec| spec.options.loop_track)
                        else {
                            break;
                        };
                        match reopen_session(spec, 0).await {
                            Ok(new_session) => {
                                completed_loops = completed_loops.saturating_add(1);
                                publish_loop_event(
                                    &loop_sender,
                                    &loop_notifications,
                                    completed_loops,
                                    new_session.track_info().clone(),
                                );
                                session = new_session;
                                last_emitted_ms = None;
                            }
                            Err(error) => {
                                let _ = sender.send(Err(error)).await;
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    let Some(spec) = refresh.as_ref() else {
                        let _ = sender.send(Err(error)).await;
                        break;
                    };
                    if refreshes >= MAX_REFRESHES {
                        let _ = sender.send(Err(error)).await;
                        break;
                    }
                    refreshes += 1;
                    let start_time_ms = last_emitted_ms.unwrap_or(0).saturating_add(1);
                    let reopened = reopen_session(spec, start_time_ms);
                    match tokio::select! {
                        _ = &mut cancel_rx => break,
                        result = reopened => result,
                    } {
                        Ok(new_session) => session = new_session,
                        Err(reopen_error) => {
                            if refreshes >= MAX_REFRESHES {
                                let _ = sender.send(Err(reopen_error)).await;
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    AudioStream {
        info,
        receiver,
        signals,
        cancel: Some(cancel_tx),
        worker: Some(worker),
        callback_worker: None,
    }
}

pub(crate) fn cluster_progress(
    info: &TrackInfo,
    timecode_ms: u64,
    duration_ms: u64,
    bytes: u64,
) -> AudioProgress {
    let buffered_ms = timecode_ms
        .saturating_add(duration_ms)
        .min(info.duration_ms);
    let percent = if info.duration_ms == 0 {
        0
    } else {
        let duration = u128::from(info.duration_ms);
        let rounded = (u128::from(buffered_ms) * 100 + duration / 2) / duration;
        u8::try_from(rounded.min(100)).unwrap_or(100)
    };
    AudioProgress {
        buffered_ms,
        duration_ms: info.duration_ms,
        percent,
        bytes,
        itag: info.itag,
    }
}

fn publish_progress(sender: &watch::Sender<Option<AudioProgress>>, progress: AudioProgress) {
    sender.send_replace(Some(progress));
}

fn publish_loop_event(
    sender: &watch::Sender<AudioLoopEvent>,
    notifications: &broadcast::Sender<AudioLoopEvent>,
    iteration: u64,
    info: TrackInfo,
) {
    let event = AudioLoopEvent { iteration, info };
    let _ = notifications.send(event.clone());
    sender.send_replace(event);
}

pub(crate) fn spawn_progress_callback<F>(
    mut progress: watch::Receiver<Option<AudioProgress>>,
    callback: F,
) -> JoinHandle<()>
where
    F: Fn(AudioProgress) + Send + Sync + 'static,
{
    let callback = Arc::new(callback);
    tokio::spawn(async move {
        let initial = { progress.borrow_and_update().clone() };
        if let Some(value) = initial {
            let callback = Arc::clone(&callback);
            if tokio::task::spawn_blocking(move || callback(value))
                .await
                .is_err()
            {
                return;
            }
        }
        while progress.changed().await.is_ok() {
            let latest = { progress.borrow_and_update().clone() };
            let Some(value) = latest else {
                continue;
            };
            let callback = Arc::clone(&callback);
            if tokio::task::spawn_blocking(move || callback(value))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

async fn reopen_session(spec: &RefreshSpec, start_time_ms: u64) -> Result<SabrSession> {
    let mut options = spec.options.clone();
    options.start_time_ms = start_time_ms;
    let context = spec
        .innertube
        .resolve_context_for_media(&spec.target, &options)
        .await?;
    SabrSession::open_with_sabr_client(context, spec.http.clone(), spec.decipher.clone(), options)
        .await
}

async fn send_chunked(
    sender: &mpsc::Sender<Result<Bytes>>,
    cancel: &mut oneshot::Receiver<()>,
    bytes: Bytes,
) -> bool {
    let mut offset = 0;
    while offset < bytes.len() {
        let end = offset.saturating_add(AUDIO_CHUNK_BYTES).min(bytes.len());
        let chunk = bytes.slice(offset..end);
        let sent = tokio::select! {
            _ = &mut *cancel => return false,
            sent = sender.send(Ok(chunk)) => sent.is_ok(),
        };
        if !sent {
            return false;
        }
        offset = end;
    }
    true
}

/// Starts an audio worker after the initial TV player resolution has completed.
pub(crate) async fn open_audio_stream(
    context: SabrContext,
    client: reqwest::Client,
    decipher: PlayerDecipher,
    options: StreamOptions,
    stream_buffer_bytes: usize,
    refresh: Option<RefreshSpec>,
) -> Result<AudioStream> {
    let session = SabrSession::open_with_sabr_client(context, client, decipher, options).await?;
    let info = session.track_info().clone();
    Ok(spawn_audio_stream(
        session,
        info,
        stream_buffer_bytes,
        refresh,
    ))
}

#[allow(dead_code)]
fn _assert_send_sync<T: Send + Sync>() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> TrackInfo {
        TrackInfo {
            video_id: "abcdefghijk".into(),
            url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
            title: "Song".into(),
            author: "Artist".into(),
            duration_sec: 1,
            duration_ms: 1_000,
            effective_duration_ms: 1_000,
            itag: 251,
            mime_type: "audio/webm; codecs=opus".into(),
            bitrate: 135_000,
            sample_rate: 48_000,
            channels: 2,
            is_guest: true,
            mode: "TV_GUEST_SABR_251".into(),
            speed: 1.0,
            preserve_pitch: true,
            atempo_filter: "atempo=1.0".into(),
            filename: "Artist - Song.opus".into(),
            thumbnail: None,
        }
    }

    #[tokio::test]
    async fn output_channel_applies_backpressure_and_cancellation() {
        let (tx, mut rx) = mpsc::channel::<Result<Bytes>>(1);
        let (_cancel_tx, mut cancel_rx) = oneshot::channel();
        let data = Bytes::from(vec![7; AUDIO_CHUNK_BYTES * 2]);
        let worker = tokio::spawn(async move { send_chunked(&tx, &mut cancel_rx, data).await });
        tokio::task::yield_now().await;
        assert_eq!(rx.len(), 1);
        assert!(!worker.is_finished());
        assert_eq!(rx.recv().await.unwrap().unwrap().len(), AUDIO_CHUNK_BYTES);
        assert_eq!(rx.recv().await.unwrap().unwrap().len(), AUDIO_CHUNK_BYTES);
        assert!(worker.await.unwrap());

        let (tx, rx) = mpsc::channel::<Result<Bytes>>(1);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let worker = tokio::spawn(async move {
            send_chunked(
                &tx,
                &mut cancel_rx,
                Bytes::from(vec![8; AUDIO_CHUNK_BYTES * 2]),
            )
            .await
        });
        tokio::task::yield_now().await;
        drop(rx);
        let _ = cancel_tx.send(());
        assert!(!worker.await.unwrap());
    }

    #[test]
    fn progress_uses_cluster_end_time_and_counts_emitted_bytes() {
        let progress = cluster_progress(&sample_track(), 450, 250, 1_024);
        assert_eq!(progress.buffered_ms, 700);
        assert_eq!(progress.duration_ms, 1_000);
        assert_eq!(progress.percent, 70);
        assert_eq!(progress.bytes, 1_024);
        assert_eq!(progress.itag, 251);
        assert_eq!(cluster_progress(&sample_track(), 416, 250, 1).percent, 67);
    }

    #[tokio::test]
    async fn progress_watch_keeps_the_latest_value_without_backpressure() {
        let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(None);
        let first = AudioProgress {
            buffered_ms: 100,
            duration_ms: 1_000,
            percent: 10,
            bytes: 1_000,
            itag: 251,
        };
        let latest = AudioProgress {
            buffered_ms: 300,
            duration_ms: 1_000,
            percent: 30,
            bytes: 3_000,
            itag: 251,
        };
        publish_progress(&progress_tx, first);
        publish_progress(&progress_tx, latest.clone());
        progress_rx.changed().await.unwrap();
        assert_eq!(progress_rx.borrow().as_ref(), Some(&latest));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn progress_callback_receives_latest_value_when_attached_late() {
        let (progress_tx, progress_rx) = tokio::sync::watch::channel(None);
        publish_progress(
            &progress_tx,
            AudioProgress {
                buffered_ms: 500,
                duration_ms: 1_000,
                percent: 50,
                bytes: 10_000,
                itag: 251,
            },
        );
        let (called_tx, called_rx) = std::sync::mpsc::channel();
        let worker = spawn_progress_callback(progress_rx, move |progress| {
            called_tx.send(progress.bytes).unwrap();
        });
        assert_eq!(
            called_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            10_000
        );
        drop(progress_tx);
        worker.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn progress_callback_runs_off_worker_and_coalesces_slow_updates() {
        let (progress_tx, progress_rx) = tokio::sync::watch::channel(None);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (called_tx, called_rx) = std::sync::mpsc::channel();
        let worker = spawn_progress_callback(progress_rx, move |progress| {
            if progress.bytes == 100 {
                started_tx.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            called_tx.send(progress.bytes).unwrap();
        });

        let progress = |bytes| AudioProgress {
            buffered_ms: bytes,
            duration_ms: 1_000,
            percent: 1,
            bytes,
            itag: 251,
        };
        publish_progress(&progress_tx, progress(100));
        started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        publish_progress(&progress_tx, progress(200));
        publish_progress(&progress_tx, progress(300));
        assert_eq!(
            called_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            100
        );
        assert_eq!(
            called_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            300
        );
        drop(progress_tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn loop_updates_are_kept_separate_from_progress_updates() {
        let (loop_tx, mut loop_rx) = tokio::sync::watch::channel(AudioLoopEvent {
            iteration: 0,
            info: sample_track(),
        });
        let (notifications, _) = tokio::sync::broadcast::channel(4);
        publish_loop_event(&loop_tx, &notifications, 2, sample_track());
        loop_rx.changed().await.unwrap();
        assert_eq!(loop_rx.borrow().iteration, 2);
        assert_eq!(loop_rx.borrow().info.video_id, "abcdefghijk");
    }

    #[tokio::test]
    async fn audio_stream_subscribers_observe_progress_and_loop_state() {
        let (_audio_sender, audio_receiver) = mpsc::channel(1);
        let (cancel_sender, _cancel_receiver) = oneshot::channel();
        let worker = tokio::spawn(async {});
        let (progress_sender, progress_receiver) = tokio::sync::watch::channel(None);
        let (loop_sender, loop_receiver) = tokio::sync::watch::channel(AudioLoopEvent {
            iteration: 0,
            info: sample_track(),
        });
        let (loop_notifications, _) = tokio::sync::broadcast::channel(4);
        let audio = AudioStream::from_parts(
            sample_track(),
            audio_receiver,
            cancel_sender,
            worker,
            StreamSignalReceivers {
                progress: progress_receiver,
                loops: loop_receiver,
                loop_notifications: loop_notifications.clone(),
            },
        );
        let mut progress = audio.subscribe_progress();
        let mut loops = audio.subscribe_loop_events();
        publish_progress(
            &progress_sender,
            AudioProgress {
                buffered_ms: 500,
                duration_ms: 1_000,
                percent: 50,
                bytes: 10_000,
                itag: 251,
            },
        );
        publish_loop_event(&loop_sender, &loop_notifications, 1, sample_track());
        progress.changed().await.unwrap();
        loops.changed().await.unwrap();
        assert_eq!(progress.borrow().as_ref().unwrap().percent, 50);
        assert_eq!(loops.borrow().iteration, 1);
    }
}
