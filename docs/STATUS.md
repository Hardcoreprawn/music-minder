# Project Status Summary

## Current Workspace: v0.1.12

### Validation checkpoint: 2026-12-28

#### PR #48 review follow-up

- Addressed twenty-one review comments: metadata-only cache hole
  planning, bounded Graph range downloads, real-schema native fixture checks,
  strict queue boundaries and stopped toggles, seek/volume preparation
  invalidation, cancellable initial device authorization and token installation,
  OS-temporary fixtures, and local details independent of cloud selection.
  The latest six fixes add cross-process cache ownership, bounded 1 MiB ranges
  with in-memory signed URL reuse, stopped remote seek protection, Ctrl-C
  interruption of strict CLI probes, pause preparation invalidation, and
  cancellation-aware catalog rollback before commit.
- The final two UI findings use the displayed library order for local
  enrichment, remove the obsolete independently sorted index, and constrain
  toast/detail overlays to the main content above the activity/player rows.
  Ten focused cloud-state, library ordering/filtering and toast tests passed.
  This preserves access to transport controls as the footer wraps; native
  narrow-window visual verification remains outstanding.
- Configuration changes now use a shared worker API that holds a cross-process
  lock across strict reload, mutation and atomic save. Output, OneDrive and API
  key changes preserve one another; malformed files are not overwritten.
  Twenty focused configuration/cloud/output tests passed, including concurrent
  saves and malformed-file preservation.
- Native Rust 1.88 selected workspace library tests passed: **436 passed,
  0 failed, 2 ignored, 3 device probes filtered**. Strict workspace all-target
  Clippy, formatting and the native executable build passed.
- Strict workspace all-target Clippy also passed with Rust 1.101, matching
  hosted CI's compiler. Older MSRV validation alone did not cover its newer
  Clippy rules; the additional fixes preserve behavior and Rust 1.88 support.
- All twelve Python harness tests passed with an owned portable Python 3.12.10
  interpreter; no global interpreter or shared service was changed.
- Hosted Linux tests and lint passed on PR head `879d1ba`; follow-up hosted CI is
  tracked on the PR and is not inferred from local checks. Native visual,
  real-account and hardware release prerequisites remain outstanding.

#### Final PR preparation

- Native Windows Rust 1.88:
  `cargo +1.88.0 check --locked --workspace --all-targets`,
  `cargo +1.88.0 clippy --locked --keep-going --workspace --all-targets -- -D warnings`
  and `cargo +1.88.0 fmt --all -- --check` passed.
- `cargo +1.88.0 test --locked --workspace --lib -- --test-threads=2 --skip test_enumerate_audio_devices --skip test_device_trait_methods --skip test_output_callback_info_exists`
  passed: **414 tests, 0 failed, 2 ignored, 3 device probes filtered**.
  The first run exposed a Windows file-lock race in catalog-test cleanup;
  the fixture now uses an OS-managed temporary directory instead of a
  checkout-local database and immediate manual file deletion.
- Power plans, including manufacturer-specific plans, are now informational;
  plan names alone neither establish playback failure nor guarantee continuity.
  Two focused power-plan regressions, strict Clippy, formatting and the native
  executable rebuild passed.
- Python harness tests could not be rerun on this Windows host because Python
  is unavailable. The earlier 11-test harness result is not a new final run.
- These are software checks, not live-account, native visual/accessibility or
  hardware-fidelity verification. The manual OS-matrix workflow was not dispatched.

#### Native UI feedback: layout and artwork fixes

- Replaced the fixed 72-pixel now-playing footer with content-sized layout,
  bounded metadata width and wrapping control groups.
- Artwork views now share a persistent image handle rather than creating new
  Iced cache identities every render. Only pending same-track requests are
  deduplicated; explicit refresh retains displayed artwork while loading and
  replaces its handle when bytes change. Failed refreshes remain retryable.
- Native Rust 1.88 affected all-target check, the initial 15-test feedback batch,
  four final artwork-transition tests, strict all-target Clippy, formatting and
  the updated Windows executable build passed. The feedback batch also covered
  the corrected OneDrive error guidance.
