//! Bounded protobuf helpers and the YouTube UMP/SABR response demultiplexer.

use std::{collections::HashMap, fmt};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::{BufMut, Bytes, BytesMut};
use url::Url;

use crate::{Result, YtdlmError};

const MAX_PROTO_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_UMP_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_UMP_PART_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROTO_FIELDS: usize = 100_000;
const MAX_REDIRECT_URL_BYTES: usize = 4_096;
/// Audio itags accepted as audio payloads in UMP media headers.
pub const UMP_AUDIO_ITAGS: [u32; 8] = [774, 251, 250, 249, 141, 140, 139, 171];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed32(&'a [u8]),
    Fixed64(&'a [u8]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtoField<'a> {
    pub number: u32,
    pub value: ProtoValue<'a>,
}

impl<'a> ProtoField<'a> {
    pub const fn varint(self) -> Option<u64> {
        match self.value {
            ProtoValue::Varint(value) => Some(value),
            _ => None,
        }
    }

    pub const fn bytes(self) -> Option<&'a [u8]> {
        match self.value {
            ProtoValue::Bytes(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UmpSegment {
    pub itag: u32,
    pub is_init: bool,
    pub sequence: u64,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub payload: Bytes,
}

#[derive(Clone, Default)]
pub struct UmpResponse {
    pub segments: Vec<UmpSegment>,
    pub next_playback_cookie: Option<Bytes>,
    pub redirect_url: Option<Url>,
    pub sabr_error: Option<String>,
}

impl fmt::Debug for UmpResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redirect = self.redirect_url.as_ref().map(|url| {
            format!(
                "{}://{}{}",
                url.scheme(),
                url.host_str().unwrap_or(""),
                url.path()
            )
        });
        formatter
            .debug_struct("UmpResponse")
            .field("segment_count", &self.segments.len())
            .field(
                "next_playback_cookie",
                &self.next_playback_cookie.as_ref().map(|_| "[REDACTED]"),
            )
            .field("redirect_url", &redirect)
            .field("sabr_error", &self.sabr_error)
            .finish()
    }
}

/// Reads a standard protobuf varint, advancing `offset` only on success.
pub fn read_varint(input: &[u8], offset: &mut usize) -> Result<u64> {
    let start = *offset;
    let mut cursor = start;
    let mut value = 0_u64;

    for index in 0..10 {
        let byte = *input
            .get(cursor)
            .ok_or_else(|| protocol_error("truncated protobuf varint"))?;
        cursor += 1;

        if index == 9 && byte > 1 {
            return Err(protocol_error("protobuf varint overflows u64"));
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            *offset = cursor;
            return Ok(value);
        }
    }

    Err(protocol_error("protobuf varint is longer than 10 bytes"))
}

pub fn encode_varint(value: u64) -> Vec<u8> {
    let mut output = Vec::with_capacity(10);
    put_varint(&mut output, value);
    output
}

fn put_varint(output: &mut impl BufMut, mut value: u64) {
    while value >= 0x80 {
        output.put_u8(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    output.put_u8(value as u8);
}

/// Concatenates byte chunks into a bounded, shared byte buffer.
pub fn concat_chunks(chunks: &[Bytes]) -> Result<Bytes> {
    let total = chunks
        .iter()
        .try_fold(0_usize, |total, chunk| total.checked_add(chunk.len()))
        .ok_or_else(|| protocol_error("protobuf chunk size overflow"))?;
    ensure_message_size(total)?;

    let mut output = BytesMut::with_capacity(total);
    for chunk in chunks {
        output.extend_from_slice(chunk);
    }
    Ok(output.freeze())
}

/// Decodes standard or URL-safe Base64, accepting optional padding and ASCII whitespace.
pub fn decode_base64(input: &str) -> Result<Bytes> {
    if input.len() > MAX_PROTO_MESSAGE_BYTES.saturating_mul(2) {
        return Err(protocol_error("Base64 input exceeds the size limit"));
    }
    let mut normalized = Vec::with_capacity(input.len());
    for byte in input.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        normalized.push(match byte {
            b'+' => b'-',
            b'/' => b'_',
            other => other,
        });
    }
    while normalized.last() == Some(&b'=') {
        normalized.pop();
    }
    if normalized.contains(&b'=') {
        return Err(protocol_error(
            "Base64 padding appears before the end of input",
        ));
    }

    let decoded = URL_SAFE_NO_PAD
        .decode(&normalized)
        .map_err(|_| protocol_error("invalid Base64 input"))?;
    ensure_message_size(decoded.len())?;
    Ok(Bytes::from(decoded))
}

/// Encodes a length-delimited protobuf field, rejecting invalid field numbers and oversized data.
pub fn wrap_length_delimited(field_number: u64, payload: &[u8]) -> Result<Bytes> {
    validate_field_number(field_number)?;
    ensure_message_size(payload.len())?;
    let tag = (field_number << 3) | 2;
    // A validated tag fits five bytes; bounded payload lengths fit four.
    let mut output = BytesMut::with_capacity(payload.len() + 9);
    put_varint(&mut output, tag);
    put_varint(&mut output, payload.len() as u64);
    output.extend_from_slice(payload);
    Ok(output.freeze())
}

/// Parses wire types 0, 1, 2, and 5 with strict bounds checking.
pub fn parse_fields(input: &[u8]) -> Result<Vec<ProtoField<'_>>> {
    let mut fields = Vec::new();
    visit_fields(input, |field| fields.push(field))?;
    Ok(fields)
}

fn visit_fields<'a>(input: &'a [u8], mut visit: impl FnMut(ProtoField<'a>)) -> Result<()> {
    ensure_message_size(input.len())?;
    let mut offset = 0;
    let mut count = 0;
    while offset < input.len() {
        if count >= MAX_PROTO_FIELDS {
            return Err(protocol_error("protobuf message contains too many fields"));
        }
        let tag = read_varint(input, &mut offset)?;
        if tag > u64::from(u32::MAX) {
            return Err(protocol_error(
                "protobuf tag exceeds the supported field range",
            ));
        }
        let field_number = tag >> 3;
        let wire_type = (tag & 7) as u8;
        validate_field_number(field_number)?;

        let value = match wire_type {
            0 => ProtoValue::Varint(read_varint(input, &mut offset)?),
            1 => ProtoValue::Fixed64(take(input, &mut offset, 8)?),
            2 => {
                let length = read_varint(input, &mut offset)?;
                let length = usize::try_from(length)
                    .map_err(|_| protocol_error("protobuf field length is too large"))?;
                if length > MAX_PROTO_MESSAGE_BYTES {
                    return Err(protocol_error("protobuf field exceeds the size limit"));
                }
                ProtoValue::Bytes(take(input, &mut offset, length)?)
            }
            5 => ProtoValue::Fixed32(take(input, &mut offset, 4)?),
            _ => return Err(protocol_error("unsupported protobuf wire type")),
        };

        visit(ProtoField {
            number: field_number as u32,
            value,
        });
        count += 1;
    }
    Ok(())
}

pub fn build_format_id_msg(itag: u32, last_modified: u64, xtags: Option<&str>) -> Result<Bytes> {
    let mut output = BytesMut::with_capacity(32);
    append_varint_field(&mut output, 1, u64::from(itag))?;
    append_varint_field(&mut output, 2, last_modified)?;
    if let Some(xtags) = xtags.filter(|value| !value.is_empty()) {
        append_bytes_field(&mut output, 3, xtags.as_bytes())?;
    }
    Ok(output.freeze())
}

pub fn build_client_info_msg(
    client_version: &str,
    language: &str,
    country: &str,
    client_name_id: u32,
) -> Result<Bytes> {
    let mut output =
        BytesMut::with_capacity(client_version.len() + language.len() + country.len() + 24);
    append_bytes_field(&mut output, 1, language.as_bytes())?;
    append_bytes_field(&mut output, 2, country.as_bytes())?;
    append_varint_field(&mut output, 16, u64::from(client_name_id))?;
    append_bytes_field(&mut output, 17, client_version.as_bytes())?;
    Ok(output.freeze())
}

/// Builds the nested ABR request used by a SABR UMP session.
pub fn build_abr_request(
    ustreamer_config: &[u8],
    format_id: &[u8],
    client_info: &[u8],
    has_init: bool,
    player_time_ms: u64,
    playback_cookie: Option<&[u8]>,
) -> Result<Bytes> {
    ensure_message_size(ustreamer_config.len())?;
    ensure_message_size(format_id.len())?;
    ensure_message_size(client_info.len())?;
    if let Some(cookie) = playback_cookie {
        ensure_message_size(cookie.len())?;
    }

    let mut client_state = BytesMut::with_capacity(24);
    append_varint_field(&mut client_state, 28, player_time_ms)?;
    append_varint_field(&mut client_state, 40, 1)?;

    let mut request = BytesMut::new();
    append_bytes_field(&mut request, 1, &client_state)?;
    if has_init {
        append_bytes_field(&mut request, 2, format_id)?;
    }
    append_bytes_field(&mut request, 5, ustreamer_config)?;
    append_bytes_field(&mut request, 16, format_id)?;

    let mut session_context = BytesMut::new();
    append_bytes_field(&mut session_context, 1, client_info)?;
    if let Some(cookie) = playback_cookie.filter(|value| !value.is_empty()) {
        append_bytes_field(&mut session_context, 3, cookie)?;
    }
    append_bytes_field(&mut request, 19, &session_context)?;
    ensure_message_size(request.len())?;
    Ok(request.freeze())
}

/// Demultiplexes a bounded UMP response, retaining payload slices where possible.
pub fn demux_ump(input: Bytes, target_itag: u32) -> Result<UmpResponse> {
    if input.len() > MAX_UMP_RESPONSE_BYTES {
        return Err(protocol_error("UMP response exceeds the size limit"));
    }

    let mut response = UmpResponse::default();
    let mut headers = Vec::<MediaHeader>::new();
    let mut header_indices = HashMap::<u32, usize>::new();
    let mut offset = 0;

    while offset < input.len() {
        let part_type = read_ump_varint(&input, &mut offset)?;
        let part_size = read_ump_varint(&input, &mut offset)? as usize;
        if part_size > MAX_UMP_PART_BYTES {
            return Err(protocol_error("UMP part exceeds the size limit"));
        }
        let payload_end = offset
            .checked_add(part_size)
            .filter(|end| *end <= input.len())
            .ok_or_else(|| protocol_error("UMP part is truncated"))?;
        let payload = &input[offset..payload_end];

        match part_type {
            20 => {
                let header = parse_media_header(payload)?;
                if let Some(index) = header_indices.get(&header.id).copied() {
                    headers[index] = header;
                } else {
                    header_indices.insert(header.id, headers.len());
                    headers.push(header);
                }
            }
            21 => {
                let mut media_offset = 0;
                let header_id = read_ump_varint(payload, &mut media_offset)?;
                if let Some(index) = header_indices.get(&header_id).copied() {
                    let header = &mut headers[index];
                    if matches_target(header.itag, target_itag) && media_offset < payload.len() {
                        header
                            .payloads
                            .push(input.slice(offset + media_offset..payload_end));
                    }
                }
            }
            35 => {
                for field in parse_fields(payload)? {
                    if field.number == 7 {
                        if let Some(cookie) = field.bytes() {
                            response.next_playback_cookie = Some(Bytes::copy_from_slice(cookie));
                            break;
                        }
                    }
                }
            }
            33 | 42 | 43 => {
                let mut found_redirect = false;
                for field in parse_fields(payload)? {
                    if field.number == 1 {
                        if let Some(candidate) = field.bytes() {
                            if let Some(url) = parse_redirect(candidate) {
                                response.redirect_url = Some(url);
                                found_redirect = true;
                                break;
                            }
                        }
                    }
                }
                if !found_redirect && (part_type == 42 || part_type == 43) {
                    response.sabr_error = Some(format!("SABR error in UMP part {part_type}"));
                }
            }
            _ => {}
        }
        offset = payload_end;
    }

    for header in headers {
        if !matches_target(header.itag, target_itag) || header.payloads.is_empty() {
            continue;
        }
        let payload = join_payloads(header.payloads)?;
        let begins_with_ebml = payload.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]);
        response.segments.push(UmpSegment {
            itag: if header.itag == 0 {
                target_itag
            } else {
                header.itag
            },
            is_init: header.is_init || begins_with_ebml,
            sequence: header.sequence,
            start_ms: header.start_ms,
            duration_ms: header.duration_ms,
            payload,
        });
    }

    Ok(response)
}

#[derive(Debug)]
struct MediaHeader {
    id: u32,
    itag: u32,
    is_init: bool,
    sequence: u64,
    start_ms: u64,
    duration_ms: u64,
    payloads: Vec<Bytes>,
}

fn parse_media_header(payload: &[u8]) -> Result<MediaHeader> {
    // Retain only the first occurrence of each relevant id, while still validating
    // the entire message (including fields past the last one we need).
    let mut fields = [None; 15];
    visit_fields(payload, |field| {
        if let Some(slot) = fields.get_mut(field.number as usize) {
            slot.get_or_insert(field);
        }
    })?;
    let varint = |n: usize| fields[n].and_then(ProtoField::varint);
    let id = varint(1)
        .unwrap_or(0)
        .try_into()
        .map_err(|_| protocol_error("UMP media header id exceeds u32"))?;
    let mut itag = varint(3).unwrap_or(0);
    if itag == 0 {
        if let Some(format_bytes) = fields[13].and_then(ProtoField::bytes) {
            let format_fields = parse_fields(format_bytes)?;
            itag = first_varint(&format_fields, 1).unwrap_or(0);
        }
    }
    let itag = itag
        .try_into()
        .map_err(|_| protocol_error("UMP itag exceeds u32"))?;
    let mut start_ms = varint(11).unwrap_or(0);
    let mut duration_ms = varint(12).unwrap_or(0);

    if (start_ms == 0 || duration_ms == 0)
        && let Some(time_range) = fields[14].and_then(ProtoField::bytes)
    {
        let range_fields = parse_fields(time_range)?;
        let start = first_varint(&range_fields, 1).unwrap_or(0);
        let duration = first_varint(&range_fields, 2).unwrap_or(0);
        let scale = first_varint(&range_fields, 3).unwrap_or(1_000);
        if scale > 0 {
            if start_ms == 0 && start > 0 {
                start_ms = scale_ticks_to_ms(start, scale);
            }
            if duration_ms == 0 && duration > 0 {
                duration_ms = scale_ticks_to_ms(duration, scale);
            }
        }
    }

    Ok(MediaHeader {
        id,
        itag,
        is_init: varint(8) == Some(1),
        sequence: varint(9).unwrap_or(0),
        start_ms,
        duration_ms,
        payloads: Vec::new(),
    })
}

fn scale_ticks_to_ms(value: u64, scale: u64) -> u64 {
    let scaled = (u128::from(value) * 1_000 + u128::from(scale) / 2) / u128::from(scale);
    scaled.min(u128::from(u64::MAX)) as u64
}

fn first_varint(fields: &[ProtoField<'_>], number: u32) -> Option<u64> {
    fields
        .iter()
        .find(|field| field.number == number)
        .and_then(|field| field.varint())
}

fn matches_target(itag: u32, target_itag: u32) -> bool {
    if target_itag == 774 {
        itag == 774
    } else {
        itag == target_itag || UMP_AUDIO_ITAGS.contains(&itag)
    }
}

fn parse_redirect(candidate: &[u8]) -> Option<Url> {
    if candidate.len() <= 24 || candidate.len() >= MAX_REDIRECT_URL_BYTES {
        return None;
    }
    let candidate = std::str::from_utf8(candidate).ok()?;
    let url = Url::parse(candidate).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "https"
        && (host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/videoplayback"
        && url.query().is_some())
    .then_some(url)
}

fn join_payloads(mut payloads: Vec<Bytes>) -> Result<Bytes> {
    if payloads.len() == 1 {
        return Ok(payloads.pop().unwrap_or_default());
    }
    let total = payloads
        .iter()
        .try_fold(0_usize, |total, payload| total.checked_add(payload.len()))
        .ok_or_else(|| protocol_error("UMP media payload size overflow"))?;
    if total > MAX_UMP_RESPONSE_BYTES {
        return Err(protocol_error(
            "assembled UMP media payload exceeds the size limit",
        ));
    }
    let mut joined = BytesMut::with_capacity(total);
    for payload in payloads {
        joined.extend_from_slice(&payload);
    }
    Ok(joined.freeze())
}

/// Reads a UMP varint and advances `offset` only after a complete value is available.
pub fn read_ump_varint(input: &[u8], offset: &mut usize) -> Result<u32> {
    let first = *input
        .get(*offset)
        .ok_or_else(|| protocol_error("truncated UMP varint"))?;
    let count = if first & 0x80 == 0 {
        1
    } else if first & 0xc0 == 0x80 {
        2
    } else if first & 0xe0 == 0xc0 {
        3
    } else if first & 0xf0 == 0xe0 {
        4
    } else {
        5
    };
    let end = offset
        .checked_add(count)
        .filter(|end| *end <= input.len())
        .ok_or_else(|| protocol_error("truncated UMP varint"))?;
    let bytes = &input[*offset..end];
    let value = match count {
        1 => u32::from(bytes[0]),
        2 => u32::from(bytes[0] & 0x3f) | (u32::from(bytes[1]) << 6),
        3 => u32::from(bytes[0] & 0x1f) | (u32::from(bytes[1]) << 5) | (u32::from(bytes[2]) << 13),
        4 => {
            u32::from(bytes[0] & 0x0f)
                | (u32::from(bytes[1]) << 4)
                | (u32::from(bytes[2]) << 12)
                | (u32::from(bytes[3]) << 20)
        }
        _ => u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
    };
    *offset = end;
    Ok(value)
}

fn append_varint_field(output: &mut BytesMut, field_number: u64, value: u64) -> Result<()> {
    validate_field_number(field_number)?;
    put_varint(output, field_number << 3);
    put_varint(output, value);
    ensure_message_size(output.len())
}

fn append_bytes_field(output: &mut BytesMut, field_number: u64, value: &[u8]) -> Result<()> {
    validate_field_number(field_number)?;
    ensure_message_size(value.len())?;
    put_varint(output, (field_number << 3) | 2);
    put_varint(output, value.len() as u64);
    output.extend_from_slice(value);
    ensure_message_size(output.len())
}

fn validate_field_number(number: u64) -> Result<()> {
    if !(1..=0x1fff_ffff).contains(&number) {
        return Err(protocol_error(
            "protobuf field number is outside the valid range",
        ));
    }
    Ok(())
}

fn ensure_message_size(size: usize) -> Result<()> {
    if size > MAX_PROTO_MESSAGE_BYTES {
        return Err(protocol_error("protobuf message exceeds the size limit"));
    }
    Ok(())
}

fn take<'a>(input: &'a [u8], offset: &mut usize, length: usize) -> Result<&'a [u8]> {
    let end = offset
        .checked_add(length)
        .filter(|end| *end <= input.len())
        .ok_or_else(|| protocol_error("truncated protobuf field"))?;
    let value = &input[*offset..end];
    *offset = end;
    Ok(value)
}

fn protocol_error(message: impl Into<String>) -> YtdlmError {
    YtdlmError::Protocol(message.into())
}
