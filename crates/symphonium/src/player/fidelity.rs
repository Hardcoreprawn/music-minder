//! Explicit software fidelity contracts. CPAL shared output is never a hardware
//! bit-perfect guarantee: the OS mixer, driver and device remain unverified.

use cpal::{SampleFormat, SupportedStreamConfig, SupportedStreamConfigRange};

use super::{AudioDecoder, PlayerError};

/// Integer PCM source requirements for a fixed native-output session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSource {
    /// Source sample rate. No resampling is permitted.
    pub sample_rate: u32,
    /// Source channels. No channel mapping is permitted.
    pub channels: u16,
    /// Known integer precision, 16, 24 or 32 bits.
    pub bit_depth: u16,
}

/// Output negotiation is opt-in; existing constructors retain device defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputPolicy {
    /// Existing f32 processing pipeline and selected device default.
    #[default]
    DeviceDefault,
    /// Prefer a supported source-rate f32/I16 config, then device default.
    /// This does not preserve arbitrary integer32 precision.
    SourceMatched {
        /// Requested source rate.
        sample_rate: u32,
        /// Requested source channel count.
        channels: u16,
    },
    /// Require source rate/channels and I32 output, unity gain and no DSP.
    /// Unsupported formats fail, never silently fall back to float/resampling.
    PreserveInteger(NativeSource),
}

/// Actual sample representation passed to the CPAL callback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputSampleFormat {
    /// Output has not been initialized.
    #[default]
    Unknown,
    /// Normalized floating point with 24 significant binary digits.
    F32,
    /// Signed 16-bit integer PCM.
    I16,
    /// Signed 32-bit integer PCM.
    I32,
}

/// Source PCM numeric representation; bit depth is reported separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceSampleFormat {
    /// Codec metadata does not establish the representation.
    #[default]
    Unknown,
    /// Signed or unsigned linear integer PCM, including lossless codecs.
    Integer,
    /// Floating-point PCM or lossy decoded floating-point audio.
    Float,
}

impl From<SampleFormat> for OutputSampleFormat {
    fn from(value: SampleFormat) -> Self {
        match value {
            SampleFormat::F32 => Self::F32,
            SampleFormat::I16 => Self::I16,
            SampleFormat::I32 => Self::I32,
            _ => Self::Unknown,
        }
    }
}

/// Software sample-path precision, not device or OS mixer verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PrecisionStatus {
    /// No source/output sample path has been established.
    #[default]
    Unknown,
    /// Integer PCM is decoded directly into a typed I32 ring and copied at unity.
    ExactInteger,
    /// Normalized f32 path; integer precision up to 24 bits can be represented.
    Float32,
    /// Source precision exceeds float/output precision or is unknown.
    PrecisionLimited,
    /// Gain, resampling or channel mixing changes samples.
    Processed,
}

/// Structured refusal of an explicitly requested native precision contract.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FidelityError {
    /// The requested source contract is invalid.
    #[error(
        "Native integer output requires a nonzero rate/channels and known 16/24/32-bit integer PCM"
    )]
    InvalidSource,
    /// CPAL did not expose a suitable configuration on the selected device.
    #[error(
        "No CPAL I32 output at {sample_rate} Hz / {channels} channels; no fallback attempted (shared output remains unverified)"
    )]
    UnsupportedConfig {
        /// Requested rate.
        sample_rate: u32,
        /// Requested channels.
        channels: u16,
    },
    /// A different track cannot silently change an established output contract.
    #[error("Track does not match the fixed native integer rate/channels/precision contract")]
    SourceMismatch,
    /// Float decoder output cannot enter the integer path.
    #[error(
        "Decoder produced non-integer samples; native integer output cannot use float conversion"
    )]
    NonIntegerSamples,
    /// Native output never silently applies gain or DSP.
    #[error(
        "Precision-preserving output requires unity volume and disabled DSP, resampling and channel mapping"
    )]
    ProcessingNotAllowed,
}

