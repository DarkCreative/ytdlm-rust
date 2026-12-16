use std::{collections::BTreeMap, ops::Range};

use bytes::Bytes;
use tokio::io::AsyncSeekExt;
use ytdlm_rs::protocol::UmpSegment;
use ytdlm_rs::webm;
use ytdlm_rs::webm::{
    ClusterFileRange, CuePoint, WebmClusterAssembler, WebmEvent, build_seekable_webm_file,
    build_streaming_init, build_webm_cues, build_webm_seek_head, copy_and_patch_seekable_webm,
    encode_ebml_uint, encode_ebml_vint, get_cluster_duration_ms, is_audio_init_segment,
    parse_and_patch_webm_init, read_ebml_vint, read_ebml_vint_info,
};

fn vint(value: usize) -> Vec<u8> {
    assert!(value < 127);
    vec![0x80 | value as u8]
}

fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut bytes = id.to_vec();
    bytes.extend(vint(payload.len()));
    bytes.extend(payload);
    bytes
}

fn minimal_opus_init() -> Bytes {
    let ebml = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80];
    let info = element(
        &[0x15, 0x49, 0xa9, 0x66],
        &element(&[0x2a, 0xd7, 0xb1], &[0x0f, 0x42, 0x40]),
    );
    let mut track = Vec::new();
    track.extend(element(&[0xd7], &[1]));
    track.extend(element(&[0x83], &[2]));
    track.extend(element(&[0x86], b"A_OPUS"));
    let tracks = element(&[0x16, 0x54, 0xae, 0x6b], &element(&[0xae], &track));
    let mut init = ebml;
    init.extend([
        0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    ]);
    init.extend(info);
    init.extend(tracks);
    Bytes::from(init)
}

fn init_prefix_with_known_segment_size(segment_size: u64) -> Bytes {
    let mut init = minimal_opus_init().to_vec();
    let encoded_size = segment_size.to_be_bytes();
    init[9] = 0x01;
    init[10..17].copy_from_slice(&encoded_size[1..]);
    Bytes::from(init)
}

fn cluster(timecode: u16) -> Bytes {
    let mut payload = vec![0xe7, 0x82];
    payload.extend(timecode.to_be_bytes());
    payload.extend([0xa3, 0x85, 0x81, 0x00, 0x00, 0x80, 0x11]);
    let mut bytes = vec![0x1f, 0x43, 0xb6, 0x75, 0x8b];
    bytes.extend(payload);
    Bytes::from(bytes)
}

fn segment(payload: Bytes, is_init: bool, start_ms: u64) -> UmpSegment {
    UmpSegment {
        itag: 251,
        is_init,
        sequence: 0,
        start_ms,
        duration_ms: 1_000,
        payload,
    }
}

#[test]
fn reads_ebml_vint_widths() {
    assert_eq!(read_ebml_vint(&[0x85], 0).unwrap(), (5, 1));
    assert_eq!(read_ebml_vint(&[0x40, 0x01], 0).unwrap(), (1, 2));
    assert_eq!(read_ebml_vint(&[0x20, 0x00, 0x02], 0).unwrap(), (2, 3));
}

#[test]
fn exposes_javascript_webm_speed_helpers_in_the_webm_module() {
    assert_eq!(webm::MIN_PLAYBACK_SPEED, 0.10);
    assert_eq!(webm::MAX_PLAYBACK_SPEED, 4.00);
    assert_eq!(webm::normalize_playback_speed(1.234), 1.23);
}

