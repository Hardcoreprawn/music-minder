//! Audio decoder using symphonia for multi-format support.
//!
//! Enabled formats (codec support is not an end-to-end fidelity guarantee):
//! FLAC, WAV/PCM, OGG/Vorbis, MP3, AAC (ADTS and MP4), ALAC/MP4, and AIFF.
//! Opus, WavPack and Monkey's Audio are not decoded by the current Symphonia
//! configuration.
//! Normalized 24-bit integer PCM fits exactly in f32; arbitrary 32-bit integer
//! PCM and f64 samples may lose precision at conversion. Volume, resampling,
//! output conversion and OS mixing can further change playback samples.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL,
    CODEC_TYPE_PCM_ALAW, CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE,
    CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_MULAW, CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16LE,
    CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32LE,
    CODEC_TYPE_PCM_U8, CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16LE, CODEC_TYPE_PCM_U24BE,
    CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE, CODEC_TYPE_VORBIS, Decoder,
    DecoderOptions,
};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
pub use symphonia::core::io::MediaSource;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use super::PlayerError;
use super::state::TrackInfo;

/// Audio format information for quality tracking.
#[derive(Debug, Clone)]
pub struct AudioFormatInfo {
    /// Codec name (e.g., "FLAC", "MP3")
    pub codec: String,
    /// Whether the codec is lossless
    pub is_lossless: bool,
    /// Source bit depth, when known.
    pub bit_depth: u16,
    /// Bitrate in kbps (for lossy formats)
    pub bitrate_kbps: Option<u32>,
    /// Source numeric representation, independent of codec name and bit depth.
    pub sample_format: super::SourceSampleFormat,
}

impl Default for AudioFormatInfo {
    fn default() -> Self {
        Self {
            codec: "Unknown".to_string(),
            is_lossless: false,
            bit_depth: 0,
            bitrate_kbps: None,
            sample_format: super::SourceSampleFormat::Unknown,
        }
    }
}

/// Audio decoder wrapper for symphonia.
pub struct AudioDecoder {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    sample_rate: u32,
    channels: u16,
    known_channels: Option<u16>,
    duration: Duration,
    time_base: Option<symphonia::core::units::TimeBase>,
    seek_target_ts: Option<u64>,
    /// Format information for quality tracking
    pub format_info: AudioFormatInfo,
}

