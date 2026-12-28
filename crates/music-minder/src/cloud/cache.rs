//! Bounded, generation-scoped disk storage for progressive downloads.
//!
//! All methods perform blocking filesystem work: call them on a producer/decoder
//! worker or with [`DiskCache::blocking`], never from an audio callback.
//! Immutable chunk files represent verified coverage, not sparse-file length.
//! An atomic, versioned manifest publishes chunks only after they are synced.
//! Interrupted/unpublished chunks are discarded on restart; committed chunks
//! are length- and SHA-256-checked before they are reported available.
//!
//! # Budget semantics
//!
//! [`CacheConfig::max_bytes`] is a **downloaded-payload budget**, including staged
//! admission, not an entire-cache disk-space limit. Committed and staged chunk
//! lengths together never exceed this budget. A logical remote file may be larger
//! because only its downloaded intervals consume the budget.
//!
//! Serialized metadata is independently bounded to 8 MiB per manifest, 4096
//! entries, and 4096 chunks per entry. Publication holds at most two manifests
//! (old committed + pending/new committed), so cache-written JSON occupies at
//! most 16 MiB, including an interrupted publication. Cleanup must succeed
//! before another publication; any I/O failure disables writes until recovery.
//! A rejected metadata update writes neither a manifest nor a new chunk.
//! Thus cache-written file *lengths* are bounded by `max_bytes + 16 MiB`.
//! Each chunk record contains a 64-byte hash, so the serialized limit also
//! bounds total committed chunk records to at most 131072 (a conservative bound
//! ignoring all other JSON). Only one chunk can be staged before cleanup or a
//! terminal storage failure: at most 131073 payload files and two manifests.
//! Filesystem allocation-unit slack, directory entries, journaling, and other
//! filesystem bookkeeping are **not accounted for**; this is not an allocated-
//! disk-space quota. A product presenting an entire-cache disk cap must reserve
//! filesystem overhead separately or use an external filesystem quota.
//!
//! A cache directory must be private. An OS-exclusive lock is retained for the
//! lifetime of all handles/leases; a second process is rejected before recovery.
//! Duplicate opens within a process are also rejected (clone the existing
//! handle). The empty lock file is never removed, avoiding lock-inode races.
//! External/malformed files are explicit recovery errors, not included in the
//! bound on files written by this cache.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHUNKS: usize = 4096;
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const LOCK_FILENAME: &str = "owner.lock";
static OPEN_ROOTS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Stable provider identity, deliberately unrelated to display names or URLs.
#[derive(Clone)]
pub struct CacheKey {
    id: String,
    generation: String,
}

impl CacheKey {
    /// Hash stable account/drive/item/content-generation IDs into safe filenames.
    /// Supply a content tag, not a metadata-only tag, token, or signed URL.
    pub fn new(
        account: &str,
        drive: &str,
        item: &str,
        content_generation: &str,
    ) -> Result<Self, CacheError> {
        if [account, drive, item, content_generation]
            .iter()
            .any(|id| id.is_empty() || id.len() > 4096)
        {
            return Err(CacheError::InvalidInput("empty or oversized identity"));
        }
        Ok(Self {
            id: digest(&serde_json::to_vec(&(
                account,
                drive,
                item,
                content_generation,
            ))?),
            generation: digest(content_generation.as_bytes()),
        })
    }

    /// Adapt the existing catalog identity without interpreting its display path.
    pub fn from_catalog(
        identity: &soundstore::catalog::OneDriveIdentity,
        content_generation: &str,
    ) -> Result<Self, CacheError> {
        Self::new(
            &identity.source.account_namespace,
            &identity.source.drive_id,
            &identity.item_id,
            content_generation,
        )
    }

    /// Safe, stable, opaque cache identifier; contains no provider credentials.
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Disk rotation policy: a 2-GiB payload budget and 30-day retention by default.
///
/// This is not a quota on total allocated disk space: up to 16 MiB of serialized
/// metadata plus unaccounted filesystem bookkeeping may exist outside the
/// payload budget. See the module's [budget semantics](self#budget-semantics).
#[derive(Debug, Clone)]
pub struct CacheConfig {
    /// Private local storage directory, not a remote display path.
    pub root: PathBuf,
    /// Maximum committed + staged downloaded payload bytes, even when every
    /// entry is pinned. Excludes JSON metadata and filesystem allocation slack;
    /// do not label this setting an entire-cache disk-space limit.
    pub max_bytes: u64,
    /// Idle retention and interval after which remote validation is required.
    pub max_age_seconds: u64,
}

impl CacheConfig {
    /// Construct the default payload/retention policy for a private directory.
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            max_bytes: 2 * 1024 * 1024 * 1024,
            max_age_seconds: 30 * 24 * 60 * 60,
        }
    }
}

