use std::path::Path;

use clap::Args;
use serde_json::json;

use crate::playback::{OutputPreference, PlaybackPreferences, observed_output, plan_local};
use crate::player::{BufferConfig, PlayerEvent};

/// Shared local/cloud CLI output options.
#[derive(Debug, Clone, Copy, Args)]
pub struct OutputArgs {
    /// Existing device-default path or strict integer-preserving 16/24/32 PCM.
    #[arg(long, value_enum, default_value = "device-default")]
    pub output: OutputPreference,
    /// Linear volume (0..=1); preserve-integer requires exactly 1.
    #[arg(long, default_value_t = 1.0)]
    pub volume: f32,
}

impl OutputArgs {
    /// Convert CLI options into the common playback requirements.
    pub fn preferences(self) -> PlaybackPreferences {
        PlaybackPreferences {
            output: self.output,
            volume: self.volume,
            ..Default::default()
        }
    }
}

impl Default for OutputArgs {
    fn default() -> Self {
        Self {
            output: OutputPreference::DeviceDefault,
            volume: 1.0,
        }
    }
}

pub async fn run(
    path: &Path,
    output: OutputArgs,
    dry_run: bool,
    json_output: bool,
    verbose: bool,
) -> anyhow::Result<()> {
    let owned_path = path.to_owned();
    let plan = tokio::task::spawn_blocking(move || plan_local(output.preferences(), &owned_path))
        .await??;
    if dry_run {
        let report = json!({"dry_run": true, "path": path, "output": plan.report()});
        if json_output {
            println!("{report}");
        } else {
            println!(
                "Dry run: no audio device opened. Output plan: {}",
                plan.report()
            );
        }

        return Ok(());
    }
    if verbose {
        eprintln!("Output plan: {}", plan.report());
    }
    let mut player = plan.open_player(BufferConfig::default())?;
    player.play_file(path.to_owned())?;
    let cancellation = tokio::signal::ctrl_c();
    tokio::pin!(cancellation);
    let finished = loop {
        let mut finished = false;
        for event in player.poll_events() {
            match event {
                PlayerEvent::PlaybackFinished => finished = true,
                PlayerEvent::Error(error) => {
                    let _ = player.stop();
                    anyhow::bail!("Local playback failed: {error}");
                }
                _ => {}
            }
        }
        if finished {
            break true;
        }
        tokio::select! {
            result = &mut cancellation => { result?; break false; }
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    };
    let observed = observed_output(&player);
    let _ = player.stop();
    if json_output {
        println!(
            "{}",
            json!({"finished": finished, "cancelled": !finished, "output": plan.report(), "observed_output": observed})
        );
    } else {
        println!(
            "Local playback {}. Output: {observed}",
            if finished { "finished" } else { "cancelled" }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, CloudCommands, Commands};
    use clap::Parser;

    #[test]
    fn playback_cli_local_and_cloud_use_identical_output_options() {
        let local = Cli::try_parse_from([
            "music-minder",
            "play",
            "track.wav",
            "--output",
            "preserve-integer",
            "--volume",
            "1",
            "--json",
            "--verbose",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            local.command,
            Some(Commands::Play {
                output: OutputArgs {
                    output: OutputPreference::PreserveInteger,
                    volume: 1.0
                },
                dry_run: true,
                json: true,
                verbose: true,
                ..
            })
        ));
        let cloud = Cli::try_parse_from([
            "music-minder",
            "cloud",
            "play",
            "--account",
            "account",
            "--drive",
            "drive",
            "item",
            "--output",
            "preserve-integer",
            "--volume",
            "1",
            "--json",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            cloud.command,
            Some(Commands::Cloud {
                command: CloudCommands::Play {
                    output: OutputArgs {
                        output: OutputPreference::PreserveInteger,
                        volume: 1.0
                    },
                    dry_run: true,
                    ..
                },
                ..
            })
        ));
        let default = Cli::try_parse_from(["music-minder", "play", "track.wav"]).unwrap();
        assert!(matches!(
            default.command,
            Some(Commands::Play {
                output: OutputArgs {
                    output: OutputPreference::DeviceDefault,
                    volume: 1.0
                },
                ..
            })
        ));
    }

    #[tokio::test]
    async fn playback_local_default_dry_run_never_opens_missing_source_or_device() {
        run(
            Path::new("nonexistent-output-fixture"),
            OutputArgs::default(),
            true,
            true,
            true,
        )
        .await
        .unwrap();
    }
}