- No app was stopped or restarted. New-layout visual confirmation and dynamic
  thumbnail verification still require checking the updated running build;
  software tests alone do not establish that native result.

#### Personal OneDrive release prerequisite

The authentication backend targets personal Microsoft accounts, not enterprise
sign-in. However, this development build does not bundle a registered Music
Minder client ID. Its publisher must configure that application identity before
ordinary users can sign in and consent; listeners must not be instructed to
create an Entra tenant or register an app. The software tests below do not prove
a ready-to-use consumer login or live Microsoft service access.

#### Final GUI integer-fidelity consumer: complete and software-validated

The final bounded modernization/OneDrive/software-fidelity code task is complete.
**Settings → Audio → Output fidelity** persists Device default / Preserve integer.
Selection does not modify active playback or raise gain: set volume to 100%
deliberately and use **Reload current source**, stopped Play or a new track
selection. Requested and active sessions are displayed separately. Queue
advancement retains the active mode; session format changes preserve all queue
items, shuffle order, repeat and cursor. Queue edits, stop/seek and source/account
changes invalidate obsolete planning. Strict local/cloud planning uses the
shared CLI/core API on a worker before opening output; default output does not
add a source probe. Unsupported formats/devices and non-unity native gain are
refused without fallback. Strict remote probes may fetch/cache ranges.

Final native Windows Rust 1.88 results, using the isolated Rust homes and
`target\native-windows-msrv-1.88.0`, with one validator and six Cargo workers:

| Exact command | Result |
| --- | --- |
| `cargo +1.88.0 check --locked -p music-minder --all-targets` | Passed |
| `cargo +1.88.0 test --locked -p music-minder --lib gui_output -- --test-threads=2` | 5 passed |
| `cargo +1.88.0 test --locked -p music-minder --lib playback -- --test-threads=2` | 30 passed |
| `cargo +1.88.0 test --locked -p music-minder --lib ui::cloud::tests -- --test-threads=2` | 7 passed |
| `cargo +1.88.0 test --locked -p music-minder --lib config::tests -- --test-threads=2` | 4 passed |
| `cargo +1.88.0 test --locked -p symphonium --lib fidelity -- --test-threads=2` | 4 passed |
| `cargo +1.88.0 test --locked -p symphonium --lib remote_seek_stop_and_replacement_cancel_source_and_reject_stale_start -- --test-threads=2` | 1 passed |
| `cargo +1.88.0 clippy --locked --keep-going -p music-minder --all-targets -- -D warnings` | Passed |
| `cargo +1.88.0 fmt --all` | Passed |
| `cargo +1.88.0 fmt --all -- --check` | Passed |
| `cargo +1.88.0 build --locked -p music-minder --bin music-minder` | Passed; updated usable native binary |
| `target\native-windows-msrv-1.88.0\debug\music-minder.exe --help` | Passed |
| `target\native-windows-msrv-1.88.0\debug\music-minder.exe play --help` | Passed |
| `target\native-windows-msrv-1.88.0\debug\music-minder.exe cloud play --help` | Passed |

The 51 selected tests are mock/pure/software regressions, not GUI/device proof.
Initial compile/type and Clippy findings introduced during this task were fixed;
the final commands above passed. No GUI, browser, real account, audio device or
profile actions were run. Native visual/accessibility, live-service/account,
audio-device/driver fidelity and remaining OS-matrix gates remain unverified.
No hardware bit-perfect claim, commits, pushes, shared-service disruption or new
backend work. The existing dirty worktree was preserved; bounded validator
processes exited and no new background helper/service was left running.

#### OneDrive GUI integration: implemented and software-validated

- Windows-first personal-account browser PKCE, public client-ID setup, explicit
  DPAPI/session-only storage, stable folder selection, sync and saved-catalog browsing.
- Cloud music appears alongside local tracks in the virtualized library with
  typed identities, shared search/sort/selection and read-only operation guards.
- GUI play/queue and CLI `cloud play` share the progressive cache/player path.
  Remote seek cancels a pending read before reopening; stale account/source
  completions cannot start a superseded source. Local playback remains supported.
- Cache defaults: 2 GiB downloaded payload, 30-day retention and LRU eviction.
  Partial cached coverage is not a complete offline download.