/// Explicit failures; capacity exhaustion means stream without caching or retry.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// Filesystem operation failed.
    #[error("cache filesystem error: {0}")]
    Io(#[from] std::io::Error),
    /// Persisted metadata is not valid JSON.
    #[error("cache metadata error: {0}")]
    Json(#[from] serde_json::Error),
    /// Caller supplied an invalid size, identity, time, or range.
    #[error("invalid cache input: {0}")]
    InvalidInput(&'static str),
    /// Persisted bytes or metadata failed integrity validation.
    #[error("corrupt cache: {0}")]
    Corrupt(&'static str),
    /// Cache is owned by an existing handle or another application process.
    #[error("cache directory is already open")]
    AlreadyOpen,
    /// Pinned/current entries leave insufficient space; no cap overrun occurs.
    #[error("cache full: need {requested} bytes, only {available} eligible bytes available")]
    Capacity {
        /// Requested additional bytes.
        requested: u64,
        /// Capacity available after all eligible eviction.
        available: u64,
    },
    /// Entry was never admitted or was evicted.
    #[error("cache entry not found")]
    NotFound,
    /// Requested byte starts in a hole in downloaded coverage.
    #[error("requested bytes have not been downloaded")]
    MissingRange,
    /// Downloads must not overwrite already published coverage.
    #[error("download overlaps verified coverage")]
    Overlap,
    /// Opt-in chunk retirement would affect another lease of the same entry.
    #[error("rotating cache write requires the entry's sole lease")]
    RetirementPinned,
    /// Provider reported a different content generation or size.
    #[error("cached content generation is invalidated")]
    StaleGeneration,
    /// Bounded metadata limits require a different fetch/chunk policy.
    #[error("cache metadata limit reached")]
    MetadataLimit,
    /// A worker panicked or cache mutex was poisoned.
    #[error("cache worker failed")]
    Worker,
}

/// Offline availability is derived from verified chunks, never file length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheState {
    /// No retained entry.
    Missing,
    /// Some bytes (possibly none yet) are missing.
    Partial,
    /// Every byte of the known content length is downloaded.
    Complete,
    /// Provider explicitly invalidated this generation.
    Invalidated,
}

/// Snapshot suitable for catalog/UI reporting, without asserting remote freshness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    /// Local coverage state.
    pub state: CacheState,
    /// Exact merged half-open downloaded intervals.
    pub ranges: Vec<Range<u64>>,
    /// Last successful provider generation/size validation, if any.
    pub validated_at: Option<u64>,
    /// True for unvalidated, expired, or explicitly invalidated content.
    pub requires_validation: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    start: u64,
    end: u64,
    hash: String,
    #[serde(default)]
    publication_revision: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    generation: String,
    size: u64,
    last_access: u64,
    validated_at: Option<u64>,
    invalidated: bool,
    chunks: Vec<Chunk>,
    #[serde(skip)]
    pins: usize,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    revision: u64,
    entries: BTreeMap<String, Entry>,
}

struct Inner {
    config: CacheConfig,
    ownership_lock: File,
    manifest: Manifest,
    // A failed persistence/cleanup operation requires reopen and recovery.
    failed: bool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut roots) = open_roots().lock() {
            let _ = FileExt::unlock(&self.ownership_lock);
            roots.remove(&self.config.root);
        }
    }
}

/// Cloneable cache handle. A mutex serializes admission, publication and reads.
#[derive(Clone)]
pub struct DiskCache(Arc<Mutex<Inner>>);

/// RAII playback/download pin. Its generation never changes under the reader.
///
/// Dropping the lease releases its pin; clones must use [`DiskCache::lease`].
/// A later provider invalidation stops new writes/pins but existing leases can
/// finish reading already verified bytes of their original generation. Only the
/// explicit [`Self::write_rotating`] operation permits a sole lease to retire
/// its own chunks; normal eviction and [`Self::write`] never do so.
pub struct CacheLease {
    cache: DiskCache,
    key: CacheKey,
}

