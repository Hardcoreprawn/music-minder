//! CLI command definitions and dispatch.
//!
//! This module provides the command-line interface for Music Minder.
//! Each subcommand is implemented in its own submodule for maintainability:
//! - `scan`: Library scanning and file watching
//! - `organize`: File organization by metadata
//! - `enrich`: Audio fingerprinting and metadata enrichment
//! - `health`: File health checking and diagnostics

mod cloud;
mod enrich;
mod health;
mod organize;
mod play;
mod scan;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::runtime::Runtime;

// Shared audio file detection
use musicographer::scanner::is_audio_file;

pub use cloud::{CloudCommands, SelectCommands};
pub use enrich::{cmd_check_tools, cmd_enrich, cmd_identify, cmd_write_tags};
pub use health::{
    cmd_check, cmd_check_with_options, cmd_diagnose, cmd_diagnose_resilience,
    cmd_diagnose_with_options, cmd_quality, cmd_validate,
};
pub use organize::cmd_organize;
pub use play::OutputArgs;
pub use scan::{cmd_list, cmd_scan, cmd_watch};

/// Music Minder CLI
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Available subcommands
#[derive(Subcommand)]
pub enum Commands {
    /// Play a local file using the existing audio engine
    Play {
        /// Local audio file
        path: PathBuf,
        #[command(flatten)]
        output: OutputArgs,
        /// Plan without opening audio; strict mode probes source metadata only
        #[arg(long)]
        dry_run: bool,
        /// Emit structured playback information
        #[arg(long)]
        json: bool,
        /// Show output planning details
        #[arg(short, long)]
        verbose: bool,
    },
    /// Connect a read-only OneDrive library source
    Cloud {
        /// Public Microsoft Entra application client ID (or MUSIC_MINDER_ONEDRIVE_CLIENT_ID)
        #[arg(long, global = true, env = "MUSIC_MINDER_ONEDRIVE_CLIENT_ID")]
        client_id: Option<String>,
        /// Use process-memory token storage instead of Windows DPAPI persistence
        #[arg(long, global = true)]
        session_only: bool,
        /// Emit structured JSON (device sign-in codes are never included)
        #[arg(long, global = true)]
        json: bool,
        /// Include additional sync details
        #[arg(short, long, global = true)]
        verbose: bool,
        #[command(subcommand)]
        command: CloudCommands,
    },
    /// Scan a directory for music
    Scan {
        /// Path to the directory to scan
        path: PathBuf,
    },
    /// List all tracks in the database
    List,
    /// Organize music files based on metadata
    Organize {
        /// Destination root directory
        #[arg(short, long)]
        destination: PathBuf,
        /// Pattern for organizing files (default: {Artist}/{Album}/{TrackNum} - {Title}.{ext})
        #[arg(
            short,
            long,
            default_value = "{Artist}/{Album}/{TrackNum} - {Title}.{ext}"
        )]
        pattern: String,
        /// Dry run - show what would be done without actually moving files
        #[arg(long)]
        dry_run: bool,
    },
    /// Identify a track using audio fingerprinting
    Identify {
        /// Path to the audio file
        path: PathBuf,
        /// AcoustID API key (or set ACOUSTID_API_KEY env var)
        #[arg(short, long, env = "ACOUSTID_API_KEY")]
        api_key: Option<String>,
        /// Write identified metadata to the file
        #[arg(long)]
        write: bool,
        /// Only fill empty tags when writing
        #[arg(long)]
        fill_only: bool,
    },
    /// Check if fingerprinting tools are installed
    CheckTools,
    /// Write metadata to an audio file
    WriteTags {
        /// Path to the audio file
        path: PathBuf,
        /// Track title
        #[arg(long)]
        title: Option<String>,
        /// Artist name
        #[arg(long)]
        artist: Option<String>,
        /// Album name
        #[arg(long)]
        album: Option<String>,
        /// Track number
        #[arg(long)]
        track: Option<u32>,
        /// Release year
        #[arg(long)]
        year: Option<i32>,
        /// Only fill empty tags
        #[arg(long)]
        fill_only: bool,
        /// Preview changes without writing
        #[arg(long)]
        preview: bool,
    },
    /// Batch enrich multiple audio files
    Enrich {
        /// Path to file or directory to enrich
        path: PathBuf,
        /// AcoustID API key (or set ACOUSTID_API_KEY env var)
        #[arg(short, long, env = "ACOUSTID_API_KEY")]
        api_key: Option<String>,
        /// Write identified metadata to files
        #[arg(long)]
        write: bool,
        /// Only fill empty tags when writing
        #[arg(long)]
        fill_only: bool,
        /// Recursive directory scan
        #[arg(short, long)]
        recursive: bool,
        /// Minimum confidence threshold (0.0-1.0)
        #[arg(long, default_value = "0.5")]
        min_confidence: f32,
        /// Dry run - show what would be done without making changes
        #[arg(long)]
        dry_run: bool,
        /// Database path for tracking file health (enables health tracking)
        #[arg(long, env = "MUSIC_MINDER_DB")]
        db: Option<PathBuf>,
    },
    /// Check file health status
    Check {
        /// Path to file or directory to check
        path: Option<PathBuf>,
        /// Database path
        #[arg(long, env = "MUSIC_MINDER_DB", default_value = "music_minder.db")]
        db: PathBuf,
        /// Show only files with errors
        #[arg(long)]
        errors_only: bool,
        /// Show detailed information
        #[arg(short, long)]
        verbose: bool,
    },
    /// Run system diagnostics for audio readiness
    Diagnose {
        /// Output format: text, json
        #[arg(long, default_value = "text")]
        format: String,
        /// Run quick check (skip slow measurements)
        #[arg(long)]
        quick: bool,
        /// Report evidence availability and resilience, without timed benchmarks or capture
        #[arg(long)]
        resilience: bool,
        /// Include manual Windows WPR/WPA guidance; never starts a recording
        #[arg(long, requires = "resilience")]
        deep_windows: bool,
    },
    /// Assess metadata quality for library tracks
    Quality {
        /// Database path
        #[arg(long, env = "MUSIC_MINDER_DB", default_value = "music_minder.db")]
        db: PathBuf,
        /// Show detailed output for each track
        #[arg(short, long)]
        verbose: bool,
    },
    /// Watch a directory for file changes (for debugging/testing)
    Watch {
        /// Path to the directory to watch
        path: PathBuf,
        /// Show verbose output including all file events
        #[arg(short, long)]
        verbose: bool,
        /// Database path for incremental scan comparison
        #[arg(long, env = "MUSIC_MINDER_DB")]
        db: Option<PathBuf>,
        /// Run an initial incremental scan before watching
        #[arg(long)]
        scan_first: bool,
    },
    /// Validate library files for corruption and incomplete metadata
    Validate {
        /// Path to file or directory to validate
        path: Option<PathBuf>,
        /// Database path
        #[arg(long, env = "MUSIC_MINDER_DB", default_value = "music_minder.db")]
        db: PathBuf,
        /// Verify tags are readable
        #[arg(long)]
        check_tags: bool,
        /// Verify audio is decodable
        #[arg(long)]
        check_audio: bool,
        /// Verify fpcalc can process file
        #[arg(long)]
        check_fingerprint: bool,
        /// Show only files with errors or warnings
        #[arg(long)]
        problems_only: bool,
        /// Parallel validation using multiple threads
        #[arg(long)]
        parallel: bool,
        /// Output format: text, json
        #[arg(long, default_value = "text")]
        format: String,
    },
}

