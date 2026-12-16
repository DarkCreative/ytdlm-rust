use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use tokio::time::sleep;
use tokio_util::task::AbortOnDropHandle;
use url::Url;

use crate::{
    PlayerDecipher, Result, SabrContext, StreamOptions, YtdlmError,
    protocol::{
        UmpResponse, build_abr_request, build_client_info_msg, build_format_id_msg, demux_ump,
    },
    webm::{WebmClusterAssembler, WebmEvent},
};

const MAX_UMP_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RETRIES: usize = 3;
const MAX_REDIRECTS: usize = 8;
const MAX_PENDING_AUDIO_BYTES: usize = 64 * 1024 * 1024;
const RANGE_TOLERANCE_MS: u64 = 20;
const DEFAULT_PIPELINE_DEPTH: usize = 6;
const MAX_PIPELINE_DEPTH: usize = 6;
const MAX_LOOKAHEAD_FAILURES: u8 = 3;

fn parse_pipeline_depth(value: Option<&str>) -> usize {
    value
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|depth| (1..=MAX_PIPELINE_DEPTH).contains(depth))
        .unwrap_or(DEFAULT_PIPELINE_DEPTH)
}

fn pipeline_depth() -> usize {
    static DEPTH: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *DEPTH.get_or_init(|| {
        parse_pipeline_depth(std::env::var("YTDLM_SABR_PIPELINE_DEPTH").ok().as_deref())
    })
}

struct PendingRequest {
    target_ms: u64,
    task: AbortOnDropHandle<Result<UmpResponse>>,
}

/// One active SABR UMP session. All mutable transport/cookie state is owned by this value.
pub struct SabrSession {
    context: SabrContext,
    http: reqwest::Client,
    url: Url,
    format_id: Bytes,
    client_info: Bytes,
    assembler: WebmClusterAssembler,
    playback_cookie: Option<Bytes>,
    has_init: bool,
    request_number: u64,
    segment_step: Option<u64>,
    lookahead: VecDeque<PendingRequest>,
    serial_only: bool,
    lookahead_failures: u8,
    next_target_ms: u64,
    next_output_ms: u64,
    start_time_ms: u64,
    media_ranges: BTreeMap<u64, u64>,
    pending_segments: BTreeMap<u64, crate::protocol::UmpSegment>,
    pending_payload_bytes: usize,
    last_cluster_ms: Option<u64>,
    empty_responses: u8,
    finished: bool,
}

impl fmt::Debug for SabrSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SabrSession")
            .field("video_id", &self.context.video_id)
            .field("itag", &self.context.format.itag)
            .field("url", &safe_url(&self.url))
            .field("has_init", &self.has_init)
            .field("request_number", &self.request_number)
            .field(
                "playback_cookie",
                &self.playback_cookie.as_ref().map(|_| "[REDACTED]"),
            )
            .field("finished", &self.finished)
            .finish()
    }
}

impl SabrSession {
    /// Opens a fresh session and applies the player `n` challenge before sending any request.
    pub async fn open(
        context: SabrContext,
        _client: reqwest::Client,
        decipher: PlayerDecipher,
        options: StreamOptions,
    ) -> Result<Self> {
        let http = new_sabr_http_client(decipher.request_timeout())?;
        Self::open_with_sabr_client(context, http, decipher, options).await
    }

    /// Opens a session with a client configured for SABR's manually validated redirects.
    pub(crate) async fn open_with_sabr_client(
        context: SabrContext,
        http: reqwest::Client,
        decipher: PlayerDecipher,
        options: StreamOptions,
    ) -> Result<Self> {
        let started = std::time::Instant::now();
        let url = decipher
            .decipher_sabr_url(&context.raw_sabr_url, &context.player_js_url)
            .await?;
        crate::perf_trace(format_args!("SABR URL decipher {:?}", started.elapsed()));
        Self::from_deciphered(context, http, url, options)
    }

    fn from_deciphered(
        context: SabrContext,
        http: reqwest::Client,
        url: Url,
        options: StreamOptions,
    ) -> Result<Self> {
        if context.ustreamer_config.len() < 16 {
            return Err(YtdlmError::Protocol(
                "SABR context has an invalid ustreamer configuration".into(),
            ));
        }
        if !is_googlevideo(&url) && !is_loopback_http(&url) {
            return Err(YtdlmError::Protocol("untrusted SABR session URL".into()));
        }
        let format_id = build_format_id_msg(
            context.format.itag,
            context.format.last_modified,
            context.format.xtags.as_deref(),
        )?;
        let client_info = build_client_info_msg(&context.client_version, "vi", "VN", 7)?;
        let speed = crate::normalize_speed(options.speed.unwrap_or(context.track.speed));
        let assembler = WebmClusterAssembler::new_streaming(speed);
        let next_target_ms = options.start_time_ms;
        Ok(Self {
            context,
            http,
            url,
            format_id,
            client_info,
            assembler,
            playback_cookie: None,
            has_init: false,
            request_number: 0,
            segment_step: None,
            lookahead: VecDeque::new(),
            serial_only: false,
            lookahead_failures: 0,
            next_target_ms,
            next_output_ms: next_target_ms,
            start_time_ms: next_target_ms,
            media_ranges: BTreeMap::new(),
            pending_segments: BTreeMap::new(),
            pending_payload_bytes: 0,
            last_cluster_ms: None,
            empty_responses: 0,
            finished: false,
        })
    }