#[test]
fn exposes_the_javascript_webm_helpers_as_rust_utilities() {
    let unknown = read_ebml_vint_info(&[0xff], 0).unwrap();
    assert_eq!(unknown.value, 127);
    assert_eq!(unknown.length, 1);
    assert!(unknown.is_unknown);

    let encoded = encode_ebml_vint(5, Some(2)).unwrap();
    assert_eq!(read_ebml_vint(&encoded, 0).unwrap(), (5, 2));
    assert_eq!(
        encode_ebml_uint(0xe7, 128).unwrap().as_ref(),
        &[0xe7, 0x81, 0x80]
    );

    let init = minimal_opus_init();
    assert!(is_audio_init_segment(&init));
    let parsed = parse_and_patch_webm_init(&init, 12_000, 1.0).unwrap();
    assert!(!parsed.info.is_empty());
    assert!(!parsed.tracks.is_empty());

    let cluster = cluster(0);
    assert_eq!(get_cluster_duration_ms(&cluster, 0).unwrap(), 20);
    assert!(get_cluster_duration_ms(&cluster, cluster.len() + 1).is_err());

    let seek_head = build_webm_seek_head(56, 128, 192).unwrap();
    assert_eq!(seek_head.len(), 56);
    let cues = build_webm_cues(
        &[CuePoint {
            timecode: 1_000,
            cluster_offset: 256,
        }],
        1,
    )
    .unwrap();
    assert!(cues.starts_with(&[0x1c, 0x53, 0xbb, 0x6b]));
}

#[test]
fn rejects_truncated_vints_and_clusters() {
    assert!(read_ebml_vint(&[0x40], 0).is_err());
    let mut assembler = WebmClusterAssembler::default();
    assembler
        .feed(&segment(minimal_opus_init(), true, 0))
        .unwrap();
    let truncated = Bytes::from_static(&[0x1f, 0x43, 0xb6, 0x75, 0x85, 0xe7, 0x81, 0x00]);
    assembler.feed(&segment(truncated, false, 0)).unwrap();
    assert!(assembler.finish().is_err());
}

#[test]
fn patches_streaming_segment_to_unknown_size() {
    let init = minimal_opus_init();
    let patched = build_streaming_init(&init, 12_000, 1.0).unwrap();
    assert!(patched.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]));
    assert_eq!(
        &patched[5..17],
        &[
            0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
        ]
    );
}

#[test]
fn accepts_init_prefix_with_full_stream_segment_size() {
    let init = init_prefix_with_known_segment_size(10_202_162);

    let patched = build_streaming_init(&init, 0, 1.0).unwrap();

    assert_eq!(
        &patched[5..17],
        &[
            0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
        ]
    );
}

#[test]
fn rejects_encrypted_audio_initialization() {
    let mut init = minimal_opus_init().to_vec();
    init.extend([0x6d, 0x80, 0x81, 0x00]);
    assert!(build_streaming_init(&init, 0, 1.0).is_err());
}

#[test]
fn assembles_init_and_fragmented_clusters_in_order() {
    let mut assembler = WebmClusterAssembler::default();
    let init_events = assembler
        .feed(&segment(minimal_opus_init(), true, 0))
        .unwrap();
    assert!(matches!(init_events.as_slice(), [WebmEvent::Init(_)]));

    let cluster_bytes = cluster(1000);
    let first = assembler
        .feed(&segment(cluster_bytes.slice(..3), false, 1_000))
        .unwrap();
    assert!(first.is_empty());
    let second = assembler
        .feed(&segment(cluster_bytes.slice(3..), false, 1_000))
        .unwrap();
    let [
        WebmEvent::Cluster {
            timecode_ms, bytes, ..
        },
    ] = second.as_slice()
    else {
        panic!("expected one completed cluster")
    };
    assert_eq!(*timecode_ms, 1_000);
    assert_eq!(bytes.as_ref(), cluster_bytes.as_ref());
}

