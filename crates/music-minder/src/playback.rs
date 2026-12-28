//! Device-free output planning shared by CLI and future GUI consumers.
//! Strict probing belongs on a worker; default planning performs no source I/O.

use std::path::Path;

use anyhow::Context;
use serde_json::{Value, json};
use symphonium::player::RemoteSource;
use symphonium::{AudioDecoder, BufferConfig, NativeSource, OutputPolicy, Player};

/// Deliberate application output preference, not a backend selection.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum OutputPreference {
    /// Existing device-default processing.
    #[default]
    DeviceDefault,
    /// Require known integer 16/24/32 PCM and the existing native I32 path.
    PreserveInteger,
}

impl std::fmt::Display for OutputPreference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DeviceDefault => "Device default",
            Self::PreserveInteger => "Preserve integer",
        })
    }
}

/// Transform requirements must be supplied honestly by every consumer.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackPreferences {
    /// Requested output path.
    pub output: OutputPreference,
    /// Linear volume, in 0..=1; strict output requires exactly 1.
    pub volume: f32,
    /// Whether the consumer requests DSP.
    pub dsp: bool,
    /// Whether the consumer requests resampling.
    pub resampling: bool,
    /// Whether the consumer requests channel mapping.
    pub channel_mapping: bool,
}

impl Default for PlaybackPreferences {
    fn default() -> Self {
        Self {
            output: OutputPreference::DeviceDefault,
            volume: 1.0,
            dsp: false,
            resampling: false,
            channel_mapping: false,
        }
    }
}

impl PlaybackPreferences {
    /// Reject incompatible transforms before source, credential or device access.
    pub fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.volume.is_finite() && (0.0..=1.0).contains(&self.volume),
            "Volume must be finite and between 0 and 1"
        );
        anyhow::ensure!(
            !self.dsp && !self.resampling && !self.channel_mapping,
            "This playback interface does not apply DSP, explicit resampling or channel mapping; disable these transformations"
        );
        anyhow::ensure!(
            self.output != OutputPreference::PreserveInteger || self.volume == 1.0,
            "Preserve-integer requires unity volume (--volume 1); no fallback attempted"
        );
        Ok(())
    }
}

/// Validated source/transform prerequisites; device support is still unknown.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackPlan {
    policy: OutputPolicy,
    volume: f32,
}

impl PlaybackPlan {
    /// Negotiation policy for the standard engine builder.
    pub fn output_policy(self) -> OutputPolicy {
        self.policy
    }

    /// Open the standard player only after planning. Errors never fall back.
    pub fn open_player(self, buffer: BufferConfig) -> anyhow::Result<Player> {
        let player = Player::with_output_policy(buffer, self.policy)
            .context("Output unavailable for requested policy; no fallback attempted. Use --output device-default to allow normal processing")?;
        player.set_volume(self.volume);
        Ok(player)
    }

    /// Truthful device-free report: requested output is not negotiated output.
    pub fn report(self) -> Value {
        let source = match self.policy {
            OutputPolicy::PreserveInteger(source) => json!({
                "sample_format": "integer", "bit_depth": source.bit_depth,
                "sample_rate": source.sample_rate, "channels": source.channels
            }),
            _ => Value::Null,
        };
        let strict = matches!(self.policy, OutputPolicy::PreserveInteger(_));
        json!({
            "preference": if strict { "preserve-integer" } else { "device-default" },
            "source": source,
            "requested_output_format": if strict { "i32" } else { "device-default" },
            "volume": self.volume,
            "dsp": false,
            "resampling": if strict { json!(false) } else { Value::Null },
            "channel_mapping": if strict { json!(false) } else { Value::Null },
            "device_support": "unknown",
            "hardware_bit_perfect": false
        })
    }
}

