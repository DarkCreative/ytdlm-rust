mod assembler;
mod ebml;
mod seek;

use bytes::{Bytes, BytesMut};

use crate::{Result, normalize_speed};

pub use crate::speed::{
    MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED, build_atempo_filter, build_speed_filter,
    normalize_speed as normalize_playback_speed,
};
pub use assembler::{WebmClusterAssembler, WebmEvent, get_cluster_duration_ms};
pub use ebml::{EbmlVintInfo, WebmInitParts, read_ebml_id, read_ebml_vint, read_ebml_vint_info};
pub use seek::{
    BuiltSeekableWebm, ClusterFileRange, CuePoint, SeekableWebmInfo, build_seekable_webm_file,
    build_webm_cues, build_webm_seek_head, copy_and_patch_seekable_webm,
};

/// Encodes an EBML size VINT, optionally preserving a specific encoded width.
pub fn encode_ebml_vint(value: u64, fixed_width: Option<usize>) -> Result<Bytes> {
    ebml::encode_vint(value, fixed_width).map(Bytes::from)
}

/// Encodes an unsigned integer as a complete EBML element.
pub fn encode_ebml_uint(id: u64, value: u64) -> Result<Bytes> {
    ebml::encode_uint_element(id, value)
}

/// Parses a WebM init segment and patches its Info element for the given duration and speed.
pub fn parse_and_patch_webm_init(
    init: &[u8],
    duration_ms: u64,
    speed: f64,
) -> Result<WebmInitParts> {
    ebml::parse_init_parts(init, duration_ms, speed)
}

/// Returns whether an initialization segment is a valid supported audio WebM segment.
pub fn is_audio_init_segment(init: &[u8]) -> bool {
    init.len() >= 32 && ebml::parse_init_parts(init, 0, 1.0).is_ok()
}

/// Rewrites a WebM init segment for streaming, with an unknown-size Segment header.
pub fn build_streaming_init(init: &[u8], duration_ms: u64, speed: f64) -> Result<Bytes> {
    let speed = normalize_speed(speed);
    let parts = ebml::parse_init_parts(init, duration_ms, speed)?;
    Ok(streaming_init_from_parts(&parts))
}

fn streaming_init_from_parts(parts: &WebmInitParts) -> Bytes {
    let mut output = BytesMut::with_capacity(
        parts.ebml_header.len()
            + 12
            + parts.info.len()
            + parts.tracks.len()
            + parts.other.iter().map(Bytes::len).sum::<usize>(),
    );
    output.extend_from_slice(&parts.ebml_header);
    output.extend_from_slice(&[
        0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    ]);
    output.extend_from_slice(&parts.info);
    output.extend_from_slice(&parts.tracks);
    for element in &parts.other {
        output.extend_from_slice(element);
    }
    output.freeze()
}