#[test]
fn retains_cluster_metadata_and_finds_missing_ranges() {
    let init = minimal_opus_init();
    let mut assembler = WebmClusterAssembler::with_options(1.0, true, 0);
    assembler.feed(&segment(init.clone(), true, 0)).unwrap();
    assembler.feed(&segment(cluster(0), false, 0)).unwrap();
    assembler
        .feed(&segment(cluster(3_000), false, 3_000))
        .unwrap();

    assert_eq!(
        assembler.raw_init_segment().unwrap().as_ref(),
        init.as_ref()
    );
    assert_eq!(assembler.clusters_count(), 2);
    assert_eq!(assembler.clusters().len(), 2);
    assert_eq!(assembler.cluster_sizes().len(), 2);
    assert_eq!(
        assembler.total_bytes(),
        (cluster(0).len() + cluster(3_000).len()) as u64,
    );
    assert_eq!(assembler.total_cluster_duration_ms(), 2_000);
    assert_eq!(assembler.max_timecode_ms(), 3_000);
    assert_eq!(assembler.max_end_time_ms(), 4_000);
    assert_eq!(assembler.get_next_missing_time_ms(0).unwrap(), Some(1_015));
}

#[test]
fn can_collect_missing_range_metadata_without_retaining_cluster_payloads() {
    let mut assembler = WebmClusterAssembler::with_options(1.0, false, 500);
    assembler
        .feed(&segment(minimal_opus_init(), true, 500))
        .unwrap();
    assembler.feed(&segment(cluster(0), false, 500)).unwrap();

    assert!(!assembler.retains_clusters());
    assert!(assembler.clusters().is_empty());
    assert_eq!(assembler.clusters_count(), 1);
    assert_eq!(assembler.get_next_missing_time_ms(0).unwrap(), None);
}

#[test]
fn finishes_an_unknown_size_cluster_at_end_of_stream() {
    let mut assembler = WebmClusterAssembler::default();
    assembler
        .feed(&segment(minimal_opus_init(), true, 0))
        .unwrap();
    let mut bytes = cluster(500).to_vec();
    bytes[4] = 0xff;
    let events = assembler
        .feed(&segment(Bytes::from(bytes.clone()), false, 500))
        .unwrap();
    assert!(events.is_empty());
    let final_events = assembler.finish().unwrap();
    let [
        WebmEvent::Cluster {
            timecode_ms,
            bytes: final_bytes,
            ..
        },
    ] = final_events.as_slice()
    else {
        panic!("expected final unknown-size Cluster")
    };
    assert_eq!(*timecode_ms, 500);
    assert_eq!(final_bytes.as_ref(), bytes.as_slice());
}

#[tokio::test]
async fn writes_seek_head_and_sorted_cues_for_synthetic_clusters() {
    let init = minimal_opus_init();
    let later = cluster(1_000);
    let earlier = cluster(0);
    let mut spool_bytes = init.to_vec();
    let later_offset = spool_bytes.len() as u64;
    spool_bytes.extend_from_slice(&later);
    let earlier_offset = spool_bytes.len() as u64;
    spool_bytes.extend_from_slice(&earlier);

    let init_range: Range<u64> = 0..init.len() as u64;
    let ranges = [
        ClusterFileRange {
            timecode_ms: 1_000,
            duration_ms: 1_000,
            offset: later_offset,
            length: later.len() as u64,
        },
        ClusterFileRange {
            timecode_ms: 0,
            duration_ms: 1_000,
            offset: earlier_offset,
            length: earlier.len() as u64,
        },
    ];
    let mut spool = std::io::Cursor::new(spool_bytes);
    let mut output = std::io::Cursor::new(Vec::new());
    let info =
        copy_and_patch_seekable_webm(&mut spool, init_range, &ranges, &mut output, 2_000, 1.0)
            .await
            .unwrap();
    output.rewind().await.unwrap();
    let output_bytes = output.into_inner();
    assert_eq!(info.cluster_count, 2);
    assert_eq!(info.bytes_written, output_bytes.len() as u64);
    assert!(
        output_bytes
            .windows(4)
            .any(|window| window == [0x11, 0x4d, 0x9b, 0x74])
    );
    assert!(
        output_bytes
            .windows(4)
            .any(|window| window == [0x1c, 0x53, 0xbb, 0x6b])
    );
    let early = output_bytes
        .windows(earlier.len())
        .position(|window| window == earlier);
    let late = output_bytes
        .windows(later.len())
        .position(|window| window == later);
    assert!(
        early < late,
        "clusters and cue positions should be time ordered"
    );
}