    pub fn track_info(&self) -> &crate::TrackInfo {
        &self.context.track
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn last_cluster_ms(&self) -> Option<u64> {
        self.last_cluster_ms
    }

    /// Requests the next bounded UMP response and returns newly assembled WebM events.
    pub async fn next_events(&mut self) -> Result<Vec<WebmEvent>> {
        if self.finished {
            return Ok(Vec::new());
        }
        if self.has_init
            && self.context.track.duration_ms > 0
            && self.next_target_ms >= self.context.track.duration_ms
        {
            return self.finish();
        }

        let target_ms = if self.has_init {
            self.next_target_ms
        } else {
            0
        };
        let mut redirects = 0;
        loop {
            let ump = self.fetch_next_ump(target_ms).await?;
            if let Some(cookie) = &ump.next_playback_cookie {
                self.playback_cookie = Some(cookie.clone());
            }
            if let Some(url) = ump.redirect_url {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(YtdlmError::Protocol("too many SABR URL redirects".into()));
                }
                self.lookahead.clear();
                self.segment_step = None;
                self.url = url;
                continue;
            }
            let events = self.accept_ump(ump, target_ms)?;
            self.segment_step = self
                .next_target_ms
                .checked_sub(target_ms)
                .filter(|step| *step > 0 && self.has_init && self.pending_segments.is_empty());
            return Ok(events);
        }
    }

    // Keep initialization and seeks sequential. Once the server establishes
    // a cadence, request only the configured number of segments ahead. Commit
    // cookies and feed the assembler in the order dictated by media coverage.
    async fn fetch_next_ump(&mut self, target: u64) -> Result<UmpResponse> {
        if self
            .lookahead
            .front()
            .is_some_and(|pending| pending.target_ms != target)
        {
            self.disable_lookahead();
        }
        let step = self.segment_step.unwrap_or(0);
        let duration = self.context.track.duration_ms;
        let max_pending_requests = pipeline_depth();
        let can_predict = !self.serial_only
            && self.request_number >= 2
            && step > 0
            && target.saturating_add(step) < duration;
        if self.lookahead.is_empty() && (!can_predict || max_pending_requests == 1) {
            let response = self.request_current(target).await?;
            self.resume_lookahead_after_serial(&response, target);
            return Ok(response);
        }

        // Each session owns its requests. If the consumer stops reading, only
        // the bounded lookahead responses remain queued; Drop cancels them.
        while can_predict && self.lookahead.len() < max_pending_requests {
            let next = target.saturating_add(step.saturating_mul(self.lookahead.len() as u64));
            if next >= duration {
                break;
            }
            let body = self.request_body(next)?;
            let http = self.http.clone();
            let url = self.url.clone();
            let itag = self.context.format.itag;
            self.request_number = self.request_number.saturating_add(1);
            let number = self.request_number;
            let task = tokio::spawn(async move {
                Self::request_ump(&http, &url, body, itag, next, number, false).await
            });
            self.lookahead.push_back(PendingRequest {
                target_ms: next,
                task: AbortOnDropHandle::new(task),
            });
        }

        let Some(pending) = self.lookahead.pop_front() else {
            return self.request_current(target).await;
        };
        if let Ok(Ok(response)) = pending.task.await {
            if response.redirect_url.is_some() {
                self.disable_lookahead();
                return Ok(response);
            }
            if response_matches_target(&response, target) {
                self.lookahead_failures = 0;
                return Ok(response);
            }
        }
        // A speculative request may need the preceding response's cookie, or the
        // server cadence may have changed. Fall back to a serial request for this
        // target; one recovery keeps lookahead available, while repeated failures
        // switch the rest of the session to serial requests.
        self.lookahead_failures = self.lookahead_failures.saturating_add(1);
        crate::perf_trace(format_args!(
            "SABR lookahead fallback at {} ms (failure {})",
            target, self.lookahead_failures
        ));
        self.disable_lookahead();
        let response = self.request_current(target).await?;
        self.resume_lookahead_after_serial(&response, target);
        Ok(response)
    }

    fn resume_lookahead_after_serial(&mut self, response: &UmpResponse, target: u64) {
        if self.serial_only
            && self.lookahead_failures < MAX_LOOKAHEAD_FAILURES
            && response_matches_target(response, target)
        {
            crate::perf_trace(format_args!("SABR lookahead resumed after {} ms", target));
            self.serial_only = false;
        }
    }

