use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, future::BoxFuture};
use tokio::sync::{mpsc, oneshot};

use crate::{AudioProgress, Result, StreamOptions, TrackInfo, YtdlmClient, YtdlmError};

/// Asynchronous source of track targets for a continuous audio stream.
pub trait TrackProvider: Send + Sync + 'static {
    fn next(&self, index: u64) -> BoxFuture<'_, Result<Option<String>>>;
}

/// A fixed list of YouTube IDs, URLs, or search terms.
#[derive(Debug, Clone)]
pub struct VecTrackProvider {
    items: Vec<String>,
    loop_playlist: bool,
}

impl VecTrackProvider {
    pub fn new(items: Vec<String>, loop_playlist: bool) -> Self {
        Self {
            items,
            loop_playlist,
        }
    }
}

impl TrackProvider for VecTrackProvider {
    fn next(&self, index: u64) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            if self.items.is_empty() {
                return Ok(None);
            }
            let position = usize::try_from(index).unwrap_or(usize::MAX);
            if position < self.items.len() {
                return Ok(Some(self.items[position].clone()));
            }
            if self.loop_playlist {
                Ok(Some(self.items[position % self.items.len()].clone()))
            } else {
                Ok(None)
            }
        })
    }
}

#[derive(Debug, Clone)]
pub enum ContinuousAudioEvent {
    TrackStart {
        info: TrackInfo,
    },
    Progress {
        progress: AudioProgress,
    },
    Audio(Bytes),
    TrackEnd {
        video_id: String,
    },
    TrackError {
        index: u64,
        target: Option<String>,
        message: String,
    },
}

/// A bounded stream that reports track lifecycle events alongside audio bytes.
pub struct ContinuousAudioStream {
    receiver: mpsc::Receiver<Result<ContinuousAudioEvent>>,
    cancel: Option<oneshot::Sender<()>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for ContinuousAudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinuousAudioStream")
            .field("queued_events", &self.receiver.len())
            .finish_non_exhaustive()
    }
}

impl Stream for ContinuousAudioStream {
    type Item = Result<ContinuousAudioEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for ContinuousAudioStream {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

pub(crate) fn spawn_continuous_stream(
    client: YtdlmClient,
    provider: Arc<dyn TrackProvider>,
    options: StreamOptions,
    queue_capacity: usize,
) -> ContinuousAudioStream {
    let (sender, receiver) = mpsc::channel(queue_capacity.clamp(1, 32));
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let worker = tokio::spawn(async move {
        let mut index = 0_u64;
        loop {
            let target = tokio::select! {
                _ = &mut cancel_rx => break,
                result = provider.next(index) => result,
            };
            let target = match target {
                Ok(Some(target)) => target,
                Ok(None) => break,
                Err(error) => {
                    if sender
                        .send(Ok(ContinuousAudioEvent::TrackError {
                            index,
                            target: None,
                            message: safe_error_message(&error).into(),
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    index = index.saturating_add(1);
                    tokio::select! {
                        _ = &mut cancel_rx => break,
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                    continue;
                }
            };

            let mut stream = tokio::select! {
                _ = &mut cancel_rx => break,
                result = client.stream_audio(&target, options.clone()) => match result {
                    Ok(stream) => stream,
                    Err(error) => {
                        if sender.send(Ok(ContinuousAudioEvent::TrackError {
                            index,
                            target: Some(target.clone()),
                            message: safe_error_message(&error).into(),
                        })).await.is_err() { break; }
                        index = index.saturating_add(1);
                        tokio::select! {
                            _ = &mut cancel_rx => break,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                        }
                        continue;
                    }
                },
            };

            let info = stream.info.clone();
            let mut progress = stream.subscribe_progress();
            if sender
                .send(Ok(ContinuousAudioEvent::TrackStart { info: info.clone() }))
                .await
                .is_err()
            {
                break;
            }
            let mut stream_failed = false;
            loop {
                enum Next {
                    Audio(Option<Result<Bytes>>),
                    Progress,
                }
                let item = tokio::select! {
                    _ = &mut cancel_rx => return,
                    item = stream.next() => Next::Audio(item),
                    changed = progress.changed() => if changed.is_ok() { Next::Progress } else { Next::Audio(None) },
                };
                match item {
                    Next::Progress => {
                        let latest = { *progress.borrow_and_update() };
                        if let Some(progress) = latest {
                            if sender
                                .send(Ok(ContinuousAudioEvent::Progress { progress }))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Next::Audio(Some(Ok(bytes))) => {
                        if sender
                            .send(Ok(ContinuousAudioEvent::Audio(bytes)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Next::Audio(Some(Err(error))) => {
                        stream_failed = true;
                        if sender
                            .send(Ok(ContinuousAudioEvent::TrackError {
                                index,
                                target: Some(target.clone()),
                                message: safe_error_message(&error).into(),
                            }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        break;
                    }
                    Next::Audio(None) => break,
                }
            }
            drop(stream);
            if !stream_failed
                && sender
                    .send(Ok(ContinuousAudioEvent::TrackEnd {
                        video_id: info.video_id,
                    }))
                    .await
                    .is_err()
            {
                break;
            }
            index = index.saturating_add(1);
        }
    });
    ContinuousAudioStream {
        receiver,
        cancel: Some(cancel_tx),
        worker: Some(worker),
    }
}

fn safe_error_message(error: &YtdlmError) -> &'static str {
    match error {
        YtdlmError::Input(_) => "invalid track target",
        YtdlmError::Authentication(_) => "authentication failed",
        YtdlmError::Protocol(_) => "YouTube response could not be processed",
        YtdlmError::Decipher(_) => "player decipher failed",
        YtdlmError::Media(_) => "audio media could not be processed",
        YtdlmError::Filesystem(_) => "filesystem operation failed",
        YtdlmError::Json(_) => "YouTube response data was invalid",
        YtdlmError::Url(_) => "URL was invalid",
        YtdlmError::Server(_) => "audio server request failed",
        YtdlmError::Network(_) => "network request failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AsyncProvider;

    impl TrackProvider for AsyncProvider {
        fn next(&self, index: u64) -> BoxFuture<'_, Result<Option<String>>> {
            Box::pin(async move { Ok((index == 4).then(|| "abcdefghijk".to_owned())) })
        }
    }

    #[tokio::test]
    async fn vec_provider_loops_only_when_enabled() {
        let once = VecTrackProvider::new(vec!["a".into(), "b".into()], false);
        let loops = VecTrackProvider::new(vec!["a".into(), "b".into()], true);
        assert_eq!(once.next(1).await.unwrap().as_deref(), Some("b"));
        assert!(once.next(2).await.unwrap().is_none());
        assert_eq!(loops.next(2).await.unwrap().as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn async_provider_returns_next_target() {
        assert_eq!(
            AsyncProvider.next(4).await.unwrap().as_deref(),
            Some("abcdefghijk")
        );
    }

    #[test]
    fn legacy_speed_helpers_keep_their_signatures() {
        let speed: f64 = crate::normalize_speed(1.25);
        let filter: String = crate::build_atempo_filter(speed);
        assert_eq!(speed, 1.25);
        assert!(!filter.is_empty());
    }
}