impl AudioDecoder {
    #[cfg(test)]
    pub(super) fn test_pcm_decoder() -> Self {
        let mut wav = Vec::new();
        let samples: Vec<i16> = (1..=200).collect();
        let data_len = samples.len() as u32 * 2;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1000_u32.to_le_bytes());
        wav.extend_from_slice(&2000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(wav)), Default::default());
        Self::from_stream(mss, Path::new("memory.wav")).unwrap()
    }

    /// Open a file for decoding.
    pub fn open(path: &Path) -> Result<Self, PlayerError> {
        // Create a media source stream
        let file = File::open(path)
            .map_err(|e| PlayerError::FileNotFound(format!("{}: {}", path.display(), e)))?;

        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        Self::from_stream(mss, path)
    }

    /// Decode a seekable local or progressive source on a normal worker.
    ///
    /// Source reads/probing/seeking may block. Never call this or decode methods
    /// from the real-time render callback. The source must return zero only at
    /// actual EOF, and propagate missing bytes/cancellation as I/O errors.
    pub fn open_source(
        source: Box<dyn MediaSource>,
        extension: Option<&str>,
    ) -> Result<Self, PlayerError> {
        let hint_path = extension
            .map(|ext| format!("source.{ext}"))
            .unwrap_or_default();
        Self::from_stream(
            MediaSourceStream::new(source, Default::default()),
            Path::new(&hint_path),
        )
    }

    fn from_stream(mss: MediaSourceStream, path: &Path) -> Result<Self, PlayerError> {
        // Probe the format
        let mut hint = Hint::new();
        if let Some(ext) = path.extension() {
            hint.with_extension(&ext.to_string_lossy());
        }

        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let metadata_opts = MetadataOptions::default();

        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &metadata_opts)
            .map_err(|e| match e {
                SymphoniaError::IoError(error) => PlayerError::Source(error.into()),
                error => PlayerError::UnsupportedFormat(error.to_string()),
            })?;

        let reader = probed.format;

        // Find the first audio track
        let track = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| PlayerError::UnsupportedFormat("No audio track found".to_string()))?;

        let track_id = track.id;
        let codec_params = track.codec_params.clone();

        // Get audio parameters
        let sample_rate = codec_params
            .sample_rate
            .ok_or_else(|| PlayerError::Decode("Unknown sample rate".to_string()))?;
        let known_channels = codec_params.channels.map(|c| c.count() as u16);
        let channels = known_channels.unwrap_or(2);

        // Extract format information for quality tracking
        let format_info = Self::extract_format_info(&codec_params);

        // Calculate duration
        let time_base = codec_params.time_base;
        let duration = if let Some(n_frames) = codec_params.n_frames {
            if let Some(tb) = time_base {
                let time = tb.calc_time(n_frames);
                Duration::from_secs_f64(time.seconds as f64 + time.frac)
            } else {
                // Estimate from sample rate
                Duration::from_secs_f64(n_frames as f64 / sample_rate as f64)
            }
        } else {
            Duration::ZERO
        };

        // Create decoder
        let decoder_opts = DecoderOptions::default();
        let decoder = symphonia::default::get_codecs()
            .make(&codec_params, &decoder_opts)
            .map_err(|e| PlayerError::Decode(e.to_string()))?;

        Ok(Self {
            reader,
            decoder,
            track_id,
            sample_rate,
            channels,
            known_channels,
            duration,
            time_base,
            seek_target_ts: None,
            format_info,
        })
    }

    /// Extract format information from codec parameters.
    fn extract_format_info(params: &symphonia::core::codecs::CodecParameters) -> AudioFormatInfo {
        let codec = params.codec;

        // Determine codec name and lossless status
        let (codec_name, is_lossless) = match codec {
            CODEC_TYPE_FLAC => ("FLAC", true),
            CODEC_TYPE_PCM_S16LE | CODEC_TYPE_PCM_S16BE | CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE | CODEC_TYPE_PCM_S32LE | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F32BE | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE | CODEC_TYPE_PCM_U8 | CODEC_TYPE_PCM_U16LE
            | CODEC_TYPE_PCM_U16BE | CODEC_TYPE_PCM_U24LE | CODEC_TYPE_PCM_U24BE
            | CODEC_TYPE_PCM_U32LE | CODEC_TYPE_PCM_U32BE => ("PCM", true),
            CODEC_TYPE_PCM_ALAW => ("G.711 A-law", false),
            CODEC_TYPE_PCM_MULAW => ("G.711 μ-law", false),
            CODEC_TYPE_ALAC => ("ALAC", true),
            CODEC_TYPE_MP3 => ("MP3", false),
            CODEC_TYPE_AAC => ("AAC", false),
            CODEC_TYPE_VORBIS => ("Vorbis", false),
            _ => ("Unknown", false),
        };

        // Determine bit depth
        let bit_depth = params.bits_per_sample.map(|b| b as u16).unwrap_or_else(|| {
            // Infer from codec type
            match codec {
                CODEC_TYPE_PCM_U8 | CODEC_TYPE_PCM_ALAW | CODEC_TYPE_PCM_MULAW => 8,
                CODEC_TYPE_PCM_S16LE | CODEC_TYPE_PCM_S16BE | CODEC_TYPE_PCM_U16LE
                | CODEC_TYPE_PCM_U16BE => 16,
                CODEC_TYPE_PCM_S24LE | CODEC_TYPE_PCM_S24BE | CODEC_TYPE_PCM_U24LE
                | CODEC_TYPE_PCM_U24BE => 24,
                CODEC_TYPE_PCM_S32LE | CODEC_TYPE_PCM_S32BE | CODEC_TYPE_PCM_U32LE
                | CODEC_TYPE_PCM_U32BE | CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F32BE => 32,
                CODEC_TYPE_PCM_F64LE | CODEC_TYPE_PCM_F64BE => 64,
                _ => 0,
            }
        });

        AudioFormatInfo {
            codec: codec_name.to_string(),
            is_lossless,
            bit_depth,
            bitrate_kbps: None, // Could be extracted from metadata
            sample_format: if codec_name == "Unknown" {
                super::SourceSampleFormat::Unknown
            } else if matches!(
                codec,
                CODEC_TYPE_PCM_F32LE
                    | CODEC_TYPE_PCM_F32BE
                    | CODEC_TYPE_PCM_F64LE
                    | CODEC_TYPE_PCM_F64BE
            ) || !is_lossless
            {
                super::SourceSampleFormat::Float
            } else if is_lossless {
                super::SourceSampleFormat::Integer
            } else {
                super::SourceSampleFormat::Unknown
            },
        }
    }

    /// Get the sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Get the number of channels.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Actual channel metadata, without the legacy stereo playback fallback.
    pub fn known_channels(&self) -> Option<u16> {
        self.known_channels
    }

    /// Get the total duration.
    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// Get track metadata.
    pub fn metadata(&mut self) -> TrackInfo {
        // Extract metadata from the format reader
        let mut info = TrackInfo::default();

        if let Some(metadata) = self.reader.metadata().current() {
            for tag in metadata.tags() {
                match tag.std_key {
                    Some(symphonia::core::meta::StandardTagKey::TrackTitle) => {
                        info.title = Some(tag.value.to_string());
                    }
                    Some(symphonia::core::meta::StandardTagKey::Artist) => {
                        info.artist = Some(tag.value.to_string());
                    }
                    Some(symphonia::core::meta::StandardTagKey::Album) => {
                        info.album = Some(tag.value.to_string());
                    }
                    Some(symphonia::core::meta::StandardTagKey::TrackNumber) => {
                        if let Ok(n) = tag.value.to_string().parse() {
                            info.track_number = Some(n);
                        }
                    }
                    Some(symphonia::core::meta::StandardTagKey::Date) => {
                        // Try to parse year from date
                        let s = tag.value.to_string();
                        if let Some(year_str) = s.split('-').next()
                            && let Ok(y) = year_str.parse()
                        {
                            info.year = Some(y);
                        }
                    }
                    Some(symphonia::core::meta::StandardTagKey::Genre) => {
                        info.genre = Some(tag.value.to_string());
                    }
                    _ => {}
                }
            }
        }

        info
    }

    /// Seek to a position (0.0 - 1.0).
    pub fn seek(&mut self, position: f32) -> Result<(), PlayerError> {
        if self.duration.is_zero() || self.time_base.is_none() {
            return Err(PlayerError::Decode(
                "Cannot accurately seek a stream with unknown duration/time base".into(),
            ));
        }

        let position = if position.is_finite() {
            position.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let target_time = self.duration.as_secs_f64() * position as f64;
        let seek_to = SeekTo::Time {
            time: Time::from(target_time),
            track_id: Some(self.track_id),
        };

        let seeked = self
            .reader
            .seek(SeekMode::Accurate, seek_to)
            .map_err(|e| match e {
                SymphoniaError::IoError(error) => PlayerError::Source(error.into()),
                error => PlayerError::Decode(format!("Seek failed: {error}")),
            })?;

        // Reset decoder state after seeking
        self.decoder.reset();
        self.seek_target_ts = Some(seeked.required_ts);

        Ok(())
    }

    /// Decode the next chunk of audio samples.
    ///
    /// Returns `Ok(None)` at end of stream.
    /// The callback receives interleaved f32 samples.
    pub fn decode_next<F>(&mut self, mut callback: F) -> Result<Option<DecodedFrame>, PlayerError>
    where
        F: FnMut(&[f32]),
    {
        self.decode_converted(
            |buffer, channels| Ok(Self::convert_to_f32(buffer, channels)),
            &mut callback,
            false,
        )
    }

    /// Decode integer PCM directly to left-aligned signed I32 samples.
    ///
    /// No f32 conversion occurs. Signed/unsigned integer decoder buffers are
    /// accepted; floating point buffers are refused rather than quantized.
    /// EOF and accurate-seek preroll semantics match [`Self::decode_next`].
    /// Damaged packets and midstream format resets return errors; they are not
    /// silently skipped in a precision-preserving sample path.
    pub fn decode_next_i32<F>(
        &mut self,
        mut callback: F,
    ) -> Result<Option<DecodedFrame>, PlayerError>
    where
        F: FnMut(&[i32]),
    {
        self.decode_converted(Self::convert_to_i32, &mut callback, true)
    }

    fn decode_converted<T, F>(
        &mut self,
        convert: fn(&AudioBufferRef, u16) -> Result<Vec<T>, PlayerError>,
        callback: &mut F,
        strict_integer: bool,
    ) -> Result<Option<DecodedFrame>, PlayerError>
    where
        F: FnMut(&[T]),
    {
        loop {
            // Read next packet
            let packet = match self.reader.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None); // End of stream
                }
                Err(SymphoniaError::IoError(error)) => {
                    return Err(PlayerError::Source(error.into()));
                }
                Err(SymphoniaError::ResetRequired) => {
                    if strict_integer {
                        return Err(super::FidelityError::SourceMismatch.into());
                    }
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(PlayerError::Decode(e.to_string())),
            };

            // Skip packets from other tracks
            if packet.track_id() != self.track_id {
                continue;
            }

            // Calculate timestamp
            let timestamp = if let Some(tb) = self.time_base {
                let time = tb.calc_time(packet.ts());
                Duration::from_secs_f64(time.seconds as f64 + time.frac)
            } else {
                Duration::ZERO
            };

            // Decode packet
            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymphoniaError::DecodeError(_)) if !strict_integer => continue,
                Err(e) => return Err(PlayerError::Decode(e.to_string())),
            };
            if strict_integer
                && (decoded.spec().rate != self.sample_rate
                    || decoded.spec().channels.count() != usize::from(self.channels))
            {
                return Err(super::FidelityError::SourceMismatch.into());
            }

            // Convert to f32 samples
            let channels = self.channels;
            let samples = convert(&decoded, channels)?;
            // Accurate container seeks may land on an earlier codec packet.
            // Decode preroll, but never enqueue samples before the target.
            let skip_frames = if let (Some(target), Some(tb)) =
                (self.seek_target_ts, self.time_base)
            {
                let delta = tb.calc_time(target.saturating_sub(packet.ts()));
                ((delta.seconds as f64 + delta.frac) * f64::from(self.sample_rate)).round() as usize
            } else {
                0
            };
            if skip_frames >= samples.len() / channels as usize && skip_frames != 0 {
                continue;
            }
            let samples = &samples[skip_frames * channels as usize..];
            self.seek_target_ts = None;
            let frame = DecodedFrame {
                samples: samples.len() / channels as usize,
                timestamp: timestamp
                    + Duration::from_secs_f64(skip_frames as f64 / f64::from(self.sample_rate)),
            };

            callback(samples);

            return Ok(Some(frame));
        }
    }

    /// Convert audio buffer to interleaved f32 samples.
    fn convert_to_f32(buffer: &AudioBufferRef, _channels: u16) -> Vec<f32> {
        let mut output = SampleBuffer::<f32>::new(buffer.capacity() as u64, *buffer.spec());
        output.copy_interleaved_ref(buffer.clone());
        output.samples().to_vec()
    }

    fn convert_to_i32(buffer: &AudioBufferRef, _channels: u16) -> Result<Vec<i32>, PlayerError> {
        if matches!(buffer, AudioBufferRef::F32(_) | AudioBufferRef::F64(_)) {
            return Err(super::FidelityError::NonIntegerSamples.into());
        }
        let mut output = SampleBuffer::<i32>::new(buffer.capacity() as u64, *buffer.spec());
        output.copy_interleaved_ref(buffer.clone());
        Ok(output.samples().to_vec())
    }
}

