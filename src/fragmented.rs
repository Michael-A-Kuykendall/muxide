//! Fragmented MP4 (fMP4) support for streaming applications.
//!
//! Fragmented MP4 splits the container into an init segment (ftyp + moov)
//! and media segments (moof + mdat). This is essential for:
//! - DASH streaming
//! - HLS with fMP4
//! - Low-latency live streaming
//!
//! # Track Configurations
//!
//! The `FragmentedMuxer` supports three track configurations:
//!
//! 1. **Video-only** — Created with [`FragmentedMuxer::new`]. Contains a single
//!    video track (track ID 1). Use [`write_video`] to queue samples.
//!    [`write_audio`] will return [`FragmentedError::AudioTrackNotConfigured`].
//!
//! 2. **Audio-only** — Created with [`FragmentedMuxer::new_audio_only`]. Contains a
//!    single audio track (track ID 1). Use [`write_audio`] to queue samples.
//!    [`write_video`] will return [`FragmentedError::VideoTrackNotConfigured`].
//!
//! 3. **Video + Audio (two-track)** — Created with [`FragmentedMuxer::new_with_audio`].
//!    Contains a video track (track ID 1) and an audio track (track ID 2).
//!    Use [`write_video`] for video samples and [`write_audio`] for audio samples.
//!    Both methods enforce monotonic DTS per track. The init segment contains
//!    two `trak` boxes and two `trex` entries. Media segments (`moof` + `mdat`)
//!    contain two `traf` boxes (one per track), each with its own `tfdt` and `trun`.
//!
//! # Fragment Duration
//!
//! The [`FragmentConfig::fragment_duration_ms`] field controls the target
//! duration of each fragment. Use [`ready_to_flush`] to determine when enough
//! samples have been queued to produce a fragment of the desired duration.
//! Call [`flush_segment`] to produce a media segment (`moof` + `mdat`).
//!
//! # Example: Two-Track Fragmented MP4
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use muxide::api::{VideoCodec, AudioCodec, AacProfile};
//! use muxide::fragmented::{FragmentConfig, FragmentedMuxer, FragmentAudioConfig};
//!
//! // Configure video + audio
//! let config = FragmentConfig::new(1920, 1080, 90000);
//! let audio = FragmentAudioConfig {
//!     codec: AudioCodec::Aac(AacProfile::Lc),
//!     sample_rate: 48000,
//!     channels: 2,
//! };
//! let mut muxer = FragmentedMuxer::new_with_audio(config, audio)?;
//!
//! // Get init segment (ftyp + moov with two tracks)
//! let init = muxer.init_segment();
//!
//! // Write video and audio frames
//! let video_frame_data = vec![0u8; 100];
//! let audio_frame_data = vec![0u8; 50];
//! muxer.write_video(0, 0, &video_frame_data, true)?;
//! muxer.write_audio(0, 0, &audio_frame_data)?;
//!
//! // Flush when ready
//! if let Some(segment) = muxer.flush_segment() {
//!     // Send segment to client
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Example: Audio-Only Fragmented MP4
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use muxide::api::{AudioCodec, AacProfile};
//! use muxide::fragmented::{FragmentedMuxer, FragmentAudioConfig};
//!
//! let audio = FragmentAudioConfig {
//!     codec: AudioCodec::Aac(AacProfile::Lc),
//!     sample_rate: 48000,
//!     channels: 2,
//! };
//! let mut muxer = FragmentedMuxer::new_audio_only(audio)?;
//!
//! let init = muxer.init_segment();
//! let audio_frame = vec![0u8; 50];
//! muxer.write_audio(0, 0, &audio_frame)?;
//! if let Some(segment) = muxer.flush_segment() { /* ... */ }
//! # Ok(())
//! # }
//! ```
//!
//! # Example: Video-Only Fragmented MP4
//!
//! ```
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use muxide::api::VideoCodec;
//! use muxide::fragmented::{FragmentConfig, FragmentedMuxer};
//!
//! let config = FragmentConfig::new(1920, 1080, 90000);
//! let mut muxer = FragmentedMuxer::new(config)?;
//!
//! let init = muxer.init_segment();
//! let frame_data = vec![0u8; 100];
//! muxer.write_video(0, 0, &frame_data, true)?;
//! if let Some(segment) = muxer.flush_segment() { /* ... */ }
//! # Ok(())
//! # }
//! ```

use std::borrow::Cow;

use crate::api::AudioCodec;
use crate::codec::h264::annexb_to_avcc;
use crate::codec::opus_packet_samples;
use crate::muxer::mp4::{
    build_mp4a_box, build_opus_box, check_aac_config, encode_language_code, Mp4AudioTrack,
};

/// Errors that can occur during fragmented MP4 muxing.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum FragmentedError {
    /// DTS values must be non-decreasing.
    NonMonotonicDts { prev_dts: u64, curr_dts: u64 },
    /// `write_audio` was called on a muxer that has no audio track.
    AudioTrackNotConfigured,
    /// `write_video` was called on a muxer that has no video track.
    VideoTrackNotConfigured,
    /// Video width or height is outside `1..=65535`.
    InvalidDimensions { width: u32, height: u32 },
    /// The AAC configuration is invalid (bad channels, or an HE/HEv2
    /// core rate that cannot be signaled).
    InvalidAacConfig { reason: String },
    /// A video sample is neither length-prefixed nor Annex B.
    MalformedVideoSample { reason: String },
}

impl std::error::Error for FragmentedError {}

impl std::fmt::Display for FragmentedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FragmentedError::NonMonotonicDts { prev_dts, curr_dts } => {
                write!(
                    f,
                    "DTS values must be non-decreasing: prev={}, curr={}",
                    prev_dts, curr_dts
                )
            }
            FragmentedError::AudioTrackNotConfigured => {
                write!(f, "audio track is not configured on this muxer")
            }
            FragmentedError::VideoTrackNotConfigured => {
                write!(f, "video track is not configured on this muxer")
            }
            FragmentedError::InvalidDimensions { width, height } => {
                write!(
                    f,
                    "video dimensions {width}x{height} are outside the supported range 1..=65535"
                )
            }
            FragmentedError::InvalidAacConfig { reason } => {
                write!(f, "invalid AAC configuration: {}", reason)
            }
            FragmentedError::MalformedVideoSample { reason } => {
                write!(f, "malformed video sample: {}", reason)
            }
        }
    }
}

fn validate_visual_dimensions(width: u32, height: u32) -> Result<(), FragmentedError> {
    if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        Err(FragmentedError::InvalidDimensions { width, height })
    } else {
        Ok(())
    }
}

/// Configuration for fragmented MP4 output.
#[derive(Debug, Clone)]
pub struct FragmentConfig {
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// Media timescale (typically 90000 for video).
    pub timescale: u32,
    /// Target fragment duration in milliseconds.
    pub fragment_duration_ms: u32,
    /// SPS NAL unit (H.264 required for init segment).
    pub sps: Vec<u8>,
    /// PPS NAL unit (H.264 required for init segment).
    pub pps: Vec<u8>,
    /// VPS NAL unit (H.265 required for init segment).
    pub vps: Option<Vec<u8>>,
    /// Sequence Header OBU (AV1 required for init segment).
    pub av1_sequence_header: Option<Vec<u8>>,
    /// VP9 configuration (extracted from first keyframe).
    pub vp9_config: Option<crate::codec::vp9::Vp9Config>,
}

impl FragmentConfig {
    /// Create a new fragmented MP4 configuration.
    ///
    /// The SPS/PPS (and VPS for H.265) must be real codec parameter sets
    /// extracted from the encoder output. Using example or placeholder bytes
    /// produces a structurally valid but semantically wrong MP4.
    pub fn new(width: u32, height: u32, timescale: u32) -> Self {
        Self {
            width,
            height,
            timescale,
            fragment_duration_ms: 2000,
            sps: Vec::new(),
            pps: Vec::new(),
            vps: None,
            av1_sequence_header: None,
            vp9_config: None,
        }
    }

    /// Set the target fragment duration in milliseconds.
    pub fn with_fragment_duration_ms(mut self, duration_ms: u32) -> Self {
        self.fragment_duration_ms = duration_ms;
        self
    }
}

/// Configuration for the audio track of a fragmented MP4.
///
/// Used with [`FragmentedMuxer::new_audio_only`] to produce audio-only
/// fMP4 output (init segment with a single audio `trak`).
#[derive(Debug, Clone)]
pub struct FragmentAudioConfig {
    /// Audio codec (AAC or Opus).
    pub codec: AudioCodec,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of audio channels.
    pub channels: u16,
}