#[tokio::test]
async fn builds_a_seekable_buffer_with_the_same_container_as_the_file_writer() {
    let init = minimal_opus_init();
    let earlier = cluster(0);
    let later = cluster(1_000);
    let clusters = BTreeMap::from([(0, earlier.clone()), (1_000, later.clone())]);
    let durations = BTreeMap::from([(0, 1_000), (1_000, 1_000)]);
    let built = build_seekable_webm_file(&init, &clusters, &durations, 2_000, 1.0).unwrap();

    let mut spool_bytes = init.to_vec();
    let earlier_offset = spool_bytes.len() as u64;
    spool_bytes.extend_from_slice(&earlier);
    let later_offset = spool_bytes.len() as u64;
    spool_bytes.extend_from_slice(&later);
    let mut spool = std::io::Cursor::new(spool_bytes);
    let mut file_output = std::io::Cursor::new(Vec::new());
    let init_range = 0..init.len() as u64;
    let ranges = [
        ClusterFileRange {
            timecode_ms: 0,
            duration_ms: 1_000,
            offset: earlier_offset,
            length: earlier.len() as u64,
        },
        ClusterFileRange {
            timecode_ms: 1_000,
            duration_ms: 1_000,
            offset: later_offset,
            length: later.len() as u64,
        },
    ];
    let file_info = copy_and_patch_seekable_webm(
        &mut spool,
        init_range,
        &ranges,
        &mut file_output,
        2_000,
        1.0,
    )
    .await
    .unwrap();

    assert_eq!(built.bytes.as_ref(), file_output.get_ref().as_slice());
    assert_eq!(built.info, file_info);
}

#[test]
fn split_cluster_header_survives_every_size_width_and_boundary() {
    for width in 1..=8 {
        let mut data = cluster(123).to_vec();
        data.splice(4..5, encode_ebml_vint(11, Some(width)).unwrap());
        for split in 1..4 + width {
            let mut asm = WebmClusterAssembler::default();
            asm.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
            assert!(
                asm.feed_bytes(&data[..split], false, 0, 500)
                    .unwrap()
                    .is_empty()
            );
            let events = asm.feed_bytes(&data[split..], false, 0, 0).unwrap();
            assert!(
                matches!(events.as_slice(),
                [WebmEvent::Cluster { timecode_ms: 123, duration_ms: 500, bytes }]
                if bytes.as_ref() == data),
                "width={width}, split={split}"
            );
            assert!(asm.flush().unwrap().is_empty());
        }
    }
}

#[test]
fn unknown_cluster_skips_marker_in_frame_and_finds_split_successor() {
    let mut first = cluster(0).to_vec();
    first[4] = 0xff;
    first[9 + 1] = 0x8a;
    first.extend([0x1f, 0x43, 0xb6, 0x75, 0x80]);
    let mut next = cluster(1000).to_vec();
    next.splice(4..5, encode_ebml_vint(11, Some(8)).unwrap());
    let mut asm = WebmClusterAssembler::default();
    asm.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
    for b in first.iter().chain(next.iter()) {
        asm.feed_bytes(std::slice::from_ref(b), false, 0, 0)
            .unwrap();
    }
    asm.flush().unwrap();
    assert_eq!(asm.clusters_count(), 2);
    assert_eq!(asm.clusters()[&0].as_ref(), first);
    assert_eq!(asm.clusters()[&1000].as_ref(), next);
}

