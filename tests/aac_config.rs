//! B06 AAC contract: correct AudioSpecificConfig bytes, `mp4a` sample rate,
//! and builder rejection of invalid AAC configurations.

use muxide::api::{AacProfile, AudioCodec, MuxerBuilder};
use muxide::fragmented::{FragmentAudioConfig, FragmentConfig, FragmentedError, FragmentedMuxer};

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn parse_child(haystack: &[u8], typ: [u8; 4]) -> &[u8] {
    let mut cursor = 0;
    while cursor + 8 <= haystack.len() {
        let size = be_u32(&haystack[cursor..cursor + 4]) as usize;
        if size < 8 || cursor + size > haystack.len() {
            break;
        }
        if haystack[cursor + 4..cursor + 8] == typ {
            return &haystack[cursor..cursor + size];
        }
        cursor += size;
    }
    panic!("missing box {:?}", std::str::from_utf8(&typ).unwrap());
}

/// Extract the AudioSpecificConfig bytes from an `esds` box payload.
fn asc_from_esds(esds_payload: &[u8]) -> Vec<u8> {
    // version/flags (4), ES_Descriptor tag (0x03) + len, ES_ID (2) + flags (1),
    // DecoderConfigDescriptor tag (0x04) + len, 13 fixed bytes, then
    // DecoderSpecificInfo tag (0x05) + len + ASC.
    assert_eq!(esds_payload[4], 0x03, "expected ES_Descriptor");
    let mut cursor = 4 + 2 + 3;
    assert_eq!(esds_payload[cursor], 0x04, "expected DecoderConfigDescriptor");
    let dec_len = esds_payload[cursor + 1] as usize;
    cursor += 2 + 13;
    assert_eq!(
        esds_payload[cursor], 0x05,
        "expected DecoderSpecificInfo, got {:#x} (payload len {})",
        esds_payload[cursor],
        esds_payload.len()
    );
    let asc_len = esds_payload[cursor + 1] as usize;
    assert!(dec_len >= asc_len + 2 + 13, "descriptor lengths consistent");
    esds_payload[cursor + 2..cursor + 2 + asc_len].to_vec()
}

/// `mp4a` samplerate field (16.16 fixed point at entry offset 24) and ASC.
fn mp4a_fields(data: &[u8]) -> (u32, Vec<u8>) {
    let top_off = find_top(data, *b"moov");
    let moov = &data[top_off..];
    let trak = parse_child(&moov[8..], *b"trak");
    let mdia = parse_child(&trak[8..], *b"mdia");
    let minf = parse_child(&mdia[8..], *b"minf");
    let stbl = parse_child(&minf[8..], *b"stbl");
    let stsd = parse_child(&stbl[8..], *b"stsd");
    // stsd payload: version/flags (4) + entry_count (4), then entries.
    let mp4a = parse_child(&stsd[16..], *b"mp4a");
    let entry = &mp4a[8..];
    let rate = be_u32(&entry[24..28]);
    // mp4a entry: 28-byte fixed header, then child boxes (esds).
    let esds = parse_child(&entry[28..], *b"esds");
    let asc = asc_from_esds(&esds[8..]);
    (rate, asc)
}

fn find_top(data: &[u8], typ: [u8; 4]) -> usize {
    let mut cursor = 0;
    while cursor + 8 <= data.len() {
        let size = be_u32(&data[cursor..cursor + 4]) as usize;
        if size < 8 || cursor + size > data.len() {
            break;
        }
        if data[cursor + 4..cursor + 8] == typ {
            return cursor;
        }
        cursor += size;
    }
    panic!("missing top-level box {:?}", std::str::from_utf8(&typ).unwrap());
}

fn progressive_aac(profile: AacProfile, sample_rate: u32, channels: u16) -> Vec<u8> {
    let mut muxer = MuxerBuilder::new(Vec::new())
        .audio(AudioCodec::Aac(profile), sample_rate, channels)
        .with_fast_start(false)
        .build()
        .expect("valid AAC config must build");
    // ADTS frame: syncword + minimal valid header; content is irrelevant
    // for the esds/mp4a assertions (ADTS is stripped, headers parsed).
    let mut frame = vec![0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC];
    frame.extend_from_slice(&[0u8; 100]);
    let frame_len = frame.len();
    frame[3] = (frame[3] & 0xFC) | ((frame_len >> 11) as u8 & 0x03);
    frame[4] = ((frame_len >> 3) & 0xFF) as u8;
    frame[5] = ((frame[5] & 0x1F) | (((frame_len & 0x07) << 5) as u8)) as u8;
    muxer.write_audio(0.0, &frame).unwrap();
    muxer.write_audio(1024.0 / sample_rate as f64, &frame).unwrap();
    muxer.finish_in_place().unwrap();
    muxer.into_writer()
}