impl NativeSource {
    /// Derive a native session contract from known lossless integer metadata.
    /// This does not negotiate a device or guarantee that it supports I32.
    pub fn from_decoder(decoder: &AudioDecoder) -> Result<Self, FidelityError> {
        if decoder.format_info.sample_format != SourceSampleFormat::Integer
            || !decoder.format_info.is_lossless
        {
            return Err(FidelityError::NonIntegerSamples);
        }
        let source = Self {
            sample_rate: decoder.sample_rate(),
            channels: decoder
                .known_channels()
                .ok_or(FidelityError::InvalidSource)?,
            bit_depth: decoder.format_info.bit_depth,
        };
        source.validate()?;
        Ok(source)
    }

    /// Validate the native output prerequisites before device access.
    pub fn validate(self) -> Result<(), FidelityError> {
        if self.sample_rate == 0 || self.channels == 0 || !matches!(self.bit_depth, 16 | 24 | 32) {
            return Err(FidelityError::InvalidSource);
        }
        Ok(())
    }

    pub(super) fn matches(self, decoder: &AudioDecoder) -> bool {
        decoder.sample_rate() == self.sample_rate
            && decoder.known_channels() == Some(self.channels)
            && decoder.format_info.bit_depth == self.bit_depth
            && decoder.format_info.is_lossless
            && decoder.format_info.sample_format == SourceSampleFormat::Integer
    }
}

