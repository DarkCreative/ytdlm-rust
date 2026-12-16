use std::collections::BTreeMap;

use bytes::{Bytes, BytesMut};

use crate::protocol::UmpSegment;
use crate::{Result, YtdlmError};

use super::ebml::{
    EBML_ID_CLUSTER, MAX_CLUSTER_BYTES, WebmInitParts, parse_element, parse_init_parts,
    read_ebml_id, read_ebml_vint, read_ebml_vint_info,
};
use super::streaming_init_from_parts;

/// Reads the WebM Cluster's approximate duration in milliseconds.
pub fn get_cluster_duration_ms(bytes: &[u8], cluster_start: usize) -> Result<u64> {
    let cluster = bytes
        .get(cluster_start..)
        .ok_or_else(|| media_error("WebM Cluster starts outside the provided buffer"))?;
    cluster_duration_ms(cluster)
}

pub(super) fn cluster_duration_ms(bytes: &[u8]) -> Result<u64> {
    cluster_metrics(bytes, 1_000_000).map(|(_, duration_ms)| duration_ms)
}

const CLUSTER_ID_BYTES: [u8; 4] = [0x1f, 0x43, 0xb6, 0x75];
const MAX_FEED_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebmEvent {
    Init(Bytes),
    Cluster {
        timecode_ms: u64,
        duration_ms: u64,
        bytes: Bytes,
    },
}

#[derive(Debug)]
pub struct WebmClusterAssembler {
    raw_init_segment: Option<Bytes>,
    init_segment: Option<Bytes>,
    init_parts: Option<WebmInitParts>,
    buffer: BytesMut,
    // The next child header in an open-ended Cluster, possibly beyond bytes received so far.
    next_child: usize,
    speed: f64,
    retain_clusters: bool,
    start_offset_ms: u64,
    clusters: BTreeMap<u64, Bytes>,
    cluster_sizes: BTreeMap<u64, usize>,
    cluster_durations: BTreeMap<u64, u64>,
    total_bytes: u64,
    total_cluster_duration_ms: u64,
    max_timecode_ms: u64,
    max_end_time_ms: u64,
    hint_start_ms: u64,
    hint_duration_ms: u64,
}

impl Default for WebmClusterAssembler {
    fn default() -> Self {
        Self::with_options(1.0, true, 0)
    }
}

impl WebmClusterAssembler {
    /// Creates an assembler that retains completed clusters, matching the JavaScript helper default.
    pub fn new(speed: f64) -> Self {
        Self::with_options(speed, true, 0)
    }

    /// Configures cluster retention and the time offset used for missing-range calculations.
    pub fn with_options(speed: f64, retain_clusters: bool, start_offset_ms: u64) -> Self {
        Self {
            raw_init_segment: None,
            init_segment: None,
            init_parts: None,
            buffer: BytesMut::new(),
            next_child: 0,
            speed: crate::normalize_speed(speed),
            retain_clusters,
            start_offset_ms,
            clusters: BTreeMap::new(),
            cluster_sizes: BTreeMap::new(),
            cluster_durations: BTreeMap::new(),
            total_bytes: 0,
            total_cluster_duration_ms: 0,
            max_timecode_ms: 0,
            max_end_time_ms: 0,
            hint_start_ms: 0,
            hint_duration_ms: 0,
        }
    }

    /// Creates a streaming assembler that discards completed cluster payloads.
    pub(crate) fn new_streaming(speed: f64) -> Self {
        Self::with_options(speed, false, 0)
    }

    /// Returns the original initialization segment before streaming patches are applied.
    pub fn raw_init_segment(&self) -> Option<&Bytes> {
        self.raw_init_segment.as_ref()
    }

    /// Returns the initialization segment patched for streaming playback.
    pub fn init_segment(&self) -> Option<&Bytes> {
        self.init_segment.as_ref()
    }

    pub const fn retains_clusters(&self) -> bool {
        self.retain_clusters
    }

    pub const fn start_offset_ms(&self) -> u64 {
        self.start_offset_ms
    }

    pub fn clusters(&self) -> &BTreeMap<u64, Bytes> {
        &self.clusters
    }

    pub fn cluster_sizes(&self) -> &BTreeMap<u64, usize> {
        &self.cluster_sizes
    }