/// Run the specified CLI command.
///
/// Returns `Ok(true)` if a command was run, `Ok(false)` if no command was specified
/// (meaning the GUI should launch).
pub fn run_command(cli: &Cli) -> anyhow::Result<bool> {
    let rt = Runtime::new()?;

    match &cli.command {
        Some(Commands::Play {
            path,
            output,
            dry_run,
            json,
            verbose,
        }) => {
            rt.block_on(play::run(path, *output, *dry_run, *json, *verbose))?;
            Ok(true)
        }
        Some(Commands::Cloud {
            client_id,
            session_only,
            json,
            verbose,
            command,
        }) => {
            let db_url = crate::config::database_url();
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cloud::run_command(
                &rt,
                pool,
                client_id.as_deref(),
                *session_only,
                *json,
                *verbose,
                command,
            )?;
            Ok(true)
        }
        Some(Commands::Scan { path }) => {
            let db_url = crate::config::database_url();
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_scan(&rt, path, pool)?;
            Ok(true)
        }
        Some(Commands::List) => {
            let db_url = crate::config::database_url();
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_list(&rt, pool)?;
            Ok(true)
        }
        Some(Commands::Organize {
            destination,
            pattern,
            dry_run,
        }) => {
            let db_url = crate::config::database_url();
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_organize(&rt, pool, destination, pattern, *dry_run)?;
            Ok(true)
        }
        Some(Commands::Identify {
            path,
            api_key,
            write,
            fill_only,
        }) => {
            cmd_identify(&rt, path, api_key.as_deref(), *write, *fill_only)?;
            Ok(true)
        }
        Some(Commands::CheckTools) => {
            cmd_check_tools()?;
            Ok(true)
        }
        Some(Commands::WriteTags {
            path,
            title,
            artist,
            album,
            track,
            year,
            fill_only,
            preview,
        }) => {
            cmd_write_tags(
                path,
                title.as_deref(),
                artist.as_deref(),
                album.as_deref(),
                *track,
                *year,
                *fill_only,
                *preview,
            )?;
            Ok(true)
        }
        Some(Commands::Enrich {
            path,
            api_key,
            write,
            fill_only,
            recursive,
            min_confidence,
            dry_run,
            db,
        }) => {
            let pool = if let Some(db_path) = db {
                let db_url = format!("sqlite:{}", db_path.display());
                Some(rt.block_on(crate::db::init_db(&db_url))?)
            } else {
                None
            };
            cmd_enrich(
                &rt,
                path,
                api_key.as_deref(),
                *write,
                *fill_only,
                *recursive,
                *min_confidence,
                *dry_run,
                pool,
            )?;
            Ok(true)
        }
        Some(Commands::Check {
            path,
            db,
            errors_only,
            verbose,
        }) => {
            let db_url = format!("sqlite:{}", db.display());
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_check_with_options(&rt, pool, path.as_ref(), *errors_only, *verbose)?;
            Ok(true)
        }
        Some(Commands::Diagnose {
            format,
            quick,
            resilience,
            deep_windows,
        }) => {
            if *resilience {
                cmd_diagnose_resilience(format, *deep_windows)?;
            } else {
                cmd_diagnose_with_options(format, *quick)?;
            }
            Ok(true)
        }
        Some(Commands::Quality { db, verbose }) => {
            let db_url = format!("sqlite:{}", db.display());
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_quality(&rt, pool, *verbose)?;
            Ok(true)
        }
        Some(Commands::Watch {
            path,
            verbose,
            db,
            scan_first,
        }) => {
            let pool = if let Some(db_path) = db {
                let db_url = format!("sqlite:{}", db_path.display());
                Some(rt.block_on(crate::db::init_db(&db_url))?)
            } else {
                None
            };
            cmd_watch(&rt, path, *verbose, pool, *scan_first)?;
            Ok(true)
        }
        Some(Commands::Validate {
            path,
            db,
            check_tags,
            check_audio,
            check_fingerprint,
            problems_only,
            parallel,
            format,
        }) => {
            let db_url = format!("sqlite:{}", db.display());
            let pool = rt.block_on(crate::db::init_db(&db_url))?;
            cmd_validate(
                &rt,
                pool,
                path.as_ref(),
                *check_tags,
                *check_audio,
                *check_fingerprint,
                *problems_only,
                *parallel,
                format,
            )?;
            Ok(true)
        }
        None => Ok(false),
    }
}