impl DiskCache {
    /// Recover the last committed manifest, verify payload, discard unpublished
    /// files and rotate eligible entries using Unix time `now` (seconds).
    /// Corruption is an explicit error, not a silent downgrade to offline-ready.
    pub fn open(mut config: CacheConfig, now: u64) -> Result<Self, CacheError> {
        if config.max_bytes == 0 || config.max_age_seconds == 0 {
            return Err(CacheError::InvalidInput("zero cache limit"));
        }
        fs::create_dir_all(&config.root)?;
        config.root = fs::canonicalize(&config.root)?;
        let ownership_lock = {
            let mut roots = open_roots().lock().map_err(|_| CacheError::Worker)?;
            if roots.contains(&config.root) {
                return Err(CacheError::AlreadyOpen);
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(config.root.join(LOCK_FILENAME))?;
            FileExt::try_lock_exclusive(&file).map_err(|error| {
                if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                    CacheError::AlreadyOpen
                } else {
                    CacheError::Io(error)
                }
            })?;
            roots.insert(config.root.clone());
            file
        };
        let manifest = match recover(&config.root) {
            Ok(manifest) => manifest,
            Err(error) => {
                if let Ok(mut roots) = open_roots().lock() {
                    roots.remove(&config.root);
                }
                return Err(error);
            }
        };
        let cache = Self(Arc::new(Mutex::new(Inner {
            config,
            ownership_lock,
            manifest,
            failed: false,
        })));
        cache.evict(now)?;
        Ok(cache)
    }