Latest native Windows Rust 1.88 gates (all passed):

```text
cargo +1.88.0 check --locked -p music-minder -p symphonium --all-targets
cargo +1.88.0 clippy --locked --keep-going -p music-minder -p symphonium --all-targets -- -D warnings
cargo +1.88.0 fmt --all
cargo +1.88.0 fmt --all -- --check
cargo +1.88.0 build --locked -p music-minder --bin music-minder
target\native-windows-msrv-1.88.0\debug\music-minder.exe --help
target\native-windows-msrv-1.88.0\debug\music-minder.exe cloud play --help
```

Focused account/library/source regression gates passed before the final build;
the broader workspace suites below were not rerun for this integration.
Post-cancellation-fix selectors (all passed):

```text
cargo +1.88.0 test --locked -p music-minder --lib factory_cancel_interrupts_pending_read_without_publishing_and_can_reopen -- --nocapture
cargo +1.88.0 test --locked -p symphonium --lib remote_seek_stop_and_replacement_cancel_source_and_reject_stale_start
cargo +1.88.0 test --locked -p symphonium --lib remote_source_load_and_seek_use_decoder_without_a_filesystem_path
cargo +1.88.0 test --locked -p music-minder --lib cloud_source_reopens_from_cached_ranges_and_advances_as_pathless_queue_item
cargo +1.88.0 test --locked -p symphonium --lib player::queue::tests
cargo +1.88.0 test --locked -p symphonium --lib precision_request_selects_i32_only_and_never_resamples_or_maps_channels
cargo +1.88.0 test --locked -p symphonium --lib native_gain_is_refused_before_device_access
```

The pending-read test measured cancellation at **468.4 µs**, asserting **<1 s**
against a **15 s** read deadline; it also checks unchanged output, no cached
publication and successful reopening. The local queue selector passed 18 tests.
These are mocked/no-device software results, not native hardware fidelity proof.
The updated binary is `target\native-windows-msrv-1.88.0\debug\music-minder.exe`.
Native visual/accessibility, live Microsoft account/service, macOS and audio-device
verification remain outstanding; hardware bit-perfect playback is not claimed.

#### Earlier dependency-upgrade baseline