    fn disable_lookahead(&mut self) {
        self.lookahead.clear();
        self.serial_only = true;
    }

    async fn request_current(&mut self, target: u64) -> Result<UmpResponse> {
        let body = self.request_body(target)?;
        self.request_number = self.request_number.saturating_add(1);
        Self::request_ump(
            &self.http,
            &self.url,
            body,
            self.context.format.itag,
            target,
            self.request_number,
            true,
        )
        .await
    }

    fn request_body(&self, target_ms: u64) -> Result<Bytes> {
        build_abr_request(
            &self.context.ustreamer_config,
            &self.format_id,
            &self.client_info,
            self.has_init,
            target_ms,
            self.playback_cookie.as_deref(),
        )
    }

    async fn request_ump(
        http: &reqwest::Client,
        url: &Url,
        body: Bytes,
        itag: u32,
        target_ms: u64,
        number: u64,
        retry: bool,
    ) -> Result<UmpResponse> {
        let started = std::time::Instant::now();
        let response = Self::send_with_retry(http, url, body, number, retry).await?;
        crate::perf_trace(format_args!(
            "SABR request {} target {} ms bytes {} elapsed {:?}",
            number,
            target_ms,
            response.len(),
            started.elapsed()
        ));
        demux_ump(response, itag)
    }

    async fn send_with_retry(
        http: &reqwest::Client,
        url: &Url,
        body: Bytes,
        number: u64,
        retry: bool,
    ) -> Result<Bytes> {
        let mut last_error = None;
        let attempts = if retry { MAX_RETRIES } else { 1 };
        for attempt in 0..attempts {
            let mut request_url = url.clone();
            let retained_query = request_url
                .query_pairs()
                .filter(|(key, _)| key != "alr" && key != "rn")
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>();
            request_url.set_query(None);
            {
                let mut query = request_url.query_pairs_mut();
                for (key, value) in retained_query {
                    query.append_pair(&key, &value);
                }
                query.append_pair("alr", "yes");
                query.append_pair("rn", &number.to_string());
            }
            let response = Self::send_with_redirects(http, request_url, &body, number).await;
            match response {
                Ok(response) => {
                    if !is_googlevideo(response.url()) && !is_loopback_http(response.url()) {
                        return Err(YtdlmError::Protocol(
                            "SABR HTTP redirect changed to an untrusted origin".into(),
                        ));
                    }
                    let status = response.status();
                    if status.is_success() {
                        return read_bounded_response(response).await;
                    }
                    let error = YtdlmError::Server(format!(
                        "SABR request returned HTTP {}",
                        status.as_u16()
                    ));
                    if !(status.is_server_error() || status.as_u16() == 429) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
                Err(error @ YtdlmError::Protocol(_)) => return Err(error),
                Err(error) => last_error = Some(error),
            }
            if attempt + 1 < attempts {
                crate::perf_trace(format_args!("SABR retry attempt {}", attempt + 1));
                sleep(Duration::from_millis(100_u64 << attempt)).await;
            }
        }
        Err(last_error.unwrap_or_else(|| YtdlmError::Server("SABR request failed".into())))
    }

    async fn send_with_redirects(
        http: &reqwest::Client,
        mut url: Url,
        body: &Bytes,
        number: u64,
    ) -> Result<reqwest::Response> {
        let mut method = reqwest::Method::POST;
        for redirects in 0..=MAX_REDIRECTS {
            if !is_googlevideo(&url) && !is_loopback_http(&url) {
                return Err(YtdlmError::Protocol(
                    "SABR HTTP redirect changed to an untrusted origin".into(),
                ));
            }
            let mut request = http.request(method.clone(), url.clone());
            if method == reqwest::Method::POST {
                request = request
                    .header("content-type", "application/vnd.youtube.ump")
                    .body(body.clone());
            }
            let started = std::time::Instant::now();
            let response = request.send().await.map_err(YtdlmError::Network)?;
            crate::perf_trace(format_args!(
                "SABR headers request {} {:?} status {} in {:?}",
                number,
                response.version(),
                response.status().as_u16(),
                started.elapsed()
            ));
            if !is_googlevideo(response.url()) && !is_loopback_http(response.url()) {
                return Err(YtdlmError::Protocol(
                    "SABR HTTP response came from an untrusted origin".into(),
                ));
            }
            if !response.status().is_redirection() {
                return Ok(response);
            }
            if redirects == MAX_REDIRECTS {
                return Err(YtdlmError::Protocol("too many SABR HTTP redirects".into()));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    YtdlmError::Protocol("SABR redirect had no Location header".into())
                })?;
            let next_url = response
                .url()
                .join(location)
                .map_err(|_| YtdlmError::Protocol("SABR redirect URL was invalid".into()))?;
            if !is_googlevideo(&next_url) && !is_loopback_http(&next_url) {
                return Err(YtdlmError::Protocol(
                    "SABR HTTP redirect changed to an untrusted origin".into(),
                ));
            }
            match response.status().as_u16() {
                303 => method = reqwest::Method::GET,
                301 | 302 if method == reqwest::Method::POST => method = reqwest::Method::GET,
                _ => {}
            }
            url = next_url;
        }
        Err(YtdlmError::Protocol("too many SABR HTTP redirects".into()))
    }

