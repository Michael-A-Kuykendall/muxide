//! B03 streaming progressive layout: `MuxerBuilder::build_streaming()`.
//!
//! Payloads are written during `write_*` and never retained; `mdat`
//! carries a patched `largesize` and `moov` is appended at the end.

mod support;

use muxide::api::{AacProfile, AudioCodec, MuxerBuilder, MuxerError, VideoCodec};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::{fs, path::Path};
use support::{parse_boxes, Mp4Box, SharedSeekBuffer};

type SeekHandle = Arc<Mutex<Cursor<Vec<u8>>>>;
type TrackEntries = Vec<(u64, u32)>;

/// Top-level box walk that understands the 16-byte `largesize` header
/// (`size == 1`). Nested boxes in these files all use 32-bit sizes.
fn top_boxes(data: &[u8]) -> Vec<Mp4Box> {
    let mut boxes = Vec::new();
    let mut cursor = 0;
    while cursor + 8 <= data.len() {
        let size32 = be_u32(&data[cursor..cursor + 4]);
        let typ: [u8; 4] = data[cursor + 4..cursor + 8].try_into().unwrap();
        let size = if size32 == 1 {
            if cursor + 16 > data.len() {
                break;
            }
            be_u64(&data[cursor + 8..cursor + 16]) as usize
        } else {
            size32 as usize
        };
        if size < 8 || cursor + size > data.len() {
            break;
        }
        boxes.push(Mp4Box {
            typ,
            size,
            offset: cursor,
        });
        cursor += size;
    }
    boxes
}

fn read_hex_fixture(dir: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir)
        .join(name);
    let contents = fs::read_to_string(&path).expect("fixture must be readable");
    let hex: String = contents.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"));
    }
    out
}

fn video_frames() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    (
        read_hex_fixture("video_samples", "frame0_key.264"),
        read_hex_fixture("video_samples", "frame1_p.264"),
        read_hex_fixture("video_samples", "frame2_p.264"),
    )
}

fn audio_frames() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    (
        read_hex_fixture("audio_samples", "frame0.aac.adts"),
        read_hex_fixture("audio_samples", "frame1.aac.adts"),
        read_hex_fixture("audio_samples", "frame2.aac.adts"),
    )
}

fn find_box(haystack: &[u8], typ: [u8; 4]) -> Mp4Box {
    *parse_boxes(haystack)
        .iter()
        .find(|b| b.typ == typ)
        .unwrap_or_else(|| panic!("missing box {:?}", std::str::from_utf8(&typ).unwrap()))
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn be_u64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().unwrap())
}

/// Write the standard 3-video + 3-audio fixture sequence.
fn write_av_sequence(muxer: &mut muxide::api::Muxer<SharedSeekBuffer>) {
    let (f0, f1, f2) = video_frames();
    let (a0, a1, a2) = audio_frames();
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.write_audio(0.0, &a0).unwrap();
    muxer.write_audio(1024.0 / 48_000.0, &a1).unwrap();
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    muxer.write_audio(2048.0 / 48_000.0, &a2).unwrap();
    muxer.write_video(2.0 / 30.0, &f2, false).unwrap();
}

fn streaming_av() -> (muxide::api::Muxer<SharedSeekBuffer>, SeekHandle) {
    let (writer, handle) = SharedSeekBuffer::new();
    let muxer = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(false)
        .build_streaming()
        .expect("build streaming muxer");
    (muxer, handle)
}

/// Buffered AV file with the same fixtures, for payload comparison.
fn buffered_av() -> Vec<u8> {
    let (writer, handle) = support::SharedBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(false)
        .build()
        .expect("build buffered muxer");
    let (f0, f1, f2) = video_frames();
    let (a0, a1, a2) = audio_frames();
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.write_audio(0.0, &a0).unwrap();
    muxer.write_audio(1024.0 / 48_000.0, &a1).unwrap();
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    muxer.write_audio(2048.0 / 48_000.0, &a2).unwrap();
    muxer.write_video(2.0 / 30.0, &f2, false).unwrap();
    muxer.finish_in_place().unwrap();
    let produced = handle.lock().unwrap().clone();
    produced
}