    /// Current wall-clock Unix seconds; tests can supply a deterministic clock.
    pub fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Run a storage operation on Tokio's blocking pool, outside the callback.
    /// Cancellation of the awaiting task does not interrupt atomic publication.
    pub async fn blocking<T, F>(&self, operation: F) -> Result<T, CacheError>
    where
        T: Send + 'static,
        F: FnOnce(DiskCache) -> Result<T, CacheError> + Send + 'static,
    {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || operation(cache))
            .await
            .map_err(|_| CacheError::Worker)?
    }

    /// Register the exact generation and known content size, without allocating
    /// a sparse file or claiming any downloaded coverage. No network validation
    /// is implied: call [`Self::validate_generation`] after a provider check.
    pub fn admit(&self, key: &CacheKey, size: u64, now: u64) -> Result<(), CacheError> {
        if size > i64::MAX as u64 {
            return Err(CacheError::InvalidInput(
                "content exceeds supported offsets",
            ));
        }
        let mut inner = self.lock()?;
        if let Some(entry) = inner.manifest.entries.get(key.id()) {
            if entry.size != size || entry.generation != key.generation || entry.invalidated {
                return Err(CacheError::StaleGeneration);
            }
            return Ok(());
        }
        inner.rotate(now, 0, None)?;
        if inner.manifest.entries.len() >= MAX_ENTRIES {
            return Err(CacheError::MetadataLimit);
        }
        let mut next = inner.manifest.clone();
        next.entries.insert(
            key.id.clone(),
            Entry {
                generation: key.generation.clone(),
                size,
                last_access: now,
                validated_at: None,
                invalidated: false,
                chunks: Vec::new(),
                pins: 0,
            },
        );
        inner.commit(next)
    }

    /// Pin an entry against age, invalidation and LRU eviction for playback or
    /// a fetch. Unvalidated offline bytes can be pinned; invalidated ones cannot.
    pub fn lease(&self, key: &CacheKey, now: u64) -> Result<CacheLease, CacheError> {
        let mut inner = self.lock()?;
        let mut next = inner.manifest.clone();
        let entry = next.entries.get_mut(key.id()).ok_or(CacheError::NotFound)?;
        if entry.invalidated {
            return Err(CacheError::StaleGeneration);
        }
        entry.last_access = entry.last_access.max(now);
        entry.pins = entry.pins.checked_add(1).ok_or(CacheError::MetadataLimit)?;
        inner.commit(next)?;
        Ok(CacheLease {
            cache: self.clone(),
            key: key.clone(),
        })
    }

    /// Compare authoritative provider content generation AND size. A mismatch
    /// durably invalidates this entry without modifying pinned bytes. Register
    /// a new key for new content; never append new-generation bytes to this key.
    /// A failed/offline provider request must not call this method.
    pub fn validate_generation(
        &self,
        key: &CacheKey,
        observed_generation: &str,
        observed_size: u64,
        now: u64,
    ) -> Result<(), CacheError> {
        if observed_generation.is_empty()
            || observed_generation.len() > 4096
            || observed_size > i64::MAX as u64
        {
            return Err(CacheError::InvalidInput(
                "invalid observed generation or size",
            ));
        }
        let mut inner = self.lock()?;
        let mut next = inner.manifest.clone();
        let entry = next.entries.get_mut(key.id()).ok_or(CacheError::NotFound)?;
        let matches = !entry.invalidated
            && entry.generation == digest(observed_generation.as_bytes())
            && entry.size == observed_size;
        if matches {
            entry.validated_at = Some(entry.validated_at.unwrap_or(0).max(now));
        } else {
            entry.invalidated = true;
        }
        inner.commit(next)?;
        if matches {
            Ok(())
        } else {
            Err(CacheError::StaleGeneration)
        }
    }

    /// Invalidate a deleted/replaced provider item without evicting active
    /// playback bytes. New leases and writes fail; old leases remain isolated.
    pub fn invalidate(&self, key: &CacheKey) -> Result<(), CacheError> {
        let mut inner = self.lock()?;
        let mut next = inner.manifest.clone();
        next.entries
            .get_mut(key.id())
            .ok_or(CacheError::NotFound)?
            .invalidated = true;
        inner.commit(next)
    }

    /// Inspect verified offline coverage without changing LRU order.
    pub fn availability(&self, key: &CacheKey, now: u64) -> Result<Availability, CacheError> {
        let inner = self.lock()?;
        let Some(entry) = inner.manifest.entries.get(key.id()) else {
            return Ok(Availability {
                state: CacheState::Missing,
                ranges: Vec::new(),
                validated_at: None,
                requires_validation: true,
            });
        };
        for chunk in &entry.chunks {
            read_chunk(&chunk_path(&inner.config.root, key.id(), chunk), chunk)?;
        }
        let ranges = coverage(entry);
        let complete = entry.size == 0
            || matches!(ranges.as_slice(), [range] if range.start == 0 && range.end == entry.size);
        Ok(Availability {
            state: if entry.invalidated {
                CacheState::Invalidated
            } else if complete {
                CacheState::Complete
            } else {
                CacheState::Partial
            },
            ranges,
            validated_at: entry.validated_at,
            requires_validation: entry.invalidated
                || entry
                    .validated_at
                    .is_none_or(|time| now.saturating_sub(time) >= inner.config.max_age_seconds),
        })
    }

    /// Evict idle/invalidated unpinned entries, then LRU until within the cap.
    /// Returns the number of removed entries; pinned exhaustion is explicit.
    pub fn evict(&self, now: u64) -> Result<usize, CacheError> {
        self.lock()?.rotate(now, 0, None)
    }

    /// Total committed payload bytes, not logical remote file lengths.
    pub fn used_bytes(&self) -> Result<u64, CacheError> {
        total_bytes(&self.lock()?.manifest)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, CacheError> {
        let inner = self.0.lock().map_err(|_| CacheError::Worker)?;
        if inner.failed {
            return Err(CacheError::Corrupt(
                "storage failed; close and recover cache",
            ));
        }
        Ok(inner)
    }
}

impl CacheLease {
    /// Find the next published chunk start strictly after `offset` for planning
    /// a fetch from a hole. This inspects only in-memory metadata, not payload
    /// files, and does not assert offline availability or payload integrity.
    /// Recovery and [`Self::read_at`] still verify all recovered/consumed chunks.
    pub fn next_cached_offset(&self, offset: u64) -> Result<Option<u64>, CacheError> {
        let inner = self.cache.lock()?;
        let entry = inner
            .manifest
            .entries
            .get(self.key.id())
            .ok_or(CacheError::NotFound)?;
        if offset > entry.size {
            return Err(CacheError::InvalidInput("read exceeds content bounds"));
        }
        let index = entry.chunks.partition_point(|chunk| chunk.start <= offset);
        Ok(entry.chunks.get(index).map(|chunk| chunk.start))
    }