    fn accept_ump(&mut self, ump: UmpResponse, target_ms: u64) -> Result<Vec<WebmEvent>> {
        if !ump.segments.is_empty() {
            let mut newly_accepted = 0_usize;
            let mut events = Vec::new();
            for segment in ump.segments {
                if segment.is_init {
                    self.has_init = true;
                    for event in self.assembler.feed(&segment)? {
                        if let WebmEvent::Cluster { timecode_ms, .. } = &event {
                            self.last_cluster_ms = Some(
                                self.last_cluster_ms
                                    .map_or(*timecode_ms, |last| last.max(*timecode_ms)),
                            );
                        }
                        events.push(event);
                    }
                    continue;
                }
                let start = segment.start_ms;
                let end = start.saturating_add(segment.duration_ms.max(1));
                if self.media_ranges.is_empty()
                    && self.pending_segments.is_empty()
                    && self.start_time_ms == 0
                    && start > 0
                {
                    self.start_time_ms = start;
                    self.next_output_ms = start;
                }
                let duplicate = self
                    .media_ranges
                    .range(..=start)
                    .next_back()
                    .is_some_and(|(_, covered_end)| *covered_end >= end)
                    || self.pending_segments.contains_key(&start);
                if duplicate {
                    continue;
                }
                newly_accepted += 1;
                self.pending_payload_bytes = self
                    .pending_payload_bytes
                    .saturating_add(segment.payload.len());
                if self.pending_payload_bytes > MAX_PENDING_AUDIO_BYTES {
                    return Err(YtdlmError::Protocol(
                        "out-of-order SABR media exceeds the pending audio limit".into(),
                    ));
                }
                self.insert_media_range(start, end);
                self.pending_segments.insert(start, segment);
            }

            while let Some(entry) = self.pending_segments.first_entry() {
                if *entry.key() > self.next_output_ms.saturating_add(RANGE_TOLERANCE_MS) {
                    break;
                }
                let segment = entry.remove();
                self.pending_payload_bytes = self
                    .pending_payload_bytes
                    .saturating_sub(segment.payload.len());
                self.next_output_ms = self.next_output_ms.max(
                    segment
                        .start_ms
                        .saturating_add(segment.duration_ms.max(1))
                        .saturating_add(RANGE_TOLERANCE_MS),
                );
                for event in self.assembler.feed(&segment)? {
                    if let WebmEvent::Cluster { timecode_ms, .. } = &event {
                        self.last_cluster_ms = Some(
                            self.last_cluster_ms
                                .map_or(*timecode_ms, |last| last.max(*timecode_ms)),
                        );
                    }
                    events.push(event);
                }
            }
            self.next_target_ms = self.earliest_missing_ms();
            if newly_accepted == 0 {
                self.empty_responses = self.empty_responses.saturating_add(1);
                if self.empty_responses >= 3 {
                    let furthest = self
                        .media_ranges
                        .last_key_value()
                        .map_or(self.start_time_ms, |(_, end)| *end);
                    if self.next_target_ms.saturating_add(RANGE_TOLERANCE_MS) < furthest {
                        return Err(YtdlmError::Protocol(format!(
                            "SABR did not recover missing media near {} ms",
                            self.next_target_ms
                        )));
                    }
                    return self.finish();
                }
            } else {
                self.empty_responses = 0;
            }
            if events.is_empty() {
                return Ok(Vec::new());
            }
            return Ok(events);
        }

        if ump.sabr_error.is_some() {
            return Err(YtdlmError::Protocol(
                ump.sabr_error.unwrap_or_else(|| "SABR UMP error".into()),
            ));
        }
        self.empty_responses = self.empty_responses.saturating_add(1);
        let furthest = self
            .media_ranges
            .last_key_value()
            .map_or(self.start_time_ms, |(_, end)| *end);
        let has_known_gap = self.next_target_ms.saturating_add(RANGE_TOLERANCE_MS) < furthest;
        if has_known_gap && self.empty_responses >= 3 {
            return Err(YtdlmError::Protocol(format!(
                "SABR did not recover missing media near {} ms",
                self.next_target_ms
            )));
        }
        if !has_known_gap && (target_ms > 5_000 || self.empty_responses >= 3) {
            return self.finish();
        }
        if has_known_gap {
            self.next_target_ms = self.earliest_missing_ms();
        } else {
            self.next_target_ms = self
                .earliest_missing_ms()
                .max(target_ms.saturating_add(5_000));
        }
        Ok(Vec::new())
    }

