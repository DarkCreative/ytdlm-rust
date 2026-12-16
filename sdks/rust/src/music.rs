//! Voice-backend-neutral guild queues and playback controls.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Instant,
};

use tokio::sync::Mutex;

use crate::{
    AudioFormat, Result, StreamOptions, TrackInfo, TrackProvider, YtdlmClient, normalize_speed,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoopMode {
    #[default]
    Off,
    Track,
    Queue,
}

#[derive(Debug, Clone)]
struct QueuedTrack {
    target: String,
    info: TrackInfo,
}

struct GuildSession {
    queue: VecDeque<QueuedTrack>,
    current: Option<QueuedTrack>,
    base_options: StreamOptions,
    loop_mode: LoopMode,
    speed: f64,
    offset_ms: u64,
    started_at: Option<Instant>,
    radio_provider: Option<Arc<dyn TrackProvider>>,
    radio_index: u64,
    generation: u64,
}

impl GuildSession {
    fn new(options: &StreamOptions) -> Self {
        Self {
            queue: VecDeque::new(),
            current: None,
            base_options: options.clone(),
            loop_mode: LoopMode::Off,
            speed: normalize_speed(options.speed.unwrap_or(1.0)),
            offset_ms: 0,
            started_at: None,
            radio_provider: None,
            radio_index: 0,
            generation: 0,
        }
    }

    fn request(&self, guild_id: u64, track: &QueuedTrack) -> PlaybackRequest {
        let options = StreamOptions {
            format: match track.info.itag {
                774 => AudioFormat::Itag774,
                249 => AudioFormat::Itag249,
                250 => AudioFormat::Itag250,
                _ => AudioFormat::Itag251,
            },
            speed: Some(self.speed),
            start_time_ms: self.offset_ms,
            loop_track: self.loop_mode == LoopMode::Track,
            ..self.base_options.clone()
        };
        let mut info = track.info.clone();
        info.speed = self.speed;
        info.effective_duration_ms = if info.duration_ms == 0 {
            0
        } else {
            (info.duration_ms as f64 / self.speed).round() as u64
        };
        info.preserve_pitch = self.base_options.preserve_pitch;
        info.atempo_filter = crate::build_speed_filter(self.speed, info.preserve_pitch);
        PlaybackRequest {
            guild_id,
            target: track.target.clone(),
            info,
            options,
        }
    }
}

/// A resolved request for a Discord voice adapter to hand to its audio player.
#[derive(Debug, Clone)]
pub struct PlaybackRequest {
    pub guild_id: u64,
    pub target: String,
    pub info: TrackInfo,
    pub options: StreamOptions,
}

/// Manages independent queues and seek/speed/loop state for multiple guilds.
///
/// This type does not depend on Serenity, Songbird, or Discord.js. A voice adapter calls
/// `advance` when its player becomes idle, then starts the returned native stream request.
#[derive(Clone)]
pub struct GuildMusicManager {
    client: YtdlmClient,
    default_options: StreamOptions,
    guilds: Arc<Mutex<HashMap<u64, GuildSession>>>,
}

impl GuildMusicManager {
    #[must_use]
    pub fn new(client: YtdlmClient, mut default_options: StreamOptions) -> Self {
        client.apply_client_defaults(&mut default_options);
        Self {
            client,
            default_options,
            guilds: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Resolves a target before adding it to this guild's queue.
    pub async fn enqueue(&self, guild_id: u64, target: impl Into<String>) -> Result<TrackInfo> {
        let target = target.into();
        let speed = {
            let mut guilds = self.guilds.lock().await;
            let session = guilds
                .entry(guild_id)
                .or_insert_with(|| GuildSession::new(&self.default_options));
            session.speed
        };
        let mut options = self.default_options.clone();
        options.speed = Some(speed);
        let info = self.client.get_info_with_options(&target, options).await?;
        let track = QueuedTrack {
            target,
            info: info.clone(),
        };
        let mut guilds = self.guilds.lock().await;
        let session = guilds
            .entry(guild_id)
            .or_insert_with(|| GuildSession::new(&self.default_options));
        session.queue.push_back(track);
        session.generation = session.generation.saturating_add(1);
        Ok(info)
    }

    /// Starts the next queued track, loops the current track/queue, or asks the radio provider.
    pub async fn advance(&self, guild_id: u64) -> Result<Option<PlaybackRequest>> {
        enum Choice {
            Ready(QueuedTrack),
            Radio(Arc<dyn TrackProvider>, u64, u64),
            Empty,
        }
        let choice = {
            let mut guilds = self.guilds.lock().await;
            let Some(session) = guilds.get_mut(&guild_id) else {
                return Ok(None);
            };
            if session.loop_mode == LoopMode::Track
                && let Some(current) = session.current.clone()
            {
                session.offset_ms = 0;
                session.started_at = Some(Instant::now());
                session.generation = session.generation.saturating_add(1);
                Choice::Ready(current)
            } else if let Some(next) = session.queue.pop_front() {
                if session.loop_mode == LoopMode::Queue
                    && let Some(current) = session.current.clone()
                {
                    session.queue.push_back(current);
                }
                session.current = Some(next.clone());
                session.offset_ms = 0;
                session.started_at = Some(Instant::now());
                session.generation = session.generation.saturating_add(1);
                Choice::Ready(next)
            } else if let Some(provider) = session.radio_provider.clone() {
                let index = session.radio_index;
                session.radio_index = session.radio_index.saturating_add(1);
                session.generation = session.generation.saturating_add(1);
                Choice::Radio(provider, index, session.generation)
            } else {
                session.current = None;
                session.started_at = None;
                Choice::Empty
            }
        };
        match choice {
            Choice::Ready(track) => {
                let guilds = self.guilds.lock().await;
                Ok(guilds
                    .get(&guild_id)
                    .map(|session| session.request(guild_id, &track)))
            }
            Choice::Radio(provider, index, generation) => {
                let Some(target) = provider.next(index).await? else {
                    let mut guilds = self.guilds.lock().await;
                    if let Some(session) = guilds.get_mut(&guild_id)
                        && session.generation == generation
                    {
                        session.current = None;
                        session.started_at = None;
                    }
                    return Ok(None);
                };
                let mut options = self.default_options.clone();
                {
                    let guilds = self.guilds.lock().await;
                    let Some(session) = guilds.get(&guild_id) else {
                        return Ok(None);
                    };
                    if session.generation != generation {
                        return Ok(None);
                    }
                    options.speed = Some(session.speed);
                }
                let info = self.client.get_info_with_options(&target, options).await?;
                let track = QueuedTrack { target, info };
                let mut guilds = self.guilds.lock().await;
                let Some(session) = guilds.get_mut(&guild_id) else {
                    return Ok(None);
                };
                if session.generation != generation {
                    return Ok(None);
                }
                session.current = Some(track.clone());
                session.offset_ms = 0;
                session.started_at = Some(Instant::now());
                session.generation = session.generation.saturating_add(1);
                Ok(Some(session.request(guild_id, &track)))
            }
            Choice::Empty => Ok(None),
        }
    }

    /// Reopens the current track at `position_ms`, suitable for instant seek in a voice adapter.
    pub async fn seek(&self, guild_id: u64, position_ms: u64) -> Option<PlaybackRequest> {
        let mut guilds = self.guilds.lock().await;
        let session = guilds.get_mut(&guild_id)?;
        let current = session.current.clone()?;
        let maximum = current.info.duration_ms.saturating_sub(1_000);
        session.offset_ms = position_ms.min(maximum);
        session.started_at = Some(Instant::now());
        session.generation = session.generation.saturating_add(1);
        Some(session.request(guild_id, &current))
    }

    /// Changes speed and returns a seek-adjusted request for the current track, if any.
    pub async fn set_speed(&self, guild_id: u64, speed: f64) -> Option<PlaybackRequest> {
        let mut guilds = self.guilds.lock().await;
        let session = guilds.get_mut(&guild_id)?;
        let speed = normalize_speed(speed);
        let current = session.current.clone();
        if let Some(current) = &current {
            let elapsed = session.started_at.map_or(0, |started| {
                started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
            });
            let position = session
                .offset_ms
                .saturating_add((elapsed as f64 * session.speed).round() as u64);
            session.offset_ms = position.min(current.info.duration_ms.saturating_sub(1_000));
            session.started_at = Some(Instant::now());
        }
        session.speed = speed;
        session.generation = session.generation.saturating_add(1);
        if let Some(track) = session.current.as_mut() {
            track.info.speed = speed;
            track.info.effective_duration_ms = if track.info.duration_ms == 0 {
                0
            } else {
                (track.info.duration_ms as f64 / speed).round() as u64
            };
            track.info.preserve_pitch = session.base_options.preserve_pitch;
            track.info.atempo_filter =
                crate::build_speed_filter(speed, session.base_options.preserve_pitch);
        }
        current.map(|track| session.request(guild_id, &track))
    }

    pub async fn set_loop_mode(&self, guild_id: u64, mode: LoopMode) -> bool {
        let mut guilds = self.guilds.lock().await;
        let Some(session) = guilds.get_mut(&guild_id) else {
            return false;
        };
        session.loop_mode = mode;
        session.generation = session.generation.saturating_add(1);
        true
    }

    /// Registers an optional auto-radio provider used when the queue becomes empty.
    pub async fn set_radio_provider(
        &self,
        guild_id: u64,
        provider: Option<Arc<dyn TrackProvider>>,
    ) {
        let mut guilds = self.guilds.lock().await;
        let session = guilds
            .entry(guild_id)
            .or_insert_with(|| GuildSession::new(&self.default_options));
        session.radio_provider = provider;
        session.radio_index = 0;
        session.generation = session.generation.saturating_add(1);
    }

    /// Stops the current item and returns the next playback request, if any.
    pub async fn skip(&self, guild_id: u64) -> Result<Option<PlaybackRequest>> {
        self.advance(guild_id).await
    }

    /// Removes one guild's playback state without affecting other guilds.
    pub async fn destroy_guild(&self, guild_id: u64) -> bool {
        self.guilds.lock().await.remove(&guild_id).is_some()
    }

    pub async fn current_track(&self, guild_id: u64) -> Option<TrackInfo> {
        self.guilds
            .lock()
            .await
            .get(&guild_id)
            .and_then(|session| session.current.as_ref().map(|track| track.info.clone()))
    }

    /// Marks the moment a voice adapter actually starts the current request.
    pub async fn mark_started(&self, guild_id: u64) -> bool {
        let mut guilds = self.guilds.lock().await;
        let Some(session) = guilds.get_mut(&guild_id) else {
            return false;
        };
        if session.current.is_none() {
            return false;
        }
        session.started_at = Some(Instant::now());
        true
    }

    pub async fn queued_tracks(&self, guild_id: u64) -> Vec<TrackInfo> {
        self.guilds
            .lock()
            .await
            .get(&guild_id)
            .map(|session| {
                session
                    .queue
                    .iter()
                    .map(|track| track.info.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Default for GuildMusicManager {
    fn default() -> Self {
        Self::new(YtdlmClient::default(), StreamOptions::default())
    }
}

impl std::fmt::Debug for GuildMusicManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GuildMusicManager")
            .field("default_options", &self.default_options)
            .finish_non_exhaustive()
    }
}