    /// Publish a fully downloaded chunk (maximum 8 MiB) at a validated offset.
    /// Buffer cancellation before this call publishes nothing. I/O failure
    /// before manifest commit publishes no coverage. Overlap is rejected so
    /// concurrent fetches must recheck coverage after obtaining this lock.
    pub fn write(&self, offset: u64, bytes: &[u8], now: u64) -> Result<(), CacheError> {
        self.write_inner(offset, bytes, now, false)
    }

    /// Opt into a bounded rolling window for content larger than the budget or
    /// chunk-count limit. First evict eligible other entries normally, then
    /// retire the oldest downloaded whole chunks of this entry as necessary.
    /// Ordering uses persisted publication revisions (not wall-clock time);
    /// legacy chunks without revisions sort oldest, with offset breaking ties.
    ///
    /// Retirement requires this entry's sole lease; otherwise it returns
    /// [`CacheError::RetirementPinned`]. Other pinned entries are never touched.
    /// Retirement is committed and its files removed *before* new bytes are
    /// staged, so even transient payload stays within budget. A failure or
    /// cancellation afterward can leave retired holes but cannot publish invalid
    /// coverage. Retired offsets must be refetched when seeking back.
    ///
    /// This is explicit caller consent to discard its own previously read bytes;
    /// do not use it when the decoder requires all earlier intervals retained.
    /// Bounds, overlap, invalidation, metadata and oversized-admission errors
    /// remain explicit; this never turns a partial entry into an offline file.
    pub fn write_rotating(&self, offset: u64, bytes: &[u8], now: u64) -> Result<(), CacheError> {
        self.write_inner(offset, bytes, now, true)
    }

    fn write_inner(
        &self,
        offset: u64,
        bytes: &[u8],
        now: u64,
        rotating: bool,
    ) -> Result<(), CacheError> {
        let mut inner = self.cache.lock()?;
        let entry = inner
            .manifest
            .entries
            .get(self.key.id())
            .ok_or(CacheError::NotFound)?;
        if entry.invalidated {
            return Err(CacheError::StaleGeneration);
        }
        if bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES {
            tracing::debug!(bytes = bytes.len(), "rejecting invalid cache chunk length");
            return Err(CacheError::InvalidInput("empty or oversized chunk"));
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= entry.size)
            .ok_or_else(|| {
                tracing::debug!(
                    offset,
                    bytes = bytes.len(),
                    "rejecting out-of-bounds cache chunk"
                );
                CacheError::InvalidInput("chunk exceeds content bounds")
            })?;
        if entry
            .chunks
            .iter()
            .any(|chunk| offset < chunk.end && end > chunk.start)
        {
            tracing::debug!(offset, end, "rejecting overlapping cache download");
            return Err(CacheError::Overlap);
        }
        let chunk = Chunk {
            start: offset,
            end,
            hash: digest(bytes),
            publication_revision: inner
                .manifest
                .revision
                .checked_add(1)
                .ok_or(CacheError::MetadataLimit)?,
        };
        if rotating {
            inner.retire_for_write(self.key.id(), &chunk, now)?;
        } else {
            if entry.chunks.len() >= MAX_CHUNKS {
                return Err(CacheError::MetadataLimit);
            }
            inner.rotate(now, bytes.len() as u64, Some(self.key.id()))?;
        }
        let path = chunk_path(&inner.config.root, self.key.id(), &chunk);
        let staging = path.with_extension("pending");
        let mut next = inner.manifest.clone();
        let entry = next
            .entries
            .get_mut(self.key.id())
            .ok_or(CacheError::NotFound)?;
        entry.chunks.push(chunk);
        entry.chunks.sort_by_key(|chunk| chunk.start);
        entry.last_access = entry.last_access.max(now);
        // Preflight metadata before any bytes consume the admitted budget.
        inner.encode_next(&mut next)?;
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&staging, &path)?;
            sync_directory(&inner.config.root)?;
            inner.commit(next)
        })();
        if result.is_err() {
            inner.failed = true;
        }
        result
    }

    /// Read contiguous downloaded bytes starting at `offset`, stopping before
    /// the first hole or EOF. A hole at the starting offset is `MissingRange`,
    /// not EOF. Reads may return fewer bytes than the supplied buffer.
    /// Every touched immutable chunk is hash-verified before copying its bytes.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8], now: u64) -> Result<usize, CacheError> {
        let mut inner = self.cache.lock()?;
        let entry = inner
            .manifest
            .entries
            .get(self.key.id())
            .ok_or(CacheError::NotFound)?;
        if offset > entry.size {
            return Err(CacheError::InvalidInput("read exceeds content bounds"));
        }
        if offset == entry.size || buffer.is_empty() {
            return Ok(0);
        }
        let mut read = 0;
        let mut position = offset;
        for chunk in &entry.chunks {
            if chunk.end <= position {
                continue;
            }
            if chunk.start > position {
                break;
            }
            let bytes = read_chunk(&chunk_path(&inner.config.root, self.key.id(), chunk), chunk)?;
            let start = (position - chunk.start) as usize;
            let count = (bytes.len() - start).min(buffer.len() - read);
            buffer[read..read + count].copy_from_slice(&bytes[start..start + count]);
            read += count;
            position += count as u64;
            if read == buffer.len() {
                break;
            }
        }
        if read == 0 {
            return Err(CacheError::MissingRange);
        }
        let mut next = inner.manifest.clone();
        let entry = next
            .entries
            .get_mut(self.key.id())
            .ok_or(CacheError::NotFound)?;
        entry.last_access = entry.last_access.max(now);
        inner.commit(next)?;
        Ok(read)
    }
}

