# 🎵 Music Minder

**A love letter to Winamp** — the legendary audio player that defined a generation.

Music Minder is a fast, native music library manager built with Rust. Scan, organize, enrich metadata, and play your collection with a responsive interface. No Electron. Local-first music, with optional read-only OneDrive support.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.88+-orange.svg)](https://www.rust-lang.org/)

> *"It really whips the llama's ass"* — Winamp, 1997

## ✨ Features

- **🎧 Audio Playback** - Low-latency playback with real-time visualization (spectrum analyzer, waveform, VU meters). Queue management with shuffle and repeat.

- **📂 Smart Library Scanning** - Recursively scan directories for MP3, FLAC, OGG, WAV, and M4A files. Background scanning keeps your library fresh without interrupting playback.

- **☁️ Optional OneDrive Library** - Select personal-account music folders by stable IDs and browse them alongside local tracks. Progressive playback, seeking and a bounded rotating cache use the same player; cloud files and tags remain read-only.

- **🏷️ Metadata Enrichment** - Audio fingerprinting via AcoustID, MusicBrainz lookups, and automatic cover art from Cover Art Archive.

- **📁 File Organization** - Pattern-based organization (Artist/Album/Track) with preview, undo support, and batch operations.

- **🎛️ OS Integration** - Media key support (play/pause/next/prev), system overlay with track info, and Bluetooth/headphone button controls via Windows SMTC / Linux MPRIS / macOS MediaPlayer.

- **⚡ Native Performance** - Built with Rust for minimal memory usage and maximum speed. No Electron, no web views. Instant startup.

## 📸 Screenshots

### Coming soon

## 🚀 Installation

### Download

Download the latest release for your platform from the [Releases page](https://github.com/Hardcoreprawn/music-minder/releases).

### Build from Source

Requirements:

- Rust 1.88+ (workspace MSRV; Iced 0.14 requires 1.88)
- On Windows: Visual Studio Build Tools
- On Linux: `libasound2-dev libdbus-1-dev pkg-config`

```bash
git clone https://github.com/Hardcoreprawn/music-minder.git
cd music-minder
cargo build --release
```

The binary will be at `target/release/music-minder` (or `.exe` on Windows).

## 🎮 Usage

### GUI Mode (default)

```bash
music-minder
```

For OneDrive in a publisher-configured build, open **Settings → OneDrive**, sign
in with your personal Microsoft account, approve read-only access, select music
folders and sync. You do not need an enterprise account or your own Entra tenant.
This development build does not bundle a registered Music Minder client ID;
until the publisher provides one, browser sign-in is unavailable. The client-ID
override is developer configuration, not an ordinary user setup step.
Local playback needs no account. Windows uses current-user DPAPI for
credentials, or explicitly choose session-only storage. See
[OneDrive setup and limits](docs/ONEDRIVE.md).

Cloud rows can be played or queued from the Library. Choose **Local files only**
before organizer/enrichment operations; remote and mixed scopes are rejected.
The default cache retains up to 2 GiB of downloaded payload for 30 days using
LRU eviction. Partial cached files are not guaranteed playable offline.
Software/OS conversion can change samples; live-account, native visual and
audio-device fidelity verification remain separate.

For software integer preservation, open **Settings → Audio → Output fidelity**
and select **Preserve integer**. Set volume to **100% yourself**, then choose
**Reload current source** (or explicitly select a new track). Selecting a mode
does not change current playback or raise volume. Requested and active sessions
are displayed separately. Lossless integer 16/24/32-bit sources require device
I32 support at the exact source rate/channels, with no transforms; unsupported
requests fail without fallback. This does not prove hardware bit-perfect output.

### CLI Commands

```bash
# Scan a directory for music files
music-minder scan /path/to/music

# Identify a track using audio fingerprinting
music-minder identify track.mp3

# Enrich metadata for files in a directory
music-minder enrich /path/to/music --write

# Preview file organization without moving
music-minder organize --destination /path/to/organized --dry-run

# Show all error records with details (normal output previews up to 10 errors)
music-minder check --errors-only --verbose

# Skip timed measurements while retaining system/device capability checks
music-minder diagnose --quick
```

The CLI keeps device-code login (`music-minder cloud login`) and exposes
progressive playback through the same source/cache/player seam:

```powershell
music-minder cloud list --json
music-minder cloud play --account ACCOUNT_NAMESPACE --drive DRIVE_ID ITEM_ID --dry-run

# Deliberate existing integer-preserving output policy (no new backend)
music-minder play 'C:\Music\integer32.wav' --output preserve-integer --volume 1 --dry-run --json
music-minder cloud play --account ACCOUNT_NAMESPACE --drive DRIVE_ID ITEM_ID --output preserve-integer --volume 1
```

Remove `--dry-run` to play; `--seek 0.5` seeks after loading, and `--offline`
permits only verified cached ranges. `cloud list` returns remote identities;
the existing `list` command still lists local tracks.

Local `play` and `cloud play` share `--output device-default|preserve-integer`
and `--volume 0..1`, plus `--verbose`, `--json` and `--dry-run`. The default
keeps the existing player path without additional source probing. Strict mode
requires verified lossless integer 16/24/32-bit metadata, exact source
rate/channels, unity volume and no transformations; it requires CPAL I32 output
and refuses incompatible sources/devices without fallback. Float32 and a
32-bit container with lower valid precision are not full-width integer32.
Local strict dry-run probes decoder metadata but opens no audio device.
Cloud dry-run accesses neither auth nor cache and therefore refuses strict
requests whose source format cannot be verified; it never claims device support.
Actual cloud strict playback may fetch/cache metadata ranges before opening
audio, then reopens the same pinned content generation. JSON distinguishes
the requested plan from actual engine observations. Software preservation is
not Windows mixer, driver or hardware bit-perfect proof. GUI exposure remains
separate; the shared API is `music_minder::playback`.

`diagnose --quick` omits SIMD benchmarks and the timed Windows CPU usage
sample; normal diagnostics still include them.
Enrichment and validation report missing/unreadable paths or directory
enumeration errors instead of panicking or silently processing a partial list.

### Library settings and database location

The GUI restores `[library]` settings from the OS config directory's
`music-minder/config.toml`. `last_scan_path` selects the rescan input, then the
first entry in `paths`, then the user's Music folder. The watcher uses all
configured `paths` (or the selected scan path if none are configured) and
honors `watch_for_changes = false`. Restoring these settings does not trigger
an initial scan.

For compatibility, the default database remains `music_minder.db` in the
working directory. No database is automatically moved or replaced. To share
one existing database between GUI and CLI launches from different directories,
set **`MUSIC_MINDER_DB` to its absolute file path**:

```powershell
$env:MUSIC_MINDER_DB = 'C:\Music\music_minder.db'
music-minder
music-minder list
```

Commands exposing `--db` use the same environment variable; an explicit
`--db` takes precedence. Setting the variable also enables database tracking
for `enrich` and `watch`. Point it at the existing database you want to keep
(with an existing parent directory); a different nonexistent file creates a
new library, not a migration.

**Keyboard:** Ctrl+F opens the Library pane and focuses search without clearing
the current query. Playback shortcuts such as Space only act on key events
not captured by a widget, so typing in text inputs does not toggle playback.

## 🛠️ Tech Stack

| Component | Technology |
|-----------|------------|
| Language | Rust 2024 Edition |
| GUI | [Iced](https://iced.rs/) 0.14 |
| Audio Decode | [Symphonia](https://github.com/pdeljanov/Symphonia) |
| Audio Output | [CPAL](https://github.com/RustAudio/cpal) (WASAPI/CoreAudio/ALSA) |
| Database | SQLite via [SQLx](https://github.com/launchbadge/sqlx) 0.8.6 |
| HTTP | [Reqwest](https://docs.rs/reqwest/) 0.13 with Rustls, without default features |
| Async Runtime | [Tokio](https://tokio.rs/) |
| Metadata | [Lofty](https://github.com/Serial-ATA/lofty-rs) |
| Media Controls | [Souvlaki](https://github.com/Sinono3/souvlaki) |

The Iced migration preserves the Winamp-inspired UI and keyboard behavior.
Reqwest explicitly enables JSON, gzip, form, query, and streaming support;
0.13 renames `rustls-tls` to `rustls` and gates form/query helpers separately.
SQLx 0.9 is deferred: its Rust 1.94 requirement exceeds the current MSRV.

## 📋 Roadmap

See [ROADMAP.md](docs/ROADMAP.md) for the full development roadmap.

### Vision: Winamp for the Modern Era

Music Minder captures that early-2000s magic — instant startup, tiny footprint, mesmerizing visualizations — while leveraging modern Rust for rock-solid performance.

### Current Phase: Library UX & Queue Management

- [x] Background file watching and incremental library updates
- [x] Library search/filter (instant as-you-type filtering)
- [x] Column sorting (click headers)
- [x] Queue management UI (view, reorder, remove, drag-drop)
- [x] Repeat/shuffle mode toggles
- [x] In-app keyboard shortcuts (Space, arrows, Ctrl+F)

**Upcoming:**

- Winamp-inspired UI polish (dark theme, LED displays, beveled panels)
- Equalizer with classic presets
- Gapless playback
- Playlist management
- Fullscreen visualizations

## 🤝 Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add some amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

## 📄 License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## � Code Signing Policy

Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/)

- **Committers / Reviewers / Approvers:** [@Hardcoreprawn](https://github.com/Hardcoreprawn)

**Privacy:** This program will not transfer any information to other networked systems unless specifically requested by the user (metadata enrichment via MusicBrainz/AcoustID APIs).

## �🙏 Acknowledgments

- [Symphonia](https://github.com/pdeljanov/Symphonia) for excellent audio decoding
- [Iced](https://iced.rs/) for the beautiful GUI framework
- [MusicBrainz](https://musicbrainz.org/) and [AcoustID](https://acoustid.org/) for metadata services
- [Cover Art Archive](https://coverartarchive.org/) for album artwork