/// Sample information for fragmented muxing.
#[derive(Debug, Clone)]
struct FragmentSample {
    /// Presentation timestamp in timescale units.
    pts: u64,
    /// Decode timestamp in timescale units.
    dts: u64,
    /// Sample data (AVCC format).
    data: Vec<u8>,
    /// Whether this is a sync sample (keyframe).
    is_sync: bool,
}

/// A sample buffer for a single track (video or audio).
#[derive(Debug, Default)]
struct TrackSamples {
    samples: Vec<FragmentSample>,
    last_dts: Option<u64>,
    base_media_decode_time: u64,
}

impl TrackSamples {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, sample: FragmentSample) -> Result<(), FragmentedError> {
        if let Some(last) = self.last_dts {
            if sample.dts < last {
                return Err(FragmentedError::NonMonotonicDts {
                    prev_dts: last,
                    curr_dts: sample.dts,
                });
            }
        }
        self.last_dts = Some(sample.dts);
        self.samples.push(sample);
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    fn take_samples(&mut self) -> Vec<FragmentSample> {
        std::mem::take(&mut self.samples)
    }
}

/// A fragmented MP4 muxer for streaming applications.
#[derive(Debug)]
pub struct FragmentedMuxer {
    config: FragmentConfig,
    audio: Option<FragmentAudioConfig>,
    has_video: bool,
    video_track: TrackSamples,
    audio_track: TrackSamples,
    sequence_number: u32,
    init_segment: Option<Vec<u8>>,
}

impl FragmentedMuxer {
    /// Create a new fragmented muxer with the given (video) configuration.
    ///
    /// # Errors
    ///
    /// Returns [`FragmentedError::InvalidDimensions`] when `width` or `height`
    /// is outside `1..=65535`.
    pub fn new(config: FragmentConfig) -> Result<Self, FragmentedError> {
        validate_visual_dimensions(config.width, config.height)?;
        Ok(Self {
            config,
            audio: None,
            has_video: true,
            video_track: TrackSamples::new(),
            audio_track: TrackSamples::new(),
            sequence_number: 1,
            init_segment: None,
        })
    }

    /// Create a new fragmented muxer with both video and audio tracks.
    ///
    /// This creates a two-track fMP4 suitable for DASH/HLS streaming with both
    /// video and audio. The video configuration comes from `config` and the
    /// audio configuration from `audio`.
    ///
    /// # Errors
    ///
    /// Returns an error if the audio codec is `AudioCodec::None`, or if the
    /// video dimensions are outside `1..=65535`.
    ///
    /// Audio timestamps passed to [`write_audio`](Self::write_audio) are in
    /// audio samples (the audio sample rate), not the video timescale.
    pub fn new_with_audio(
        config: FragmentConfig,
        audio: FragmentAudioConfig,
    ) -> Result<Self, FragmentedError> {
        if audio.codec == AudioCodec::None {
            return Err(FragmentedError::AudioTrackNotConfigured);
        }
        if let AudioCodec::Aac(profile) = audio.codec {
            if let Err(reason) =
                check_aac_config(audio.sample_rate, audio.channels, profile)
            {
                return Err(FragmentedError::InvalidAacConfig { reason });
            }
        }
        validate_visual_dimensions(config.width, config.height)?;
        Ok(Self {
            config,
            audio: Some(audio),
            has_video: true,
            video_track: TrackSamples::new(),
            audio_track: TrackSamples::new(),
            sequence_number: 1,
            init_segment: None,
        })
    }

    /// Create a new audio-only fragmented muxer.
    ///
    /// The init segment contains `ftyp` + `moov` with a single audio `trak`
    /// (AAC `mp4a` or `Opus` sample entry) and an `mvex` box referencing it.
    /// The media timescale equals the audio sample rate, so sample timestamps
    /// passed to [`write_audio`](Self::write_audio) are in audio samples.
    ///
    /// # Errors
    ///
    /// Returns an error if the codec is `AudioCodec::None`.
    pub fn new_audio_only(audio: FragmentAudioConfig) -> Result<Self, FragmentedError> {
        if audio.codec == AudioCodec::None {
            return Err(FragmentedError::AudioTrackNotConfigured);
        }
        if let AudioCodec::Aac(profile) = audio.codec {
            if let Err(reason) =
                check_aac_config(audio.sample_rate, audio.channels, profile)
            {
                return Err(FragmentedError::InvalidAacConfig { reason });
            }
        }
        let timescale = audio.sample_rate.max(1);
        let config = FragmentConfig {
            width: 0,
            height: 0,
            timescale,
            fragment_duration_ms: 2000,
            sps: Vec::new(),
            pps: Vec::new(),
            vps: None,
            av1_sequence_header: None,
            vp9_config: None,
        };
        Ok(Self {
            config,
            audio: Some(audio),
            has_video: false,
            video_track: TrackSamples::new(),
            audio_track: TrackSamples::new(),
            sequence_number: 1,
            init_segment: None,
        })
    }

    /// Get the initialization segment (ftyp + moov).
    /// This should be sent once at the start of a stream.
    pub fn init_segment(&mut self) -> Vec<u8> {
        if let Some(ref init) = self.init_segment {
            return init.clone();
        }

        let mut buf = Vec::new();

        // ftyp box
        let ftyp = build_ftyp_fmp4();
        buf.extend_from_slice(&ftyp);

        // moov box (no sample tables for fMP4)
        let moov = build_moov_fmp4(&self.config, self.has_video, self.audio.as_ref());
        buf.extend_from_slice(&moov);

        self.init_segment = Some(buf.clone());
        buf
    }

    /// True for H.264/H.265 tracks, whose samples are NAL units that may
    /// arrive Annex B or length-prefixed. Mirrors the codec selection in
    /// `build_stsd_fmp4`: anything without an AV1 sequence header or a VP9
    /// config is H.264/H.265. AV1 and VP9 samples pass through unchanged.
    fn video_needs_nal_normalization(config: &FragmentConfig) -> bool {
        config.av1_sequence_header.is_none() && config.vp9_config.is_none()
    }

    /// Queue a video sample for the current fragment.
    ///
    /// - `pts`: Presentation timestamp in timescale units
    /// - `dts`: Decode timestamp in timescale units
    /// - `data`: H.264/H.265 samples in Annex B or 4-byte length-prefixed
    ///   format (Annex B is converted); AV1 length-prefixed OBUs and raw VP9
    ///   frames pass through unchanged.
    /// - `is_sync`: True if this is a sync sample (keyframe)
    pub fn write_video(
        &mut self,
        pts: u64,
        dts: u64,
        data: &[u8],
        is_sync: bool,
    ) -> Result<(), FragmentedError> {
        if !self.has_video {
            return Err(FragmentedError::VideoTrackNotConfigured);
        }
        let normalized: Cow<[u8]> = if Self::video_needs_nal_normalization(&self.config) {
            normalize_nal_sample(data)?
        } else {
            Cow::Borrowed(data)
        };
        let sample = FragmentSample {
            pts,
            dts,
            data: normalized.into_owned(),
            is_sync,
        };
        self.video_track.push(sample)
    }

    /// Queue an audio sample for the current fragment (audio-only or two-track muxers).
    ///
    /// - `pts`: Presentation timestamp in audio samples (the audio sample rate)
    /// - `dts`: Decode timestamp in audio samples (equal to `pts` for audio)
    /// - `data`: Raw encoded audio sample (AAC raw frame or Opus packet)
    ///
    /// Audio samples are always sync samples.
    pub fn write_audio(&mut self, pts: u64, dts: u64, data: &[u8]) -> Result<(), FragmentedError> {
        if self.audio.is_none() {
            return Err(FragmentedError::AudioTrackNotConfigured);
        }
        let sample = FragmentSample {
            pts,
            dts,
            data: data.to_vec(),
            is_sync: true,
        };
        self.audio_track.push(sample)
    }