fn fragmented_aac_init(profile: AacProfile, sample_rate: u32, channels: u16) -> Vec<u8> {
    let audio = FragmentAudioConfig {
        codec: AudioCodec::Aac(profile),
        sample_rate,
        channels,
    };
    FragmentedMuxer::new_audio_only(audio)
        .expect("valid AAC config must build")
        .init_segment()
}

#[test]
fn aac_asc_bytes_in_progressive_esds() {
    let cases = [
        (AacProfile::Lc, 44100, 2, vec![0x12, 0x10]),
        (AacProfile::Lc, 96000, 2, vec![0x10, 0x10]),
        (AacProfile::Lc, 44100, 6, vec![0x12, 0x30]),
        (AacProfile::Lc, 37800, 1, vec![0x17, 0x80, 0x49, 0xD4, 0x08]),
        (AacProfile::He, 24000, 2, vec![0x2B, 0x11, 0x88, 0x00]),
        (AacProfile::Hev2, 24000, 2, vec![0xEB, 0x09, 0x88, 0x00]),
    ];
    for (profile, rate, channels, expected) in cases {
        let data = progressive_aac(profile, rate, channels);
        let (_, asc) = mp4a_fields(&data);
        assert_eq!(asc, expected, "ASC mismatch for {:?} {} Hz", profile, rate);
    }
}

#[test]
fn aac_asc_bytes_in_fragmented_init_segment() {
    let cases = [
        (AacProfile::Lc, 44100, 2, vec![0x12, 0x10]),
        (AacProfile::Lc, 37800, 1, vec![0x17, 0x80, 0x49, 0xD4, 0x08]),
        (AacProfile::He, 24000, 2, vec![0x2B, 0x11, 0x88, 0x00]),
        (AacProfile::Hev2, 24000, 2, vec![0xEB, 0x09, 0x88, 0x00]),
    ];
    for (profile, rate, channels, expected) in cases {
        let data = fragmented_aac_init(profile, rate, channels);
        let (_, asc) = mp4a_fields(&data);
        assert_eq!(
            asc, expected,
            "fMP4 ASC mismatch for {:?} {} Hz",
            profile, rate
        );
    }
}

#[test]
fn mp4a_samplerate_field() {
    let (rate, _) = mp4a_fields(&progressive_aac(AacProfile::Lc, 48000, 2));
    assert_eq!(rate, 0xBB80_0000, "48000 must be 16.16 fixed point");
    let (rate, _) = mp4a_fields(&progressive_aac(AacProfile::Lc, 96000, 2));
    assert_eq!(rate, 0x0000_0000, "96000 exceeds 16.16, must be 0");
    let (rate, _) = mp4a_fields(&progressive_aac(AacProfile::He, 24000, 2));
    assert_eq!(rate, 0xBB80_0000, "HE 24000 reports doubled 48000 output");
}

#[test]
fn progressive_builder_rejects_invalid_aac() {
    // channels 0
    assert!(matches!(
        MuxerBuilder::new(Vec::<u8>::new())
            .audio(AudioCodec::Aac(AacProfile::Lc), 48000, 0)
            .build(),
        Err(muxide::api::MuxerError::InvalidAacConfig { .. })
    ));
    // channels 8
    assert!(matches!(
        MuxerBuilder::new(Vec::<u8>::new())
            .audio(AudioCodec::Aac(AacProfile::Lc), 48000, 8)
            .build(),
        Err(muxide::api::MuxerError::InvalidAacConfig { .. })
    ));
    // HE core rate above 48000
    assert!(matches!(
        MuxerBuilder::new(Vec::<u8>::new())
            .audio(AudioCodec::Aac(AacProfile::He), 64000, 2)
            .build(),
        Err(muxide::api::MuxerError::InvalidAacConfig { .. })
    ));
    // HEv2 without stereo output channels
    assert!(matches!(
        MuxerBuilder::new(Vec::<u8>::new())
            .audio(AudioCodec::Aac(AacProfile::Hev2), 24000, 1)
            .build(),
        Err(muxide::api::MuxerError::InvalidAacConfig { .. })
    ));
}

#[test]
fn fragmented_builders_reject_invalid_aac() {
    let bad = [
        FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 0,
        },
        FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 8,
        },
        FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::He),
            sample_rate: 64000,
            channels: 2,
        },
        FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Hev2),
            sample_rate: 24000,
            channels: 1,
        },
    ];
    for audio in &bad {
        assert!(
            matches!(
                FragmentedMuxer::new_audio_only(audio.clone()),
                Err(FragmentedError::InvalidAacConfig { .. })
            ),
            "new_audio_only must reject {:?}",
            audio
        );
        assert!(
            matches!(
                FragmentedMuxer::new_with_audio(FragmentConfig::new(640, 480, 90000), audio.clone()),
                Err(FragmentedError::InvalidAacConfig { .. })
            ),
            "new_with_audio must reject {:?}",
            audio
        );
    }
}
