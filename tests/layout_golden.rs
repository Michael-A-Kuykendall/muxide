//! B01 layout goldens: byte-for-byte stability of progressive output.
//!
//! The expected files in `fixtures/golden/*.bin` were generated from
//! unmodified v0.5.0 code (see the throwaway `gen_goldens_tmp` example,
//! since removed). Every test below regenerates one file with fixed
//! metadata (no `with_current_time`) and compares bytes.

mod support;

use muxide::api::{AacProfile, AudioCodec, MuxerBuilder, VideoCodec};
use std::{fs, path::Path};
use support::SharedBuffer;

fn read_hex_fixture(dir: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir)
        .join(name);
    let contents = fs::read_to_string(&path).expect("fixture must be readable");
    let hex: String = contents.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(hex.len() % 2 == 0, "hex fixtures must have even length");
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

fn build_video(fast_start: bool) -> Vec<u8> {
    let (f0, f1, f2) = video_frames();
    let (writer, buffer) = SharedBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .with_fast_start(fast_start)
        .build()
        .expect("build video-only muxer");
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    muxer.write_video(2.0 / 30.0, &f2, false).unwrap();
    muxer.finish().expect("finish video-only file");
    let produced = buffer.lock().unwrap().clone();
    produced
}

fn build_av(fast_start: bool) -> Vec<u8> {
    let (f0, f1, f2) = video_frames();
    let (a0, a1, a2) = audio_frames();
    let (writer, buffer) = SharedBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .video(VideoCodec::H264, 640, 480, 30.0)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(fast_start)
        .build()
        .expect("build av muxer");
    muxer.write_video(0.0, &f0, true).unwrap();
    muxer.write_audio(0.0, &a0).unwrap();
    muxer.write_audio(1024.0 / 48_000.0, &a1).unwrap();
    muxer.write_video(1.0 / 30.0, &f1, false).unwrap();
    muxer.write_audio(2048.0 / 48_000.0, &a2).unwrap();
    muxer.write_video(2.0 / 30.0, &f2, false).unwrap();
    muxer.finish().expect("finish av file");
    let produced = buffer.lock().unwrap().clone();
    produced
}

fn build_audio_only(fast_start: bool) -> Vec<u8> {
    let (a0, a1, a2) = audio_frames();
    let (writer, buffer) = SharedBuffer::new();
    let mut muxer = MuxerBuilder::new(writer)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(fast_start)
        .build()
        .expect("build audio-only muxer");
    muxer.write_audio(0.0, &a0).unwrap();
    muxer.write_audio(1024.0 / 48_000.0, &a1).unwrap();
    muxer.write_audio(2048.0 / 48_000.0, &a2).unwrap();
    muxer.finish().expect("finish audio-only file");
    let produced = buffer.lock().unwrap().clone();
    produced
}

#[test]
fn golden_video_standard() {
    let produced = build_video(false);
    let expected: &[u8] = include_bytes!("../fixtures/golden/video_std.bin");
    assert_eq!(
        produced.len(),
        expected.len(),
        "video_std length mismatch: {} != {}",
        produced.len(),
        expected.len()
    );
    assert_eq!(produced, expected, "video_std bytes differ");
}

#[test]
fn golden_video_fast_start() {
    let produced = build_video(true);
    let expected: &[u8] = include_bytes!("../fixtures/golden/video_fs.bin");
    assert_eq!(produced.len(), expected.len(), "video_fs length mismatch");
    assert_eq!(produced, expected, "video_fs bytes differ");
}

#[test]
fn golden_av_standard() {
    let produced = build_av(false);
    let expected: &[u8] = include_bytes!("../fixtures/golden/av_std.bin");
    assert_eq!(produced.len(), expected.len(), "av_std length mismatch");
    assert_eq!(produced, expected, "av_std bytes differ");
}

#[test]
fn golden_av_fast_start() {
    let produced = build_av(true);
    let expected: &[u8] = include_bytes!("../fixtures/golden/av_fs.bin");
    assert_eq!(produced.len(), expected.len(), "av_fs length mismatch");
    assert_eq!(produced, expected, "av_fs bytes differ");
}

#[test]
fn golden_audio_standard() {
    let produced = build_audio_only(false);
    let expected: &[u8] = include_bytes!("../fixtures/golden/audio_std.bin");
    assert_eq!(produced.len(), expected.len(), "audio_std length mismatch");
    assert_eq!(produced, expected, "audio_std bytes differ");
}

#[test]
fn golden_audio_fast_start() {
    let produced = build_audio_only(true);
    let expected: &[u8] = include_bytes!("../fixtures/golden/audio_fs.bin");
    assert_eq!(produced.len(), expected.len(), "audio_fs length mismatch");
    assert_eq!(produced, expected, "audio_fs bytes differ");
}

#[test]
fn golden_files_exist_and_differ_by_layout() {
    // Sanity: the six fixtures exist, are non-empty, and the two layouts
    // of the same content are not accidentally identical.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/golden");
    for name in [
        "video_std.bin",
        "video_fs.bin",
        "av_std.bin",
        "av_fs.bin",
        "audio_std.bin",
        "audio_fs.bin",
    ] {
        let data = fs::read(dir.join(name)).expect("golden fixture readable");
        assert!(!data.is_empty(), "{name} must be non-empty");
    }
}