    fn insert_media_range(&mut self, mut start: u64, mut end: u64) {
        // In-order responses normally extend the last range: no scan, temporary
        // allocation, removal or tree insertion is needed in that case.
        if let Some(mut last) = self.media_ranges.last_entry()
            && *last.key() <= start
            && last.get().saturating_add(RANGE_TOLERANCE_MS) >= start
        {
            *last.get_mut() = (*last.get()).max(end);
            return;
        }
        let overlaps = self
            .media_ranges
            .iter()
            .filter(|(range_start, range_end)| {
                **range_start <= end.saturating_add(RANGE_TOLERANCE_MS)
                    && **range_end >= start.saturating_sub(RANGE_TOLERANCE_MS)
            })
            .map(|(range_start, range_end)| (*range_start, *range_end))
            .collect::<Vec<_>>();
        for (range_start, range_end) in overlaps {
            start = start.min(range_start);
            end = end.max(range_end);
            self.media_ranges.remove(&range_start);
        }
        self.media_ranges.insert(start, end);
    }

    fn earliest_missing_ms(&self) -> u64 {
        let mut cursor = self.start_time_ms;
        for (start, end) in &self.media_ranges {
            if *end <= cursor {
                continue;
            }
            if *start > cursor.saturating_add(RANGE_TOLERANCE_MS) {
                break;
            }
            cursor = cursor.max(*end);
            if self.context.track.duration_ms > 0 && cursor >= self.context.track.duration_ms {
                return self.context.track.duration_ms;
            }
        }
        cursor
    }

    fn finish(&mut self) -> Result<Vec<WebmEvent>> {
        self.finished = true;
        self.assembler.finish()
    }
}

pub(crate) fn new_sabr_http_client(timeout: Duration) -> Result<reqwest::Client> {
    crate::ensure_crypto_provider();
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("ytdlm-rs/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Into::into)
}

async fn read_bounded_response(response: reqwest::Response) -> Result<Bytes> {
    let expected = response.content_length().unwrap_or(0);
    if expected > MAX_UMP_RESPONSE_BYTES as u64 {
        return Err(YtdlmError::Protocol(
            "UMP response exceeds the size limit".into(),
        ));
    }
    let mut stream = response.bytes_stream();
    let Some(first) = stream.next().await.transpose()? else {
        return Ok(Bytes::new());
    };
    if first.len() > MAX_UMP_RESPONSE_BYTES {
        return Err(YtdlmError::Protocol(
            "UMP response exceeds the size limit".into(),
        ));
    }
    // Return a one-chunk body without copying, but only after checking EOF.
    let Some(second) = stream.next().await.transpose()? else {
        return Ok(first);
    };
    let received = first.len().saturating_add(second.len());
    if received > MAX_UMP_RESPONSE_BYTES {
        return Err(YtdlmError::Protocol(
            "UMP response exceeds the size limit".into(),
        ));
    }
    // Limit speculative allocation even if Content-Length is wildly overreported.
    let mut output = BytesMut::with_capacity(received.max((expected as usize).min(512 * 1024)));
    output.extend_from_slice(&first);
    output.extend_from_slice(&second);
    drop((first, second));
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if output.len().saturating_add(chunk.len()) > MAX_UMP_RESPONSE_BYTES {
            return Err(YtdlmError::Protocol(
                "UMP response exceeds the size limit".into(),
            ));
        }
        output.extend_from_slice(&chunk);
    }
    Ok(output.freeze())
}

fn response_matches_target(response: &UmpResponse, target_ms: u64) -> bool {
    response.sabr_error.is_none()
        && response
            .segments
            .iter()
            .any(|part| !part.is_init && part.start_ms.abs_diff(target_ms) <= RANGE_TOLERANCE_MS)
}

fn is_googlevideo(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
}

fn is_loopback_http(url: &Url) -> bool {
    #[cfg(test)]
    {
        url.scheme() == "http"
            && url.host().is_some_and(|host| match host {
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
                url::Host::Domain(_) => false,
            })
    }
    #[cfg(not(test))]
    {
        let _ = url;
        false
    }
}