// ============================================================================
// Shared helper functions
// ============================================================================

/// Print installation instructions for fpcalc
pub(crate) fn print_fpcalc_install_instructions() {
    eprintln!("Error: fpcalc not found.");
    eprintln!("Install Chromaprint:");
    eprintln!("  Windows: winget install AcoustID.Chromaprint");
    eprintln!("  macOS:   brew install chromaprint");
    eprintln!("  Linux:   apt install libchromaprint-tools");
}

/// Collect audio files from a path (file or directory)
pub(crate) fn collect_audio_files(path: &PathBuf, recursive: bool) -> anyhow::Result<Vec<PathBuf>> {
    use anyhow::Context;

    let metadata =
        std::fs::metadata(path).with_context(|| format!("Failed to inspect {}", path.display()))?;
    if metadata.is_dir() {
        if recursive {
            walkdir::WalkDir::new(path)
                .into_iter()
                .map(|entry| {
                    let entry =
                        entry.with_context(|| format!("Failed to enumerate {}", path.display()))?;
                    Ok((entry.file_type().is_file() && is_audio_file(entry.path()))
                        .then(|| entry.path().to_path_buf()))
                })
                .filter_map(|result: anyhow::Result<Option<PathBuf>>| result.transpose())
                .collect()
        } else {
            std::fs::read_dir(path)
                .with_context(|| format!("Failed to read directory {}", path.display()))?
                .map(|entry| {
                    let entry =
                        entry.with_context(|| format!("Failed to enumerate {}", path.display()))?;
                    let file_type = entry
                        .file_type()
                        .with_context(|| format!("Failed to inspect {}", entry.path().display()))?;
                    Ok((file_type.is_file() && is_audio_file(&entry.path())).then(|| entry.path()))
                })
                .filter_map(|result: anyhow::Result<Option<PathBuf>>| result.transpose())
                .collect()
        }
    } else {
        Ok(vec![path.clone()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resilience_cli_is_opt_in_and_deep_guidance_requires_it() {
        let cli = Cli::try_parse_from([
            "music-minder",
            "diagnose",
            "--resilience",
            "--deep-windows",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Diagnose {
                resilience: true,
                deep_windows: true,
                quick: false,
                format,
            }) if format == "json"
        ));
        assert!(Cli::try_parse_from(["music-minder", "diagnose", "--deep-windows"]).is_err());
        let cli = Cli::try_parse_from(["music-minder", "diagnose", "--quick"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Diagnose {
                resilience: false,
                deep_windows: false,
                quick: true,
                ..
            })
        ));
    }

    #[test]
    fn collection_respects_recursion_and_filters_non_audio_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let nested = root.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let direct = root.join("song.mp3");
        let child = nested.join("song.flac");
        for path in [&direct, &child, &root.join("notes.txt")] {
            std::fs::write(path, []).unwrap();
        }
        assert_eq!(
            collect_audio_files(&root, false).unwrap(),
            vec![direct.clone()]
        );
        let mut files = collect_audio_files(&root, true).unwrap();
        files.sort();
        let mut expected = vec![direct.clone(), child];
        expected.sort();
        assert_eq!(files, expected);
        assert_eq!(collect_audio_files(&direct, false).unwrap(), vec![direct]);
    }

    #[test]
    fn collection_returns_contextual_errors_instead_of_partial_success() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        for recursive in [false, true] {
            let error = collect_audio_files(&missing, recursive).unwrap_err();
            assert!(error.to_string().contains(&missing.display().to_string()));
        }
    }
}