/// Information about a decoded frame.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    /// Number of samples (per channel) decoded
    pub samples: usize,
    /// Timestamp of this frame
    pub timestamp: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::audio::{AsAudioBufferRef, AudioBuffer, Channels, Signal, SignalSpec};
    use symphonia::core::sample::u24;

    const PCM_MATRIX_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
    const PCM_MATRIX_FRAMES: usize = 4096;

    #[test]
    fn known_integer_pcm16_24_32_decodes_and_renders_without_losing_any_source_bits() {
        use super::super::render::{BufferConfig, Renderer};
        use super::super::state::AudioSharedState;
        use rtrb::RingBuffer;

        for bits in [16, 24, 32] {
            let min = -(1_i64 << (bits - 1));
            let max = (1_i64 << (bits - 1)) - 1;
            let known = [min, min + 1, -32769, -1, 0, 1, 32767, max - 1, max];
            let known: Vec<i64> = known
                .into_iter()
                .map(|sample| sample.clamp(min, max))
                .collect();
            let (mut wav, _) = make_pcm_wav(1000, 1, bits, known.len());
            let width = usize::from(bits / 8);
            for (bytes, sample) in wav[44..].chunks_exact_mut(width).zip(&known) {
                bytes.copy_from_slice(&sample.to_le_bytes()[..width]);
            }
            let stream = MediaSourceStream::new(
                Box::new(std::io::Cursor::new(wav.clone())),
                Default::default(),
            );
            let mut decoder = AudioDecoder::from_stream(stream, Path::new("memory.wav")).unwrap();
            let mut decoded = Vec::new();
            while decoder
                .decode_next_i32(|samples| decoded.extend_from_slice(samples))
                .unwrap()
                .is_some()
            {}
            let expected: Vec<i32> = known
                .iter()
                .map(|sample| (*sample << (32 - bits)) as i32)
                .collect();
            assert_eq!(decoded, expected, "{bits}-bit typed decoder");
            let layout = BufferConfig {
                capacity_ms: 20,
                startup_ms: 1,
                recovery_ms: 2,
            }
            .layout(1000, 1)
            .unwrap();
            let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
            for sample in decoded {
                producer.push(sample).unwrap();
            }
            let shared = AudioSharedState::default();
            shared.set_playing(true);
            shared.require_unity_volume();
            shared.set_producer_finished(true);
            let mut output = vec![99_i32; expected.len() + 1];
            Renderer::new(layout).render(&mut output, &mut consumer, &shared);
            assert_eq!(
                output[..expected.len()],
                expected,
                "{bits}-bit actual renderer"
            );
            assert_eq!(output[expected.len()], 0);
            if bits == 16 {
                let stream =
                    MediaSourceStream::new(Box::new(std::io::Cursor::new(wav)), Default::default());
                let mut decoder =
                    AudioDecoder::from_stream(stream, Path::new("memory.wav")).unwrap();
                let (mut producer, mut consumer) = RingBuffer::new(layout.capacity);
                while decoder
                    .decode_next(|samples| {
                        for sample in samples {
                            producer.push(*sample).unwrap();
                        }
                    })
                    .unwrap()
                    .is_some()
                {}
                let mut output = vec![99_i16; known.len() + 1];
                Renderer::new(layout).render(&mut output, &mut consumer, &shared);
                assert_eq!(
                    output[..known.len()],
                    known
                        .iter()
                        .map(|sample| *sample as i16)
                        .collect::<Vec<_>>()
                );
                assert_eq!(output[known.len()], 0);
            }
        }
    }

    #[test]
    fn native_integer_conversion_refuses_float_and_retains_i32_low_bits() {
        let spec = SignalSpec::new(48_000, Channels::FRONT_LEFT);
        let mut float = AudioBuffer::<f32>::new(4, spec);
        float.render_silence(None);
        assert!(matches!(
            AudioDecoder::convert_to_i32(&float.as_audio_buffer_ref(), 1),
            Err(PlayerError::Fidelity(
                super::super::FidelityError::NonIntegerSamples
            ))
        ));
        let mut integer = AudioBuffer::<i32>::new(4, spec);
        integer.render_silence(None);
        integer
            .chan_mut(0)
            .copy_from_slice(&[i32::MIN, i32::MIN + 1, i32::MAX - 1, i32::MAX]);
        let native = AudioDecoder::convert_to_i32(&integer.as_audio_buffer_ref(), 1).unwrap();
        assert_eq!(native, [i32::MIN, i32::MIN + 1, i32::MAX - 1, i32::MAX]);
        let float = AudioDecoder::convert_to_f32(&integer.as_audio_buffer_ref(), 1);
        assert_eq!(float[0], float[1]);
        assert_eq!(float[2], float[3]);
    }

    #[test]
    fn native_integer_seek_discards_preroll_without_float_conversion() {
        let mut decoder = AudioDecoder::test_pcm_decoder();
        decoder.seek(0.5).unwrap();
        let mut samples = Vec::new();
        while decoder
            .decode_next_i32(|decoded| samples.extend_from_slice(decoded))
            .unwrap()
            .is_some()
        {}
        assert_eq!(
            samples,
            (101..=200).map(|sample| sample << 16).collect::<Vec<i32>>()
        );
    }

    #[test]
    fn native_contract_rejects_unknown_channels_without_changing_legacy_fallback() {
        let mut decoder = AudioDecoder::test_pcm_decoder();
        let source = super::super::NativeSource::from_decoder(&decoder).unwrap();
        decoder.known_channels = None;
        decoder.channels = 2;
        assert_eq!(decoder.channels(), 2);
        assert_eq!(decoder.known_channels(), None);
        assert_eq!(
            super::super::NativeSource::from_decoder(&decoder),
            Err(super::super::FidelityError::InvalidSource)
        );
        assert!(!source.matches(&decoder));
    }

    fn make_pcm_wav(
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        frames: usize,
    ) -> (Vec<u8>, Vec<f32>) {
        let bytes_per_sample = usize::from(bits_per_sample / 8);
        let data_len = (frames * usize::from(channels) * bytes_per_sample) as u32;
        let block_align = channels * (bits_per_sample / 8);
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&bits_per_sample.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());

        let scale = (1_i64 << (bits_per_sample - 1)) as f64;
        let mut expected = Vec::with_capacity(frames * usize::from(channels));
        for frame in 0..frames {
            for channel in 0..channels {
                let amplitude = if channel == 0 { 0.25 } else { 0.20 };
                let phase =
                    std::f64::consts::TAU * 997.0 * (frame + 1) as f64 / f64::from(sample_rate);
                let value = (phase.sin() * amplitude * scale).round() as i64;
                expected.push((value as f64 / scale) as f32);
                match bits_per_sample {
                    16 => wav.extend_from_slice(&(value as i16).to_le_bytes()),
                    24 => {
                        let bytes = (value as i32).to_le_bytes();
                        wav.extend_from_slice(&bytes[..3]);
                    }
                    32 => wav.extend_from_slice(&(value as i32).to_le_bytes()),
                    _ => unreachable!("test helper only generates integer PCM16/24/32"),
                }
            }
        }

        (wav, expected)
    }

    fn decode_bytes(bytes: &[u8], extension: &str) -> (AudioDecoder, Vec<f32>, usize) {
        let source = MediaSourceStream::new(
            Box::new(std::io::Cursor::new(bytes.to_vec())),
            Default::default(),
        );
        let mut decoder = AudioDecoder::from_stream(source, Path::new(extension)).unwrap();
        let mut decoded = Vec::new();
        let mut frame_count = 0;
        while let Some(frame) = decoder
            .decode_next(|chunk| decoded.extend_from_slice(chunk))
            .unwrap()
        {
            frame_count += frame.samples;
        }
        (decoder, decoded, frame_count)
    }

    #[test]
    fn decodes_lossless_and_lossy_format_acceptance_fixtures() {
        let (_, source_pcm, source_frames) = decode_bytes(
            include_bytes!("../../tests/fixtures/acceptance.wav"),
            "acceptance.wav",
        );
        assert_eq!(source_frames, 1920);

        let fixtures: [(&str, &[u8], &str, bool); 8] = [
            (
                "acceptance.flac",
                include_bytes!("../../tests/fixtures/acceptance.flac"),
                "FLAC",
                true,
            ),
            (
                "acceptance-alac.m4a",
                include_bytes!("../../tests/fixtures/acceptance-alac.m4a"),
                "ALAC",
                true,
            ),
            (
                "acceptance-aac.m4a",
                include_bytes!("../../tests/fixtures/acceptance-aac.m4a"),
                "AAC",
                false,
            ),
            (
                "acceptance.aac",
                include_bytes!("../../tests/fixtures/acceptance.aac"),
                "AAC",
                false,
            ),
            (
                "acceptance.mp3",
                include_bytes!("../../tests/fixtures/acceptance.mp3"),
                "MP3",
                false,
            ),
            (
                "acceptance.ogg",
                include_bytes!("../../tests/fixtures/acceptance.ogg"),
                "Vorbis",
                false,
            ),
            (
                "acceptance.aiff",
                include_bytes!("../../tests/fixtures/acceptance.aiff"),
                "PCM",
                true,
            ),
            (
                "pcm.wav",
                include_bytes!("../../tests/fixtures/acceptance.wav"),
                "PCM",
                true,
            ),
        ];

        for (extension, fixture, codec, is_lossless) in fixtures {
            let (decoder, samples, frames) = decode_bytes(fixture, extension);
            assert_eq!(decoder.sample_rate(), 48_000, "{extension}");
            assert_eq!(decoder.channels(), 2, "{extension}");
            assert_eq!(decoder.format_info.codec, codec, "{extension}");
            assert_eq!(decoder.format_info.is_lossless, is_lossless, "{extension}");
            assert!(
                samples.iter().all(|sample| sample.is_finite()),
                "{extension}"
            );
            assert_eq!(samples.len() % 2, 0, "{extension}");
            for channel in 0..2 {
                let peak = samples
                    .iter()
                    .skip(channel)
                    .step_by(2)
                    .map(|sample| sample.abs())
                    .fold(0.0_f32, f32::max);
                assert!(peak > 0.05, "{extension} channel {channel} is silent");
            }

            if is_lossless {
                assert_eq!(frames, 1920, "{extension}");
                assert_eq!(
                    samples, source_pcm,
                    "{extension} must retain the known 24-bit source samples"
                );
            } else {
                // Encoder delay and padding differ between lossy formats.
                assert!(
                    (1600..=4000).contains(&frames),
                    "{extension}: {frames} frames"
                );
            }
        }

        for (extension, fixture, codec) in [
            (
                "acceptance-alaw.wav",
                include_bytes!("../../tests/fixtures/acceptance-alaw.wav").as_slice(),
                "G.711 A-law",
            ),
            (
                "acceptance-mulaw.wav",
                include_bytes!("../../tests/fixtures/acceptance-mulaw.wav").as_slice(),
                "G.711 μ-law",
            ),
        ] {
            let (decoder, samples, frames) = decode_bytes(fixture, extension);
            assert_eq!(frames, 1920, "{extension}");
            assert_eq!(decoder.format_info.codec, codec, "{extension}");
            assert!(!decoder.format_info.is_lossless, "{extension}");
            assert_eq!(decoder.format_info.bit_depth, 8, "{extension}");
            assert!(samples.iter().all(|sample| sample.is_finite()));
            for channel in 0..2 {
                assert!(
                    samples
                        .iter()
                        .skip(channel)
                        .step_by(2)
                        .any(|sample| sample.abs() > 0.05),
                    "{extension} channel {channel} is silent"
                );
            }
        }
    }

    #[test]
    fn decodes_pcm16_24_and_32_with_original_interleaving_and_normalization() {
        for bits_per_sample in [16, 24, 32] {
            for channels in [1, 2] {
                let (wav, expected) = make_pcm_wav(44_100, channels, bits_per_sample, 31);
                let (decoder, actual, frames) = decode_bytes(&wav, "generated.wav");
                assert_eq!(decoder.sample_rate(), 44_100);
                assert_eq!(decoder.channels(), channels);
                assert_eq!(decoder.format_info.bit_depth, bits_per_sample);
                assert_eq!(frames, 31);
                assert_eq!(actual.len(), expected.len());

                for (actual, expected) in actual.iter().zip(expected) {
                    if bits_per_sample == 32 {
                        assert!(
                            (actual - expected).abs() <= 1.0e-7,
                            "PCM32 conversion exceeded f32 tolerance: {actual} vs {expected}"
                        );
                    } else {
                        assert_eq!(*actual, expected, "PCM{bits_per_sample}");
                    }
                }
            }
        }
    }

    #[test]
    fn decodes_and_resamples_mono_and_stereo_through_192khz() {
        for sample_rate in PCM_MATRIX_RATES {
            for channels in [1, 2] {
                let (wav, expected) = make_pcm_wav(sample_rate, channels, 16, PCM_MATRIX_FRAMES);
                let (decoder, decoded, frames) = decode_bytes(&wav, "rate-matrix.wav");
                assert_eq!(decoder.sample_rate(), sample_rate);
                assert_eq!(decoder.channels(), channels);
                assert_eq!(frames, PCM_MATRIX_FRAMES);
                assert_eq!(decoded.len(), expected.len());
                assert_eq!(&decoded[..8], &expected[..8]);

                let mut resampler =
                    super::super::resampler::Resampler::new(sample_rate, 48_000, channels);
                let mut output = resampler.process(&decoded);
                output.extend(resampler.flush());
                let output_frames = output.len() / usize::from(channels);
                let expected_frames =
                    (PCM_MATRIX_FRAMES as f64 * 48_000.0 / f64::from(sample_rate)).round();
                assert!(
                    (output_frames as f64 - expected_frames).abs() <= expected_frames * 0.08 + 2.0,
                    "{sample_rate}Hz/{channels}ch produced {output_frames} frames; expected about {expected_frames}"
                );
                assert!(output.iter().all(|sample| sample.is_finite()));
                for channel in 0..usize::from(channels) {
                    let peak = output
                        .iter()
                        .skip(channel)
                        .step_by(usize::from(channels))
                        .map(|sample| sample.abs())
                        .fold(0.0_f32, f32::max);
                    assert!(
                        peak > 0.05,
                        "{sample_rate}Hz/{channels}ch channel {channel}"
                    );
                    let tail_peak = output
                        .iter()
                        .skip((output_frames.saturating_sub(16)) * usize::from(channels) + channel)
                        .step_by(usize::from(channels))
                        .map(|sample| sample.abs())
                        .fold(0.0_f32, f32::max);
                    assert!(
                        tail_peak > 0.05,
                        "{sample_rate}Hz/{channels}ch channel {channel} lost its EOF tail"
                    );
                }
                assert!(resampler.flush().is_empty());
            }
        }
    }

    #[test]
    fn unsupported_opus_wavpack_and_ape_are_reported_as_errors() {
        for (extension, fixture) in [
            (
                "unsupported.opus",
                include_bytes!("../../tests/fixtures/unsupported.opus").as_slice(),
            ),
            (
                "unsupported.wv",
                include_bytes!("../../tests/fixtures/unsupported.wv").as_slice(),
            ),
            ("unsupported.ape", b"MAC\0\0\0\0".as_slice()),
        ] {
            let source = MediaSourceStream::new(
                Box::new(std::io::Cursor::new(fixture.to_vec())),
                Default::default(),
            );
            assert!(
                AudioDecoder::from_stream(source, Path::new(extension)).is_err(),
                "{extension} must not be reported as a successfully decoded format"
            );
        }
    }

    #[test]
    fn seek_discards_packet_preroll_before_returning_audio() {
        let mut decoder = AudioDecoder::test_pcm_decoder();
        let mut samples = Vec::new();
        decoder
            .decode_next(|chunk| samples.extend_from_slice(chunk))
            .unwrap();
        assert_eq!(samples[0], 1.0 / 32768.0);
        decoder.seek(0.5).unwrap();
        samples.clear();
        let frame = decoder
            .decode_next(|chunk| samples.extend_from_slice(chunk))
            .unwrap()
            .unwrap();
        assert_eq!(
            samples,
            (101..=200).map(|n| n as f32 / 32768.0).collect::<Vec<_>>()
        );
        assert_eq!(frame.timestamp, Duration::from_millis(100));
        assert!(
            decoder
                .decode_next(|_| panic!("Unexpected audio after EOF"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_decoder_nonexistent_file() {
        let result = AudioDecoder::open(Path::new("/nonexistent/file.mp3"));
        assert!(result.is_err());
    }

    #[test]
    fn converts_unsigned_16_bit_pcm_to_normalized_f32() {
        let spec = SignalSpec::new(44_100, Channels::FRONT_LEFT);
        let mut buffer = AudioBuffer::<u16>::new(2, spec);
        buffer.render_reserved(Some(2));
        buffer.chan_mut(0).copy_from_slice(&[0, 32_768]);

        let samples = AudioDecoder::convert_to_f32(&buffer.as_audio_buffer_ref(), 1);

        assert_eq!(samples, [-1.0, 0.0]);
    }

    #[test]
    fn converts_unsigned_24_bit_pcm_to_normalized_f32() {
        let spec = SignalSpec::new(44_100, Channels::FRONT_LEFT);
        let mut buffer = AudioBuffer::<u24>::new(2, spec);
        buffer.render_reserved(Some(2));
        buffer
            .chan_mut(0)
            .copy_from_slice(&[u24(0), u24(8_388_608)]);

        let samples = AudioDecoder::convert_to_f32(&buffer.as_audio_buffer_ref(), 1);

        assert_eq!(samples, [-1.0, 0.0]);
    }

    #[test]
    fn converts_f64_pcm_to_interleaved_f32() {
        let spec = SignalSpec::new(44_100, Channels::FRONT_LEFT | Channels::FRONT_RIGHT);
        let mut buffer = AudioBuffer::<f64>::new(2, spec);
        buffer.render_reserved(Some(2));
        buffer.chan_mut(0).copy_from_slice(&[-0.5, 0.25]);
        buffer.chan_mut(1).copy_from_slice(&[0.5, -0.25]);

        let samples = AudioDecoder::convert_to_f32(&buffer.as_audio_buffer_ref(), 2);

        assert_eq!(samples, [-0.5, 0.5, 0.25, -0.25]);
    }
}
