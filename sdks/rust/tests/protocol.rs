use bytes::Bytes;
use ytdlm_rs::protocol::{
    UMP_AUDIO_ITAGS, build_abr_request, build_client_info_msg, build_format_id_msg, concat_chunks,
    decode_base64, demux_ump, encode_varint, parse_fields, read_ump_varint, read_varint,
    wrap_length_delimited,
};

fn field_varint(field: u64, value: u64) -> Vec<u8> {
    let mut bytes = encode_varint((field << 3) | 0);
    bytes.extend(encode_varint(value));
    bytes
}

fn field_bytes(field: u64, value: &[u8]) -> Vec<u8> {
    wrap_length_delimited(field, value).unwrap().to_vec()
}

fn ump_varint(value: u32) -> Vec<u8> {
    if value < 0x80 {
        vec![value as u8]
    } else if value < 0x4000 {
        vec![((value & 0x3f) | 0x80) as u8, (value >> 6) as u8]
    } else {
        panic!("fixture value too large")
    }
}

fn ump_part(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut part = ump_varint(kind);
    part.extend(ump_varint(payload.len() as u32));
    part.extend(payload);
    part
}

#[test]
fn round_trips_protobuf_varint_boundaries() {
    for value in [0, 1, 127, 128, 16_383, 16_384, u32::MAX as u64, u64::MAX] {
        let encoded = encode_varint(value);
        let mut offset = 0;
        assert_eq!(read_varint(&encoded, &mut offset).unwrap(), value);
        assert_eq!(offset, encoded.len());
    }
}

#[test]
fn rejects_truncated_and_overflowing_varints() {
    let mut offset = 0;
    assert!(read_varint(&[0x80], &mut offset).is_err());
    let mut offset = 0;
    assert!(read_varint(&[0x80; 10], &mut offset).is_err());
    assert!(parse_fields(&[0x0a, 0x03, b'x']).is_err());
}

#[test]
fn decodes_standard_and_url_safe_base64() {
    assert_eq!(
        decode_base64("aGVsbG8=").unwrap(),
        Bytes::from_static(b"hello")
    );
    assert_eq!(
        decode_base64("-__v\n").unwrap(),
        Bytes::from_static(&[0xfb, 0xff, 0xef])
    );
    assert!(decode_base64("a=bc").is_err());
    assert!(decode_base64("a").is_err());
}

#[test]
fn concatenates_chunks_without_exposing_mutable_output() {
    let chunks = [Bytes::from_static(b"one"), Bytes::from_static(b"two")];
    assert_eq!(
        concat_chunks(&chunks).unwrap(),
        Bytes::from_static(b"onetwo")
    );
    assert!(concat_chunks(&[]).unwrap().is_empty());
}

#[test]
fn reads_ump_varints_and_exports_supported_audio_itags() {
    let mut offset = 0;
    assert_eq!(read_ump_varint(&[0x81, 0x02], &mut offset).unwrap(), 129);
    assert_eq!(offset, 2);
    let mut offset = 0;
    assert!(read_ump_varint(&[0x80], &mut offset).is_err());
    assert_eq!(UMP_AUDIO_ITAGS, [774, 251, 250, 249, 141, 140, 139, 171]);
}

#[test]
fn parses_length_delimited_fields_with_bounds() {
    let encoded = wrap_length_delimited(3, b"hello").unwrap();
    let fields = parse_fields(&encoded).unwrap();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].number, 3);
    assert_eq!(fields[0].bytes(), Some(&b"hello"[..]));
    assert!(wrap_length_delimited(1, b"abc").unwrap().len() > 3);
}

#[test]
fn builds_format_client_and_abr_messages() {
    let fmt = build_format_id_msg(251, 1_700_000_000_000_000, Some("x")).unwrap();
    let client = build_client_info_msg("7.20260728.17.00", "en", "US", 85).unwrap();
    let abr =
        build_abr_request(b"\x08\x01", &fmt, &client, false, 15_000, Some(b"cookie")).unwrap();
    assert!(!fmt.is_empty());
    assert!(!client.is_empty());
    assert!(abr.len() > fmt.len() + client.len());
}

#[test]
fn demuxes_target_audio_and_redirect_parts() {
    let mut header = Vec::new();
    header.extend(field_varint(1, 7));
    header.extend(field_varint(3, 251));
    header.extend(field_varint(8, 1));
    header.extend(field_varint(9, 2));
    header.extend(field_varint(12, 1_000));

    let mut response = ump_part(20, &header);
    let mut media = ump_varint(7);
    media.extend([0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x02]);
    response.extend(ump_part(21, &media));
    response.extend(ump_part(35, &field_bytes(7, b"next-cookie")));
    response.extend(ump_part(
        33,
        &field_bytes(1, b"https://r1---sn.googlevideo.com/videoplayback?x=1"),
    ));

    let result = demux_ump(Bytes::from(response), 251).unwrap();
    assert_eq!(result.segments.len(), 1);
    assert_eq!(result.segments[0].itag, 251);
    assert!(result.segments[0].is_init);
    assert_eq!(result.segments[0].duration_ms, 1_000);
    assert_eq!(result.segments[0].payload.len(), 6);
    assert_eq!(
        result.next_playback_cookie,
        Some(Bytes::from_static(b"next-cookie"))
    );
    assert_eq!(
        result.redirect_url.unwrap().host_str(),
        Some("r1---sn.googlevideo.com")
    );
}

#[test]
fn rejects_truncated_ump_parts_and_untrusted_redirects() {
    assert!(demux_ump(Bytes::from_static(&[20, 5, 1]), 251).is_err());

    let response = ump_part(
        33,
        &field_bytes(1, b"https://example.com/videoplayback?x=1"),
    );
    let result = demux_ump(Bytes::from(response), 251).unwrap();
    assert!(result.redirect_url.is_none());
}

#[test]
fn sparse_media_fields_keep_first_values_and_validate_unknown_trailing_fields() {
    let mut header = field_varint(1, 3);
    header.extend(field_varint(1, 4));
    header.extend(field_varint(2048, 5));
    header.extend(field_bytes(13, &field_varint(1, 251)));
    let mut time = field_varint(1, 96_000);
    time.extend(field_varint(2, 48_000));
    time.extend(field_varint(3, 48_000));
    header.extend(field_bytes(14, &time));
    let mut input = ump_part(20, &header);
    input.extend(ump_part(21, &[3, 1, 2]));
    input.extend(ump_part(21, &[3, 3]));
    let result = demux_ump(Bytes::from(input), 251).unwrap();
    assert_eq!(result.segments.len(), 1);
    let segment = &result.segments[0];
    assert_eq!(segment.payload.as_ref(), &[1, 2, 3]);
    assert_eq!((segment.start_ms, segment.duration_ms), (2_000, 1_000));
    header.extend([0x82, 0x08, 0x04, 0x01]);
    assert!(demux_ump(Bytes::from(ump_part(20, &header)), 251).is_err());
}

#[test]
fn direct_length_prefixes_match_the_reference_at_varint_boundaries() {
    for field in [1, 15, 16, 2048, 0x1fff_ffff] {
        for len in [0, 1, 127, 128, 16383, 16384] {
            let payload = vec![0xab; len];
            let mut expected = encode_varint((field << 3) | 2);
            expected.extend(encode_varint(len as u64));
            expected.extend_from_slice(&payload);
            assert_eq!(wrap_length_delimited(field, &payload).unwrap(), expected);
        }
    }
}
