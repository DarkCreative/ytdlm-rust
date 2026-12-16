use bytes::{Bytes, BytesMut};

use crate::{Result, YtdlmError, normalize_speed};

pub(crate) const MAX_INIT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_CLUSTER_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const EBML_ID_CLUSTER: u64 = 0x1f43_b675;
const EBML_ID_HEADER: u64 = 0x1a45_dfa3;
const EBML_ID_SEGMENT: u64 = 0x1853_8067;
const EBML_ID_INFO: u64 = 0x1549_a966;
const EBML_ID_TRACKS: u64 = 0x1654_ae6b;
const EBML_ID_SEEK_HEAD: u64 = 0x114d_9b74;
const EBML_ID_CUES: u64 = 0x1c53_bb6b;
const EBML_ID_VOID: u64 = 0xec;
const EBML_ID_DURATION: u64 = 0x4489;
const EBML_ID_TIMECODE_SCALE: u64 = 0x002a_d7b1;

#[derive(Debug, Clone, Copy)]
pub(crate) struct EbmlElement {
    pub id: u64,
    pub start: usize,
    pub data_start: usize,
    pub end: usize,
    pub unknown_size: bool,
}

/// Parsed WebM initialization elements with the Info element patched for a target duration/speed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebmInitParts {
    pub ebml_header: Bytes,
    pub info: Bytes,
    pub tracks: Bytes,
    pub other: Vec<Bytes>,
    pub timecode_scale_ns: u64,
    pub track_number: u64,
}

/// Value and encoded width of an EBML size VINT, including the unknown-size marker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EbmlVintInfo {
    pub value: u64,
    pub length: usize,
    pub is_unknown: bool,
}

pub fn read_ebml_vint(input: &[u8], offset: usize) -> Result<(u64, usize)> {
    let (value, width, _) = read_vint_info(input, offset)?;
    Ok((value, width))
}

pub fn read_ebml_vint_info(input: &[u8], offset: usize) -> Result<EbmlVintInfo> {
    let (value, length, is_unknown) = read_vint_info(input, offset)?;
    Ok(EbmlVintInfo {
        value,
        length,
        is_unknown,
    })
}