    /// Flush all queued samples as a media segment (moof + mdat).
    /// Returns None if there are no samples to flush.
    pub fn flush_segment(&mut self) -> Option<Vec<u8>> {
        if self.video_track.is_empty() && self.audio_track.is_empty() {
            return None;
        }

        let video_fallback = (self.config.timescale / 30).max(1);
        let audio_fallback = match self.audio.as_ref() {
            Some(audio) => {
                let packet = self
                    .audio_track
                    .samples
                    .first()
                    .map(|sample| sample.data.as_slice())
                    .unwrap_or(&[]);
                match audio.codec {
                    AudioCodec::Opus => opus_packet_samples(packet).unwrap_or(960),
                    AudioCodec::Aac(_) | AudioCodec::None => 1024,
                }
            }
            None => 1024,
        };
        let audio_track_id = if self.has_video { 2 } else { 1 };

        // Calculate new base times before taking samples
        let new_video_base = if self.video_track.samples.len() >= 2 {
            let samples = &self.video_track.samples;
            let duration_total = samples.last().unwrap().dts.saturating_sub(samples[0].dts);
            let avg_duration = duration_total / (samples.len() as u64 - 1);
            Some(samples.last().unwrap().dts + avg_duration)
        } else if self.video_track.samples.len() == 1 {
            Some(self.video_track.samples[0].dts + u64::from(video_fallback))
        } else {
            None
        };

        let new_audio_base = if self.audio_track.samples.len() >= 2 {
            let samples = &self.audio_track.samples;
            let duration_total = samples.last().unwrap().dts.saturating_sub(samples[0].dts);
            let avg_duration = duration_total / (samples.len() as u64 - 1);
            Some(samples.last().unwrap().dts + avg_duration)
        } else if self.audio_track.samples.len() == 1 {
            Some(self.audio_track.samples[0].dts + u64::from(audio_fallback))
        } else {
            None
        };

        let video_samples = self.video_track.take_samples();
        let audio_samples = self.audio_track.take_samples();

        let segment = build_media_segment(&MediaSegment {
            video_samples: &video_samples,
            audio_samples: &audio_samples,
            sequence_number: self.sequence_number,
            video_base_time: self.video_track.base_media_decode_time,
            audio_base_time: self.audio_track.base_media_decode_time,
            audio_track_id,
            video_fallback,
            audio_fallback,
        });

        // Update state for next segment
        self.sequence_number += 1;
        if let Some(base) = new_video_base {
            self.video_track.base_media_decode_time = base;
        }
        if let Some(base) = new_audio_base {
            self.audio_track.base_media_decode_time = base;
        }

        Some(segment)
    }

    /// Check if we have enough samples to make a fragment.
    pub fn ready_to_flush(&self) -> bool {
        if self.video_track.is_empty() && self.audio_track.is_empty() {
            return false;
        }
        self.buffered_duration_ms() >= self.config.fragment_duration_ms as u64
    }

    /// Get current fragment duration in milliseconds.
    pub fn current_fragment_duration_ms(&self) -> u64 {
        self.buffered_duration_ms()
    }

    /// Duration spanned by the buffered samples, in milliseconds.
    ///
    /// Returns 0 when fewer than two samples are buffered (no inter-sample
    /// interval is available yet).
    fn buffered_duration_ms(&self) -> u64 {
        let mut max_duration = 0u64;

        if self.video_track.samples.len() >= 2 {
            let first_dts = self.video_track.samples[0].dts;
            let last_dts = self.video_track.samples.last().unwrap().dts;
            let dur = last_dts.saturating_sub(first_dts) * 1000 / self.config.timescale as u64;
            max_duration = max_duration.max(dur);
        }

        if self.audio_track.samples.len() >= 2 {
            let first_dts = self.audio_track.samples[0].dts;
            let last_dts = self.audio_track.samples.last().unwrap().dts;
            let audio_timescale = if let Some(audio) = &self.audio {
                audio.sample_rate
            } else {
                self.config.timescale
            };
            let dur = last_dts.saturating_sub(first_dts) * 1000 / audio_timescale as u64;
            max_duration = max_duration.max(dur);
        }

        max_duration
    }
}

// ============================================================================
// Box building functions for fMP4
// ============================================================================

fn build_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(size as usize);
    buf.extend_from_slice(&size.to_be_bytes());
    buf.extend_from_slice(typ);
    buf.extend_from_slice(payload);
    buf
}

fn build_ftyp_fmp4() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(b"iso5"); // Major brand: ISO Base Media File Format v5
    payload.extend_from_slice(&0u32.to_be_bytes()); // Minor version
    payload.extend_from_slice(b"iso5"); // Compatible brands
    payload.extend_from_slice(b"iso6");
    payload.extend_from_slice(b"mp41");
    build_box(b"ftyp", &payload)
}

fn build_moov_fmp4(
    config: &FragmentConfig,
    has_video: bool,
    audio: Option<&FragmentAudioConfig>,
) -> Vec<u8> {
    let video_track_id: u32 = 1;
    let audio_track_id: u32 = if has_video { 2 } else { 1 };
    let next_track_id = if has_video && audio.is_some() { 3 } else { 2 };

    let mut payload = Vec::new();

    // mvhd (movie header)
    let mvhd = build_mvhd_fmp4(config.timescale, next_track_id);
    payload.extend_from_slice(&mvhd);

    // trak boxes — ISO 14496-12 §8.3: trak must precede mvex
    if has_video {
        let trak = build_trak_fmp4(config);
        payload.extend_from_slice(&trak);
    }
    if let Some(audio_config) = audio {
        let trak = build_audio_trak_fmp4(audio_config, audio_track_id);
        payload.extend_from_slice(&trak);
    }

    // mvex (movie extends) — required for fragmented MP4; one trex per trak
    let mut mvex_payload = Vec::new();
    if has_video {
        mvex_payload.extend_from_slice(&build_trex(video_track_id));
    }
    if audio.is_some() {
        mvex_payload.extend_from_slice(&build_trex(audio_track_id));
    }
    let mvex = build_box(b"mvex", &mvex_payload);
    payload.extend_from_slice(&mvex);

    build_box(b"moov", &payload)
}

fn build_mvhd_fmp4(timescale: u32, next_track_id: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Creation time
    payload.extend_from_slice(&0u32.to_be_bytes()); // Modification time
    payload.extend_from_slice(&timescale.to_be_bytes()); // Timescale
    payload.extend_from_slice(&0u32.to_be_bytes()); // Duration (unknown for live)
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // Rate (1.0)
    payload.extend_from_slice(&0x0100_u16.to_be_bytes()); // Volume (1.0)
    payload.extend_from_slice(&[0u8; 10]); // Reserved
                                           // Unity matrix (36 bytes)
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x4000_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 24]); // Pre-defined
    payload.extend_from_slice(&next_track_id.to_be_bytes()); // Next track ID
    build_box(b"mvhd", &payload)
}

fn build_trex(track_id: u32) -> Vec<u8> {
    // trex (track extends) - default sample flags
    let mut trex_payload = Vec::new();
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    trex_payload.extend_from_slice(&track_id.to_be_bytes()); // Track ID
    trex_payload.extend_from_slice(&1u32.to_be_bytes()); // Default sample description index
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // Default sample duration
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // Default sample size
    trex_payload.extend_from_slice(&0u32.to_be_bytes()); // Default sample flags
    build_box(b"trex", &trex_payload)
}

fn build_trak_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // tkhd (track header)
    let tkhd = build_tkhd_fmp4(config);
    payload.extend_from_slice(&tkhd);

    // mdia (media)
    let mdia = build_mdia_fmp4(config);
    payload.extend_from_slice(&mdia);

    build_box(b"trak", &payload)
}

fn build_tkhd_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0000_0003_u32.to_be_bytes()); // Version 0, flags: enabled + in_movie
    payload.extend_from_slice(&0u32.to_be_bytes()); // Creation time
    payload.extend_from_slice(&0u32.to_be_bytes()); // Modification time
    payload.extend_from_slice(&1u32.to_be_bytes()); // Track ID
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&0u32.to_be_bytes()); // Duration
    payload.extend_from_slice(&[0u8; 8]); // Reserved
    payload.extend_from_slice(&0u16.to_be_bytes()); // Layer
    payload.extend_from_slice(&0u16.to_be_bytes()); // Alternate group
    payload.extend_from_slice(&0u16.to_be_bytes()); // Volume (0 for video)
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
                                                    // Unity matrix (36 bytes)
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x4000_0000_u32.to_be_bytes());
    // Width and height in fixed-point 16.16
    payload.extend_from_slice(&((config.width) << 16).to_be_bytes());
    payload.extend_from_slice(&((config.height) << 16).to_be_bytes());
    build_box(b"tkhd", &payload)
}

fn build_mdia_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // mdhd (media header)
    let mdhd = build_mdhd_fmp4(config.timescale, None);
    payload.extend_from_slice(&mdhd);

    // hdlr (handler)
    let hdlr = build_hdlr_video();
    payload.extend_from_slice(&hdlr);

    // minf (media info)
    let minf = build_minf_fmp4(config);
    payload.extend_from_slice(&minf);

    build_box(b"mdia", &payload)
}