/// Per-track `(offset, size)` sample entries; asserts one chunk per sample.
fn track_tables(data: &[u8]) -> (TrackEntries, TrackEntries) {
    let top = top_boxes(data);
    let moov = top.iter().find(|b| b.typ == *b"moov").unwrap();
    let moov_payload = moov.payload(data);
    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut cursor = 0;
    while cursor + 8 <= moov_payload.len() {
        let size = be_u32(&moov_payload[cursor..cursor + 4]) as usize;
        if size < 8 || cursor + size > moov_payload.len() {
            break;
        }
        if &moov_payload[cursor + 4..cursor + 8] == b"trak" {
            let trak_payload = &moov_payload[cursor + 8..cursor + size];
            let mdia = find_box(trak_payload, *b"mdia");
            let mdia_payload = mdia.payload(trak_payload);
            let hdlr = find_box(mdia_payload, *b"hdlr");
            let handler: [u8; 4] = hdlr.payload(mdia_payload)[8..12].try_into().unwrap();
            let minf = find_box(mdia_payload, *b"minf");
            let minf_payload = minf.payload(mdia_payload);
            let stbl = find_box(minf_payload, *b"stbl");
            let stbl_payload = stbl.payload(minf_payload);
            let offsets: Vec<u64> = if let Some(stco) = parse_boxes(stbl_payload)
                .iter()
                .find(|b| b.typ == *b"stco")
            {
                let p = stco.payload(stbl_payload);
                let count = be_u32(&p[4..8]) as usize;
                (0..count)
                    .map(|i| be_u32(&p[8 + i * 4..12 + i * 4]) as u64)
                    .collect()
            } else if let Some(co64) = parse_boxes(stbl_payload)
                .iter()
                .find(|b| b.typ == *b"co64")
            {
                let p = co64.payload(stbl_payload);
                let count = be_u32(&p[4..8]) as usize;
                (0..count)
                    .map(|i| be_u64(&p[8 + i * 8..16 + i * 8]))
                    .collect()
            } else {
                panic!("stbl has neither stco nor co64");
            };
            let stsz = find_box(stbl_payload, *b"stsz");
            let p = stsz.payload(stbl_payload);
            let sample_size = be_u32(&p[4..8]);
            let count = be_u32(&p[8..12]) as usize;
            let sizes: Vec<u32> = if sample_size != 0 {
                vec![sample_size; count]
            } else {
                (0..count)
                    .map(|i| be_u32(&p[12 + i * 4..16 + i * 4]))
                    .collect()
            };
            assert_eq!(offsets.len(), sizes.len(), "stco/stsz entry mismatch");
            // One chunk per sample in streaming mode: stsc entry {1, 1, 1}.
            let stsc = find_box(stbl_payload, *b"stsc");
            let sp = stsc.payload(stbl_payload);
            assert_eq!(be_u32(&sp[4..8]), 1, "stsc must have one entry");
            assert_eq!(be_u32(&sp[8..12]), 1, "first chunk must be 1");
            assert_eq!(
                be_u32(&sp[12..16]),
                1,
                "streaming uses one chunk per sample"
            );
            let entries: TrackEntries = offsets.into_iter().zip(sizes).collect();
            if handler == *b"vide" {
                video = entries;
            } else if handler == *b"soun" {
                audio = entries;
            }
        }
        cursor += size;
    }
    (video, audio)
}

#[test]
fn streaming_retains_no_payloads() {
    let (mut muxer, _handle) = streaming_av();
    let (f0, f1, _f2) = video_frames();
    let (a0, _a1, _a2) = audio_frames();
    assert_eq!(muxer.retained_payload_bytes(), 0);
    muxer.write_video(0.0, &f0, true).unwrap();
    assert_eq!(muxer.retained_payload_bytes(), 0);
    muxer.write_audio(0.0, &a0).unwrap();
    assert_eq!(muxer.retained_payload_bytes(), 0);
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    assert_eq!(muxer.retained_payload_bytes(), 0);
}

#[test]
fn streaming_grows_buffer_before_finish() {
    let (mut muxer, handle) = streaming_av();
    let (f0, f1, _f2) = video_frames();
    let (a0, _a1, _a2) = audio_frames();
    // ftyp + the 16-byte mdat header are on disk right after build.
    let at_build = SharedSeekBuffer::bytes(&handle).len();
    assert!(at_build > 16, "ftyp + mdat header must exist at build");
    muxer.write_video(0.0, &f0, true).unwrap();
    let after_video = SharedSeekBuffer::bytes(&handle).len();
    assert!(after_video > at_build, "video payload must hit disk on write");
    muxer.write_audio(0.0, &a0).unwrap();
    let after_audio = SharedSeekBuffer::bytes(&handle).len();
    assert!(after_audio > after_video, "audio payload must hit disk on write");
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    assert!(SharedSeekBuffer::bytes(&handle).len() > after_audio);
}