impl Drop for CacheLease {
    fn drop(&mut self) {
        // Pins are process-only; recovery always resets them. Release even if a
        // prior I/O failure made further public operations unavailable.
        if let Ok(mut inner) = self.cache.0.lock()
            && let Some(entry) = inner.manifest.entries.get_mut(self.key.id())
        {
            entry.pins = entry.pins.saturating_sub(1);
        }
    }
}

impl Inner {
    fn encode_next(&self, next: &mut Manifest) -> Result<Vec<u8>, CacheError> {
        if next.entries.len() > MAX_ENTRIES
            || next
                .entries
                .values()
                .any(|entry| entry.chunks.len() > MAX_CHUNKS)
        {
            return Err(CacheError::MetadataLimit);
        }
        next.revision = self
            .manifest
            .revision
            .checked_add(1)
            .ok_or(CacheError::MetadataLimit)?;
        let bytes = serde_json::to_vec(next)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(CacheError::MetadataLimit);
        }
        Ok(bytes)
    }

    fn commit(&mut self, mut next: Manifest) -> Result<(), CacheError> {
        let bytes = self.encode_next(&mut next)?;
        let path = manifest_path(&self.config.root, next.revision);
        let staging = path.with_extension("pending");
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            // Destination is unique: portable atomic rename, including Windows.
            fs::rename(&staging, &path)?;
            sync_directory(&self.config.root)?;
            self.manifest = next;
            cleanup(&self.config.root, &self.manifest)
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn rotate(
        &mut self,
        now: u64,
        requested: u64,
        exclude: Option<&str>,
    ) -> Result<usize, CacheError> {
        let (next, removed) = self.plan_rotation(&self.manifest, now, requested, exclude)?;
        if removed != 0 {
            self.commit(next)?;
            tracing::debug!(removed, requested, "rotated eligible disk cache entries");
        }
        Ok(removed)
    }

    fn plan_rotation(
        &self,
        base: &Manifest,
        now: u64,
        requested: u64,
        exclude: Option<&str>,
    ) -> Result<(Manifest, usize), CacheError> {
        let used = total_bytes(base)?;
        let mut candidates: Vec<_> = base
            .entries
            .iter()
            .filter(|(id, entry)| entry.pins == 0 && Some(id.as_str()) != exclude)
            .map(|(id, entry)| {
                (
                    !(entry.invalidated
                        || now.saturating_sub(entry.last_access) >= self.config.max_age_seconds),
                    entry.last_access,
                    id.clone(),
                    entry_bytes(entry),
                )
            })
            .collect();
        candidates.sort();
        let reclaimable: u64 = candidates.iter().map(|candidate| candidate.3).sum();
        let available = self.config.max_bytes.saturating_sub(used - reclaimable);
        if requested > available {
            tracing::debug!(requested, available, "disk cache admission exhausted");
            return Err(CacheError::Capacity {
                requested,
                available,
            });
        }
        let mut next = base.clone();
        let mut remaining = used;
        let mut removed = 0;
        for (not_expired, _, id, bytes) in candidates {
            if not_expired && remaining.saturating_add(requested) <= self.config.max_bytes {
                break;
            }
            next.entries.remove(&id);
            remaining -= bytes;
            removed += 1;
        }
        Ok((next, removed))
    }

    fn retire_for_write(&mut self, id: &str, chunk: &Chunk, now: u64) -> Result<(), CacheError> {
        let requested = chunk.end - chunk.start;
        let pinned_other_bytes: u64 = self
            .manifest
            .entries
            .iter()
            .filter(|(entry_id, entry)| entry_id.as_str() != id && entry.pins != 0)
            .map(|(_, entry)| entry_bytes(entry))
            .sum();
        let available = self.config.max_bytes.saturating_sub(pinned_other_bytes);
        if requested > available {
            return Err(CacheError::Capacity {
                requested,
                available,
            });
        }
        let mut base = self.manifest.clone();
        let mut retired = 0;
        loop {
            let plan = self.plan_rotation(&base, now, requested, Some(id));
            let failure = match plan {
                Ok((next, removed)) => {
                    let mut proposed = next.clone();
                    let entry = proposed.entries.get_mut(id).ok_or(CacheError::NotFound)?;
                    entry.chunks.push(chunk.clone());
                    match self.encode_next(&mut proposed) {
                        Ok(_) => {
                            if retired != 0 || removed != 0 {
                                self.commit(next)?;
                                tracing::debug!(retired, removed, "retired rolling cache chunks");
                            }
                            return Ok(());
                        }
                        Err(CacheError::MetadataLimit) => CacheError::MetadataLimit,
                        Err(error) => return Err(error),
                    }
                }
                Err(error @ CacheError::Capacity { .. }) => error,
                Err(error) => return Err(error),
            };
            let entry = base.entries.get_mut(id).ok_or(CacheError::NotFound)?;
            let Some(oldest) = entry
                .chunks
                .iter()
                .enumerate()
                .min_by_key(|(_, chunk)| (chunk.publication_revision, chunk.start))
                .map(|(index, _)| index)
            else {
                return Err(failure);
            };
            if entry.pins != 1 {
                return Err(CacheError::RetirementPinned);
            }
            entry.chunks.remove(oldest);
            retired += 1;
        }
    }
}