fn safe_url(url: &Url) -> String {
    format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.path()
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use axum::{
        Router,
        body::Bytes as AxumBytes,
        extract::{ConnectInfo, State},
        http::StatusCode,
        routing::post,
    };

    use super::*;
    use crate::{
        AuthMode, FormatMetadata, TrackInfo,
        protocol::{encode_varint, wrap_length_delimited},
    };

    #[tokio::test]
    async fn bounded_response_shares_single_chunks_and_preserves_late_errors() {
        fn response(parts: Vec<std::io::Result<Bytes>>) -> reqwest::Response {
            let body = reqwest::Body::wrap_stream(futures_util::stream::iter(parts));
            reqwest::Response::from(http::Response::new(body))
        }
        let bytes = Bytes::from_static(b"first");
        let single = read_bounded_response(response(vec![Ok(bytes.clone())]))
            .await
            .unwrap();
        assert_eq!(single.as_ptr(), bytes.as_ptr());
        assert!(
            read_bounded_response(response(vec![]))
                .await
                .unwrap()
                .is_empty()
        );
        let several = response(vec![
            Ok(bytes.clone()),
            Ok(Bytes::from_static(b"-")),
            Ok(Bytes::from_static(b"last")),
        ]);
        assert_eq!(
            read_bounded_response(several).await.unwrap().as_ref(),
            b"first-last"
        );
        let broken = response(vec![
            Ok(bytes),
            Err(std::io::Error::other("fixture interrupted")),
        ]);
        assert!(read_bounded_response(broken).await.is_err());
    }

    #[derive(Clone, Default)]
    struct RequestLog(Arc<Mutex<Vec<(String, Vec<u8>)>>>);

    #[derive(Clone, Default)]
    struct PeerLog(Arc<Mutex<Vec<SocketAddr>>>);

    async fn peer_handler(
        State(log): State<PeerLog>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ) -> StatusCode {
        log.0.lock().unwrap().push(peer);
        StatusCode::NO_CONTENT
    }

    async fn sabr_handler(
        State(log): State<RequestLog>,
        uri: axum::http::Uri,
        body: AxumBytes,
    ) -> AxumBytes {
        log.0.lock().unwrap().push((uri.to_string(), body.to_vec()));
        let requests = log.0.lock().unwrap().len();
        AxumBytes::from(if requests == 1 {
            mock_init_cluster_response()
        } else {
            Vec::new()
        })
    }

    fn mock_media_response(start_ms: u64) -> Vec<u8> {
        let id = 9;
        let mut header = field_varint(1, id);
        header.extend(field_varint(3, 251));
        header.extend(field_varint(8, 0));
        header.extend(field_varint(9, id));
        header.extend(field_varint(11, start_ms));
        header.extend(field_varint(12, 1_000));
        let mut output = ump_part(20, &header);
        let mut media = ump_varint(id as u32);
        media.extend(minimal_cluster());
        output.extend(ump_part(21, &media));
        output
    }

    async fn media_handler(State(log): State<RequestLog>) -> AxumBytes {
        log.0.lock().unwrap().push((String::new(), Vec::new()));
        AxumBytes::from(mock_media_response(2_500))
    }

    fn invalid_prediction(target_ms: u64) -> PendingRequest {
        let task = tokio::spawn(async move {
            Ok(UmpResponse {
                segments: vec![crate::protocol::UmpSegment {
                    itag: 251,
                    is_init: false,
                    sequence: 99,
                    start_ms: 9_000,
                    duration_ms: 1_000,
                    payload: Bytes::new(),
                }],
                ..UmpResponse::default()
            })
        });
        PendingRequest {
            target_ms,
            task: AbortOnDropHandle::new(task),
        }
    }

    fn context(url: Url, player_url: Url) -> SabrContext {
        SabrContext {
            video_id: "abcdefghijk".into(),
            track: TrackInfo {
                video_id: "abcdefghijk".into(),
                url: "https://www.youtube.com/watch?v=abcdefghijk".into(),
                title: "fixture".into(),
                author: "test".into(),
                duration_sec: 20,
                duration_ms: 20_000,
                effective_duration_ms: 20_000,
                itag: 251,
                is_guest: true,
                mode: "guest".into(),
                mime_type: "audio/webm; codecs=opus".into(),
                bitrate: 128_000,
                sample_rate: 48_000,
                channels: 2,
                speed: 1.0,
                preserve_pitch: true,
                atempo_filter: "atempo=1.0".into(),
                filename: "test - fixture.opus".into(),
                thumbnail: None,
            },
            format: FormatMetadata {
                itag: 251,
                mime_type: "audio/webm; codecs=opus".into(),
                bitrate: 128_000,
                content_length: 0,
                sample_rate: 48_000,
                channels: 2,
                last_modified: 0,
                xtags: None,
            },
            raw_sabr_url: url,
            player_js_url: player_url,
            ustreamer_config: Bytes::from(vec![1; 24]),
            client_version: "7.20261115.00.00".into(),
            auth_mode: AuthMode::Guest,
        }
    }

    #[test]
    fn sabr_pipeline_depth_defaults_and_rejects_out_of_range_values() {
        assert_eq!(parse_pipeline_depth(None), 6);
        assert_eq!(parse_pipeline_depth(Some("2")), 2);
        assert_eq!(parse_pipeline_depth(Some("3")), 3);
        assert_eq!(parse_pipeline_depth(Some("4")), 4);
        assert_eq!(parse_pipeline_depth(Some("5")), 5);
        assert_eq!(parse_pipeline_depth(Some("6")), 6);
        assert_eq!(parse_pipeline_depth(Some("0")), 6);
        assert_eq!(parse_pipeline_depth(Some("7")), 6);
        assert_eq!(parse_pipeline_depth(Some("fast")), 6);
    }

    fn ump_varint(value: u32) -> Vec<u8> {
        if value < 0x80 {
            vec![value as u8]
        } else {
            vec![((value & 0x3f) | 0x80) as u8, (value >> 6) as u8]
        }
    }

    fn field_varint(field: u64, value: u64) -> Vec<u8> {
        let mut bytes = encode_varint(field << 3);
        bytes.extend(encode_varint(value));
        bytes
    }

    fn ump_part(kind: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = ump_varint(kind);
        bytes.extend(ump_varint(payload.len() as u32));
        bytes.extend(payload);
        bytes
    }

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        bytes.push(0x80 | payload.len() as u8);
        bytes.extend(payload);
        bytes
    }

    fn minimal_init() -> Vec<u8> {
        let mut init = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80];
        init.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        init.extend(element(
            &[0x15, 0x49, 0xa9, 0x66],
            &element(&[0x2a, 0xd7, 0xb1], &[0x0f, 0x42, 0x40]),
        ));
        let mut track = Vec::new();
        track.extend(element(&[0xd7], &[1]));
        track.extend(element(&[0x83], &[2]));
        track.extend(element(&[0x86], b"A_OPUS"));
        init.extend(element(
            &[0x16, 0x54, 0xae, 0x6b],
            &element(&[0xae], &track),
        ));
        init
    }

    fn minimal_cluster() -> Vec<u8> {
        vec![
            0x1f, 0x43, 0xb6, 0x75, 0x8b, 0xe7, 0x82, 0x03, 0xe8, 0xa3, 0x85, 0x81, 0x00, 0x00,
            0x80, 0x11,
        ]
    }

    fn mock_init_cluster_response() -> Vec<u8> {
        let mut output = Vec::new();
        for (id, is_init, start, data) in [
            (7, true, 0, minimal_init()),
            (8, false, 1_000, minimal_cluster()),
        ] {
            let mut header = field_varint(1, id);
            header.extend(field_varint(3, 251));
            header.extend(field_varint(8, u64::from(is_init)));
            header.extend(field_varint(9, id));
            header.extend(field_varint(11, start));
            header.extend(field_varint(12, 1_000));
            output.extend(ump_part(20, &header));
            let mut media = ump_varint(id as u32);
            media.extend(data);
            output.extend(ump_part(21, &media));
        }
        output.extend(ump_part(
            35,
            &wrap_length_delimited(7, b"playback-cookie").unwrap(),
        ));
        output
    }

    #[test]
    fn session_debug_redacts_sabr_query_and_cookie() {
        let context = context(
            Url::parse("https://r1.googlevideo.com/videoplayback?n=secret&sig=secret").unwrap(),
            Url::parse("https://www.youtube.com/base.js").unwrap(),
        );
        let safe_url = Url::parse("https://r1.googlevideo.com/videoplayback?n=secret").unwrap();
        let session = SabrSession::from_deciphered(
            context,
            reqwest::Client::new(),
            safe_url,
            StreamOptions::default(),
        )
        .unwrap();
        let debug = format!("{session:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("sig="));
    }

    #[tokio::test]
    async fn sends_abr_requests_and_preserves_playback_cookie() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/videoplayback", post(sabr_handler))
            .with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut context = context(
            Url::parse("https://r1.googlevideo.com/videoplayback?n=fixture").unwrap(),
            Url::parse("https://www.youtube.com/base.js").unwrap(),
        );
        context.track.duration_ms = 20_000;
        let local_url = Url::parse(&format!("http://{address}/videoplayback?n=fixture")).unwrap();
        let mut session = SabrSession::from_deciphered(
            context,
            reqwest::Client::new(),
            local_url,
            StreamOptions::default(),
        )
        .unwrap();

        let events = session.next_events().await.unwrap();
        assert!(matches!(events.first(), Some(WebmEvent::Init(_))));
        assert!(events.iter().any(|event| matches!(
            event,
            WebmEvent::Cluster {
                timecode_ms: 1_000,
                ..
            }
        )));
        assert!(session.next_events().await.unwrap().is_empty());
        assert!(session.next_events().await.unwrap().is_empty());
        assert!(session.is_finished());

        let requests = log.0.lock().unwrap();
        assert!(requests[0].0.contains("alr=yes"));
        assert!(requests[0].0.contains("rn=1"));
        assert!(
            requests[1]
                .1
                .windows(b"playback-cookie".len())
                .any(|window| window == b"playback-cookie")
        );
        drop(requests);
        server.abort();
    }

    #[tokio::test]
    async fn lookahead_preserves_order_and_recovers_from_an_invalid_prediction() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/videoplayback", post(sabr_handler))
            .with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = Url::parse(&format!("http://{address}/videoplayback")).unwrap();
        let mut session = SabrSession::from_deciphered(
            context(
                url.clone(),
                Url::parse("https://www.youtube.com/base.js").unwrap(),
            ),
            reqwest::Client::new(),
            url,
            StreamOptions::default(),
        )
        .unwrap();
        session.request_number = 2;
        session.has_init = true;
        session.segment_step = Some(1000);
        session.playback_cookie = Some(Bytes::from_static(b"previous-cookie"));
        // A later result is ready first. The next target must still be served first.
        for target_ms in [2000, 3000] {
            let task = tokio::spawn(async move {
                if target_ms == 2000 {
                    tokio::task::yield_now().await;
                }
                Ok(UmpResponse {
                    segments: vec![crate::protocol::UmpSegment {
                        itag: 251,
                        is_init: false,
                        sequence: target_ms / 1000,
                        start_ms: target_ms,
                        duration_ms: 1000,
                        payload: Bytes::new(),
                    }],
                    ..UmpResponse::default()
                })
            });
            session.lookahead.push_back(PendingRequest {
                target_ms,
                task: AbortOnDropHandle::new(task),
            });
        }
        session.context.track.duration_ms = 3000;
        let response = session.fetch_next_ump(2000).await.unwrap();
        assert_eq!(response.segments[0].start_ms, 2000);
        assert!(log.0.lock().unwrap().is_empty());
        session.fetch_next_ump(2500).await.unwrap();
        assert!(session.lookahead.is_empty());
        assert!(session.serial_only);
        let requests = log.0.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .1
                .windows(15)
                .any(|part| part == b"previous-cookie")
        );
        server.abort();
    }

    #[tokio::test]
    async fn lookahead_resumes_after_one_recovery_and_stops_after_repeated_failures() {
        let log = RequestLog::default();
        let app = Router::new()
            .route("/videoplayback", post(media_handler))
            .with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = Url::parse(&format!("http://{address}/videoplayback")).unwrap();
        let mut session = SabrSession::from_deciphered(
            context(
                url.clone(),
                Url::parse("https://www.youtube.com/base.js").unwrap(),
            ),
            reqwest::Client::new(),
            url,
            StreamOptions::default(),
        )
        .unwrap();
        session.context.track.duration_ms = 3_000;
        session.request_number = 2;
        session.has_init = true;
        session.segment_step = Some(1_000);

        session.lookahead.push_back(invalid_prediction(2_500));
        let response = session.fetch_next_ump(2_500).await.unwrap();
        assert_eq!(response.segments[0].start_ms, 2_500);
        assert_eq!(session.lookahead_failures, 1);
        assert!(
            !session.serial_only,
            "one speculative mismatch should allow lookahead to resume"
        );
        assert!(session.lookahead.is_empty());
        assert_eq!(log.0.lock().unwrap().len(), 1);

        session.lookahead_failures = MAX_LOOKAHEAD_FAILURES - 1;
        session.serial_only = true;
        session.lookahead.push_back(invalid_prediction(2_500));
        let response = session.fetch_next_ump(2_500).await.unwrap();
        assert_eq!(response.segments[0].start_ms, 2_500);
        assert_eq!(session.lookahead_failures, MAX_LOOKAHEAD_FAILURES);
        assert!(
            session.serial_only,
            "repeated speculative mismatches should keep the session serial"
        );
        server.abort();
    }

    #[tokio::test]
    async fn shared_sabr_client_reuses_connections_across_sessions() {
        let peers = PeerLog::default();
        let app = Router::new()
            .route("/videoplayback", post(peer_handler))
            .with_state(peers.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });

        let url = Url::parse(&format!("http://{address}/videoplayback")).unwrap();
        let http = new_sabr_http_client(Duration::from_secs(5)).unwrap();
        let player_url = Url::parse("https://www.youtube.com/base.js").unwrap();
        let first = SabrSession::from_deciphered(
            context(url.clone(), player_url.clone()),
            http.clone(),
            url.clone(),
            StreamOptions::default(),
        )
        .unwrap();
        let second = SabrSession::from_deciphered(
            context(url.clone(), player_url),
            http,
            url.clone(),
            StreamOptions::default(),
        )
        .unwrap();

        for session in [&first, &second] {
            SabrSession::send_with_redirects(&session.http, url.clone(), &Bytes::new(), 1)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
        }

        let peers = peers.0.lock().unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0], peers[1]);
        drop(peers);
        server.abort();
    }
}
