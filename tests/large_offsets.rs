//! B02 64-bit layout test: >4 GiB buffered output uses `largesize` + `co64`.
//!
//! The buffered writer holds ~4.3 GB, so this test is gated behind the
//! `large-tests` feature and ignored otherwise:
//! `cargo test --release --features large-tests --test large_offsets`.

use muxide::api::{AacProfile, AudioCodec, MuxerBuilder, VideoCodec};
use std::{fs, io::Write, path::Path};

const SAMPLES: usize = 4400;
const SAMPLE_LEN: usize = 1024 * 1024;
// Audio frames to cover the same 4400/30 s of media: 4400/30*48000/1024.
const AUDIO_SAMPLES: usize = 6875;
const HEAD_CAP: usize = 64 * 1024;
const TAIL_CAP: usize = 1024 * 1024;

/// `Write` sink that counts bytes, discards them, and retains only the
/// first 64 KiB and the final 1 MiB.
struct CountingSink {
    total: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl CountingSink {
    fn new() -> Self {
        Self {
            total: 0,
            head: Vec::new(),
            tail: Vec::new(),
        }
    }
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.head.len() < HEAD_CAP {
            let take = (HEAD_CAP - self.head.len()).min(buf.len());
            self.head.extend_from_slice(&buf[..take]);
        }
        self.tail.extend_from_slice(buf);
        if self.tail.len() > TAIL_CAP {
            let drop = self.tail.len() - TAIL_CAP;
            self.tail.drain(..drop);
        }
        self.total += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_hex_fixture(dir: &str, name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(dir)
        .join(name);
    let contents = fs::read_to_string(path).expect("fixture must be readable");
    let hex: String = contents.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex"));
    }
    out
}

/// Pad an Annex B frame to exactly 1 MiB with filler NALs (type 12).
fn pad_to_mebibyte(frame: &[u8]) -> Vec<u8> {
    assert!(frame.len() < SAMPLE_LEN, "fixture must fit in 1 MiB");
    let mut out = Vec::with_capacity(SAMPLE_LEN);
    out.extend_from_slice(frame);
    while out.len() + 8 <= SAMPLE_LEN {
        out.extend_from_slice(&[0, 0, 0, 1, 12, 0, 0, 0]);
    }
    while out.len() < SAMPLE_LEN {
        out.push(0);
    }
    assert_eq!(out.len(), SAMPLE_LEN);
    out
}

/// Raw AAC payload length of an ADTS frame: frame length minus the header.
fn adts_raw_len(frame: &[u8]) -> usize {
    assert_eq!(frame[0], 0xFF, "missing ADTS syncword");
    assert_eq!(frame[1] & 0xF0, 0xF0, "missing ADTS syncword");
    let len = (((frame[3] & 0x03) as usize) << 11)
        | ((frame[4] as usize) << 3)
        | ((frame[5] >> 5) as usize);
    assert_eq!(len, frame.len(), "ADTS length must match fixture");
    let header = if frame[1] & 0x01 == 1 { 7 } else { 9 };
    len - header
}

fn find_box(haystack: &[u8], typ: [u8; 4]) -> (usize, usize) {
    let mut cursor = 0;
    while cursor + 8 <= haystack.len() {
        let size = u32::from_be_bytes(haystack[cursor..cursor + 4].try_into().unwrap()) as usize;
        if size < 8 || cursor + size > haystack.len() {
            break;
        }
        let found: [u8; 4] = haystack[cursor + 4..cursor + 8].try_into().unwrap();
        if found == typ {
            return (cursor, size);
        }
        cursor += size;
    }
    panic!("missing box {:?}", std::str::from_utf8(&typ).unwrap());
}

#[test]
#[cfg_attr(not(feature = "large-tests"), ignore)]
fn buffered_output_over_4gib_uses_largesize_and_co64() {
    let key = pad_to_mebibyte(&read_hex_fixture("video_samples", "frame0_key.264"));
    let inter = pad_to_mebibyte(&read_hex_fixture("video_samples", "frame1_p.264"));
    let audio_frames = [
        read_hex_fixture("audio_samples", "frame0.aac.adts"),
        read_hex_fixture("audio_samples", "frame1.aac.adts"),
        read_hex_fixture("audio_samples", "frame2.aac.adts"),
    ];
    let audio_raw: Vec<usize> = audio_frames.iter().map(|f| adts_raw_len(f)).collect();

    let mut muxer = MuxerBuilder::new(CountingSink::new())
        .video(VideoCodec::H264, 640, 480, 30.0)
        .audio(AudioCodec::Aac(AacProfile::Lc), 48_000, 2)
        .with_fast_start(false)
        .build()
        .expect("build av muxer");
    for i in 0..SAMPLES {
        let (sample, is_key) = if i == 0 {
            (&key, true)
        } else {
            (&inter, false)
        };
        muxer
            .write_video(i as f64 / 30.0, sample, is_key)
            .expect("write video sample");
    }
    for i in 0..AUDIO_SAMPLES {
        muxer
            .write_audio(i as f64 * 1024.0 / 48_000.0, &audio_frames[i % 3])
            .expect("write audio sample");
    }
    muxer.finish_in_place().expect("finish large file");
    let sink = muxer.into_writer();

    // Interleaved layout: one chunk per sample on each track, and both
    // tracks span the whole file, so chunk offsets span past u32::MAX.
    // Converted video payloads equal the 1 MiB Annex B inputs (4-byte
    // start codes map to 4-byte lengths); audio payloads are the ADTS
    // frames minus their headers.
    let audio_total: u64 = (0..AUDIO_SAMPLES)
        .map(|i| audio_raw[i % 3] as u64)
        .sum();
    let payload_total = SAMPLES as u64 * SAMPLE_LEN as u64 + audio_total;
    assert!(
        sink.total > u32::MAX as u64,
        "test must exceed 4 GiB, got {}",
        sink.total
    );

    // Head: ftyp, then the 16-byte mdat header (size == 1, largesize).
    let ftyp_len = u32::from_be_bytes(sink.head[0..4].try_into().unwrap()) as usize;
    assert_eq!(&sink.head[4..8], b"ftyp");
    let mdat = &sink.head[ftyp_len..ftyp_len + 16];
    assert_eq!(u32::from_be_bytes(mdat[0..4].try_into().unwrap()), 1);
    assert_eq!(&mdat[4..8], b"mdat");
    assert_eq!(
        u64::from_be_bytes(mdat[8..16].try_into().unwrap()),
        16 + payload_total,
        "mdat largesize must cover the payload"
    );

    // Tail: the final box is moov; its sample table must use co64, not stco.
    let mut moov_start = None;
    let mut cursor = 0;
    while let Some(pos) = sink.tail[cursor..]
        .windows(4)
        .position(|w| w == b"moov")
    {
        let typ_at = cursor + pos;
        let start = typ_at - 4;
        let size = u32::from_be_bytes(sink.tail[start..start + 4].try_into().unwrap()) as usize;
        if start + size == sink.tail.len() {
            moov_start = Some(start);
        }
        cursor = typ_at + 4;
    }
    let moov_start = moov_start.expect("moov must close the file");
    let moov = &sink.tail[moov_start..];
    assert_eq!(&moov[4..8], b"moov");

    // Walk every trak in moov -> mdia -> minf -> stbl. Both tracks span
    // the whole file, so every sample table must use co64, never stco.
    let mut saw_co64 = false;
    let mut saw_stco = false;
    let mut traks = 0;
    let mut cursor = 8;
    while cursor + 8 <= moov.len() {
        let size = u32::from_be_bytes(moov[cursor..cursor + 4].try_into().unwrap()) as usize;
        if size < 8 || cursor + size > moov.len() {
            break;
        }
        if &moov[cursor + 4..cursor + 8] == b"trak" {
            traks += 1;
            let trak = &moov[cursor..cursor + size];
            let (mdia_off, mdia_len) = find_box(&trak[8..], *b"mdia");
            let mdia = &trak[8 + mdia_off..8 + mdia_off + mdia_len];
            let (minf_off, minf_len) = find_box(&mdia[8..], *b"minf");
            let minf = &mdia[8 + minf_off..8 + minf_off + minf_len];
            let (stbl_off, stbl_len) = find_box(&minf[8..], *b"stbl");
            let stbl = &minf[8 + stbl_off..8 + stbl_off + stbl_len];
            let mut child = 8;
            while child + 8 <= stbl.len() {
                let csize =
                    u32::from_be_bytes(stbl[child..child + 4].try_into().unwrap()) as usize;
                if csize < 8 || child + csize > stbl.len() {
                    break;
                }
                match &stbl[child + 4..child + 8] {
                    b"co64" => saw_co64 = true,
                    b"stco" => saw_stco = true,
                    _ => {}
                }
                child += csize;
            }
        }
        cursor += size;
    }
    assert_eq!(traks, 2, "moov must hold the video and audio tracks");
    assert!(saw_co64, "moov must contain a co64 box");
    assert!(!saw_stco, "moov must not contain stco past 4 GiB");
}