    pub fn cluster_durations(&self) -> &BTreeMap<u64, u64> {
        &self.cluster_durations
    }

    pub fn clusters_count(&self) -> usize {
        self.cluster_durations.len()
    }

    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub const fn total_cluster_duration_ms(&self) -> u64 {
        self.total_cluster_duration_ms
    }

    pub const fn max_timecode_ms(&self) -> u64 {
        self.max_timecode_ms
    }

    pub const fn max_end_time_ms(&self) -> u64 {
        self.max_end_time_ms
    }

    pub fn feed(&mut self, segment: &UmpSegment) -> Result<Vec<WebmEvent>> {
        // A whole packet already belongs to Bytes. Share it with the stream consumer,
        // but don't pin a possibly much larger UMP response in a retaining assembler.
        let payload = &segment.payload;
        if !segment.is_init
            && self.init_segment.is_some()
            && self.buffer.is_empty()
            && payload.len() <= MAX_CLUSTER_BYTES
            && payload.starts_with(&CLUSTER_ID_BYTES)
            && let Ok(size) = read_ebml_vint_info(payload, 4)
            && !size.is_unknown
            && size.value == (payload.len() - 4 - size.length) as u64
        {
            self.hint_start_ms = segment.start_ms;
            self.hint_duration_ms = segment.duration_ms;
            // A retaining caller needs one right-sized allocation, not repeated
            // growth of a chunk buffer when a Cluster is larger than 64 KiB.
            let bytes = if self.retain_clusters {
                Bytes::copy_from_slice(payload)
            } else {
                payload.clone()
            };
            let event = self.cluster_event(bytes);
            self.hint_start_ms = 0;
            self.hint_duration_ms = 0;
            return Ok(event?.into_iter().collect());
        }
        self.feed_bytes(
            &segment.payload,
            segment.is_init,
            segment.start_ms,
            segment.duration_ms,
        )
    }

    /// Feeds raw initialization or cluster bytes with optional SABR timing hints.
    pub fn feed_bytes(
        &mut self,
        payload: &[u8],
        is_init: bool,
        start_ms: u64,
        duration_ms: u64,
    ) -> Result<Vec<WebmEvent>> {
        let mut events = Vec::new();
        if payload.is_empty() {
            return Ok(events);
        }
        let cluster_offset = if payload.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
            if let Some(offset) = find_cluster_start(payload, 4) {
                self.accept_init(&payload[..offset], &mut events)?;
                Some(offset)
            } else {
                // A single packet may finish the init and start a multi-byte Cluster
                // header. Prefer a valid complete init over guessing from its suffix.
                match self.accept_init(payload, &mut events) {
                    Ok(()) => None,
                    Err(error) => {
                        let keep = cluster_prefix_suffix_len(payload);
                        if keep == 0 {
                            return Err(error);
                        }
                        let offset = payload.len() - keep;
                        self.accept_init(&payload[..offset], &mut events)?;
                        Some(offset)
                    }
                }
            }
        } else if is_init {
            self.accept_init(payload, &mut events)?;
            None
        } else {
            if self.init_segment.is_none() {
                return Err(media_error(
                    "received a WebM Cluster before its initialization segment",
                ));
            }
            Some(0)
        };

