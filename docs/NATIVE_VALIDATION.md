# Manual native UI validation

`.github/workflows/native-ui-validation.yml` is an opt-in experiment, not a change
to existing CI or release gates. It uses standard public-repository GitHub-hosted
`ubuntu-latest`, `windows-latest`, and `macos-latest` runners: no premium runners,
scheduled runs, secrets, personal library, or OneDrive credentials.
Cargo uses one build job, with a 30-minute build limit, 15-minute limit per
focused test command, 65-minute native step limit, and 90-minute overall job
limit. Concurrency cancels older runs on the same branch.

After publishing the workflow on the default branch, select **Actions → Native UI
validation (manual) → Run workflow**, choosing the branch to validate. Alternatively:

```console
gh workflow run native-ui-validation.yml --ref YOUR_BRANCH
```

Do not dispatch until the desired code and workflow are published. Inspect all
three matrix jobs and download their `native-validation-*` artifacts.

## What actually runs

- `cargo build --locked -p music-minder --bin music-minder` produces the native
  debug executable from the checked-out source; no downloaded/stale binary.
- `cargo test --locked -p music-minder --lib -- ui:: diagnostics::` and
  `cargo test --locked -p symphonium --lib` run focused checks, not duplicate full CI.
- Python standard-library code creates three deterministic, one-second stereo
  PCM WAV files at 44.1, 48, and 96 kHz. The real CLI scans them into an isolated
  `MUSIC_MINDER_DB`; SQLite asserts the exact three fixture paths and generated
  RIFF INFO titles/artist, making the seeded library recognizable. The GUI then
  launches with **no arguments** against this database. The harness invokes no
  identify, enrichment, playback, or cloud commands and uses no external
  screenshot service.
- The harness isolates config/data/cache/home to its disposable state directory,
  removes inherited credential variables from app processes, disables library
  watching, and mutes playback. Fixtures contain no MusicBrainz/cover lookup IDs.
- Linux uses D-Bus, Xvfb, software OpenGL/Mesa, app-PID window discovery, and
  ImageMagick window capture. AT-SPI is probed through the distribution Python.
  Windows uses Win32 window bounds, foreground-only capture, and .NET UIA.
  macOS uses CoreGraphics window discovery, native `screencapture`, and AX.
- Keyboard checks send only Tab, after foreground/focus verification, and assert
  distinct app-owned accessibility focus nodes. No guessed coordinates or
  screenshot comparison is used.

## Read results honestly

The active Windows power plan is informational, including Balanced, Power saver
and manufacturer-specific plans. Its name alone is not evidence of playback
failure, nor does High Performance guarantee glitch-free audio. Leave a working
configuration alone; investigate observed issues in Playback Health before
considering power-mode changes.

Each artifact contains sanitized command/app logs, `report.json`, `junit.xml`,
and `summary.md`; window screenshots and accessibility/focus trees are included
**only when actually captured**. The Actions summary lists every check:

- **passed**: the stated bounded assertion was observed.
- **failed**: a build/test/scan failed, the app exited, or an available assertion
  failed (for example accessible controls exist but Tab does not change focus).
- **unsupported**: the desktop, permission, capture tool, or accessibility
  provider is unavailable, or a prerequisite prevented execution.

Overall failure takes precedence; otherwise any unsupported check means
**UNSUPPORTED**, not successful validation. The harness exits nonzero for either
failed or unsupported validation, deliberately leaving an incomplete matrix job
red. Artifact upload and summary generation run even after failure. Runner
cancellation/time limits can interrupt cleanup/upload; inspect Actions logs too.

Iced's native renderer may not publish actionable UIA/AX/AT-SPI content. A shell window in a
tree does not pass accessibility. Hosted macOS permission restrictions and
Windows desktop availability are probed, not bypassed. Screenshots alone cannot
prove that fixture rows rendered correctly or that accessibility works; review
them alongside the verified database and tree evidence.

Hosted runners **do not certify** real audio hardware, bit-perfect output,
shared/exclusive device behavior, DPC immunity, or screen-reader usability.
Local hardware/listening, keyboard and screen-reader sessions, plus separately
registered live OneDrive tests, remain necessary. This workflow is not a
performance benchmark or strict-clippy exception.

## Harness development

From the repository root, using Python 3.10 or newer:

```console
python -m unittest discover -s scripts/native-validation -p "test_*.py" -v
python scripts/native-validation/run.py
```

The second command requires the native Rust toolchain and OS dependencies; on
Linux wrap it with `dbus-run-session -- xvfb-run -a`. State and artifacts default
to `scripts/native-validation/.local/` (gitignored). Set `NATIVE_STATE` and
`NATIVE_REPORT` to dedicated paths to override. The workflow uses runner-temp
directories. Do not run the full GUI harness against a personal account/profile.
Windows profile isolation requires the dedicated hosted runner (see harness);
platform-independent unit tests do not require a desktop. macOS/Windows evidence
is unverified until their manual hosted jobs execute.

Unit tests use automatically cleaned system temporary directories and can run
against a read-only checkout.

Linux native startup also needs `libxkbcommon-x11-0` at runtime; having only
`libxkbcommon-dev` can compile successfully but panic before a window appears.
The workflow's dependency step includes this library and the desktop probes.

Windows `dirs` resolves Known Folders rather than trusting `APPDATA`. On the
dedicated Actions runner only, the harness temporarily redirects roaming/local
Known Folders to disposable state and restores them in `finally`. A local Windows
full-harness run therefore reports unsupported instead of touching your profile.