#[test]
fn streaming_layout_order_and_largesize() {
    let (mut muxer, handle) = streaming_av();
    write_av_sequence(&mut muxer);
    muxer.finish_in_place().unwrap();
    let data = SharedSeekBuffer::bytes(&handle);
    let top = top_boxes(&data);
    assert_eq!(top.len(), 3, "expected ftyp, mdat, moov");
    assert_eq!(top[0].typ, *b"ftyp");
    assert_eq!(top[1].typ, *b"mdat");
    assert_eq!(top[2].typ, *b"moov");
    assert_eq!(top[2].offset + top[2].size, data.len());
    // 16-byte mdat header: size field 1, largesize covers the real length.
    assert_eq!(be_u32(&data[top[1].offset..top[1].offset + 4]), 1);
    let largesize = be_u64(&data[top[1].offset + 8..top[1].offset + 16]);
    assert_eq!(largesize as usize, top[2].offset - top[1].offset);
}

#[test]
fn streaming_sample_slices_match_converted_payloads() {
    let (mut muxer, handle) = streaming_av();
    write_av_sequence(&mut muxer);
    muxer.finish_in_place().unwrap();
    let data = SharedSeekBuffer::bytes(&handle);
    let (video, audio) = track_tables(&data);
    assert_eq!(video.len(), 3);
    assert_eq!(audio.len(), 3);

    // Slices in file order must equal the converted payloads, which the
    // byte-identical buffered layout stores contiguously in mdat.
    let buffered = buffered_av();
    let buffered_mdat = find_box(&buffered, *b"mdat");
    let expected = buffered_mdat.payload(&buffered);
    let mut slices: Vec<(u64, u32)> = video.iter().chain(audio.iter()).cloned().collect();
    slices.sort_by_key(|(off, _)| *off);
    let mut concatenated = Vec::new();
    for (off, size) in &slices {
        concatenated.extend_from_slice(&data[*off as usize..*off as usize + *size as usize]);
    }
    assert_eq!(concatenated, expected);

    // Spot checks: AVCC length prefix on video, no ADTS syncword on audio.
    for (off, size) in &video {
        let slice = &data[*off as usize..*off as usize + *size as usize];
        let nal_len = be_u32(&slice[0..4]) as usize;
        assert!(nal_len > 0 && nal_len < slice.len());
    }
    for (off, size) in &audio {
        let slice = &data[*off as usize..*off as usize + *size as usize];
        assert!(!(slice[0] == 0xFF && slice[1] & 0xF0 == 0xF0));
    }
}

#[test]
fn streaming_with_fast_start_errors() {
    let (writer, _handle) = SharedSeekBuffer::new();
    let result = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .build_streaming();
    assert!(matches!(
        result,
        Err(MuxerError::StreamingWithFastStart)
    ));
}

#[test]
fn streaming_write_after_finish_errors() {
    let (mut muxer, _handle) = streaming_av();
    let (f0, _f1, _f2) = video_frames();
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.finish_in_place().unwrap();
    let (g0, _, _) = video_frames();
    assert!(matches!(
        muxer.write_video(1.0 / 30.0, &g0, false),
        Err(MuxerError::AlreadyFinished)
    ));
}

#[test]
fn streaming_audio_only_layout() {
    let (a0, a1, a2) = audio_frames();
    let (writer, handle) = SharedSeekBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(false)
        .build_streaming()
        .expect("build streaming audio-only muxer");
    assert_eq!(muxer.retained_payload_bytes(), 0);
    muxer.write_audio(0.0, &a0).unwrap();
    muxer.write_audio(1024.0 / 48_000.0, &a1).unwrap();
    muxer.write_audio(2048.0 / 48_000.0, &a2).unwrap();
    assert_eq!(muxer.retained_payload_bytes(), 0);
    muxer.finish_in_place().unwrap();
    let (video, audio) = track_tables(&SharedSeekBuffer::bytes(&handle));
    assert!(video.is_empty());
    assert_eq!(audio.len(), 3);
}

#[test]
fn streaming_video_only_layout() {
    let (f0, f1, f2) = video_frames();
    let (writer, handle) = SharedSeekBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .with_fast_start(false)
        .build_streaming()
        .expect("build streaming video-only muxer");
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    muxer.write_video(2.0 / 30.0, &f2, false).unwrap();
    muxer.finish_in_place().unwrap();
    let data = SharedSeekBuffer::bytes(&handle);
    let top = top_boxes(&data);
    assert_eq!(top.len(), 3);
    assert_eq!(top[0].typ, *b"ftyp");
    assert_eq!(top[1].typ, *b"mdat");
    assert_eq!(top[2].typ, *b"moov");
    let (video, audio) = track_tables(&data);
    assert_eq!(video.len(), 3);
    assert!(audio.is_empty());
}