pub(super) fn select_config(
    policy: OutputPolicy,
    default: SupportedStreamConfig,
    supported: impl IntoIterator<Item = SupportedStreamConfigRange>,
) -> Result<SupportedStreamConfig, PlayerError> {
    let (rate, channels, integer) = match policy {
        OutputPolicy::DeviceDefault => return Ok(default),
        OutputPolicy::SourceMatched {
            sample_rate,
            channels,
        } => {
            if sample_rate == 0 || channels == 0 {
                return Err(FidelityError::InvalidSource.into());
            }

            (sample_rate, channels, false)
        }
        OutputPolicy::PreserveInteger(source) => {
            source.validate()?;
            (source.sample_rate, source.channels, true)
        }
    };
    let mut candidates: Vec<_> = supported
        .into_iter()
        .filter(|config| {
            config.channels() == channels
                && config.min_sample_rate().0 <= rate
                && rate <= config.max_sample_rate().0
                && if integer {
                    config.sample_format() == SampleFormat::I32
                } else {
                    matches!(
                        config.sample_format(),
                        SampleFormat::F32 | SampleFormat::I16
                    )
                }
        })
        .collect();
    candidates.sort_by_key(|config| config.sample_format() != SampleFormat::F32);
    if let Some(config) = candidates.into_iter().next() {
        return Ok(config.with_sample_rate(cpal::SampleRate(rate)));
    }
    if integer {
        Err(FidelityError::UnsupportedConfig {
            sample_rate: rate,
            channels,
        }
        .into())
    } else {
        Ok(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{SampleRate, SupportedBufferSize};

    fn range(
        format: SampleFormat,
        channels: u16,
        min: u32,
        max: u32,
    ) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(
            channels,
            SampleRate(min),
            SampleRate(max),
            SupportedBufferSize::Unknown,
            format,
        )
    }

    #[test]
    fn source_matched_prefers_native_rate_then_explicit_float_fallback() {
        let default =
            range(SampleFormat::F32, 2, 48_000, 48_000).with_sample_rate(SampleRate(48_000));
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            let policy = OutputPolicy::SourceMatched {
                sample_rate: rate,
                channels: 2,
            };
            let selected = select_config(
                policy,
                default.clone(),
                [
                    range(SampleFormat::I16, 2, 44_100, 192_000),
                    range(SampleFormat::F32, 2, 44_100, 192_000),
                ],
            )
            .unwrap();
            assert_eq!(selected.sample_rate().0, rate);
            assert_eq!(selected.sample_format(), SampleFormat::F32);
            let fallback = select_config(policy, default.clone(), []).unwrap();
            assert_eq!(fallback.sample_rate().0, 48_000);
        }
    }

    #[test]
    fn precision_request_selects_i32_only_and_never_resamples_or_maps_channels() {
        let default =
            range(SampleFormat::F32, 2, 48_000, 48_000).with_sample_rate(SampleRate(48_000));
        let source = NativeSource {
            sample_rate: 96_000,
            channels: 2,
            bit_depth: 32,
        };
        let policy = OutputPolicy::PreserveInteger(source);
        let selected = select_config(
            policy,
            default.clone(),
            [
                range(SampleFormat::F32, 2, 44_100, 192_000),
                range(SampleFormat::I32, 2, 44_100, 192_000),
            ],
        )
        .unwrap();
        assert_eq!(selected.sample_format(), SampleFormat::I32);
        assert_eq!(selected.sample_rate().0, 96_000);
        for unsupported in [
            vec![],
            vec![range(SampleFormat::F32, 2, 44_100, 192_000)],
            vec![range(SampleFormat::I16, 2, 44_100, 192_000)],
            vec![range(SampleFormat::I32, 1, 44_100, 192_000)],
            vec![range(SampleFormat::I32, 2, 48_000, 48_000)],
        ] {
            assert!(matches!(
                select_config(policy, default.clone(), unsupported),
                Err(PlayerError::Fidelity(FidelityError::UnsupportedConfig {
                    sample_rate: 96_000,
                    channels: 2
                }))
            ));
        }
        for source in [
            NativeSource {
                sample_rate: 0,
                ..source
            },
            NativeSource {
                channels: 0,
                ..source
            },
            NativeSource {
                bit_depth: 0,
                ..source
            },
            NativeSource {
                bit_depth: 64,
                ..source
            },
        ] {
            assert_eq!(source.validate(), Err(FidelityError::InvalidSource));
        }
    }

    #[test]
    fn native_gain_is_refused_before_device_access() {
        use super::super::{AudioOutput, BufferConfig, PlayerState};
        use crossbeam_channel::bounded;
        use parking_lot::RwLock;
        use std::sync::Arc;
        let state = Arc::new(RwLock::new(PlayerState {
            volume: 0.5,
            ..PlayerState::default()
        }));
        let (_, commands) = bounded(1);
        let (events, _) = bounded(1);
        let (viz, _) = bounded(1);
        let policy = OutputPolicy::PreserveInteger(NativeSource {
            sample_rate: 48_000,
            channels: 2,
            bit_depth: 32,
        });
        assert!(matches!(
            AudioOutput::with_output_policy(
                state,
                commands,
                events,
                viz,
                BufferConfig::default(),
                policy
            ),
            Err(PlayerError::Fidelity(FidelityError::ProcessingNotAllowed))
        ));
    }

    #[test]
    fn telemetry_separates_source_precision_output_conversion_and_processing() {
        use super::super::AudioQuality;
        let mut quality = AudioQuality {
            source_format: SourceSampleFormat::Integer,
            bit_depth: 32,
            output_format: OutputSampleFormat::F32,
            ..AudioQuality::default()
        };
        assert_eq!(
            quality.current_precision(),
            PrecisionStatus::PrecisionLimited
        );
        quality.bit_depth = 24;
        assert_eq!(quality.current_precision(), PrecisionStatus::Float32);
        quality.output_format = OutputSampleFormat::I16;
        assert_eq!(
            quality.current_precision(),
            PrecisionStatus::PrecisionLimited
        );
        quality.bit_depth = 16;
        assert_eq!(quality.current_precision(), PrecisionStatus::Float32);
        quality.volume_processing = true;
        assert_eq!(quality.current_precision(), PrecisionStatus::Processed);
        quality.volume_processing = false;
        quality.resampling = true;
        assert_eq!(quality.current_precision(), PrecisionStatus::Processed);
        quality.resampling = false;
        quality.output_format = OutputSampleFormat::I32;
        quality.precision = PrecisionStatus::ExactInteger;
        assert_eq!(quality.current_precision(), PrecisionStatus::ExactInteger);
        assert!(!quality.is_bit_perfect);
    }
}