**Linux: 405 tests passed, 0 failed, 2 ignored** | **Strict all-target Clippy passed** | **6-crate Cargo workspace**

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --workspace --all-targets --keep-going --locked -- -D warnings`: passed.
- `cargo test --workspace --lib --bins --tests --locked -- --test-threads=2`: passed across 10 suites; benchmark executables were not run.
- `cargo test -p music-minder --lib --locked cloud::playback:: -- --test-threads=2`: all 17 progressive playback tests passed.
- `cargo +1.88.0 check --workspace --all-targets --locked`: passed on Linux, verifying the declared MSRV for this platform.
- Native Windows with Rust 1.88: locked all-target workspace check, formatting, and main binary build passed; `music-minder.exe --help` exited successfully with usage and command output verified.
- Native Windows software regressions: 17 OneDrive, 97 audio-engine, and 49 app-cloud tests passed; three device-probing tests were explicitly filtered out.

This is a post-upgrade software checkpoint for Iced 0.14 and Reqwest 0.13.
OneDrive authentication, catalog/indexing, cache rotation, and progressive playback
had mocked/software coverage at that baseline; GUI integration is now covered above.
macOS validation, visual/accessibility checks, audio-device fidelity, and live
OneDrive still need separate verification.

## Historical Milestone Notes

The sections below retain earlier development notes. Their performance figures
and older module layouts are not fresh measurements of the current workspace.

### Latest Achievements

**Phase B.3: Audio Pipeline Optimization ✅**

- SIMD benchmarking: Manual AVX2 is 1.7-2.9x faster than compiler
- Validated Rubato (FFT resampler) uses SIMD (already optimal)
- Validated RealFFT (visualization) uses SIMD (already optimal)
- Comprehensive documentation in `AUDIO_SIMD_VALIDATION.md`
- **Conclusion:** Audio pipeline optimally implemented

**Phase C.1: Batch Enrichment Improvements ✅**

✅ **Parallel Processing**

- 4x concurrent fingerprinting for local operations
- Intelligent rate limiting (1.1s delay for MusicBrainz compliance)
- 2-3x faster batch enrichment for typical albums

✅ **Progress Tracking**

- Real-time progress indicators during batch processing
- Timing statistics (total time, average per file)
- Throughput metrics for transparency

### Recent Achievements

**(Phase B.7: Enrichment Robustness)**

- Data safety improvements with backup/restore mechanism
- Enhanced error handling for fingerprinting
- Network resilience with retry logic

**(Phase B.6.3: Dependency Tracking)**

- Automated cargo-outdated checks in CI
- Quarterly dependency health review process

**(Phase B.1-B.2: Performance Optimization)**

✅ **Startup Performance**

- 17ms to interactive (14.5ms initial load + 2-3ms overhead)
- Database-level sorting eliminates in-memory sort
- Incremental loading (200 tracks initially, rest in background)
- Lazy player initialization (defer to first play)

✅ **Scanning Performance**

- 10x throughput improvement: 60→650 files/sec
- 25x faster DB writes: 16ms→0.64ms per file
- Transaction batching (100 files per commit)
- In-memory artist/album caching

## Completed Features ✅

### Phase 1: Foundation

- ✅ Cargo project with Rust 2024 edition
- ✅ Dependencies: Iced 0.14 (UI), Reqwest 0.13 (Rustls HTTP), Tokio (async), SQLx 0.8.6 (SQLite), Lofty (metadata), Clap (CLI). Declared workspace MSRV: Rust 1.88 (Linux all-target check passed; native OS matrix pending); SQLx 0.9 deferred because it requires Rust 1.94.
- ✅ Database schema (Artists, Albums, Tracks)
- ✅ Automatic migrations on startup
- ✅ Optimized build configuration (LTO, reduced features)

### Phase 2: Scanning & Library

- ✅ **Scanner Module** (`src/scanner/mod.rs`)
  - Recursively scans directories for audio files
  - Supports: MP3, FLAC, OGG, WAV, M4A
  - Async streaming architecture
  - Unit tested with tempfiles
  
- ✅ **Metadata Reader** (`src/metadata/mod.rs`)
  - Uses `lofty` crate for tag reading
  - Extracts: Artist, Album, Title, Duration, Track Number
  - Handles missing tags gracefully with defaults
  - Unit tested for error cases

- ✅ **Database Layer** (`src/db/mod.rs`, `src/model/mod.rs`)
  - `get_or_create_artist` - Upsert logic for artists
  - `get_or_create_album` - Upsert logic for albums
  - `insert_track` - Upsert with `ON CONFLICT`
  - `get_all_tracks` - Fetch complete library
  - `batch_update_track_paths` - Batch path updates in single transaction
  - Comprehensive test coverage (6 tests)
  
- ✅ **CLI Interface** (`src/main.rs`)
  - `scan <path>` - Scan directory and add to DB
  - `list` - Show all tracks
  - `organize` - Organize files with pattern
  - No arguments - Launch GUI

### Phase 3: Organization

- ✅ **Organizer Module** (`src/organizer/mod.rs`)
  - Pattern-based file moving: `{Artist}/{Album}/{TrackNum} - {Title}.{ext}`
  - Filename sanitization (removes `/`, `\`, `:`, etc.)
  - Cross-device copy+delete fallback
  - Undo log with JSON persistence
  - Comprehensive test coverage (6 tests)
  
- ✅ **Organize CLI Command**
  - `organize -d <dest> [-p <pattern>] [--dry-run]`
  - Dry-run mode for safety
  - Database path updates after moving

- ✅ **Organize GUI**
  - Destination folder picker
  - Pattern input with live preview
  - Streaming preview generation (batched, parallel)
  - Virtualized preview list (handles 10k+ files)
  - Progress tracking during organization
  - Undo last operation button

## Architecture Highlights

### Modular Design

```text
src/
├── main.rs          # Entry point + CLI routing
├── model/           # Database entities
├── scanner/         # File system traversal
├── metadata/        # Tag extraction (lofty)
├── db/              # SQLx queries
├── library/         # High-level scan operation
├── organizer/       # File moving logic
└── ui/
    ├── mod.rs       # Core app struct & dispatch (94 lines)
    ├── views.rs     # All view rendering functions
    ├── update.rs    # Message handlers (scan/organize/undo)
    ├── messages.rs  # Message enum
    ├── state.rs     # State types + virtualization constants
    ├── streams.rs   # Async subscription streams
    └── platform.rs  # Platform utilities