fn build_mdhd_fmp4(timescale: u32, language: Option<&str>) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Creation time
    payload.extend_from_slice(&0u32.to_be_bytes()); // Modification time
    payload.extend_from_slice(&timescale.to_be_bytes()); // Timescale
    payload.extend_from_slice(&0u32.to_be_bytes()); // Duration (unknown)
    payload.extend_from_slice(&encode_language_code(language.unwrap_or("und"))); // Language
    payload.extend_from_slice(&0u16.to_be_bytes()); // Quality
    build_box(b"mdhd", &payload)
}

fn build_hdlr_video() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(b"vide"); // Handler type
    payload.extend_from_slice(&[0u8; 12]); // Reserved
    payload.extend_from_slice(b"VideoHandler\0"); // Name
    build_box(b"hdlr", &payload)
}

fn build_audio_trak_fmp4(audio: &FragmentAudioConfig, track_id: u32) -> Vec<u8> {
    let mut payload = Vec::new();

    // tkhd (track header)
    let tkhd = build_audio_tkhd_fmp4(track_id);
    payload.extend_from_slice(&tkhd);

    // mdia (media)
    let mdia = build_audio_mdia_fmp4(audio);
    payload.extend_from_slice(&mdia);

    build_box(b"trak", &payload)
}

fn build_audio_tkhd_fmp4(track_id: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0000_0003_u32.to_be_bytes()); // Version 0, flags: enabled + in_movie
    payload.extend_from_slice(&0u32.to_be_bytes()); // Creation time
    payload.extend_from_slice(&0u32.to_be_bytes()); // Modification time
    payload.extend_from_slice(&track_id.to_be_bytes()); // Track ID
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&0u32.to_be_bytes()); // Duration
    payload.extend_from_slice(&[0u8; 8]); // Reserved
    payload.extend_from_slice(&0u16.to_be_bytes()); // Layer
    payload.extend_from_slice(&0u16.to_be_bytes()); // Alternate group
    payload.extend_from_slice(&0x0100_u16.to_be_bytes()); // Volume (1.0 for audio)
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
                                                    // Unity matrix (36 bytes)
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
    payload.extend_from_slice(&[0u8; 12]);
    payload.extend_from_slice(&0x4000_0000_u32.to_be_bytes());
    // Width and height (0 for audio)
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    build_box(b"tkhd", &payload)
}

fn build_audio_mdia_fmp4(audio: &FragmentAudioConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // mdhd timescale is the audio sample rate. Sample timestamps are in samples.
    let mdhd = build_mdhd_fmp4(audio.sample_rate.max(1), None);
    payload.extend_from_slice(&mdhd);

    // hdlr (handler)
    let hdlr = build_hdlr_sound();
    payload.extend_from_slice(&hdlr);

    // minf (media info)
    let minf = build_audio_minf_fmp4(audio);
    payload.extend_from_slice(&minf);

    build_box(b"mdia", &payload)
}

fn build_hdlr_sound() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(b"soun"); // Handler type
    payload.extend_from_slice(&[0u8; 12]); // Reserved
    payload.extend_from_slice(b"SoundHandler\0"); // Name
    build_box(b"hdlr", &payload)
}

fn build_audio_minf_fmp4(audio: &FragmentAudioConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // smhd (sound media header)
    let smhd = build_smhd_fmp4();
    payload.extend_from_slice(&smhd);

    // dinf (data information)
    let dinf = build_dinf();
    payload.extend_from_slice(&dinf);

    // stbl (sample table) - minimal for fMP4
    let stbl = build_audio_stbl_fmp4(audio);
    payload.extend_from_slice(&stbl);

    build_box(b"minf", &payload)
}

fn build_smhd_fmp4() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u16.to_be_bytes()); // Balance
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
    build_box(b"smhd", &payload)
}

fn build_audio_stbl_fmp4(audio: &FragmentAudioConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // stsd (sample description)
    let stsd = build_audio_stsd_fmp4(audio);
    payload.extend_from_slice(&stsd);

    // Empty sample tables - actual data in moof
    payload.extend_from_slice(&build_empty_stts());
    payload.extend_from_slice(&build_empty_stsc());
    payload.extend_from_slice(&build_empty_stsz());
    payload.extend_from_slice(&build_empty_stco());

    build_box(b"stbl", &payload)
}

fn build_audio_stsd_fmp4(audio: &FragmentAudioConfig) -> Vec<u8> {
    let track = Mp4AudioTrack {
        sample_rate: audio.sample_rate,
        channels: audio.channels,
        codec: audio.codec,
    };
    let sample_entry = match audio.codec {
        AudioCodec::Aac(_) => build_mp4a_box(&track),
        AudioCodec::Opus => build_opus_box(&track),
        AudioCodec::None => unreachable!("audio stsd box built with AudioCodec::None"),
    };

    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&1u32.to_be_bytes()); // Entry count
    payload.extend_from_slice(&sample_entry);
    build_box(b"stsd", &payload)
}

fn build_minf_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // vmhd (video media header)
    let vmhd = build_vmhd();
    payload.extend_from_slice(&vmhd);

    // dinf (data information)
    let dinf = build_dinf();
    payload.extend_from_slice(&dinf);

    // stbl (sample table) - minimal for fMP4
    let stbl = build_stbl_fmp4(config);
    payload.extend_from_slice(&stbl);

    build_box(b"minf", &payload)
}

fn build_vmhd() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0000_0001_u32.to_be_bytes()); // Version 0, flags: 1
    payload.extend_from_slice(&[0u8; 8]); // Graphics mode + op color
    build_box(b"vmhd", &payload)
}

fn build_dinf() -> Vec<u8> {
    // dref with self-contained data reference
    let mut dref_payload = Vec::new();
    dref_payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    dref_payload.extend_from_slice(&1u32.to_be_bytes()); // Entry count
                                                         // url box (self-contained)
    let url_payload = [0x00, 0x00, 0x00, 0x01]; // Flags: self-contained
    let url_box = build_box(b"url ", &url_payload);
    dref_payload.extend_from_slice(&url_box);
    let dref = build_box(b"dref", &dref_payload);

    build_box(b"dinf", &dref)
}

fn build_stbl_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();

    // stsd (sample description)
    let stsd = build_stsd_fmp4(config);
    payload.extend_from_slice(&stsd);

    // Empty stts (time-to-sample) - actual data in moof
    let stts = build_empty_stts();
    payload.extend_from_slice(&stts);

    // Empty stsc (sample-to-chunk)
    let stsc = build_empty_stsc();
    payload.extend_from_slice(&stsc);

    // Empty stsz (sample size)
    let stsz = build_empty_stsz();
    payload.extend_from_slice(&stsz);

    // Empty stco (chunk offset)
    let stco = build_empty_stco();
    payload.extend_from_slice(&stco);

    build_box(b"stbl", &payload)
}

/// Normalize an H.264/H.265 sample to 4-byte length-prefixed NAL units.
/// A sample that walks exactly as length-prefixed NALs is used as-is;
/// otherwise a sample starting with a start code is converted from Annex B.
/// Anything else (including empty input) is an error.
fn normalize_nal_sample(data: &[u8]) -> Result<Cow<'_, [u8]>, FragmentedError> {
    if data.is_empty() {
        return Err(FragmentedError::MalformedVideoSample {
            reason: "empty video sample".to_string(),
        });
    }
    let mut pos = 0;
    let mut length_prefixed = true;
    while pos < data.len() {
        if data.len() - pos < 4 {
            length_prefixed = false;
            break;
        }
        let nal_len =
            u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        if nal_len < 1 || pos + 4 + nal_len > data.len() {
            length_prefixed = false;
            break;
        }
        pos += 4 + nal_len;
    }
    if length_prefixed && pos == data.len() {
        return Ok(Cow::Borrowed(data));
    }
    if data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]) {
        let converted = annexb_to_avcc(data);
        if converted.is_empty() {
            return Err(FragmentedError::MalformedVideoSample {
                reason: "Annex B sample converted to empty output".to_string(),
            });
        }
        return Ok(Cow::Owned(converted));
    }
    Err(FragmentedError::MalformedVideoSample {
        reason: format!(
            "sample is neither length-prefixed nor Annex B ({} bytes)",
            data.len()
        ),
    })
}