pub fn read_ebml_id(input: &[u8], offset: usize) -> Result<(u64, usize)> {
    let first = *input
        .get(offset)
        .ok_or_else(|| media_error("truncated EBML element ID"))?;
    if first == 0 {
        return Err(media_error("invalid zero EBML element ID"));
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 {
        return Err(media_error("EBML element ID exceeds four bytes"));
    }
    let end = offset
        .checked_add(width)
        .filter(|end| *end <= input.len())
        .ok_or_else(|| media_error("truncated EBML element ID"))?;
    let mut value = 0_u64;
    for byte in &input[offset..end] {
        value = (value << 8) | u64::from(*byte);
    }
    Ok((value, width))
}

pub(crate) fn read_vint_info(input: &[u8], offset: usize) -> Result<(u64, usize, bool)> {
    let first = *input
        .get(offset)
        .ok_or_else(|| media_error("truncated EBML size VINT"))?;
    if first == 0 {
        return Err(media_error("invalid zero EBML size VINT"));
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 {
        return Err(media_error("EBML size VINT exceeds eight bytes"));
    }
    let end = offset
        .checked_add(width)
        .filter(|end| *end <= input.len())
        .ok_or_else(|| media_error("truncated EBML size VINT"))?;
    let marker_mask = if width == 8 { 0 } else { 0xff_u8 >> width };
    let mut value = u64::from(first & marker_mask);
    for byte in &input[offset + 1..end] {
        value = (value << 8) | u64::from(*byte);
    }
    let value_bits = 7 * width;
    let unknown_value = (1_u128 << value_bits) - 1;
    let unknown = u128::from(value) == unknown_value;
    Ok((value, width, unknown))
}

pub(crate) fn parse_element(input: &[u8], start: usize, limit: usize) -> Result<EbmlElement> {
    if limit > input.len() || start >= limit {
        return Err(media_error("EBML element starts outside its parent bounds"));
    }
    let (id, id_width) = read_ebml_id(input, start)?;
    let size_offset = start
        .checked_add(id_width)
        .ok_or_else(|| media_error("EBML element offset overflow"))?;
    let (size, size_width, unknown_size) = read_vint_info(input, size_offset)?;
    let data_start = size_offset
        .checked_add(size_width)
        .ok_or_else(|| media_error("EBML element offset overflow"))?;
    if data_start > limit {
        return Err(media_error("truncated EBML element header"));
    }
    let end = if unknown_size {
        limit
    } else {
        data_start
            .checked_add(
                usize::try_from(size).map_err(|_| media_error("EBML element is too large"))?,
            )
            .filter(|end| *end <= limit)
            .ok_or_else(|| media_error("truncated EBML element payload"))?
    };
    Ok(EbmlElement {
        id,
        start,
        data_start,
        end,
        unknown_size,
    })
}

fn parse_segment_prefix(input: &[u8], start: usize, limit: usize) -> Result<EbmlElement> {
    if limit > input.len() || start >= limit {
        return Err(media_error("EBML Segment starts outside its parent bounds"));
    }
    let (id, id_width) = read_ebml_id(input, start)?;
    let size_offset = start
        .checked_add(id_width)
        .ok_or_else(|| media_error("EBML Segment offset overflow"))?;
    let (size, size_width, unknown_size) = read_vint_info(input, size_offset)?;
    let data_start = size_offset
        .checked_add(size_width)
        .ok_or_else(|| media_error("EBML Segment offset overflow"))?;
    if data_start > limit {
        return Err(media_error("truncated EBML Segment header"));
    }
    let end = if unknown_size {
        limit
    } else {
        let declared_end = data_start
            .checked_add(
                usize::try_from(size).map_err(|_| media_error("EBML Segment is too large"))?,
            )
            .ok_or_else(|| media_error("EBML Segment length overflow"))?;
        // SABR supplies only the init prefix, while this size describes the full WebM Segment.
        declared_end.min(limit)
    };
    Ok(EbmlElement {
        id,
        start,
        data_start,
        end,
        unknown_size,
    })
}

pub(crate) fn parse_init_parts(init: &[u8], duration_ms: u64, speed: f64) -> Result<WebmInitParts> {
    if init.len() > MAX_INIT_BYTES {
        return Err(media_error(
            "WebM initialization segment exceeds the size limit",
        ));
    }
    if init.len() < 16 {
        return Err(media_error("WebM initialization segment is truncated"));
    }

    let header = parse_element(init, 0, init.len())?;
    if header.id != EBML_ID_HEADER {
        return Err(media_error(
            "WebM initialization segment has no EBML header",
        ));
    }
    let segment = parse_segment_prefix(init, header.end, init.len())?;
    if segment.id != EBML_ID_SEGMENT {
        return Err(media_error(
            "WebM initialization segment has no Segment element",
        ));
    }

    let mut info = None;
    let mut tracks = None;
    let mut other = Vec::new();
    let mut timecode_scale_ns = 1_000_000_u64;
    let mut position = segment.data_start;
    while position < segment.end {
        let element = parse_element(init, position, segment.end)?;
        if element.id == EBML_ID_CLUSTER {
            break;
        }
        match element.id {
            EBML_ID_INFO => {
                let (patched, scale) = patch_info(init, element, duration_ms, speed)?;
                info = Some(patched);
                timecode_scale_ns = scale;
            }
            EBML_ID_TRACKS => {
                tracks = Some(Bytes::copy_from_slice(&init[element.start..element.end]))
            }
            EBML_ID_SEEK_HEAD | EBML_ID_CUES | EBML_ID_VOID => {}
            _ => other.push(Bytes::copy_from_slice(&init[element.start..element.end])),
        }
        if element.end <= position {
            return Err(media_error("EBML parser made no progress"));
        }
        position = element.end;
        if element.unknown_size {
            break;
        }
    }

    let info = info.ok_or_else(|| media_error("WebM initialization has no Info element"))?;
    let tracks = tracks.ok_or_else(|| media_error("WebM initialization has no Tracks element"))?;
    if has_encrypted_content_encoding(init) {
        return Err(media_error("encrypted WebM tracks are not supported"));
    }
    if !contains_audio_codec(&tracks) {
        return Err(media_error(
            "WebM initialization does not contain a supported audio track",
        ));
    }
    let track_number = read_track_number(&tracks).unwrap_or(1);

    Ok(WebmInitParts {
        ebml_header: Bytes::copy_from_slice(&init[..header.end]),
        info,
        tracks,
        other,
        timecode_scale_ns,
        track_number,
    })
}

pub(crate) fn patch_info(
    input: &[u8],
    info: EbmlElement,
    duration_ms: u64,
    speed: f64,
) -> Result<(Bytes, u64)> {
    let speed = normalize_speed(speed);
    let mut children = Vec::<Bytes>::new();
    let mut source_scale = 1_000_000_u64;
    let mut valid_scale_found = false;
    let mut position = info.data_start;
    while position < info.end {
        let child = parse_element(input, position, info.end)?;
        let mut keep_child = child.id != EBML_ID_DURATION;
        if child.id == EBML_ID_TIMECODE_SCALE {
            if let Some(scale) =
                read_unsigned(&input[child.data_start..child.end]).filter(|scale| *scale > 0)
            {
                source_scale = scale;
                valid_scale_found = true;
            } else {
                keep_child = false;
            }
            if speed != 1.0 {
                keep_child = false;
            }
        }
        if keep_child {
            children.push(Bytes::copy_from_slice(&input[child.start..child.end]));
        }
        if child.end <= position {
            return Err(media_error("EBML Info parser made no progress"));
        }
        position = child.end;
        if child.unknown_size {
            break;
        }
    }

    let output_scale = if speed != 1.0 {
        ((source_scale as f64 / speed).round() as u64).max(1_000)
    } else {
        source_scale.max(1)
    };
    if speed != 1.0 || !valid_scale_found {
        children.insert(
            0,
            encode_uint_element(EBML_ID_TIMECODE_SCALE, output_scale)?,
        );
    }
    if duration_ms > 0 {
        let duration_ticks = duration_ms as f64 * 1_000_000.0 / source_scale.max(1) as f64;
        if !duration_ticks.is_finite() {
            return Err(media_error("WebM Duration is outside the supported range"));
        }
        let mut duration = Vec::with_capacity(11);
        duration.extend(id_bytes(EBML_ID_DURATION)?);
        duration.push(0x88);
        duration.extend(duration_ticks.to_be_bytes());
        children.push(Bytes::from(duration));
    }

    let payload_len = children
        .iter()
        .try_fold(0_usize, |sum, child| sum.checked_add(child.len()))
        .ok_or_else(|| media_error("WebM Info size overflow"))?;
    let mut output = BytesMut::new();
    append_element_header(&mut output, EBML_ID_INFO, payload_len as u64)?;
    for child in children {
        output.extend_from_slice(&child);
    }
    Ok((output.freeze(), output_scale))
}

pub(crate) fn encode_uint_element(id: u64, value: u64) -> Result<Bytes> {
    let width = if value == 0 {
        1
    } else {
        (64 - value.leading_zeros()).div_ceil(8) as usize
    };
    let mut payload = Vec::with_capacity(width);
    for shift in (0..width).rev() {
        payload.push((value >> (shift * 8)) as u8);
    }
    let mut element = BytesMut::new();
    append_element_header(&mut element, id, payload.len() as u64)?;
    element.extend_from_slice(&payload);
    Ok(element.freeze())
}

pub(crate) fn append_element_header(output: &mut BytesMut, id: u64, size: u64) -> Result<()> {
    output.extend_from_slice(&id_bytes(id)?);
    output.extend_from_slice(&encode_vint(size, None)?);
    Ok(())
}

pub(crate) fn id_bytes(id: u64) -> Result<Vec<u8>> {
    let width = if id > 0xffff_ffff {
        return Err(media_error("EBML element ID exceeds four bytes"));
    } else if id > 0x00ff_ffff {
        4
    } else if id > 0xffff {
        3
    } else if id > 0xff {
        2
    } else {
        1
    };
    let bytes = id.to_be_bytes();
    Ok(bytes[8 - width..].to_vec())
}

pub(crate) fn encode_vint(value: u64, fixed_width: Option<usize>) -> Result<Vec<u8>> {
    let width = if let Some(width) = fixed_width {
        if !(1..=8).contains(&width) {
            return Err(media_error(
                "EBML VINT width must be between one and eight bytes",
            ));
        }
        width
    } else {
        (1..=8)
            .find(|width| u128::from(value) < ((1_u128 << (7 * width)) - 1))
            .ok_or_else(|| media_error("value cannot be encoded as an EBML VINT"))?
    };
    let max_value = (1_u128 << (7 * width)) - 1;
    if u128::from(value) >= max_value {
        return Err(media_error("value exceeds the selected EBML VINT width"));
    }
    let marker = 1_u8 << (8 - width);
    let mut bytes = vec![0_u8; width];
    let value_bytes = value.to_be_bytes();
    bytes.copy_from_slice(&value_bytes[8 - width..]);
    bytes[0] &= !marker;
    bytes[0] |= marker;
    Ok(bytes)
}

fn read_unsigned(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte)),
    )
}