```

### Testing Strategy

- **17 unit tests** across modules
- DB tests: init, artist, album, track, batch update, get_all
- Organizer tests: preview, sanitize, move, undo log, undo restore
- Integration tests via CLI commands

### Dev Container Compatibility

- Pure Rust backend works in container
- GUI requires X11 forwarding or native Windows/WSL execution
- CLI is fully functional for headless testing

## Usage Examples

### Scan a music folder

```bash
cargo run -- scan /path/to/music
```

### View library

```bash
cargo run -- list
```

### Organize files (dry-run first!)

```bash
cargo run -- organize --destination /organized --dry-run
cargo run -- organize --destination /organized
```

### Custom pattern

```bash
cargo run -- organize -d /music -p "{Album}/{TrackNum}. {Artist} - {Title}.{ext}"
```

### Identify a track (requires ACOUSTID_API_KEY env var)

```bash
# Set API key (get one at https://acoustid.org/new-application)
export ACOUSTID_API_KEY=your_key_here

# Identify a single file
cargo run -- identify /path/to/song.mp3

# Identify and write tags to file
cargo run -- identify /path/to/song.mp3 --write

# Only fill empty fields (don't overwrite existing)
cargo run -- identify /path/to/song.mp3 --write --fill-only
```

### Write tags manually

```bash
# Preview what would be written
cargo run -- write-tags /path/to/song.mp3 --title "Song" --artist "Artist" --preview

# Write tags
cargo run -- write-tags /path/to/song.mp3 --title "Song" --artist "Artist" --album "Album"

# Only fill empty fields
cargo run -- write-tags /path/to/song.mp3 --title "Song" --fill-only
```

## Phase A.5: Code Migration ✅ (Complete)

> **Status:** COMPLETE - All code successfully extracted into modular crates

- ✅ **symphonium** - Audio pipeline (decode, resample, CPAL output, FFT visualization, media controls)
- ✅ **soundstore** - Database layer (SQLx/SQLite, schema, TrackMetadata, quality scoring)
- ✅ **discographer** - File management (metadata reading, file organization, pattern-based moving)
- ✅ **musicographer** - Scanner & watcher (async directory traversal, file change monitoring)
- ✅ **music-minder** - Main application (GUI, CLI, enrichment service)

**Test Coverage:** 198 tests across 5 crates

- discographer: 7 tests
- music-minder: 102 tests (2 ignored)
- musicographer: 7 tests
- soundstore: 13 tests
- symphonium: 66 tests

**Crate Separation Achieved:**

- Metadata write functionality restored to soundstore
- IdentifiedTrack → FullMetadata trait conversion implemented
- All imports updated to use extracted crates
- Old module stubs (metadata/, organizer/, scanner/) removed
- Zero clippy warnings across entire workspace

## What's Next?

### Phase B: Performance Optimization (In Progress)

**Current:** Phase B.4 - Benchmarking Infrastructure ✅

#### B.4: Benchmarking Infrastructure ✅ (Complete)

- ✅ Added criterion 0.5 crate to workspace dependencies
- ✅ Created benchmark suites for:
  - **symphonium**: Audio pipeline time calculations (3 benchmarks)
  - **soundstore**: Database model creation (Artist, Album, Track) - 3 benchmarks
  - **discographer**: Metadata structure creation (1 benchmark)
- ✅ HTML report generation configured
- ✅ All benchmarks compile and build successfully
- ✅ Provides baseline for performance tracking

**Benchmarks Available:**

```bash
# Run all benchmarks
cargo bench

# Run specific crate benchmarks
cargo bench -p symphonium
cargo bench -p soundstore
cargo bench -p discographer

