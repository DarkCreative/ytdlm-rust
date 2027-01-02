use std::{
    collections::HashMap,
    future::Future,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::http::StatusCode;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use tempfile::NamedTempFile;
use tokio::{
    fs::File,
    io::SeekFrom,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, watch},
};
use tokio_util::sync::CancellationToken;

use crate::{AudioFormat, SpeedMode, StreamOptions, TrackInfo};

const READER_CHUNK_BYTES: usize = 64 * 1024;
// Bounds on temporary disk use by shared audio spools.
const MAX_SPOOL_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ACTIVE_SESSIONS: usize = 32;

pub(super) type SharedByteStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send + 'static>>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct SharedStreamKey {
    target: String,
    format: u16,
    guest: bool,
    strict_hq: bool,
    start_time_ms: u64,
    speed: Option<u64>,
    preserve_pitch: bool,
    speed_mode: u8,
    ffmpeg_path: Option<PathBuf>,
}

impl SharedStreamKey {
    pub(super) fn from_options(target: &str, options: &StreamOptions) -> Option<Self> {
        if options.access_token.is_some() || options.loop_track {
            return None;
        }
        let format = match options.format {
            AudioFormat::Itag251 => 251,
            AudioFormat::Itag250 => 250,
            AudioFormat::Itag249 => 249,
            AudioFormat::Itag774 => 774,
            AudioFormat::ClientDefault | AudioFormat::BestAudio => 0,
        };
        let speed_mode = match options.speed_mode {
            SpeedMode::Auto => 0,
            SpeedMode::Container => 1,
            SpeedMode::Ffmpeg => 2,
        };
        Some(Self {
            target: target.to_owned(),
            format,
            guest: options.guest,
            strict_hq: options.strict_hq,
            start_time_ms: options.start_time_ms,
            speed: options.speed.map(|speed| speed.to_bits()),
            preserve_pitch: options.preserve_pitch,
            speed_mode,
            ffmpeg_path: options.ffmpeg_path.clone(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SharedStreamError {
    #[error("could not create shared audio spool: {0}")]
    Spool(#[from] io::Error),
    #[error("could not open shared audio source")]
    Open {
        status: StatusCode,
        message: &'static str,
    },
    #[error("shared audio source ended before metadata was available")]
    MissingMetadata,
}

#[derive(Clone, Debug)]
enum TerminalState {
    Running,
    Complete,
    Failed {
        error: Arc<str>,
        open_error: Option<(StatusCode, &'static str)>,
    },
}

#[derive(Clone, Debug)]
struct SessionSnapshot {
    info: Option<TrackInfo>,
    written: u64,
    prefix: Bytes,
    terminal: TerminalState,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            info: None,
            written: 0,
            prefix: Bytes::new(),
            terminal: TerminalState::Running,
        }
    }
}

struct SharedSession {
    spool: Arc<NamedTempFile>,
    state: watch::Sender<SessionSnapshot>,
    cancel: CancellationToken,
    subscribers: AtomicUsize,
}

struct RegistryInner {
    sessions: Mutex<HashMap<SharedStreamKey, Weak<SharedSession>>>,
}

#[derive(Clone)]
pub(super) struct SharedStreamRegistry {
    inner: Arc<RegistryInner>,
}

pub(super) struct SharedAudioSubscription {
    pub(super) info: TrackInfo,
    pub(super) stream: SharedByteStream,
}

impl Default for SharedStreamRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedStreamRegistry {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub(super) async fn subscribe<F, Fut, S>(
        &self,
        key: SharedStreamKey,
        open_stream: F,
    ) -> std::result::Result<SharedAudioSubscription, SharedStreamError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = std::result::Result<(TrackInfo, S), SharedStreamError>>
            + Send
            + 'static,
        S: Stream<Item = io::Result<Bytes>> + Send + 'static,
    {
        let mut sessions = self.inner.sessions.lock().await;
        let existing = sessions.get(&key).and_then(Weak::upgrade);
        let (session, start_source) = if let Some(session) = existing {
            session.subscribers.fetch_add(1, Ordering::AcqRel);
            (session, None)
        } else {
            sessions.retain(|_, session| session.strong_count() > 0);
            if sessions.len() >= MAX_ACTIVE_SESSIONS {
                return Err(SharedStreamError::Open {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    message: "too many active streams",
                });
            }
            let spool = Arc::new(NamedTempFile::new()?);
            let (state, _) = watch::channel(SessionSnapshot::default());
            let session = Arc::new(SharedSession {
                spool,
                state,
                cancel: CancellationToken::new(),
                subscribers: AtomicUsize::new(1),
            });
            sessions.insert(key.clone(), Arc::downgrade(&session));
            (session, Some(open_stream))
        };
        drop(sessions);

        if let Some(open_stream) = start_source {
            let session = Arc::clone(&session);
            let registry = Arc::downgrade(&self.inner);
            let producer_key = key;
            tokio::spawn(async move {
                run_producer(session, registry, producer_key, open_stream).await;
            });
        }

        let lease = Arc::new(SubscriberLease {
            session: Arc::clone(&session),
        });
        self.open_subscription(session, lease).await
    }

    async fn open_subscription(
        &self,
        session: Arc<SharedSession>,
        lease: Arc<SubscriberLease>,
    ) -> std::result::Result<SharedAudioSubscription, SharedStreamError> {
        let mut state = session.state.subscribe();
        let info = loop {
            let snapshot = state.borrow().clone();
            if let Some(info) = snapshot.info {
                break info;
            }
            if let TerminalState::Failed { open_error, .. } = snapshot.terminal {
                let (status, message) =
                    open_error.unwrap_or((StatusCode::BAD_GATEWAY, "upstream request failed"));
                return Err(SharedStreamError::Open { status, message });
            }
            if matches!(snapshot.terminal, TerminalState::Complete) {
                return Err(SharedStreamError::MissingMetadata);
            }
            if state.changed().await.is_err() {
                return Err(SharedStreamError::MissingMetadata);
            }
        };

        let spool_path = session.spool.path().to_owned();
        let body = stream::unfold(
            (None::<File>, spool_path, state, 0_u64, false, Some(lease)),
            |(mut reader, spool_path, mut state, mut offset, mut error_sent, lease)| async move {
                loop {
                    if error_sent {
                        return None;
                    }
                    let snapshot = state.borrow().clone();
                    if offset < snapshot.written {
                        if offset < snapshot.prefix.len() as u64 {
                            let end = (snapshot.prefix.len() as u64)
                                .min(offset + READER_CHUNK_BYTES as u64);
                            let chunk = snapshot.prefix.slice(offset as usize..end as usize);
                            offset = end;
                            return Some((
                                Ok(chunk),
                                (reader, spool_path, state, offset, error_sent, lease),
                            ));
                        }

                        if reader.is_none() {
                            let opened = match File::open(&spool_path).await {
                                Ok(mut reader) => {
                                    match reader.seek(SeekFrom::Start(offset)).await {
                                        Ok(_) => Ok(reader),
                                        Err(error) => Err(error),
                                    }
                                }
                                Err(error) => Err(error),
                            };
                            match opened {
                                Ok(opened) => reader = Some(opened),
                                Err(error) => {
                                    return Some((
                                        Err(error),
                                        (reader, spool_path, state, offset, true, lease),
                                    ));
                                }
                            }
                        }

                        let available = (snapshot.written - offset).min(READER_CHUNK_BYTES as u64);
                        let mut buffer = vec![0; available as usize];
                        let read_result = match reader.as_mut() {
                            Some(reader) => reader.read(&mut buffer).await,
                            None => {
                                Err(io::Error::other("shared audio spool reader was not opened"))
                            }
                        };
                        match read_result {
                            Ok(0) => {
                                return Some((
                                    Err(io::Error::other(
                                        "shared audio spool ended before its published length",
                                    )),
                                    (reader, spool_path, state, offset, true, lease),
                                ));
                            }
                            Ok(read) => {
                                buffer.truncate(read);
                                offset += read as u64;
                                return Some((
                                    Ok(Bytes::from(buffer)),
                                    (reader, spool_path, state, offset, error_sent, lease),
                                ));
                            }
                            Err(error) => {
                                return Some((
                                    Err(error),
                                    (reader, spool_path, state, offset, true, lease),
                                ));
                            }
                        }
                    }

                    match snapshot.terminal {
                        TerminalState::Complete => return None,
                        TerminalState::Failed { error, .. } if !error_sent => {
                            error_sent = true;
                            return Some((
                                Err(io::Error::other(error.to_string())),
                                (reader, spool_path, state, offset, error_sent, lease),
                            ));
                        }
                        TerminalState::Failed { .. } => return None,
                        TerminalState::Running => {}
                    }
                    if state.changed().await.is_err() {
                        return None;
                    }
                }
            },
        );

        Ok(SharedAudioSubscription {
            info,
            stream: Box::pin(body),
        })
    }

    #[cfg(test)]
    pub(super) async fn wait_for_bytes(&self, key: &SharedStreamKey, expected: u64) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let session = self
                .inner
                .sessions
                .lock()
                .await
                .get(key)
                .and_then(Weak::upgrade)
                .expect("shared stream session should exist");
            let mut state = session.state.subscribe();
            loop {
                if state.borrow().written >= expected {
                    return;
                }
                state
                    .changed()
                    .await
                    .expect("shared stream state channel should remain open");
            }
        })
        .await
        .expect("source should publish bytes");
    }

    #[cfg(test)]
    async fn spool_path(&self, key: &SharedStreamKey) -> Option<PathBuf> {
        self.inner
            .sessions
            .lock()
            .await
            .get(key)
            .and_then(Weak::upgrade)
            .map(|session| session.spool.path().to_owned())
    }
}

struct SubscriberLease {
    session: Arc<SharedSession>,
}

impl Drop for SubscriberLease {
    fn drop(&mut self) {
        if self.session.subscribers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.session.cancel.cancel();
        }
    }
}

async fn run_producer<F, Fut, S>(
    session: Arc<SharedSession>,
    registry: Weak<RegistryInner>,
    key: SharedStreamKey,
    open_stream: F,
) where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = std::result::Result<(TrackInfo, S), SharedStreamError>> + Send + 'static,
    S: Stream<Item = io::Result<Bytes>> + Send + 'static,
{
    let opened = tokio::select! {
        _ = session.cancel.cancelled() => None,
        opened = open_stream() => Some(opened),
    };
    let Some(opened) = opened else {
        finish_session(&session, TerminalState::Complete);
        remove_session(registry, &key, &session).await;
        return;
    };

    let (info, source) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            finish_session(
                &session,
                TerminalState::Failed {
                    error: Arc::from(error.to_string()),
                    open_error: match error {
                        SharedStreamError::Open { status, message } => Some((status, message)),
                        _ => None,
                    },
                },
            );
            remove_session(registry, &key, &session).await;
            return;
        }
    };
    session
        .state
        .send_modify(|snapshot| snapshot.info = Some(info));

    let writer = session.spool.reopen();
    let mut writer = match writer {
        Ok(writer) => File::from_std(writer),
        Err(error) => {
            finish_session(
                &session,
                TerminalState::Failed {
                    error: Arc::from(error.to_string()),
                    open_error: None,
                },
            );
            remove_session(registry, &key, &session).await;
            return;
        }
    };
    let mut source = Box::pin(source);
    let mut written = 0_u64;
    let terminal = loop {
        tokio::select! {
            _ = session.cancel.cancelled() => break TerminalState::Complete,
            item = source.next() => match item {
                Some(Ok(bytes)) if bytes.is_empty() => continue,
                Some(Ok(bytes)) => {
                    if written.saturating_add(bytes.len() as u64) > MAX_SPOOL_BYTES {
                        break TerminalState::Failed {
                            error: Arc::from("shared audio spool size limit reached"),
                            open_error: None,
                        };
                    }
                    if let Err(error) = writer.write_all(&bytes).await {
                        break TerminalState::Failed {
                            error: Arc::from(error.to_string()),
                            open_error: None,
                        };
                    }
                    written = written.saturating_add(bytes.len() as u64);
                    let published = written;
                    let prefix = if session.state.borrow().prefix.is_empty() {
                        let prefix_len = bytes.len().min(READER_CHUNK_BYTES);
                        Bytes::copy_from_slice(&bytes[..prefix_len])
                    } else {
                        Bytes::new()
                    };
                    session.state.send_modify(|snapshot| {
                        if snapshot.prefix.is_empty() && !prefix.is_empty() {
                            snapshot.prefix = prefix;
                        }
                        snapshot.written = published;
                    });
                }
                Some(Err(error)) => break TerminalState::Failed {
                    error: Arc::from(error.to_string()),
                    open_error: None,
                },
                None => break TerminalState::Complete,
            }
        }
    };

    let _ = writer.shutdown().await;
    finish_session(&session, terminal);
    remove_session(registry, &key, &session).await;
}