fn build_stsd_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let sample_entry = if config.av1_sequence_header.is_some() {
        build_av01_fmp4(config)
    } else if config.vp9_config.is_some() {
        build_vp09_fmp4(config)
    } else if config.vps.is_some() {
        build_hvc1_fmp4(config)
    } else {
        build_avc1_fmp4(config)
    };

    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&1u32.to_be_bytes()); // Entry count
    payload.extend_from_slice(&sample_entry);
    build_box(b"stsd", &payload)
}

fn build_avc1_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0u8; 6]); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Data reference index
    payload.extend_from_slice(&0u16.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
    payload.extend_from_slice(&[0u8; 12]); // Pre-defined
    payload.extend_from_slice(&(config.width as u16).to_be_bytes());
    payload.extend_from_slice(&(config.height as u16).to_be_bytes());
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Horizontal resolution (72 dpi)
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Vertical resolution (72 dpi)
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Frame count
    payload.extend_from_slice(&[0u8; 32]); // Compressor name
    payload.extend_from_slice(&0x0018_u16.to_be_bytes()); // Depth: 24-bit color
    payload.extend_from_slice(&0xffff_u16.to_be_bytes()); // Pre-defined (-1)

    // avcC (AVC Configuration)
    let avcc = build_avcc_fmp4(config);
    payload.extend_from_slice(&avcc);

    build_box(b"avc1", &payload)
}

fn build_hvc1_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0u8; 6]); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Data reference index
    payload.extend_from_slice(&0u16.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
    payload.extend_from_slice(&[0u8; 12]); // Pre-defined
    payload.extend_from_slice(&(config.width as u16).to_be_bytes());
    payload.extend_from_slice(&(config.height as u16).to_be_bytes());
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Horizontal resolution (72 dpi)
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Vertical resolution (72 dpi)
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Frame count
    payload.extend_from_slice(&[0u8; 32]); // Compressor name
    payload.extend_from_slice(&0x0018_u16.to_be_bytes()); // Depth: 24-bit color
    payload.extend_from_slice(&0xffff_u16.to_be_bytes()); // Pre-defined (-1)

    // hvcC (HEVC Configuration)
    let hvcc = build_hvcc_fmp4(config);
    payload.extend_from_slice(&hvcc);

    build_box(b"hvc1", &payload)
}

fn build_avcc_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = vec![
        1,                                          // Configuration version
        config.sps.get(1).copied().unwrap_or(0x42), // Profile
        config.sps.get(2).copied().unwrap_or(0x00), // Profile compatibility
        config.sps.get(3).copied().unwrap_or(0x1e), // Level
        0xff, // 6 bits reserved + 2 bits NAL unit length - 1 (3 = 4 bytes)
        0xe1, // 3 bits reserved + 5 bits number of SPS
    ];
    payload.extend_from_slice(&(config.sps.len() as u16).to_be_bytes());
    payload.extend_from_slice(&config.sps);
    payload.push(1); // Number of PPS
    payload.extend_from_slice(&(config.pps.len() as u16).to_be_bytes());
    payload.extend_from_slice(&config.pps);
    build_box(b"avcC", &payload)
}

fn build_empty_stts() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Entry count
    build_box(b"stts", &payload)
}

fn build_empty_stsc() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Entry count
    build_box(b"stsc", &payload)
}

fn build_empty_stsz() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Sample size (0 = variable)
    payload.extend_from_slice(&0u32.to_be_bytes()); // Sample count
    build_box(b"stsz", &payload)
}

fn build_empty_stco() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // Entry count
    build_box(b"stco", &payload)
}

fn build_hvcc_fmp4(config: &FragmentConfig) -> Vec<u8> {
    use crate::codec::h265::HevcConfig;

    // Extract profile/level from the provided SPS bytes using HevcConfig helpers.
    let hevc = HevcConfig::new(
        config.vps.clone().unwrap_or_default(),
        config.sps.clone(),
        config.pps.clone(),
    );
    let general_profile_space = hevc.general_profile_space();
    let general_tier_flag = hevc.general_tier_flag();
    let general_profile_idc = hevc.general_profile_idc();
    let general_level_idc = hevc.general_level_idc();

    let num_arrays: u8 = if config.vps.is_some() { 3 } else { 2 };

    let byte1 = (general_profile_space << 6)
        | (if general_tier_flag { 0x20 } else { 0 })
        | (general_profile_idc & 0x1f);

    let mut payload = vec![
        1,     // configuration_version
        byte1, // general_profile_space/tier/idc
    ];
    if let Some(ptl) = hevc.general_profile_tier_level() {
        payload.extend_from_slice(&ptl[1..12]);
    } else {
        payload.extend_from_slice(&[
            0x60,
            0x00,
            0x00,
            0x00, // compatibility flags
            0x90,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00, // constraint indicator
            general_level_idc,
        ]);
    }
    payload.extend_from_slice(&[
        0xf0, 0x00, // min_spatial_segmentation_idc (reserved=0xf + 12-bit value=0)
        0xfc, // parallelismType (reserved=0xfc)
        0xfd, // chromaFormat (reserved=0xfc | 4:2:0)
        0xf8, // bitDepthLumaMinus8 (reserved=0xf8 | 0)
        0xf8, // bitDepthChromaMinus8 (reserved=0xf8 | 0)
        0, 0,    // avgFrameRate (unspecified)
        0x07, // constantFrameRate=0, numTemporalLayers=0, temporalIdNested=1, lengthSizeMinusOne=3
        num_arrays,
    ]);

    // VPS array
    if let Some(vps) = &config.vps {
        payload.push(0b10100000); // array_completeness=1, reserved=0, nal_unit_type=32 (VPS)
        payload.extend_from_slice(&(1u16).to_be_bytes()); // numNalus
        payload.extend_from_slice(&(vps.len() as u16).to_be_bytes()); // nalUnitLength
        payload.extend_from_slice(vps);
    }

    // SPS array
    payload.push(0b10100001); // array_completeness=1, reserved=0, nal_unit_type=33 (SPS)
    payload.extend_from_slice(&(1u16).to_be_bytes()); // numNalus
    payload.extend_from_slice(&(config.sps.len() as u16).to_be_bytes()); // nalUnitLength
    payload.extend_from_slice(&config.sps);

    // PPS array
    payload.push(0b10100010); // array_completeness=1, reserved=0, nal_unit_type=34 (PPS)
    payload.extend_from_slice(&(1u16).to_be_bytes()); // numNalus
    payload.extend_from_slice(&(config.pps.len() as u16).to_be_bytes()); // nalUnitLength
    payload.extend_from_slice(&config.pps);

    build_box(b"hvcC", &payload)
}

fn build_av01_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0u8; 6]); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Data reference index
    payload.extend_from_slice(&0u16.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
    payload.extend_from_slice(&[0u8; 12]); // Pre-defined
    payload.extend_from_slice(&(config.width as u16).to_be_bytes());
    payload.extend_from_slice(&(config.height as u16).to_be_bytes());
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Horizontal resolution (72 dpi)
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Vertical resolution (72 dpi)
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Frame count
    payload.extend_from_slice(&[0u8; 32]); // Compressor name
    payload.extend_from_slice(&0x0018_u16.to_be_bytes()); // Depth: 24-bit color
    payload.extend_from_slice(&0xffff_u16.to_be_bytes()); // Pre-defined (-1)

    // av1C (AV1 Configuration)
    let av1c = build_av1c_fmp4(config);
    payload.extend_from_slice(&av1c);

    build_box(b"av01", &payload)
}

fn build_av1c_fmp4(config: &FragmentConfig) -> Vec<u8> {
    use crate::codec::av1::extract_av1_config;

    // Extract configuration from the sequence header OBU when available;
    // fall back to an all-zero config (unknown/profile-0) if parsing fails.
    let av1 = config
        .av1_sequence_header
        .as_deref()
        .and_then(extract_av1_config)
        .unwrap_or_default();

    let mut payload = Vec::new();
    // Byte 0: marker (1) + version (7) = 0x81
    payload.push(0x81);
    // Byte 1: seq_profile (3) + seq_level_idx_0 (5)
    let byte1 = ((av1.seq_profile & 0x07) << 5) | (av1.seq_level_idx & 0x1f);
    payload.push(byte1);
    // Byte 2: seq_tier_0 | high_bitdepth | twelve_bit | monochrome
    //        | chroma_subsampling_x | chroma_subsampling_y | chroma_sample_position (2)
    let byte2 = ((av1.seq_tier & 0x01) << 7)
        | (if av1.high_bitdepth { 0x40 } else { 0 })
        | (if av1.twelve_bit { 0x20 } else { 0 })
        | (if av1.monochrome { 0x10 } else { 0 })
        | (if av1.chroma_subsampling_x { 0x08 } else { 0 })
        | (if av1.chroma_subsampling_y { 0x04 } else { 0 })
        | (av1.chroma_sample_position & 0x03);
    payload.push(byte2);
    // Byte 3: initial_presentation_delay_present=0, reserved
    payload.push(0x00);
    // configOBUs: Append the Sequence Header OBU
    if let Some(seq_header) = &config.av1_sequence_header {
        payload.extend_from_slice(seq_header);
    }
    build_box(b"av1C", &payload)
}