# Generate HTML reports
cargo bench -- --plotting-backend gnuplot
```

**Next Steps (Phase B.0-B.3):**

- [ ] Phase B.0: Enhanced test coverage (end-to-end CLI, error recovery)
- [ ] Phase B.1: Startup performance optimization (target: <100ms to GUI)
- [ ] Phase B.2: Scanning speed optimization (target: 1000+ files/sec)
- [ ] Phase B.3: Audio pipeline optimization (decode/playback/FFT)

### Phase 5: Integration (Current)

- [x] CLI `identify` command with smart matching
- [x] CLI `write-tags` command with preview mode
- [x] Metadata writing with `--write` and `--fill-only` flags
- [x] Code migration to workspace crates (Phase A.5)
- [ ] CLI `enrich` command for batch processing
- [ ] GUI enrichment improvements (cover art display, batch processing)

### Phase 4: Enrichment ✅ (Complete)

- ✅ AcoustID fingerprinting (via fpcalc)
- ✅ AcoustID API client with smart URL encoding (see API Quirks below)
- ✅ Smart matching algorithm (prefers correct album based on path/metadata)
- ✅ MusicBrainz API client with DTOs and contract tests  
- ✅ Cover Art Archive client
- ✅ Enrichment service with rate limiting
- ✅ 102+ tests in enrichment subsystem

### Backlog

- [ ] Dark mode theme
- [ ] Audio playback
- [ ] Playlist management
- [ ] Duplicate detection
- [ ] Bulk metadata editing

## Known Issues / Limitations

1. GUI requires Windows native or X11 forwarding in containers
2. Database paths not updated if files manually moved
3. No duplicate file detection

## API Quirks & Workarounds

### AcoustID Meta Parameter Encoding

**Problem**: The AcoustID API uses `+` as a separator in the `meta` parameter
(e.g., `meta=recordings+releasegroups`). Standard URL encoding converts `+` to `%2B`,
but the API does NOT recognize `%2B` as a separator. When encoded, the API returns
results without metadata fields.

**Solution**: Manually construct URLs with literal `+` characters instead of using
reqwest's `.query()` method which auto-encodes.

**Evidence**:

- `meta=recordings%2Breleasegroups` → Returns only `id` and `score`
- `meta=recordings+releasegroups` → Returns full recordings metadata

### AcoustID Duration Field

The API returns duration as a float (e.g., `353.0`) not an integer. Our DTOs use `f64`
to handle this correctly.

## Testing the App

### Run Tests

```bash
cargo test
```

### Quick Demo

```bash
# Create test files
mkdir -p test_music/unsorted
ffmpeg -f lavfi -i "sine=frequency=1000:duration=1" \
  -metadata title="Test Song" -metadata artist="Test Artist" \
  test_music/unsorted/test.mp3 -y

# Scan
cargo run -- scan test_music

# Organize (CLI)
cargo run -- organize -d organized_music --dry-run
cargo run -- organize -d organized_music

# Launch GUI
cargo run
```

## Performance Optimizations

- **Virtualized lists**: Only renders visible items (handles 10k+ tracks)
- **Parallel file checks**: Rayon for concurrent I/O
- **Batch DB operations**: Single transaction for multiple updates
- **SmallVec**: Stack allocation for small error lists
- **Optimized builds**: Thin LTO, reduced tokio/chrono features

## Smart Matching Algorithm

When identifying tracks, the AcoustID API often returns 100+ possible matches
(the same song appears on many albums, compilations, karaoke releases, etc.).
Our smart matching algorithm selects the best match using:

| Factor | Score Impact |
|--------|--------------|
| AcoustID confidence | Base score (0.0-1.0) |
| Album name in file path | +15% |
| Album matches embedded tags | +20% |
| Artist matches embedded tags | +10% |
| Compilation when path has "hits/greatest/best" | +10% |
| Karaoke release | -25% |
| Live (when path doesn't indicate live) | -10% |
| Remix (when path doesn't indicate remix) | -15% |
| Original studio album (no secondary types) | +5% |

This ensures that a file in `/Music/Queen/Greatest Hits I/` correctly identifies
as "Greatest Hits" rather than "Artist Karaoke Series: Queen".