#[test]
fn complete_stream_packet_is_shared_but_still_checked_and_deduplicated() {
    let mut asm = WebmClusterAssembler::with_options(1.0, false, 0);
    let packet = segment(cluster(700), false, 700);
    assert!(asm.feed(&packet).is_err());
    asm.feed(&segment(minimal_opus_init(), true, 0)).unwrap();
    let events = asm.feed(&packet).unwrap();
    assert!(matches!(events.as_slice(),
        [WebmEvent::Cluster { bytes, duration_ms: 1000, .. }]
        if bytes.as_ptr() == packet.payload.as_ptr()));
    assert!(asm.feed(&packet).unwrap().is_empty());
    assert!(asm.clusters().is_empty());
    let mut bad = cluster(701).to_vec();
    bad[10] = 0x8f;
    assert!(asm.feed(&segment(Bytes::from(bad), false, 701)).is_err());
    assert_eq!(asm.clusters_count(), 1);
}

#[test]
fn cues_match_generic_ebml_encoding_across_integer_and_vint_widths() {
    let values = [
        0,
        1,
        127,
        255,
        256,
        65535,
        65536,
        u32::MAX as u64,
        1 << 32,
        u64::MAX,
    ];
    for track in values {
        let mut points = Vec::new();
        let mut encoded = Vec::new();
        for i in 0..=1000 {
            if [0, 1, 5, 6, 7, 8, 9, 10, 1000].contains(&i) {
                let mut expected = vec![0x1c, 0x53, 0xbb, 0x6b];
                expected.extend(encode_ebml_vint(encoded.len() as u64, None).unwrap());
                expected.extend_from_slice(&encoded);
                assert_eq!(build_webm_cues(&points, track).unwrap().as_ref(), expected);
            }
            let timecode = values[i % values.len()];
            let cluster_offset = values[values.len() - 1 - i % values.len()];
            points.push(CuePoint {
                timecode,
                cluster_offset,
            });
            let mut pos = encode_ebml_uint(0xf7, track.max(1)).unwrap().to_vec();
            pos.extend(encode_ebml_uint(0xf1, cluster_offset).unwrap());
            let mut point = encode_ebml_uint(0xb3, timecode).unwrap().to_vec();
            point.extend(element(&[0xb7], &pos));
            encoded.extend(element(&[0xbb], &point));
        }
    }
}

#[tokio::test]
async fn copies_adjacent_disjoint_and_overlapping_ranges_without_padding() {
    let init = minimal_opus_init();
    let mut input = init.to_vec();
    input.extend_from_slice(b"ABCDE--FGH");
    let mut ranges = Vec::new();
    for (i, (offset, length)) in [(0, 2), (2, 3), (7, 3), (8, 2)].into_iter().enumerate() {
        ranges.push(ClusterFileRange {
            timecode_ms: i as u64 * 1000,
            duration_ms: 1000,
            offset: init.len() as u64 + offset,
            length,
        });
    }
    let mut src = std::io::Cursor::new(input);
    let mut dest = std::io::Cursor::new(Vec::new());
    let init_range = 0..init.len() as u64;
    copy_and_patch_seekable_webm(&mut src, init_range.clone(), &ranges, &mut dest, 0, 1.0)
        .await
        .unwrap();
    assert!(dest.get_ref().ends_with(b"ABCDEFGHGH"));
    assert!(
        copy_and_patch_seekable_webm(&mut src, init_range.clone(), &ranges, &mut dest, 0, 1.0)
            .await
            .is_err()
    );
    ranges.last_mut().unwrap().length += 1;
    let mut empty = std::io::Cursor::new(Vec::new());
    assert!(
        copy_and_patch_seekable_webm(&mut src, init_range, &ranges, &mut empty, 0, 1.0)
            .await
            .is_err()
    );
}