fn build_vp09_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&[0u8; 6]); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Data reference index
    payload.extend_from_slice(&0u16.to_be_bytes()); // Pre-defined
    payload.extend_from_slice(&0u16.to_be_bytes()); // Reserved
    payload.extend_from_slice(&[0u8; 12]); // Pre-defined
    payload.extend_from_slice(&(config.width as u16).to_be_bytes());
    payload.extend_from_slice(&(config.height as u16).to_be_bytes());
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Horizontal resolution (72 dpi)
    payload.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // Vertical resolution (72 dpi)
    payload.extend_from_slice(&0u32.to_be_bytes()); // Reserved
    payload.extend_from_slice(&1u16.to_be_bytes()); // Frame count
    payload.extend_from_slice(&[0u8; 32]); // Compressor name
    payload.extend_from_slice(&0x0018_u16.to_be_bytes()); // Depth: 24-bit color
    payload.extend_from_slice(&0xffff_u16.to_be_bytes()); // Pre-defined (-1)

    // vpcC (VP9 Configuration)
    let vpcc = build_vpcc_fmp4(config);
    payload.extend_from_slice(&vpcc);

    build_box(b"vp09", &payload)
}

fn build_vpcc_fmp4(config: &FragmentConfig) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Some(vp9) = &config.vp9_config {
        // chromaSubsampling: profiles 0/2 → 4:2:0 co-sited (1); profile 1 → 4:2:2 (2); profile 3 → 4:4:4 (3)
        let chroma_subsampling: u8 = match vp9.profile {
            1 => 2,
            3 => 3,
            _ => 1,
        };
        // Packed byte: bitDepth(4) | chromaSubsampling(3) | videoFullRangeFlag(1)
        let depth_chroma_range =
            (vp9.bit_depth << 4) | (chroma_subsampling << 1) | vp9.full_range_flag;

        // FullBox header: version=1, flags=0x000000
        payload.push(1u8);
        payload.extend_from_slice(&[0u8, 0u8, 0u8]);
        // VPCodecConfigurationRecord
        payload.push(vp9.profile);
        payload.push(vp9.level);
        payload.push(depth_chroma_range);
        payload.push(vp9.color_space); // colourPrimaries
        payload.push(vp9.transfer_function); // transferCharacteristics
        payload.push(vp9.matrix_coefficients); // matrixCoefficients
        payload.extend_from_slice(&0u16.to_be_bytes()); // codecInitializationDataSize = 0
    }
    build_box(b"vpcC", &payload)
}

// ============================================================================
// Media segment building (moof + mdat)
// ============================================================================

struct MediaSegment<'a> {
    video_samples: &'a [FragmentSample],
    audio_samples: &'a [FragmentSample],
    sequence_number: u32,
    video_base_time: u64,
    audio_base_time: u64,
    audio_track_id: u32,
    video_fallback: u32,
    audio_fallback: u32,
}

fn build_media_segment(segment: &MediaSegment<'_>) -> Vec<u8> {
    let mdat_payload_size: usize = segment
        .video_samples
        .iter()
        .map(|sample| sample.data.len())
        .sum::<usize>()
        + segment
            .audio_samples
            .iter()
            .map(|sample| sample.data.len())
            .sum::<usize>();
    let video_payload_len: u32 = segment
        .video_samples
        .iter()
        .map(|sample| sample.data.len() as u32)
        .sum();

    // Offsets are fixed-width fields, so the probe moof has the same size as the final one.
    let probe = build_moof(segment, 0, 0);
    let data_base = probe.len() as u32 + 8;
    let moof = build_moof(segment, data_base, data_base + video_payload_len);

    let mut bytes = Vec::with_capacity(moof.len() + 8 + mdat_payload_size);
    bytes.extend_from_slice(&moof);

    let mdat_size = (8 + mdat_payload_size) as u32;
    bytes.extend_from_slice(&mdat_size.to_be_bytes());
    bytes.extend_from_slice(b"mdat");

    for sample in segment.video_samples {
        bytes.extend_from_slice(&sample.data);
    }
    for sample in segment.audio_samples {
        bytes.extend_from_slice(&sample.data);
    }

    bytes
}

fn build_moof(
    segment: &MediaSegment<'_>,
    video_data_offset: u32,
    audio_data_offset: u32,
) -> Vec<u8> {
    let mut payload = Vec::new();

    let mfhd = build_mfhd(segment.sequence_number);
    payload.extend_from_slice(&mfhd);

    // Video is always track 1. Audio is track 1 only when the muxer has no video track.
    if !segment.video_samples.is_empty() {
        let traf = build_traf(
            segment.video_samples,
            segment.video_base_time,
            video_data_offset,
            1,
            segment.video_fallback,
        );
        payload.extend_from_slice(&traf);
    }

    if !segment.audio_samples.is_empty() {
        let traf = build_traf(
            segment.audio_samples,
            segment.audio_base_time,
            audio_data_offset,
            segment.audio_track_id,
            segment.audio_fallback,
        );
        payload.extend_from_slice(&traf);
    }

    build_box(b"moof", &payload)
}

fn build_mfhd(sequence_number: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_be_bytes()); // Version + flags
    payload.extend_from_slice(&sequence_number.to_be_bytes());
    build_box(b"mfhd", &payload)
}

fn build_traf(
    samples: &[FragmentSample],
    base_media_decode_time: u64,
    data_offset: u32,
    track_id: u32,
    fallback_duration: u32,
) -> Vec<u8> {
    let mut payload = Vec::new();

    // tfhd (track fragment header)
    let tfhd = build_tfhd(track_id);
    payload.extend_from_slice(&tfhd);

    // tfdt (track fragment decode time)
    let tfdt = build_tfdt(base_media_decode_time);
    payload.extend_from_slice(&tfdt);

    // trun (track run)
    let trun = build_trun(samples, data_offset, fallback_duration);
    payload.extend_from_slice(&trun);

    build_box(b"traf", &payload)
}

fn build_tfhd(track_id: u32) -> Vec<u8> {
    // Flags: 0x020000 = default-base-is-moof
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0002_0000_u32.to_be_bytes()); // Version 0 + flags
    payload.extend_from_slice(&track_id.to_be_bytes()); // Track ID
    build_box(b"tfhd", &payload)
}

fn build_tfdt(base_media_decode_time: u64) -> Vec<u8> {
    // Version 1 for 64-bit decode time
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x0100_0000_u32.to_be_bytes()); // Version 1 + flags
    payload.extend_from_slice(&base_media_decode_time.to_be_bytes());
    build_box(b"tfdt", &payload)
}

fn build_trun(samples: &[FragmentSample], data_offset: u32, fallback_duration: u32) -> Vec<u8> {
    // Flags:
    // 0x000001 = data-offset-present
    // 0x000100 = sample-duration-present
    // 0x000200 = sample-size-present
    // 0x000400 = sample-flags-present
    // 0x000800 = sample-composition-time-offset-present
    let flags: u32 = 0x000001 | 0x000100 | 0x000200 | 0x000400 | 0x000800;

    let mut payload = Vec::new();
    // Version 1 for signed composition time offsets
    payload.extend_from_slice(&(0x0100_0000 | flags).to_be_bytes());
    payload.extend_from_slice(&(samples.len() as u32).to_be_bytes()); // Sample count
    payload.extend_from_slice(&data_offset.to_be_bytes()); // Data offset

    // Per-sample data
    for (i, sample) in samples.iter().enumerate() {
        // Sample duration (estimate from DTS delta)
        let duration = if i + 1 < samples.len() {
            (samples[i + 1].dts - sample.dts) as u32
        } else if i > 0 {
            // Use previous duration for last sample
            (sample.dts - samples[i - 1].dts) as u32
        } else {
            fallback_duration
        };
        payload.extend_from_slice(&duration.to_be_bytes());

        // Sample size
        payload.extend_from_slice(&(sample.data.len() as u32).to_be_bytes());

        // Sample flags
        // Bits 24-25: depends_on (2 = no other samples)
        // Bit 16: is_non_sync_sample
        let flags = if sample.is_sync {
            0x0200_0000_u32 // depends_on = 2, is_non_sync = 0
        } else {
            0x0101_0000_u32 // depends_on = 1, is_non_sync = 1
        };
        payload.extend_from_slice(&flags.to_be_bytes());

        // Composition time offset (signed, pts - dts)
        let cts = (sample.pts as i64 - sample.dts as i64) as i32;
        payload.extend_from_slice(&cts.to_be_bytes());
    }

    build_box(b"trun", &payload)
}