fn read_track_number(tracks: &[u8]) -> Option<u64> {
    let root = parse_element(tracks, 0, tracks.len()).ok()?;
    let mut position = root.data_start;
    while position < root.end {
        let track_entry = parse_element(tracks, position, root.end).ok()?;
        if track_entry.id == 0xae {
            let mut child_position = track_entry.data_start;
            while child_position < track_entry.end {
                let child = parse_element(tracks, child_position, track_entry.end).ok()?;
                if child.id == 0xd7 {
                    return read_unsigned(&tracks[child.data_start..child.end]);
                }
                if child.end <= child_position {
                    break;
                }
                child_position = child.end;
            }
        }
        if track_entry.end <= position {
            break;
        }
        position = track_entry.end;
    }
    None
}

fn contains_audio_codec(tracks: &[u8]) -> bool {
    tracks.windows(6).any(|window| window == b"A_OPUS")
        || tracks.windows(8).any(|window| window == b"A_VORBIS")
        || tracks.windows(5).any(|window| window == b"A_AAC")
        || tracks.windows(3).any(|window| window == [0x83, 0x81, 0x02])
}

fn has_encrypted_content_encoding(init: &[u8]) -> bool {
    init.windows(2).enumerate().any(|(index, bytes)| {
        if bytes != [0x6d, 0x80] {
            return false;
        }
        let offset = index + 2;
        let Ok((size, width, unknown)) = read_vint_info(init, offset) else {
            return false;
        };
        !unknown && size > 0 && size < 512 && offset + width + size as usize <= init.len()
    })
}

fn media_error(message: impl Into<String>) -> YtdlmError {
    YtdlmError::Media(message.into())
}