#[test]
fn init_and_partial_cluster_in_one_packet_keep_the_cluster_prefix() {
    let mut bytes = cluster(800).to_vec();
    bytes.splice(4..5, encode_ebml_vint(11, Some(8)).unwrap());
    for cut in 1..12 {
        let mut asm = WebmClusterAssembler::default();
        let mut first = minimal_opus_init().to_vec();
        first.extend_from_slice(&bytes[..cut]);
        let init = asm.feed_bytes(&first, true, 0, 0).unwrap();
        assert!(matches!(init.as_slice(), [WebmEvent::Init(_)]));
        assert_eq!(asm.raw_init_segment().unwrap(), &minimal_opus_init());
        asm.feed_bytes(&bytes[cut..], false, 0, 0).unwrap();
        asm.flush().unwrap();
        assert_eq!(asm.clusters()[&800].as_ref(), bytes);
    }
}

#[test]
fn simple_block_paths_validate_widths_flags_and_duration_without_hints() {
    for length in [4, 126, 127, 307, 16_382, 16_383] {
        let mut block = vec![0x81, 0x01, 0x90, 0x80];
        block.resize(length, 0);
        let mut data = vec![0xa3];
        data.extend(encode_ebml_vint(length as u64, None).unwrap());
        data.extend(block);
        let mut packet = vec![0x1f, 0x43, 0xb6, 0x75];
        packet.extend(encode_ebml_vint(data.len() as u64, None).unwrap());
        packet.extend(data);
        assert_eq!(get_cluster_duration_ms(&packet, 0).unwrap(), 420);
    }
    let multi_track = [
        0x1f, 0x43, 0xb6, 0x75, 0x87, 0xa3, 0x85, 0x40, 0x80, 0x01, 0x90, 0x80,
    ];
    assert_eq!(get_cluster_duration_ms(&multi_track, 0).unwrap(), 420);
    let no_flags = [0x1f, 0x43, 0xb6, 0x75, 0x85, 0xa3, 0x83, 0x81, 0, 0];
    assert!(get_cluster_duration_ms(&no_flags, 0).is_err());
}

#[test]
fn unknown_cluster_at_64k_boundary_and_incomplete_children() {
    let mut first = vec![0x1f, 0x43, 0xb6, 0x75, 0xff, 0xe7, 0x82, 0, 0, 0xa3];
    // The next Cluster ID straddles the assembler's internal 64 KiB feed boundary.
    let frame_len = 65_521;
    first.extend(encode_ebml_vint(frame_len, Some(3)).unwrap());
    first.extend([0x81, 0, 0, 0x80]);
    first.resize(65_534, 0);
    let mut combined = first.clone();
    combined.extend(cluster(1000));
    let mut asm = WebmClusterAssembler::default();
    asm.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
    assert_eq!(asm.feed_bytes(&combined, false, 0, 0).unwrap().len(), 2);
    assert_eq!(asm.clusters()[&0].as_ref(), first);
    assert_eq!(asm.clusters()[&1000], cluster(1000));
    let mut short = WebmClusterAssembler::default();
    short.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
    short
        .feed_bytes(&first[..first.len() - 1], false, 0, 0)
        .unwrap();
    assert!(short.finish().is_err());
    let mut large = WebmClusterAssembler::default();
    large.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
    let mut header = first[..10].to_vec();
    header.extend(encode_ebml_vint(32 * 1024 * 1024, None).unwrap());
    assert!(large.feed_bytes(&header, false, 0, 0).is_err());
}

#[test]
fn retained_packet_is_detached_from_the_input_allocation() {
    let mut asm = WebmClusterAssembler::default();
    asm.feed_bytes(&minimal_opus_init(), true, 0, 0).unwrap();
    let mut source = cluster(123).to_vec();
    let length = source.len();
    source.resize(1024 * 1024, 0);
    let packet = segment(Bytes::from(source).slice(..length), false, 0);
    asm.feed(&packet).unwrap();
    assert_eq!(asm.clusters()[&123], packet.payload);
    assert_ne!(asm.clusters()[&123].as_ptr(), packet.payload.as_ptr());
}