        let Some(cluster_offset) = cluster_offset else {
            return Ok(events);
        };
        let cluster_data = &payload[cluster_offset..];
        if self.buffer.is_empty() {
            self.hint_start_ms = start_ms;
            self.hint_duration_ms = duration_ms;
        }
        for chunk in cluster_data.chunks(MAX_FEED_CHUNK) {
            self.buffer.extend_from_slice(chunk);
            self.process_buffer(false, &mut events)?;
        }
        Ok(events)
    }

    /// Flushes a final unknown-size Cluster and rejects incomplete fixed-size clusters.
    pub fn flush(&mut self) -> Result<Vec<WebmEvent>> {
        let mut events = Vec::new();
        self.process_buffer(true, &mut events)?;
        if !self.buffer.is_empty() {
            return Err(media_error(
                "WebM Cluster ended with an incomplete EBML header",
            ));
        }
        Ok(events)
    }

    /// Completes a final unknown-size Cluster and rejects an incomplete fixed-size Cluster.
    pub fn finish(&mut self) -> Result<Vec<WebmEvent>> {
        self.flush()
    }

    /// Returns the earliest time at which another media range is needed, if any.
    pub fn get_next_missing_time_ms(&mut self, duration_ms: u64) -> Result<Option<u64>> {
        self.flush()?;
        let min_timecode = self.start_offset_ms;
        let mut sorted = self
            .cluster_durations
            .iter()
            .filter_map(|(&timecode, &duration)| {
                (timecode.saturating_add(duration) > min_timecode).then_some((timecode, duration))
            });
        let Some((first_timecode, first_duration)) = sorted.next() else {
            return Ok(Some(min_timecode));
        };
        if first_timecode > min_timecode.saturating_add(1_500) {
            return Ok(Some(min_timecode));
        }

        let mut covered_end = first_timecode.saturating_add(first_duration);
        for (timecode, duration) in sorted {
            if timecode > covered_end.saturating_add(1_500) {
                return Ok(Some(covered_end.saturating_add(15)));
            }
            covered_end = covered_end.max(timecode.saturating_add(duration));
        }

        if duration_ms > 1_200 && covered_end < duration_ms - 1_200 {
            return Ok(Some(covered_end.saturating_add(15)));
        }
        Ok(None)
    }

    fn accept_init(&mut self, init: &[u8], events: &mut Vec<WebmEvent>) -> Result<()> {
        let parts = parse_init_parts(init, 0, self.speed)?;
        self.raw_init_segment = Some(Bytes::copy_from_slice(init));
        if self.init_segment.is_none() {
            let streaming_init = streaming_init_from_parts(&parts);
            self.init_segment = Some(streaming_init.clone());
            self.init_parts = Some(parts);
            events.push(WebmEvent::Init(streaming_init));
        }
        Ok(())
    }

    fn process_buffer(&mut self, final_chunk: bool, events: &mut Vec<WebmEvent>) -> Result<()> {
        loop {
            if self.buffer.len() < 5 {
                break;
            }
            let Some(cluster_start) = find_cluster_start(&self.buffer, 0) else {
                if self.buffer.len() > MAX_CLUSTER_BYTES {
                    return Err(media_error("WebM cluster buffer exceeds the size limit"));
                }
                if final_chunk {
                    if !self.buffer.is_empty() {
                        return Err(media_error(
                            "WebM Cluster ended with an incomplete EBML header",
                        ));
                    }
                    break;
                }
                let keep = cluster_prefix_suffix_len(&self.buffer);
                let discard = self.buffer.len().saturating_sub(keep);
                let _discarded = self.buffer.split_to(discard);
                break;
            };
            if cluster_start > 0 {
                let _discarded = self.buffer.split_to(cluster_start);
            }

            // find_cluster_start already required a complete, nonzero size prefix.
            let size = read_ebml_vint_info(&self.buffer, 4)?;
            let data_start = 4 + size.length;
            let total_len = if size.is_unknown {
                let next = self.unknown_cluster_end(data_start)?;
                // A complete child has already been bounded by unknown_cluster_end.
                // Waiting for the next ID/VINT can require up to eleven extra bytes.
                if next.is_none() && !final_chunk {
                    break;
                }
                let length = next.unwrap_or(self.buffer.len());
                if length > MAX_CLUSTER_BYTES {
                    return Err(media_error("WebM Cluster exceeds the size limit"));
                }
                length
            } else {
                let length = usize::try_from(size.value)
                    .ok()
                    .and_then(|len| data_start.checked_add(len))
                    .filter(|len| *len <= MAX_CLUSTER_BYTES)
                    .ok_or_else(|| media_error("WebM Cluster exceeds the size limit"))?;
                if self.buffer.len() < length {
                    if final_chunk {
                        return Err(media_error("WebM Cluster is truncated at end of stream"));
                    }
                    break;
                }
                length
            };
            self.next_child = 0;
            let bytes = self.buffer.split_to(total_len).freeze();
            if let Some(event) = self.cluster_event(bytes)? {
                events.push(event);
            }
            self.hint_start_ms = 0;
            self.hint_duration_ms = 0;
        }
        Ok(())
    }

    // In a SABR Cluster stream, find the next Cluster only at a sibling boundary.
    // Scanning frame data is quadratic across fragments and prone to false matches.
    fn unknown_cluster_end(&mut self, data_start: usize) -> Result<Option<usize>> {
        self.next_child = self.next_child.max(data_start);
        while let Some(&first) = self.buffer.get(self.next_child) {
            if first == 0 || first.leading_zeros() >= 4 {
                return Err(media_error("invalid WebM Cluster child ID"));
            }
            let size_offset = self.next_child + first.leading_zeros() as usize + 1;
            let Some(&prefix) = self.buffer.get(size_offset) else {
                break;
            };
            if prefix == 0 {
                return Err(media_error("invalid zero EBML size VINT"));
            }
            if self.buffer.len() - size_offset <= prefix.leading_zeros() as usize {
                break;
            }
            if self.buffer[self.next_child..].starts_with(&CLUSTER_ID_BYTES) {
                return Ok(Some(self.next_child));
            }
            let size = read_ebml_vint_info(&self.buffer, size_offset)?;
            if size.is_unknown {
                // WebM allows unknown lengths on Segment and Cluster, not their children.
                return Err(media_error("unknown-size WebM Cluster child"));
            }
            self.next_child = usize::try_from(size.value)
                .ok()
                .and_then(|len| (size_offset + size.length).checked_add(len))
                .filter(|end| *end <= MAX_CLUSTER_BYTES)
                .ok_or_else(|| media_error("WebM Cluster exceeds the size limit"))?;
        }
        Ok(None)
    }

    fn cluster_event(&mut self, bytes: Bytes) -> Result<Option<WebmEvent>> {
        let scale = self
            .init_parts
            .as_ref()
            .map_or(1_000_000, |parts| parts.timecode_scale_ns);
        let (timecode, block_duration) = cluster_metrics(&bytes, scale)?;
        let timecode_ms = timecode.unwrap_or(self.hint_start_ms);
        let duration_ms = block_duration.max(self.hint_duration_ms).max(100);
        let previous_size = self.cluster_sizes.get(&timecode_ms).copied().unwrap_or(0);
        if previous_size > 0 && previous_size >= bytes.len() {
            return Ok(None);
        }
        self.total_bytes = self
            .total_bytes
            .saturating_add(bytes.len().saturating_sub(previous_size) as u64);
        self.cluster_sizes.insert(timecode_ms, bytes.len());
        let previous_duration = self
            .cluster_durations
            .get(&timecode_ms)
            .copied()
            .unwrap_or(0);
        let best_duration = previous_duration.max(duration_ms);
        self.cluster_durations.insert(timecode_ms, best_duration);
        self.total_cluster_duration_ms = self
            .total_cluster_duration_ms
            .saturating_add(best_duration.saturating_sub(previous_duration));
        self.max_timecode_ms = self.max_timecode_ms.max(timecode_ms);
        self.max_end_time_ms = self
            .max_end_time_ms
            .max(timecode_ms.saturating_add(best_duration));
        if self.retain_clusters {
            self.clusters.insert(timecode_ms, bytes.clone());
        }
        if previous_size > 0 {
            return Ok(None);
        }
        Ok(Some(WebmEvent::Cluster {
            timecode_ms,
            duration_ms: best_duration,
            bytes,
        }))
    }
}