fn open_roots() -> &'static Mutex<HashSet<PathBuf>> {
    OPEN_ROOTS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn manifest_path(root: &Path, revision: u64) -> PathBuf {
    root.join(format!("manifest-{revision:020}.json"))
}

fn chunk_path(root: &Path, id: &str, chunk: &Chunk) -> PathBuf {
    root.join(format!("{id}-{:016x}-{}.chunk", chunk.start, chunk.hash))
}

fn is_cache_filename(name: &str) -> bool {
    if let Some(revision) = name.strip_prefix("manifest-").and_then(|name| {
        name.strip_suffix(".json")
            .or_else(|| name.strip_suffix(".pending"))
    }) {
        return revision.len() == 20 && revision.bytes().all(|byte| byte.is_ascii_digit());
    }
    let Some(stem) = name
        .strip_suffix(".chunk")
        .or_else(|| name.strip_suffix(".pending"))
    else {
        return false;
    };
    let parts: Vec<_> = stem.split('-').collect();
    parts.len() == 3
        && is_hash(parts[0])
        && parts[1].len() == 16
        && parts[1]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        && is_hash(parts[2])
}

fn coverage(entry: &Entry) -> Vec<Range<u64>> {
    let mut ranges: Vec<Range<u64>> = Vec::new();
    for chunk in &entry.chunks {
        if let Some(previous) = ranges.last_mut()
            && previous.end == chunk.start
        {
            previous.end = chunk.end;
        } else {
            ranges.push(chunk.start..chunk.end);
        }
    }
    ranges
}

fn entry_bytes(entry: &Entry) -> u64 {
    entry
        .chunks
        .iter()
        .map(|chunk| chunk.end - chunk.start)
        .sum()
}

fn total_bytes(manifest: &Manifest) -> Result<u64, CacheError> {
    manifest.entries.values().try_fold(0_u64, |sum, entry| {
        sum.checked_add(entry_bytes(entry))
            .ok_or(CacheError::Corrupt("payload accounting overflow"))
    })
}