// ============================================================================
// Async fragment muxer (optional `async` feature)
// ============================================================================

/// An async writer that writes to a `tokio::io::AsyncWrite`.
#[cfg(feature = "async")]
pub struct AsyncWriter<W: tokio::io::AsyncWrite + Unpin> {
    inner: W,
}

#[cfg(feature = "async")]
impl<W: tokio::io::AsyncWrite + Unpin> AsyncWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

#[cfg(feature = "async")]
impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for AsyncWriter<W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A fragmented MP4 muxer that writes segments to an async writer.
///
/// This type is available only when the `async` feature is enabled.
/// It mirrors [`FragmentedMuxer`] but writes segments asynchronously.
#[cfg(feature = "async")]
pub struct AsyncFragmentedMuxer<W: tokio::io::AsyncWrite + Unpin> {
    muxer: FragmentedMuxer,
    writer: AsyncWriter<W>,
}

#[cfg(feature = "async")]
impl<W: tokio::io::AsyncWrite + Unpin> AsyncFragmentedMuxer<W> {
    /// Create a new async fragmented muxer with the given configuration.
    pub fn new(config: FragmentConfig, writer: W) -> Result<Self, FragmentedError> {
        Ok(Self {
            muxer: FragmentedMuxer::new(config)?,
            writer: AsyncWriter::new(writer),
        })
    }

    /// Get the initialization segment (ftyp + moov).
    pub fn init_segment(&mut self) -> Vec<u8> {
        self.muxer.init_segment()
    }

    /// Queue a video sample for the current fragment.
    pub fn write_video(
        &mut self,
        pts: u64,
        dts: u64,
        data: &[u8],
        is_sync: bool,
    ) -> Result<(), FragmentedError> {
        self.muxer.write_video(pts, dts, data, is_sync)
    }

    /// Queue an audio sample for the current fragment (audio-only muxers).
    pub fn write_audio(&mut self, pts: u64, dts: u64, data: &[u8]) -> Result<(), FragmentedError> {
        self.muxer.write_audio(pts, dts, data)
    }

    /// Flush all queued samples as a media segment (moof + mdat) and write it
    /// to the async writer. Returns the written byte count.
    pub async fn flush_segment(&mut self) -> Result<usize, std::io::Error> {
        use tokio::io::AsyncWriteExt;
        let segment = self
            .muxer
            .flush_segment()
            .ok_or_else(|| std::io::Error::other("no samples to flush"))?;
        self.writer.inner.write_all(&segment).await?;
        Ok(segment.len())
    }

    /// Check if we have enough samples to make a fragment.
    pub fn ready_to_flush(&self) -> bool {
        self.muxer.ready_to_flush()
    }

    /// Get current fragment duration in milliseconds.
    pub fn current_fragment_duration_ms(&self) -> u64 {
        self.muxer.current_fragment_duration_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::AacProfile;

    fn find_box_offset(data: &[u8], typ: &[u8; 4]) -> Option<usize> {
        data.windows(4)
            .position(|w| w == typ)
            .and_then(|pos| pos.checked_sub(4))
    }

    fn read_u32_be(data: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
    }

    fn read_u64_be(data: &[u8], offset: usize) -> u64 {
        u64::from_be_bytes(data[offset..offset + 8].try_into().unwrap())
    }

    #[test]
    fn init_segment_contains_ftyp_moov() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();
        let init = muxer.init_segment();

        // Check ftyp
        assert_eq!(&init[4..8], b"ftyp");

        // Find moov
        let ftyp_size = u32::from_be_bytes(init[0..4].try_into().unwrap()) as usize;
        assert_eq!(&init[ftyp_size + 4..ftyp_size + 8], b"moov");
    }