/// Validate transforms before invoking a strict-only decoder metadata probe.
/// A successful plan is not evidence of output-device support.
pub fn plan(
    preferences: PlaybackPreferences,
    probe: impl FnOnce() -> anyhow::Result<NativeSource>,
) -> anyhow::Result<PlaybackPlan> {
    preferences.validate()?;
    let policy = if preferences.output == OutputPreference::PreserveInteger {
        let source = probe().context(
            "Preserve-integer requires verified lossless integer 16/24/32-bit rate/channel/precision metadata; use --output device-default for incompatible or unknown sources",
        )?;
        source.validate()?;
        OutputPolicy::PreserveInteger(source)
    } else {
        OutputPolicy::DeviceDefault
    };
    tracing::debug!(
        ?policy,
        "Validated playback output plan; device support unknown"
    );
    Ok(PlaybackPlan {
        policy,
        volume: preferences.volume,
    })
}

/// Plan local playback. Only strict requests open/probe the decoder.
pub fn plan_local(preferences: PlaybackPreferences, path: &Path) -> anyhow::Result<PlaybackPlan> {
    plan(preferences, || {
        Ok(NativeSource::from_decoder(&AudioDecoder::open(path)?)?)
    })
}

/// Plan a pinned remote source on a worker before creating a player.
/// Drops the probe decoder/lease before playback reopens the same generation.
/// Never use for cloud dry-run: probing may fetch ranges and write the cache.
pub fn plan_remote(
    preferences: PlaybackPreferences,
    source: &RemoteSource,
) -> anyhow::Result<PlaybackPlan> {
    plan(preferences, || {
        let decoder =
            AudioDecoder::open_source(source.factory.open()?, source.extension.as_deref())?;
        Ok(NativeSource::from_decoder(&decoder)?)
    })
}