fn finish_session(session: &SharedSession, terminal: TerminalState) {
    session
        .state
        .send_modify(|snapshot| snapshot.terminal = terminal);
}

async fn remove_session(
    registry: Weak<RegistryInner>,
    key: &SharedStreamKey,
    session: &Arc<SharedSession>,
) {
    let Some(registry) = registry.upgrade() else {
        return;
    };
    let mut sessions = registry.sessions.lock().await;
    let is_same_session = sessions
        .get(key)
        .and_then(Weak::upgrade)
        .is_some_and(|active| Arc::ptr_eq(&active, session));
    if is_same_session {
        sessions.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use bytes::Bytes;
    use futures_util::{StreamExt, stream};
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    use crate::{AudioFormat, StreamOptions, TrackInfo};

    use super::{SharedAudioSubscription, SharedStreamKey, SharedStreamRegistry};

    fn track() -> TrackInfo {
        TrackInfo {
            video_id: "test-video".into(),
            url: "https://example.invalid/test-video".into(),
            title: "Synthetic track".into(),
            author: "test".into(),
            duration_sec: 1,
            duration_ms: 1_000,
            effective_duration_ms: 1_000,
            itag: 251,
            is_guest: true,
            mode: "sabr".into(),
            mime_type: "audio/webm".into(),
            bitrate: 128_000,
            sample_rate: 48_000,
            channels: 2,
            speed: 1.0,
            preserve_pitch: true,
            atempo_filter: String::new(),
            filename: "test.webm".into(),
            thumbnail: None,
        }
    }

    async fn collect(mut subscription: SharedAudioSubscription) -> Vec<u8> {
        let mut output = Vec::new();
        while let Some(item) = subscription.stream.next().await {
            output.extend_from_slice(&item.expect("synthetic stream should not fail"));
        }
        output
    }

    #[tokio::test]
    async fn late_subscriber_replays_from_byte_zero_and_reuses_one_source() {
        let registry = SharedStreamRegistry::new();
        let key = SharedStreamKey::from_options("test-video", &StreamOptions::default())
            .expect("anonymous non-looping streams can be shared");
        let open_count = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::channel(4);
        let open_count_for_source = Arc::clone(&open_count);
        let first = registry
            .subscribe(key.clone(), move || async move {
                open_count_for_source.fetch_add(1, Ordering::SeqCst);
                Ok((track(), ReceiverStream::new(receiver)))
            })
            .await
            .expect("first subscriber should open source");
        assert_eq!(first.info.video_id, "test-video");

        sender
            .send(Ok(Bytes::from_static(b"prefix-")))
            .await
            .unwrap();
        registry.wait_for_bytes(&key, 7).await;

        let open_count_for_unexpected_source = Arc::clone(&open_count);
        let second = registry
            .subscribe(key, move || async move {
                open_count_for_unexpected_source.fetch_add(1, Ordering::SeqCst);
                let empty = stream::empty::<io::Result<Bytes>>();
                Ok((track(), empty))
            })
            .await
            .expect("late subscriber should join the active source");

        sender
            .send(Ok(Bytes::from_static(b"suffix")))
            .await
            .unwrap();
        drop(sender);

        let (first_bytes, second_bytes) = tokio::join!(collect(first), collect(second));
        assert_eq!(first_bytes, b"prefix-suffix");
        assert_eq!(second_bytes, b"prefix-suffix");
        assert_eq!(open_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn first_audio_prefix_is_shared_and_capped_at_one_reader_chunk() {
        let registry = SharedStreamRegistry::new();
        let key = SharedStreamKey::from_options("test-video", &StreamOptions::default()).unwrap();
        let (sender, receiver) = mpsc::channel(2);
        let mut subscription = registry
            .subscribe(key.clone(), move || async move {
                Ok((track(), ReceiverStream::new(receiver)))
            })
            .await
            .expect("synthetic source should open");

        let payload = Bytes::from(vec![7; 64 * 1024 + 17]);
        sender.send(Ok(payload.clone())).await.unwrap();
        registry.wait_for_bytes(&key, payload.len() as u64).await;

        let session = registry
            .inner
            .sessions
            .lock()
            .await
            .get(&key)
            .and_then(std::sync::Weak::upgrade)
            .expect("subscriber should keep its source alive");
        let prefix = session.state.borrow().prefix.clone();
        assert_eq!(prefix.len(), 64 * 1024);
        assert_eq!(&prefix[..], &payload[..64 * 1024]);

        sender.send(Ok(Bytes::from_static(b"tail"))).await.unwrap();
        drop(sender);
        let mut received = Vec::new();
        while let Some(chunk) = subscription.stream.next().await {
            received.extend_from_slice(&chunk.expect("spooled source should remain readable"));
        }
        assert_eq!(received.len(), payload.len() + 4);
        assert_eq!(&received[..payload.len()], &payload[..]);
        assert_eq!(&received[payload.len()..], b"tail");
    }

    #[tokio::test]
    async fn different_output_options_do_not_share_a_source() {
        let registry = SharedStreamRegistry::new();
        let default_key =
            SharedStreamKey::from_options("test-video", &StreamOptions::default()).unwrap();
        let mut other_options = StreamOptions::default();
        other_options.format = AudioFormat::Itag250;
        let other_key = SharedStreamKey::from_options("test-video", &other_options).unwrap();
        let open_count = Arc::new(AtomicUsize::new(0));

        let mut subscriptions = Vec::new();
        for key in [default_key, other_key] {
            let open_count = Arc::clone(&open_count);
            let source = stream::iter([Ok(Bytes::from_static(b"audio"))]);
            subscriptions.push(
                registry
                    .subscribe(key, move || async move {
                        open_count.fetch_add(1, Ordering::SeqCst);
                        Ok((track(), source))
                    })
                    .await
                    .expect("both distinct streams should open"),
            );
        }

        for subscription in subscriptions {
            assert_eq!(collect(subscription).await, b"audio");
        }
        assert_eq!(open_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn readers_receive_bounded_chunks() {
        let registry = SharedStreamRegistry::new();
        let key = SharedStreamKey::from_options("test-video", &StreamOptions::default()).unwrap();
        let payload = Bytes::from(vec![7; 192 * 1024]);
        let expected_length = payload.len();
        let source = stream::iter([Ok(payload)]);
        let mut subscription = registry
            .subscribe(key, move || async move { Ok((track(), source)) })
            .await
            .expect("synthetic source should open");

        let mut total = 0;
        while let Some(chunk) = subscription.stream.next().await {
            let chunk = chunk.expect("spooled source should remain readable");
            assert!(chunk.len() <= 64 * 1024);
            total += chunk.len();
        }
        assert_eq!(total, expected_length);
    }

    #[tokio::test]
    async fn last_subscriber_cancels_source_and_removes_spool() {
        let registry = SharedStreamRegistry::new();
        let key = SharedStreamKey::from_options("test-video", &StreamOptions::default()).unwrap();
        let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
        let held = registry
            .subscribe(key.clone(), move || async move {
                struct DropNotice(Option<tokio::sync::oneshot::Sender<()>>);
                impl Drop for DropNotice {
                    fn drop(&mut self) {
                        if let Some(sender) = self.0.take() {
                            let _ = sender.send(());
                        }
                    }
                }
                let source = stream::unfold(DropNotice(Some(dropped_tx)), |notice| async move {
                    std::future::pending::<()>().await;
                    Some((Ok::<Bytes, io::Error>(Bytes::new()), notice))
                });
                Ok((track(), source))
            })
            .await
            .expect("source should start");
        let spool_path = registry.spool_path(&key).await.expect("active spool");
        let second = registry
            .subscribe(key.clone(), || async move {
                panic!("active source must not be opened twice");
                #[allow(unreachable_code)]
                Ok((track(), stream::empty::<io::Result<Bytes>>()))
            })
            .await
            .expect("second subscriber should join source");

        drop(held);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut dropped_rx)
                .await
                .is_err()
        );
        drop(second);
        tokio::time::timeout(Duration::from_secs(1), &mut dropped_rx)
            .await
            .expect("last disconnect should cancel upstream")
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            while registry.spool_path(&key).await.is_some() || spool_path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled session should leave the registry");
        assert!(!spool_path.exists(), "temporary spool should be deleted");
    }

    #[tokio::test]
    async fn source_errors_reach_subscribers_and_release_registry_entry() {
        let registry = SharedStreamRegistry::new();
        let key = SharedStreamKey::from_options("test-video", &StreamOptions::default()).unwrap();
        let (sender, receiver) = mpsc::channel(2);
        let mut subscription = registry
            .subscribe(key.clone(), move || async move {
                Ok((track(), ReceiverStream::new(receiver)))
            })
            .await
            .expect("metadata should resolve before the stream error");
        let spool_path = registry.spool_path(&key).await.expect("active spool");
        sender
            .send(Err(io::Error::other("synthetic upstream failure")))
            .await
            .unwrap();
        drop(sender);

        let error = subscription
            .stream
            .next()
            .await
            .expect("upstream error should be forwarded")
            .expect_err("failed source should not yield audio");
        assert!(error.to_string().contains("synthetic upstream failure"));
        drop(subscription);

        tokio::time::timeout(Duration::from_secs(1), async {
            while registry.spool_path(&key).await.is_some() || spool_path.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed source should leave the registry");
    }

    #[tokio::test]
    async fn explicit_access_token_and_looping_streams_are_not_shareable() {
        let mut token_options = StreamOptions::default();
        token_options.access_token = Some(secrecy::SecretString::from("private-token"));
        assert!(SharedStreamKey::from_options("test-video", &token_options).is_none());

        let mut looping_options = StreamOptions::default();
        looping_options.loop_track = true;
        assert!(SharedStreamKey::from_options("test-video", &looping_options).is_none());
    }
}