fn read_chunk(path: &Path, chunk: &Chunk) -> Result<Vec<u8>, CacheError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() != chunk.end - chunk.start {
        return Err(CacheError::Corrupt("chunk file type or length mismatch"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)?
        .take(MAX_CHUNK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != metadata.len() || digest(&bytes) != chunk.hash {
        return Err(CacheError::Corrupt("chunk checksum mismatch"));
    }
    Ok(bytes)
}

fn recover(root: &Path) -> Result<Manifest, CacheError> {
    let mut latest = None;
    for file in fs::read_dir(root)? {
        let file = file?;
        let name = file.file_name();
        let name = name
            .to_str()
            .ok_or(CacheError::Corrupt("non-UTF8 cache filename"))?;
        if let Some(revision) = name
            .strip_prefix("manifest-")
            .and_then(|name| name.strip_suffix(".json"))
        {
            if revision.len() != 20 || !revision.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(CacheError::Corrupt("invalid manifest filename"));
            }
            let revision: u64 = revision
                .parse()
                .map_err(|_| CacheError::Corrupt("invalid revision"))?;
            latest = Some(latest.unwrap_or(0).max(revision));
        }
    }
    let manifest = if let Some(revision) = latest {
        let path = manifest_path(root, revision);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.len() > MAX_MANIFEST_BYTES {
            return Err(CacheError::Corrupt("invalid manifest file"));
        }
        let bytes = fs::read(&path)?;
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        if manifest.version != 1
            || manifest.revision != revision
            || manifest.entries.len() > MAX_ENTRIES
        {
            return Err(CacheError::Corrupt(
                "invalid manifest version, revision or entries",
            ));
        }
        for (id, entry) in &manifest.entries {
            if !is_hash(id)
                || !is_hash(&entry.generation)
                || entry.size > i64::MAX as u64
                || entry.chunks.len() > MAX_CHUNKS
            {
                return Err(CacheError::Corrupt("invalid persisted identity or size"));
            }
            let mut end = 0;
            for chunk in &entry.chunks {
                if chunk.start < end
                    || chunk.start >= chunk.end
                    || chunk.end > entry.size
                    || chunk.end - chunk.start > MAX_CHUNK_BYTES as u64
                    || !is_hash(&chunk.hash)
                    || chunk.publication_revision > manifest.revision
                {
                    return Err(CacheError::Corrupt("invalid persisted coverage"));
                }
                read_chunk(&chunk_path(root, id, chunk), chunk)?;
                end = chunk.end;
            }
        }
        total_bytes(&manifest)?;
        manifest
    } else {
        Manifest {
            version: 1,
            revision: 0,
            entries: BTreeMap::new(),
        }
    };
    cleanup(root, &manifest)?;
    Ok(manifest)
}

fn cleanup(root: &Path, manifest: &Manifest) -> Result<(), CacheError> {
    let mut keep = HashSet::new();
    keep.insert(root.join(LOCK_FILENAME));
    keep.insert(manifest_path(root, manifest.revision));
    for (id, entry) in &manifest.entries {
        for chunk in &entry.chunks {
            keep.insert(chunk_path(root, id, chunk));
        }
    }
    for file in fs::read_dir(root)? {
        let file = file?;
        if keep.contains(&file.path()) {
            continue;
        }
        // This is an exclusive private cache directory, not a music folder.
        if !file.file_type()?.is_file() {
            return Err(CacheError::Corrupt("unexpected cache file type"));
        }
        let name = file.file_name();
        let name = name
            .to_str()
            .ok_or(CacheError::Corrupt("invalid cache filename"))?;
        if is_cache_filename(name) {
            fs::remove_file(file.path())?;
        } else {
            return Err(CacheError::Corrupt(
                "unexpected file in private cache directory",
            ));
        }
    }
    sync_directory(root)?;
    Ok(())
}

#[cfg(unix)]
fn sync_directory(root: &Path) -> Result<(), CacheError> {
    File::open(root)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_root: &Path) -> Result<(), CacheError> {
    // std cannot portably open/sync directory handles on Windows. File sync +
    // rename provides atomic publication, but not power-loss directory durability.
    Ok(())
}

#[cfg(test)]
mod tests;
