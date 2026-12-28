# OneDrive library integration

Music Minder's OneDrive integration is read-only. It keeps remote items in the
additive cloud catalog, separate from local tracks and filesystem paths. It does
not move, delete, or upload files, and it does not write tags to OneDrive.

## Personal OneDrive: user sign-in

A listener only needs a personal Microsoft account with OneDrive. In a
publisher-configured build, open **Settings → OneDrive**, choose **Sign in with
Microsoft**, approve Music Minder's read-only file access, then select music
folders and sync. No enterprise account, Entra tenant or app registration is
required from the listener.

**Current development-build limitation:** Music Minder does not bundle its own
registered Microsoft application client ID. Without publisher/developer
configuration, Sign in is unavailable even for a valid personal OneDrive account.
This is missing application setup, not an enterprise-only authentication flow.
The integration uses Microsoft's `consumers` authority for personal accounts.
Browser sign-in cancellation and its deadline cover both the loopback callback
and the token exchange; a stalled exchange must not install late credentials.
Device-code cancellation also covers the initial challenge request. Cancelled
flows do not persist credentials while waiting for the token-state lock.

## App registration: publisher/developer only

The application owner registers Music Minder once and supplies its public client
ID with the application. Individual listeners should not have to register apps.
Microsoft's registration guide currently requires an Azure account/subscription,
access to an Entra directory and the appropriate developer role. That is
publisher infrastructure, separate from the personal account used to listen;
having a personal OneDrive subscription alone does not provide those privileges.

1. Register a public-client application in Microsoft Entra that accepts
   **Personal accounts only**. Do not select an enterprise-only audience.
2. Copy the application (client) ID. Music Minder never uses a client secret.
3. Under **Authentication**, add the **Mobile and desktop applications**
   platform and register the exact redirect URI `http://localhost`. Enable
   **Allow public client flows** if prompted. Music Minder's browser PKCE
   helper listens on loopback at an OS-assigned temporary port and sends a
   redirect such as `http://localhost:49152`; Microsoft documents registering
   `http://localhost` for system-browser desktop apps. Do not register a
   fixed port or use a web redirect URI.
4. Grant the delegated `Files.Read` permission. The integration requests
   `Files.Read offline_access`; it does not request write permissions.
5. For this development build, use the developer override in **Settings →
   OneDrive**, or configure the application before launch:

   ```powershell
   $env:MUSIC_MINDER_ONEDRIVE_CLIENT_ID = "your-public-client-id"
   ```

   Alternatively, pass `--client-id` to a cloud command. The ID identifies
   Music Minder, not the listener's account, and is not a secret. Supply this
   configuration when distributing the application rather than asking each
   listener to set up a tenant or registration.

On Windows, GUI tokens are persisted using current-user DPAPI in the
application local-data directory. If protected storage fails, there is no
plaintext fallback. Other platforms do not have a persistent protected-token
backend; enable **Session only** in the GUI to keep tokens in memory for the
current app session. For the CLI, explicitly pass `--session-only`; this does
not preserve a login between CLI invocations and is not suitable for
multi-command use. A storage error is not evidence that the account is signed
in or that sync succeeded.

## CLI workflow

```powershell
# Sign in; the device code is displayed as interactive text on stderr
music-minder cloud login

# Browse the drive root, then inspect the chosen folder's children
music-minder cloud folders
music-minder cloud folders --parent FOLDER_ID

# Select only folders that belong in the cloud library
music-minder cloud select add FOLDER_ID
music-minder cloud select list

# Preview local sync state without a Graph request or catalog changes
music-minder cloud sync --dry-run

# Sync the full Graph delta traversal into the additive catalog
music-minder cloud sync

# List only tracks inside selected folders and their current descendants
music-minder cloud list

# Local-only account/token-store status and credential removal
music-minder cloud status
music-minder cloud logout

# Remove a folder from the selected scope without deleting catalog records
music-minder cloud select remove FOLDER_ID
```

`--json` and `--verbose` are available on the `cloud` command group. Structured
output never includes the device sign-in code, access/refresh tokens, delta
cursors, or signed download URLs. The user code is deliberately printed only
as interactive text during `cloud login`. `--dry-run` on selection and logout
also avoids the corresponding write; sync dry-run is local-only and does not
estimate remote changes.

The existing top-level `music-minder list` continues to list local tracks.
`cloud play --output preserve-integer --volume 1` uses the same device-free
`music_minder::playback` plan as local `play`. It probes the existing decoder
on a worker before opening output, drops the probe's cache lease, and reopens
the immutable generation through the existing source factory. Probing may
fetch verified ranges and write the cache; offline mode requires those ranges
already cached. Ctrl-C interrupts the probe's pending source read before
waiting for its worker to finish; cancelled preparation never opens output.
Strict cloud dry-run refuses unverified metadata without touching credentials,
network, cache or devices; default dry-run retains local identity validation.
Unknown device support is reported as unknown, never as a successful fidelity
check. This is the existing integer output policy, not a new audio backend or
proof of shared Windows mixer/hardware fidelity.