/// Report actual engine source/output/transform observations, not hardware proof.
pub fn observed_output(player: &Player) -> Value {
    let quality = player.state().quality;
    json!({
        "source_format": format!("{:?}", quality.source_format),
        "bit_depth": quality.bit_depth,
        "source_sample_rate": quality.source_sample_rate,
        "source_channels": quality.source_channels,
        "output_format": format!("{:?}", quality.output_format),
        "output_sample_rate": quality.output_sample_rate,
        "output_channels": quality.output_channels,
        "resampling": quality.resampling,
        "channel_mapping": quality.channel_mapping,
        "volume_processing": quality.volume_processing,
        "hardware_bit_perfect": false
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use symphonium::player::{MediaSource, PlayerError, SourceFactory};

    struct MemorySource {
        bytes: Vec<u8>,
        opens: AtomicUsize,
    }

    impl SourceFactory for MemorySource {
        fn open(&self) -> Result<Box<dyn MediaSource>, PlayerError> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Cursor::new(self.bytes.clone())))
        }
    }

    fn wav(format: u16, bits: u16, valid_bits: Option<u16>) -> Vec<u8> {
        let channels = 1_u16;
        let rate = 44_100_u32;
        let align = channels * (bits / 8);
        let fmt_size = if valid_bits.is_some() { 40_u32 } else { 16 };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(20 + fmt_size + 8).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&fmt_size.to_le_bytes());
        bytes.extend_from_slice(
            &if valid_bits.is_some() {
                0xfffe_u16
            } else {
                format
            }
            .to_le_bytes(),
        );
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        bytes.extend_from_slice(&align.to_le_bytes());
        bytes.extend_from_slice(&bits.to_le_bytes());
        if let Some(valid) = valid_bits {
            bytes.extend_from_slice(&22_u16.to_le_bytes());
            bytes.extend_from_slice(&valid.to_le_bytes());
            bytes.extend_from_slice(&1_u32.to_le_bytes());
            bytes.extend_from_slice(&u32::from(format).to_le_bytes());
            bytes.extend_from_slice(&[0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
        }
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&8_u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f]);
        bytes
    }

    fn remote(bytes: Vec<u8>) -> (RemoteSource, Arc<MemorySource>) {
        let factory = Arc::new(MemorySource {
            bytes,
            opens: AtomicUsize::new(0),
        });
        (
            RemoteSource {
                identity: "pinned-generation".into(),
                extension: Some("mp3".into()), // A hint must not establish precision.
                factory: factory.clone(),
            },
            factory,
        )
    }

    fn strict() -> PlaybackPreferences {
        PlaybackPreferences {
            output: OutputPreference::PreserveInteger,
            ..Default::default()
        }
    }

    #[test]
    fn playback_default_never_probes_local_or_remote_and_keeps_output_unknown() {
        let (source, factory) = remote(Vec::new());
        let local =
            plan_local(Default::default(), Path::new("nonexistent-output-fixture")).unwrap();
        let remote = plan_remote(Default::default(), &source).unwrap();
        assert_eq!(local.output_policy(), OutputPolicy::DeviceDefault);
        assert_eq!(remote.output_policy(), OutputPolicy::DeviceDefault);
        assert_eq!(factory.opens.load(Ordering::Relaxed), 0);
        assert_eq!(local.report()["device_support"], "unknown");
        assert!(local.report()["source"].is_null());
    }

    #[test]
    fn playback_local_and_remote_share_actual_integer_precision_contract() {
        for bits in [16, 24, 32] {
            let bytes = wav(1, bits, None);
            let directory = tempfile::tempdir_in(".").unwrap();
            let path = directory.path().join("integer.wav");
            std::fs::write(&path, &bytes).unwrap();
            let local = plan_local(strict(), &path).unwrap();
            let (source, factory) = remote(bytes);
            let remote = plan_remote(strict(), &source).unwrap();
            let expected = OutputPolicy::PreserveInteger(NativeSource {
                sample_rate: 44_100,
                channels: 1,
                bit_depth: bits,
            });
            assert_eq!(local.output_policy(), expected);
            assert_eq!(remote.output_policy(), expected);
            assert_eq!(factory.opens.load(Ordering::Relaxed), 1);
            let mut reopened =
                AudioDecoder::open_source(source.factory.open().unwrap(), None).unwrap();
            let mut samples = Vec::new();
            reopened
                .decode_next_i32(|chunk| samples.extend_from_slice(chunk))
                .unwrap();
            assert!(!samples.is_empty());
            if bits == 32 {
                assert_eq!(samples, [1, i32::MAX]);
            }
        }
    }

    #[test]
    fn playback_float32_and_padding_are_not_full_width_signed_integer32() {
        let (float, _) = remote(wav(3, 32, None));
        assert!(
            format!("{:#}", plan_remote(strict(), &float).unwrap_err()).contains("non-integer")
        );
        let (padded, _) = remote(wav(1, 32, Some(24)));
        if let Ok(plan) = plan_remote(strict(), &padded) {
            assert_eq!(plan.report()["source"]["bit_depth"], 24);
        }
    }

    #[test]
    fn playback_unknown_metadata_and_nonunity_or_transform_requests_fail_without_fallback() {
        assert!(plan(strict(), || anyhow::bail!("Unknown source metadata")).is_err());
        assert!(
            plan(strict(), || Ok(NativeSource {
                sample_rate: 44_100,
                channels: 0,
                bit_depth: 32,
            }))
            .is_err()
        );
        assert!(
            plan(strict(), || Ok(NativeSource {
                sample_rate: 44_100,
                channels: 1,
                bit_depth: 0,
            }))
            .is_err()
        );
        for preferences in [
            PlaybackPreferences {
                volume: 0.5,
                ..strict()
            },
            PlaybackPreferences {
                volume: f32::NAN,
                ..strict()
            },
            PlaybackPreferences {
                dsp: true,
                ..strict()
            },
            PlaybackPreferences {
                resampling: true,
                ..strict()
            },
            PlaybackPreferences {
                channel_mapping: true,
                ..strict()
            },
        ] {
            assert!(
                plan(preferences, || panic!(
                    "Invalid transforms must fail before probing"
                ))
                .is_err()
            );
        }
    }
}