fn find_cluster_start(input: &[u8], start: usize) -> Option<usize> {
    let tail = input.get(start..)?;
    tail.windows(4)
        .enumerate()
        .find(|(pos, id)| {
            *id == CLUSTER_ID_BYTES
                && tail.get(pos + 4).is_some_and(|&prefix| {
                    prefix != 0 && tail.len() - pos - 4 > prefix.leading_zeros() as usize
                })
        })
        .map(|(pos, _)| pos + start)
}

fn cluster_prefix_suffix_len(input: &[u8]) -> usize {
    // Up to 4 bytes of ID and 7 bytes of an incomplete 8-byte size VINT.
    (1..=input.len().min(11))
        .rev()
        .find(|&len| {
            let suffix = &input[input.len() - len..];
            if len <= 4 {
                return CLUSTER_ID_BYTES.starts_with(suffix);
            }
            suffix.starts_with(&CLUSTER_ID_BYTES)
                && suffix[4] != 0
                && len - 4 <= suffix[4].leading_zeros() as usize
        })
        .unwrap_or(0)
}

fn cluster_metrics(bytes: &[u8], scale_ns: u64) -> Result<(Option<u64>, u64)> {
    let (cluster_id, id_width) = read_ebml_id(bytes, 0)?;
    if cluster_id != EBML_ID_CLUSTER {
        return Err(media_error("UMP audio payload is not a WebM Cluster"));
    }
    let size = read_ebml_vint_info(bytes, id_width)?;
    let size_offset = id_width + size.length;
    if !size.is_unknown {
        let declared_size = usize::try_from(size.value)
            .map_err(|_| media_error("WebM Cluster exceeds addressable memory"))?;
        if size_offset.checked_add(declared_size) != Some(bytes.len()) {
            return Err(media_error(
                "WebM Cluster payload length does not match its header",
            ));
        }
    }

    let mut position = size_offset;
    let mut timecode = None;
    let mut max_relative_ticks = 0_i64;
    while position < bytes.len() {
        if bytes[position] == 0xa3
            && let Some((delta, relative)) = simple_block(&bytes[position..])
        {
            max_relative_ticks = max_relative_ticks.max(relative);
            position += delta;
            continue;
        }
        let child = parse_element(bytes, position, bytes.len())?;
        if child.id == 0xe7 {
            timecode = Some(read_be_uint(&bytes[child.data_start..child.end])?);
        } else if child.id == 0xa3 {
            max_relative_ticks =
                max_relative_ticks.max(block_relative_time(&bytes[child.data_start..child.end])?);
        } else if child.id == 0xa0 {
            let mut block_position = child.data_start;
            while block_position < child.end {
                let block = parse_element(bytes, block_position, child.end)?;
                if block.id == 0xa1 {
                    max_relative_ticks = max_relative_ticks
                        .max(block_relative_time(&bytes[block.data_start..block.end])?);
                }
                if block.end <= block_position {
                    return Err(media_error("WebM BlockGroup parser made no progress"));
                }
                block_position = block.end;
            }
        }
        if child.end <= position {
            return Err(media_error("WebM Cluster parser made no progress"));
        }
        position = child.end;
    }
    let timecode_ms = timecode
        .map(|value| ticks_to_ms(value, scale_ns))
        .transpose()?;
    let relative_ms = ticks_to_ms(max_relative_ticks.max(0) as u64, scale_ns)?;
    Ok((timecode_ms, relative_ms.saturating_add(20)))
}