## GUI output fidelity

**Settings → Audio → Output fidelity** now consumes the same shared API.
Select **Preserve integer**, deliberately set volume to **100%**, then use
**Reload current source**, stopped Play, or explicitly select a new track.
Preference selection never raises volume or modifies an active session.
Queue advancement retains the active mode; incompatible strict tracks fail
without fallback. Requested and successfully opened active policies are shown
separately; Playback Health shows actual software source/output observations.

The GUI supplies actual gain and its disabled DSP/explicit resampling/mapping
requirements. Strict local/cloud planning runs on a worker before output is
opened. Verified lossless integer 16/24/32-bit precision and exact source
rate/channels with supported device I32 output are mandatory. Explicit reload
or queue navigation can reopen a pinned remote factory, interrupting its old
reader; strict probing may fetch/cache ranges. Seek/pause/stop/source/account
changes cancel obsolete planning; stale completions cannot replace the current source.
Seeking a stopped remote source does not reopen it or restart playback.
Session recreation retains queue items, repeat, shuffle order and cursor.
Queue edits invalidate pending snapshots rather than losing the edits.

Default output performs no extra decoder probe. Native volume changes away
from unity are refused; choose **Device default** and reload first. With strict
output and no player yet, choose a playable source before queueing.
Software integer preservation is not exclusive WASAPI or hardware bit-perfect
proof; native visual, device and live-account verification remain separate.

`music-minder cloud list` is the separate remote-library query and returns typed
account/drive/item identities with presentation-only remote paths, never fake
local paths. Cloud sync stores folder ancestry so selection follows stable item
IDs across renames and moves. A deleted folder or a track moved outside the
selection no longer appears in the selected cloud listing; offline records
remain browseable. Failed or cancelled traversals do not advance the delta
cursor or imply deletions, and an expired cursor triggers a complete rebuild.
Cancellation while waiting for database access also preserves items and the
cursor. Once transactional commit starts, it completes atomically rather than
abandoning an uncertain commit.

The provider uses the shared browser PKCE and cloud query/service APIs. The
GUI opens the system browser, accepts personal-account sign-in, and allows
folder selection and sync; cancellation or failed auth/sync keeps the saved
catalog available offline. The progressive source
seam uses bounded 1 MiB range requests by default, with a 15-second request
deadline and two retries. Signed URLs are reused only in memory for up to five
minutes and refreshed on rejection; every fetched range still verifies the
immutable generation before publication. The cache root has a retained
cross-process exclusive lock, so a second GUI or CLI instance cannot recover
or overwrite an active owner's files. This validates software behavior only and
makes no claim about live-account availability, audio hardware, or playback quality.

## Deferred metadata writes: design only

Writing remains disabled until playback and live-service release gates pass.
The proposed flow is:

- Request separate incremental `Files.ReadWrite` consent, then preview and
  explicitly confirm each tag change. Folder selection is application policy,
  not folder-restricted OAuth permission. Cloud moves/deletes remain out of scope.
- Snapshot account/drive/item identity and the expected generation. Materialize
  that verified version in bounded, owned staging with a disk-space preflight;
  partial rotating cache coverage is not a complete editable file. Defer writes
  to an actively playing source rather than changing its pinned generation.
- Edit the staged copy only. Validate supported tag round-trips, unchanged
  codec-aware audio payload and stream properties before any upload; refuse
  formats whose audio-preservation checks are unavailable.
- Require verified final-commit version preconditions. Conflicts require a fresh
  preview, never a forced overwrite. Large-upload support stays gated until
  final-commit protection is documented and live-tested; session-creation checks
  alone are insufficient.
- Reconcile uncertain commit outcomes by stable identity/version before retrying.
  After confirmed success, refresh catalog metadata and invalidate old-generation
  factories/cache without silently dropping queued identities.
- Test consent, cancellation, conflict and interrupted-commit paths with mocks,
  then verify service behavior with an explicitly consented account. Keep
  read-only playback usable when write consent is absent or revoked.

Microsoft references:

- [Register an application](https://learn.microsoft.com/en-us/entra/identity-platform/quickstart-register-app) (publisher prerequisites and personal-account audience)
- [Microsoft Graph delegated access](https://learn.microsoft.com/en-us/graph/auth-v2-user) (application registration versus user sign-in/consent)
- [Configure desktop apps](https://learn.microsoft.com/en-us/entra/identity-platform/scenario-desktop-app-configuration) (system-browser redirect URI and public-client setup)
- [Authorization code flow](https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-auth-code-flow) (PKCE)