    #[test]
    fn init_segment_is_cached_after_first_call() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();
        let init1 = muxer.init_segment();
        let init2 = muxer.init_segment();
        assert_eq!(init1, init2);
    }

    #[test]
    fn media_segment_contains_moof_mdat() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();

        // Write some samples
        let sample_data = vec![0x00, 0x00, 0x00, 0x05, 0x65, 0xaa, 0xbb, 0xcc, 0xdd];
        muxer.write_video(0, 0, &sample_data, true).unwrap();
        muxer.write_video(3000, 3000, &sample_data, false).unwrap();

        let segment = muxer.flush_segment().unwrap();

        // Check moof
        assert_eq!(&segment[4..8], b"moof");

        // Find mdat
        let moof_size = u32::from_be_bytes(segment[0..4].try_into().unwrap()) as usize;
        assert_eq!(&segment[moof_size + 4..moof_size + 8], b"mdat");
    }

    #[test]
    fn ready_to_flush_tracks_sample_count_and_duration() {
        let config = FragmentConfig::new(1920, 1080, 90000).with_fragment_duration_ms(1);
        let mut muxer = FragmentedMuxer::new(config).unwrap();

        assert!(!muxer.ready_to_flush(), "empty should not be ready");

        let sample_data = vec![0, 0, 0, 5, 0x65, 1, 2, 3, 4];
        muxer.write_video(0, 0, &sample_data, true).unwrap();
        assert!(!muxer.ready_to_flush(), "single sample should not be ready");

        // 1ms at 90kHz timescale is 90 ticks.
        muxer.write_video(90, 90, &sample_data, false).unwrap();
        assert!(
            muxer.ready_to_flush(),
            "two samples reaching duration should be ready"
        );
    }

    #[test]
    fn tfdt_base_decode_time_advances_between_segments() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();

        let sample_data = vec![0, 0, 0, 5, 0x65, 1, 2, 3, 4];
        muxer.write_video(0, 0, &sample_data, true).unwrap();
        muxer.write_video(3000, 3000, &sample_data, false).unwrap();
        let _seg1 = muxer.flush_segment().unwrap();

        // base_media_decode_time should now be last.dts + avg_duration = 3000 + 3000 = 6000.
        muxer.write_video(6000, 6000, &sample_data, true).unwrap();
        let seg2 = muxer.flush_segment().unwrap();

        let tfdt_off = find_box_offset(&seg2, b"tfdt").expect("tfdt box");
        let tfdt_size = read_u32_be(&seg2, tfdt_off) as usize;
        assert!(tfdt_size >= 8 + 12);
        // payload: version+flags (4), baseMediaDecodeTime (8)
        let base = read_u64_be(&seg2, tfdt_off + 8 + 4);
        assert_eq!(base, 6000);
    }

    #[test]
    fn trun_single_sample_uses_default_duration_3000() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();

        let sample_data = vec![0, 0, 0, 5, 0x65, 1, 2, 3, 4];
        muxer.write_video(0, 0, &sample_data, true).unwrap();
        let seg = muxer.flush_segment().unwrap();

        let trun_off = find_box_offset(&seg, b"trun").expect("trun box");
        // payload begins after header (8): version+flags(4), sample_count(4), data_offset(4), then sample_duration(4)
        let duration = read_u32_be(&seg, trun_off + 8 + 12);
        assert_eq!(duration, 3000);
    }

    #[test]
    fn flush_returns_none_when_empty() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();
        assert!(muxer.flush_segment().is_none());
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn async_fragmented_muxer_flushes_segment() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut buf = Vec::new();
        let mut muxer = AsyncFragmentedMuxer::new(config, &mut buf).unwrap();

        let sample_data = vec![0u8; 100];
        muxer.write_video(0, 0, &sample_data, true).unwrap();
        muxer.write_video(3000, 3000, &sample_data, false).unwrap();

        let written = muxer.flush_segment().await.unwrap();
        assert!(written > 0);
        assert!(!buf.is_empty());
    }

    #[test]
    fn write_audio_on_video_muxer_returns_error() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let mut muxer = FragmentedMuxer::new(config).unwrap();
        let result = muxer.write_audio(0, 0, &[0u8; 10]);
        assert!(result.is_err());
        assert!(matches!(
            result,
            Err(FragmentedError::AudioTrackNotConfigured)
        ));
    }

    #[test]
    fn write_audio_on_audio_only_muxer_succeeds() {
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_audio_only(audio).unwrap();
        let result = muxer.write_audio(0, 0, &[0u8; 10]);
        assert!(result.is_ok());
    }

    #[test]
    fn new_audio_only_with_none_codec_returns_error() {
        let audio = FragmentAudioConfig {
            codec: AudioCodec::None,
            sample_rate: 48000,
            channels: 2,
        };
        let result = FragmentedMuxer::new_audio_only(audio);
        assert!(result.is_err());
    }

    #[test]
    fn two_track_muxer_creation_and_init_segment() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_with_audio(config, audio).unwrap();

        let init = muxer.init_segment();

        // Verify ftyp box
        assert_eq!(&init[4..8], b"ftyp");

        // Find moov box
        let ftyp_size = u32::from_be_bytes(init[0..4].try_into().unwrap()) as usize;
        assert_eq!(&init[ftyp_size + 4..ftyp_size + 8], b"moov");

        // Verify moov contains two trak boxes (video + audio)
        let moov_data = &init[ftyp_size + 8..]; // moov payload
        let trak_count = moov_data.windows(4).filter(|w| w == b"trak").count();
        assert_eq!(
            trak_count, 2,
            "moov should contain two trak boxes (video + audio)"
        );

        // Verify mvex contains two trex boxes
        let trex_count = moov_data.windows(4).filter(|w| w == b"trex").count();
        assert_eq!(trex_count, 2, "mvex should contain two trex boxes");
    }

    #[test]
    fn two_track_muxer_write_video_and_audio() {
        let config = FragmentConfig::new(1920, 1080, 90000);
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_with_audio(config, audio).unwrap();

        // Write video samples
        let video_data = vec![0u8; 100];
        muxer.write_video(0, 0, &video_data, true).unwrap();
        muxer.write_video(3000, 3000, &video_data, false).unwrap();

        // Write audio samples
        let audio_data = vec![0u8; 50];
        muxer.write_audio(0, 0, &audio_data).unwrap();
        muxer.write_audio(1024, 1024, &audio_data).unwrap();

        // Flush segment
        let segment = muxer.flush_segment().unwrap();

        // Verify moof has two traf boxes (one per track)
        let traf_count = segment.windows(4).filter(|w| w == b"traf").count();
        assert_eq!(
            traf_count, 2,
            "moof should contain two traf boxes (video + audio)"
        );

        // Verify mdat contains data
        let mdat_pos = segment
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("mdat box");
        assert!(mdat_pos > 0);

        // Verify sequence number incremented
        assert_eq!(muxer.sequence_number, 2);
    }

    #[test]
    fn two_track_muxer_multiple_segments() {
        let config = FragmentConfig {
            fragment_duration_ms: 10,
            ..FragmentConfig::new(1920, 1080, 90000)
        };
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_with_audio(config, audio).unwrap();

        // Video ticks are 90 kHz. Audio ticks are samples at 48 kHz.
        // 9000/90000 and 4800/48000 are both 100 ms.
        for i in 0..5 {
            let video_pts = (i * 9000) as u64;
            let audio_pts = (i * 4800) as u64;
            muxer
                .write_video(video_pts, video_pts, &[0u8; 100], i == 0)
                .unwrap();
            muxer.write_audio(audio_pts, audio_pts, &[0u8; 50]).unwrap();
        }

        // Flush first segment
        assert!(muxer.ready_to_flush());
        muxer.flush_segment().unwrap();

        // Write second batch
        for i in 5..10 {
            let video_pts = (i * 9000) as u64;
            let audio_pts = (i * 4800) as u64;
            muxer
                .write_video(video_pts, video_pts, &[0u8; 100], false)
                .unwrap();
            muxer.write_audio(audio_pts, audio_pts, &[0u8; 50]).unwrap();
        }

        // Flush second segment
        assert!(muxer.ready_to_flush());
        muxer.flush_segment().unwrap();

        // Verify we got two segments worth of data
        // The muxer should be ready for a third segment but we only wrote two batches
        assert!(!muxer.ready_to_flush(), "no samples left after two flushes");
    }

    #[test]
    fn audio_only_write_video_is_video_error() {
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48_000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_audio_only(audio).unwrap();
        let err = muxer.write_video(0, 0, &[1, 2, 3], true).unwrap_err();
        assert!(matches!(err, FragmentedError::VideoTrackNotConfigured));
        let rendered = err.to_string();
        assert!(
            !rendered.contains("audio-only"),
            "display must not claim this is an audio-only-only API: {rendered}"
        );
    }

    fn collect_payloads<'a>(data: &'a [u8], typ: &[u8; 4], out: &mut Vec<&'a [u8]>) {
        let mut pos = 0;
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            if size < 8 || pos + size > data.len() {
                break;
            }
            let payload = &data[pos + 8..pos + size];
            if &data[pos + 4..pos + 8] == typ {
                out.push(payload);
            }
            collect_payloads(payload, typ, out);
            pos += size;
        }
    }

    #[test]
    fn two_track_audio_mdhd_uses_sample_rate() {
        let config = FragmentConfig::new(1920, 1080, 90_000);
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48_000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_with_audio(config, audio).unwrap();
        let init = muxer.init_segment();
        let mut mdhds = Vec::new();
        collect_payloads(&init, b"mdhd", &mut mdhds);
        assert_eq!(mdhds.len(), 2, "video and audio each have an mdhd");
        let video_timescale = u32::from_be_bytes(mdhds[0][12..16].try_into().unwrap());
        let audio_timescale = u32::from_be_bytes(mdhds[1][12..16].try_into().unwrap());
        assert_eq!(video_timescale, 90_000);
        assert_eq!(audio_timescale, 48_000);

        muxer.write_audio(0, 0, &[0u8; 16]).unwrap();
        let segment = muxer.flush_segment().unwrap();
        let trun_off = find_box_offset(&segment, b"trun").expect("trun");
        let duration = read_u32_be(&segment, trun_off + 20);
        assert_eq!(
            duration, 1024,
            "a single AAC sample is 1024 samples, not 3000 ticks"
        );

        let opus = FragmentAudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
        };
        let mut opus_mux =
            FragmentedMuxer::new_with_audio(FragmentConfig::new(320, 240, 90_000), opus).unwrap();
        opus_mux.write_audio(0, 0, &[]).unwrap();
        let opus_segment = opus_mux.flush_segment().unwrap();
        let opus_trun = find_box_offset(&opus_segment, b"trun").expect("opus trun");
        assert_eq!(read_u32_be(&opus_segment, opus_trun + 20), 960);
    }

    #[test]
    fn two_track_audio_trun_offset_follows_video_payload() {
        let config = FragmentConfig::new(320, 240, 90_000);
        let audio = FragmentAudioConfig {
            codec: AudioCodec::Aac(AacProfile::Lc),
            sample_rate: 48_000,
            channels: 2,
        };
        let mut muxer = FragmentedMuxer::new_with_audio(config, audio).unwrap();
        let video = vec![0u8; 100];
        let audio_bytes = vec![0u8; 50];
        muxer.write_video(0, 0, &video, true).unwrap();
        muxer.write_video(3000, 3000, &video, false).unwrap();
        muxer.write_audio(0, 0, &audio_bytes).unwrap();
        muxer.write_audio(1024, 1024, &audio_bytes).unwrap();
        let segment = muxer.flush_segment().unwrap();

        let mut tfhds = Vec::new();
        collect_payloads(&segment, b"tfhd", &mut tfhds);
        assert_eq!(tfhds.len(), 2);
        let video_track = u32::from_be_bytes(tfhds[0][4..8].try_into().unwrap());
        let audio_track = u32::from_be_bytes(tfhds[1][4..8].try_into().unwrap());
        assert_eq!(video_track, 1);
        assert_eq!(audio_track, 2);

        let mut truns = Vec::new();
        collect_payloads(&segment, b"trun", &mut truns);
        assert_eq!(truns.len(), 2);
        let video_off = u32::from_be_bytes(truns[0][8..12].try_into().unwrap());
        let audio_off = u32::from_be_bytes(truns[1][8..12].try_into().unwrap());
        assert_eq!(audio_off, video_off + 200);
    }
}