// Common SimpleBlock: short known size, one-byte track, two-byte time, flags.
// Fall back to the general EBML parser for uncommon widths, unknown or invalid data.
fn simple_block(input: &[u8]) -> Option<(usize, i64)> {
    let first = *input.get(1)?;
    let (start, len) = match first {
        0x80..=0xfe => (2, usize::from(first & 0x7f)),
        0x40..=0x7f => {
            let size = (usize::from(first & 0x3f) << 8) | usize::from(*input.get(2)?);
            if size == 0x3fff {
                return None;
            }
            (3, size)
        }
        _ => return None,
    };
    let block = input.get(start..start + len)?;
    if block.len() < 4 || block[0] < 0x80 {
        return None;
    }
    Some((
        start + len,
        i64::from(i16::from_be_bytes([block[1], block[2]])),
    ))
}

fn block_relative_time(block: &[u8]) -> Result<i64> {
    let (_, track_width) = read_ebml_vint(block, 0)?;
    let timestamp_offset = track_width;
    let timestamp_end = timestamp_offset
        .checked_add(2)
        .filter(|end| *end <= block.len())
        .ok_or_else(|| media_error("truncated WebM Block timestamp"))?;
    let timestamp = i16::from_be_bytes([block[timestamp_offset], block[timestamp_offset + 1]]);
    if timestamp_end >= block.len() {
        return Err(media_error("WebM Block is missing flags and frame data"));
    }
    Ok(i64::from(timestamp))
}

fn read_be_uint(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return Err(media_error("invalid WebM unsigned integer width"));
    }
    Ok(bytes
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte)))
}

fn ticks_to_ms(ticks: u64, scale_ns: u64) -> Result<u64> {
    let nanos = u128::from(ticks)
        .checked_mul(u128::from(scale_ns))
        .ok_or_else(|| media_error("WebM timestamp overflow"))?;
    let millis = (nanos + 500_000) / 1_000_000;
    u64::try_from(millis).map_err(|_| media_error("WebM timestamp exceeds u64 milliseconds"))
}

fn media_error(message: impl Into<String>) -> YtdlmError {
    YtdlmError::Media(message.into())
}
