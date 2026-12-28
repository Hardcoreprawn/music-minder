//! Progressive, seekable OneDrive input. All networking and cache I/O runs on
//! a dedicated worker, never in a render callback. No full-file staging is used.
//! A reader retains one bounded range; verified disk chunks survive cancellation.
//! Cache capacity/metadata exhaustion is explicit, not an unbounded RAM fallback.
//! Signed URLs are held only by the transport and never logged or persisted.

use std::{
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;

use super::cache::{CacheError, CacheKey, DiskCache};

/// Authoritative content tag and size; metadata-only eTags are not sufficient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteVersion {
    /// Graph cTag, never a download URL.
    pub generation: String,
    /// Logical content length.
    pub size: u64,
}

/// Bounded fetch and reader policy.
#[derive(Clone, Debug)]
pub struct PlaybackConfig {
    /// Bytes per fetch (1..=8 MiB), default 1 MiB to amortize two generation
    /// checks per range. Startup and uncached seeks wait for one bounded range;
    /// callers can select smaller ranges when startup latency matters more.
    pub chunk_bytes: usize,
    /// Deadline for one cache/network read, including retries and resolution.
    pub read_timeout: Duration,
    /// Transient network retries, in addition to the first attempt.
    pub retries: u8,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            chunk_bytes: 1024 * 1024,
            read_timeout: Duration::from_secs(15),
            retries: 2,
        }
    }
}

/// Credential-free, typed failures. Holes are never reported as EOF.
#[derive(Debug, thiserror::Error)]
pub enum PlaybackError {
    /// Caller stopped or superseded this source.
    #[error("cloud playback cancelled")]
    Cancelled,
    /// Request exceeded its bounded deadline.
    #[error("cloud playback read timed out")]
    Timeout,
    /// No network transport and requested bytes are not cached.
    #[error("requested cloud bytes are unavailable offline")]
    OfflinePartial,
    /// Content changed; a new source/key must be opened.
    #[error("cloud content version changed")]
    VersionChanged,
    /// Retryable network failure.
    #[error("cloud network unavailable")]
    Network,
    /// Graph could not authenticate or delegated permission was rejected.
    #[error("OneDrive authentication is required")]
    AuthenticationRequired,
    /// Malformed or mismatched HTTP response.
    #[error("invalid cloud byte response")]
    InvalidResponse,
    /// Signed URL expired; the transport must resolve a fresh URL.
    #[error("cloud download URL expired")]
    Expired,
    /// Invalid configuration or seek.
    #[error("invalid cloud playback input")]
    InvalidInput,
    /// Verified cache refused the operation.
    #[error(transparent)]
    Cache(#[from] CacheError),
    /// Worker disappeared.
    #[error("cloud playback worker stopped")]
    Worker,
}

/// Worker fetch state, not a claim about output-device playback or buffering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FetchState {
    /// No request yet.
    Idle,
    /// Waiting for uncached network bytes.
    Fetching,
    /// Last read supplied verified bytes.
    Ready,
    /// Terminal failure or cancellation; inspect the read error for its cause.
    Failed,
}

/// Async transport future, always executed on the dedicated fetch worker.
pub type FetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, PlaybackError>> + Send + 'a>>;

/// A transport returns exactly the requested half-open range, only after
/// checking the authoritative generation. Cancellation must abort its I/O.
/// Implementations must not allocate a full remote file for a 200 fallback.
pub trait RangeTransport: Send + Sync + 'static {
    /// Fetch verified bytes of this fixed version.
    fn fetch<'a>(
        &'a self,
        version: &'a RemoteVersion,
        range: Range<u64>,
        cancellation: &'a CancellationToken,
    ) -> FetchFuture<'a>;
}

type ResolveFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, PlaybackError>> + Send + 'a>>;

trait DownloadResolver: Send + Sync {
    fn version(&self) -> ResolveFuture<'_, RemoteVersion>;
    fn url(&self) -> ResolveFuture<'_, reqwest::Url>;
}

struct GraphResolver {
    graph: Arc<onedrive::GraphClient>,
    drive: String,
    item: String,
    cancellation: CancellationToken,
}

impl DownloadResolver for GraphResolver {
    fn version(&self) -> ResolveFuture<'_, RemoteVersion> {
        Box::pin(async {
            let item = self
                .graph
                .get_item(&self.drive, &self.item, &self.cancellation)
                .await
                .map_err(graph_error)?;
            if item.id != self.item || item.deleted.is_some() {
                return Err(PlaybackError::VersionChanged);
            }
            Ok(RemoteVersion {
                generation: item.c_tag.ok_or(PlaybackError::InvalidResponse)?,
                size: item
                    .size
                    .and_then(|size| u64::try_from(size).ok())
                    .ok_or(PlaybackError::InvalidResponse)?,
            })
        })
    }

    fn url(&self) -> ResolveFuture<'_, reqwest::Url> {
        Box::pin(async {
            self.graph
                .resolve_download_url(&self.drive, &self.item, &self.cancellation)
                .await
                .map_err(graph_error)
        })
    }
}

/// Graph authentication/resolution stays separate from unauthenticated downloads.
pub struct GraphTransport {
    resolver: Arc<dyn DownloadResolver>,
    http: reqwest::Client,
    // Serialize fetches so a rejected URL cannot race a refreshed one.
    signed_url: tokio::sync::Mutex<Option<(reqwest::Url, Instant)>>,
}

const SIGNED_URL_MAX_AGE: Duration = Duration::from_secs(5 * 60);

impl GraphTransport {
    /// Create a no-redirect, no-default-credentials download client.
    pub fn new(
        graph: Arc<onedrive::GraphClient>,
        drive: String,
        item: String,
    ) -> Result<Self, PlaybackError> {
        Ok(Self {
            resolver: Arc::new(GraphResolver {
                graph,
                drive,
                item,
                cancellation: CancellationToken::new(),
            }),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| PlaybackError::Network)?,
            signed_url: tokio::sync::Mutex::new(None),
        })
    }

    async fn check_version(
        &self,
        version: &RemoteVersion,
        cancellation: &CancellationToken,
    ) -> Result<(), PlaybackError> {
        let observed = tokio::select! {
            _ = cancellation.cancelled() => return Err(PlaybackError::Cancelled),
            result = self.resolver.version() => result?,
        };
        if &observed != version {
            return Err(PlaybackError::VersionChanged);
        }
        Ok(())
    }
}

fn graph_error(error: onedrive::GraphError) -> PlaybackError {
    match error {
        onedrive::GraphError::Cancelled => PlaybackError::Cancelled,
        onedrive::GraphError::Offline | onedrive::GraphError::HttpStatus(429 | 500..=599) => {
            PlaybackError::Network
        }
        onedrive::GraphError::Unauthorized | onedrive::GraphError::Authentication(_) => {
            PlaybackError::AuthenticationRequired
        }
        _ => PlaybackError::InvalidResponse,
    }
}

impl RangeTransport for GraphTransport {
    fn fetch<'a>(
        &'a self,
        version: &'a RemoteVersion,
        range: Range<u64>,
        cancellation: &'a CancellationToken,
    ) -> FetchFuture<'a> {
        Box::pin(async move {
            if range.start >= range.end
                || range.end > version.size
                || range.end - range.start > 8 * 1024 * 1024
            {
                return Err(PlaybackError::InvalidInput);
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(PlaybackError::Cancelled),
                result = async {
                    let mut signed_url = self.signed_url.lock().await;
                    if let Err(error) = self.check_version(version, cancellation).await {
                        if matches!(error, PlaybackError::VersionChanged) {
                            *signed_url = None;
                        }
                        return Err(error);
                    }
                    // Keep the URL in memory for at most five minutes. A download
                    // 401/403 invalidates it immediately and permits one refresh.
                    // Transient retries retain it but repeat both version checks.
                    for refresh in 0..=1 {
                        if signed_url.as_ref().is_some_and(|(_, resolved)| {
                            resolved.elapsed() >= SIGNED_URL_MAX_AGE
                        }) {
                            *signed_url = None;
                        }
                        if signed_url.is_none() {
                            let url = self.resolver.url().await?;
                            if !(url.scheme() == "https"
                                || (cfg!(test) && url.scheme() == "http"
                                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1"))))
                                || !url.username().is_empty() || url.password().is_some()
                            {
                                return Err(PlaybackError::InvalidResponse);
                            }
                            *signed_url = Some((url, Instant::now()));
                        }
                        let url = signed_url.as_ref().ok_or(PlaybackError::Worker)?.0.clone();
                        let response = self
                            .http
                            .get(url)
                            .header(
                                reqwest::header::RANGE,
                                format!("bytes={}-{}", range.start, range.end - 1),
                            )
                            .header(reqwest::header::ACCEPT_ENCODING, "identity")
                            .send()
                            .await
                            .map_err(|_| PlaybackError::Network)?;
                        match response.status().as_u16() {
                            401 | 403 => {
                                *signed_url = None;
                                if refresh == 0 {
                                    continue;
                                }
                                return Err(PlaybackError::Expired);
                            }
                            429 | 500..=599 => return Err(PlaybackError::Network),
                            _ => {}
                        }
                        let bytes = read_response(response, version.size, range.clone()).await?;
                        // Revalidate before publishing, including refresh races.
                        if let Err(error) = self.check_version(version, cancellation).await {
                            if matches!(error, PlaybackError::VersionChanged) {
                                *signed_url = None;
                            }
                            return Err(error);
                        }
                        return Ok(bytes);
                    }
                    Err(PlaybackError::Expired)
                } => result,
            }
        })
    }
}

async fn read_response(
    mut response: reqwest::Response,
    size: u64,
    range: Range<u64>,
) -> Result<Vec<u8>, PlaybackError> {
    let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let headers = response.headers();
    let expected_len = if partial {
        range.end - range.start
    } else {
        size
    };
    if (!partial
        && (response.status() != reqwest::StatusCode::OK
            || headers.contains_key(reqwest::header::CONTENT_RANGE)))
        || headers
            .get(reqwest::header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
        || response.content_length() != Some(expected_len)
    {
        return Err(PlaybackError::InvalidResponse);
    }
    if partial {
        let expected = format!("bytes {}-{}/{}", range.start, range.end - 1, size);
        if headers
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            != Some(expected.as_str())
        {
            return Err(PlaybackError::InvalidResponse);
        }
    }
    let mut position = if partial { range.start } else { 0 };
    let mut result = Vec::with_capacity((range.end - range.start) as usize);
    while let Some(bytes) = response.chunk().await.map_err(|_| PlaybackError::Network)? {
        let end = position
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= if partial { range.end } else { size })
            .ok_or(PlaybackError::InvalidResponse)?;
        let start_copy = position.max(range.start);
        let end_copy = end.min(range.end);
        if start_copy < end_copy {
            result.extend_from_slice(
                &bytes[(start_copy - position) as usize..(end_copy - position) as usize],
            );
        }
        position = end;
        if position >= range.end {
            // A 200 body always begins at byte zero; discard its prefix in
            // bounded HTTP chunks and stop once the desired interval arrives.
            if !partial {
                break;
            }
        }
    }
    if result.len() as u64 != range.end - range.start {
        return Err(PlaybackError::InvalidResponse);
    }
    Ok(result)
}

struct Shared {
    cancellation: CancellationToken,
    generation: AtomicU64,
    state: AtomicU8,
}

/// Independently cancellable control; dropping the reader also cancels workers.
#[derive(Clone)]
pub struct PlaybackControl(Arc<Shared>);

impl PlaybackControl {
    /// Stop in-flight resolution/downloads and bounded reader waits.
    pub fn cancel(&self) {
        self.0.cancellation.cancel();
        self.0
            .state
            .store(FetchState::Failed as u8, Ordering::Release);
    }

    /// Obsolete a pending read before a user seek/track change. A decoder with
    /// an interrupted packet must be reopened rather than blindly retried.
    pub fn supersede(&self) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Report fetch activity; actual starvation is reported by the audio renderer.
    pub fn state(&self) -> FetchState {
        match self.0.state.load(Ordering::Acquire) {
            0 => FetchState::Idle,
            1 => FetchState::Fetching,
            2 => FetchState::Ready,
            _ => FetchState::Failed,
        }
    }
}

struct Request {
    offset: u64,
    generation: u64,
    cancellation: CancellationToken,
    reply: SyncSender<Result<Vec<u8>, PlaybackError>>,
}

/// Seekable fixed-generation source for [`symphonium::AudioDecoder::open_source`].
/// Reads are blocking only on a normal decoder worker and have a deadline.
pub struct ProgressiveSource {
    request: SyncSender<Request>,
    shared: Arc<Shared>,
    config: PlaybackConfig,
    size: u64,
    position: u64,
    buffer_start: u64,
    buffer: Vec<u8>,
}

impl ProgressiveSource {
    /// Open an isolated pinned generation. `None` transport means offline:
    /// cached intervals still work, holes return [`PlaybackError::OfflinePartial`].
    /// This performs cache setup I/O; invoke on a normal application worker.
    pub fn open(
        cache: DiskCache,
        key: CacheKey,
        version: RemoteVersion,
        transport: Option<Arc<dyn RangeTransport>>,
        config: PlaybackConfig,
    ) -> Result<(Self, PlaybackControl), PlaybackError> {
        if config.chunk_bytes == 0
            || config.chunk_bytes > 8 * 1024 * 1024
            || config.read_timeout.is_zero()
            || config.retries > 8
            || version.generation.is_empty()
            || version.size > i64::MAX as u64
        {
            return Err(PlaybackError::InvalidInput);
        }
        cache.admit(&key, version.size, DiskCache::now())?;
        let lease = cache.lease(&key, DiskCache::now())?;
        let shared = Arc::new(Shared {
            cancellation: CancellationToken::new(),
            generation: AtomicU64::new(0),
            state: AtomicU8::new(FetchState::Idle as u8),
        });
        let control = PlaybackControl(shared.clone());
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        let worker_shared = shared.clone();
        let worker_config = config.clone();
        let size = version.size;
        thread::Builder::new()
            .name("cloud-range-fetch".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build()
                else {
                    return;
                };
                while !worker_shared.cancellation.is_cancelled() {
                    let request = match rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(request) => request,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(_) => break,
                    };
                    let result = (|| {
                        if request.cancellation.is_cancelled()
                            || request.generation != worker_shared.generation.load(Ordering::Acquire)
                        {
                            return Err(PlaybackError::Cancelled);
                        }
                        let mut bytes = vec![0; (size - request.offset).min(worker_config.chunk_bytes as u64) as usize];
                        match lease.read_at(request.offset, &mut bytes, DiskCache::now()) {
                            Ok(count) => {
                                bytes.truncate(count);
                                return Ok(bytes);
                            }
                            Err(CacheError::MissingRange) => {}
                            Err(error) => return Err(error.into()),
                        }
                        let transport = transport.as_ref().ok_or(PlaybackError::OfflinePartial)?;
                        let end = lease.next_cached_offset(request.offset)?.unwrap_or(size)
                            .min(request.offset + worker_config.chunk_bytes as u64);
                        let range = request.offset..end;
                        worker_shared.state.store(FetchState::Fetching as u8, Ordering::Release);
                        let fetched = runtime.block_on(async {
                            tokio::select! {
                                _ = request.cancellation.cancelled() => Err(PlaybackError::Cancelled),
                                result = tokio::time::timeout(worker_config.read_timeout, async {
                                    for attempt in 0..=worker_config.retries {
                                        match transport.fetch(&version, range.clone(), &request.cancellation).await {
                                            Err(PlaybackError::Network) if attempt < worker_config.retries => {
                                                tokio::time::sleep(Duration::from_millis(50 * (u64::from(attempt) + 1))).await;
                                            }
                                            result => return result,
                                        }
                                    }
                                    Err(PlaybackError::Network)
                                }) => result.unwrap_or(Err(PlaybackError::Timeout)),
                            }
                        });
                        if matches!(fetched, Err(PlaybackError::VersionChanged)) {
                            cache.invalidate(&key)?;
                            worker_shared.cancellation.cancel();
                        }
                        let bytes = fetched?;
                        if request.cancellation.is_cancelled()
                            || request.generation != worker_shared.generation.load(Ordering::Acquire)
                        {
                            return Err(PlaybackError::Cancelled);
                        }
                        if bytes.len() as u64 != range.end - range.start {
                            return Err(PlaybackError::InvalidResponse);
                        }
                        cache.validate_generation(&key, &version.generation, size, DiskCache::now())?;
                        lease.write_rotating(request.offset, &bytes, DiskCache::now())?;
                        Ok(bytes)
                    })();
                    worker_shared.state.store(
                        if result.is_ok() { FetchState::Ready } else { FetchState::Failed } as u8,
                        Ordering::Release,
                    );
                    let _ = request.reply.send(result);
                }
            })
            .map_err(|_| PlaybackError::Worker)?;
        Ok((
            Self {
                request: tx,
                shared,
                config,
                size,
                position: 0,
                buffer_start: 0,
                buffer: Vec::new(),
            },
            control,
        ))
    }
}

fn io_error(error: PlaybackError) -> io::Error {
    let kind = match error {
        PlaybackError::Timeout => io::ErrorKind::TimedOut,
        PlaybackError::OfflinePartial => io::ErrorKind::NotConnected,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, error)
}

impl Read for ProgressiveSource {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.shared.cancellation.is_cancelled() {
            return Err(io_error(PlaybackError::Cancelled));
        }
        if self.position >= self.size {
            return Ok(0);
        }
        if self.position < self.buffer_start
            || self.position >= self.buffer_start + self.buffer.len() as u64
        {
            let (tx, rx) = mpsc::sync_channel(1);
            let cancellation = self.shared.cancellation.child_token();
            let generation = self.shared.generation.load(Ordering::Acquire);
            self.request
                .try_send(Request {
                    offset: self.position,
                    generation,
                    cancellation: cancellation.clone(),
                    reply: tx,
                })
                .map_err(|_| io_error(PlaybackError::Worker))?;
            let start = Instant::now();
            loop {
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(result) => {
                        let bytes = result.map_err(io_error)?;
                        if cancellation.is_cancelled()
                            || generation != self.shared.generation.load(Ordering::Acquire)
                        {
                            cancellation.cancel();
                            return Err(io_error(PlaybackError::Cancelled));
                        }
                        self.buffer = bytes;
                        self.buffer_start = self.position;
                        break;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(io_error(PlaybackError::Worker));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let error = if cancellation.is_cancelled()
                    || generation != self.shared.generation.load(Ordering::Acquire)
                {
                    Some(PlaybackError::Cancelled)
                } else if start.elapsed() >= self.config.read_timeout {
                    Some(PlaybackError::Timeout)
                } else {
                    None
                };
                if let Some(error) = error {
                    cancellation.cancel();
                    return Err(io_error(error));
                }
            }
        }
        let offset = (self.position - self.buffer_start) as usize;
        let count = output.len().min(self.buffer.len() - offset);
        output[..count].copy_from_slice(&self.buffer[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for ProgressiveSource {
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
        let position = match seek {
            SeekFrom::Start(position) => i128::from(position),
            SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.size) + i128::from(delta),
        };
        if !(0..=i128::from(self.size)).contains(&position) {
            return Err(io_error(PlaybackError::InvalidInput));
        }
        self.position = position as u64;
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        Ok(self.position)
    }
}

impl symphonium::MediaSource for ProgressiveSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.size)
    }
}

impl Drop for ProgressiveSource {
    fn drop(&mut self) {
        self.shared.cancellation.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::super::cache::{CacheConfig, CacheState};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    struct SlowTransport {
        bytes: Vec<u8>,
        downloaded: AtomicUsize,
        calls: AtomicUsize,
        failures: AtomicUsize,
        delay: Duration,
        changed: bool,
    }

    impl SlowTransport {
        fn new(bytes: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                bytes,
                downloaded: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                failures: AtomicUsize::new(0),
                delay: Duration::from_millis(3),
                changed: false,
            })
        }
    }

    impl RangeTransport for SlowTransport {
        fn fetch<'a>(
            &'a self,
            _: &'a RemoteVersion,
            range: Range<u64>,
            cancellation: &'a CancellationToken,
        ) -> FetchFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                tokio::select! {
                    _ = cancellation.cancelled() => return Err(PlaybackError::Cancelled),
                    _ = tokio::time::sleep(self.delay) => {}
                }
                if self.changed {
                    return Err(PlaybackError::VersionChanged);
                }
                let mut failures = self.failures.load(Ordering::SeqCst);
                while failures > 0 {
                    match self.failures.compare_exchange(
                        failures,
                        failures - 1,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => return Err(PlaybackError::Network),
                        Err(current) => failures = current,
                    }
                }
                let bytes = self.bytes[range.start as usize..range.end as usize].to_vec();
                self.downloaded.fetch_add(bytes.len(), Ordering::SeqCst);
                Ok(bytes)
            })
        }
    }

    fn cache(budget: u64) -> (tempfile::TempDir, DiskCache, CacheKey) {
        let dir = tempfile::Builder::new()
            .prefix("progressive-test-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.max_bytes = budget;
        let cache = DiskCache::open(config, DiskCache::now()).unwrap();
        let key = CacheKey::new("account", "drive", "item", "v1").unwrap();
        (dir, cache, key)
    }

    fn version(size: usize) -> RemoteVersion {
        RemoteVersion {
            generation: "v1".into(),
            size: size as u64,
        }
    }

    fn sample(index: usize) -> i16 {
        (index % 20_000) as i16 - 10_000
    }

    fn wav(samples: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        let data_len = samples as u32 * 2;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1000_u32.to_le_bytes());
        bytes.extend_from_slice(&2000_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for index in 0..samples {
            bytes.extend_from_slice(&sample(index).to_le_bytes());
        }
        bytes
    }

    #[test]
    fn decodes_before_completion_and_seeks_actual_cached_and_uncached_samples() {
        let bytes = wav(800_000);
        let transport = SlowTransport::new(bytes.clone());
        let (_dir, cache, key) = cache(bytes.len() as u64);
        let (source, control) = ProgressiveSource::open(
            cache.clone(),
            key.clone(),
            version(bytes.len()),
            Some(transport.clone()),
            PlaybackConfig::default(),
        )
        .unwrap();
        let mut decoder =
            symphonium::AudioDecoder::open_source(Box::new(source), Some("wav")).unwrap();
        let mut decoded = Vec::new();
        decoder
            .decode_next_i32(|samples| decoded.extend_from_slice(samples))
            .unwrap()
            .unwrap();
        assert_eq!(decoded[0], i32::from(sample(0)) << 16);
        assert!(transport.downloaded.load(Ordering::SeqCst) < bytes.len());
        assert_eq!(
            cache.availability(&key, DiskCache::now()).unwrap().state,
            CacheState::Partial
        );
        assert_eq!(control.state(), FetchState::Ready);
        decoder.seek(0.75).unwrap();
        decoded.clear();
        decoder
            .decode_next_i32(|samples| decoded.extend_from_slice(samples))
            .unwrap()
            .unwrap();
        assert_eq!(decoded[0], i32::from(sample(600_000)) << 16);
        let before = transport.downloaded.load(Ordering::SeqCst);
        decoder.seek(0.0).unwrap();
        decoded.clear();
        decoder
            .decode_next_i32(|samples| decoded.extend_from_slice(samples))
            .unwrap()
            .unwrap();
        assert_eq!(decoded[0], i32::from(sample(0)) << 16);
        assert_eq!(transport.downloaded.load(Ordering::SeqCst), before);
    }

    #[test]
    fn fetching_a_hole_does_not_verify_unconsumed_chunks_or_overlap_next_chunk() {
        let (dir, cache, key) = cache(32);
        cache.admit(&key, 16, DiskCache::now()).unwrap();
        let lease = cache.lease(&key, DiskCache::now()).unwrap();
        lease.write(0, b"abcd", DiskCache::now()).unwrap();
        // Corrupt the only payload file before adding the later valid chunk.
        let chunk = std::fs::read_dir(dir.path().join("cache"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "chunk")
            })
            .unwrap();
        std::fs::write(chunk, b"wxyz").unwrap();
        lease.write(8, b"ijkl", DiskCache::now()).unwrap();
        drop(lease);
        let transport = SlowTransport::new(b"abcdefghijklmnop".to_vec());
        let (mut source, _) = ProgressiveSource::open(
            cache,
            key,
            version(16),
            Some(transport.clone()),
            PlaybackConfig {
                chunk_bytes: 16,
                ..Default::default()
            },
        )
        .unwrap();
        source.seek(SeekFrom::Start(4)).unwrap();
        let mut bytes = [0; 4];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"efgh");
        assert_eq!(transport.downloaded.load(Ordering::SeqCst), 4);
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ijkl");
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        source.seek(SeekFrom::Start(0)).unwrap();
        let error = source.read(&mut bytes).unwrap_err();
        assert!(matches!(
            error.get_ref().unwrap().downcast_ref::<PlaybackError>(),
            Some(PlaybackError::Cache(CacheError::Corrupt(_)))
        ));
    }

    #[test]
    fn offline_holes_are_errors_not_eof_and_cached_ranges_are_seekable() {
        let (_dir, cache, key) = cache(32);
        cache.admit(&key, 16, DiskCache::now()).unwrap();
        cache
            .lease(&key, DiskCache::now())
            .unwrap()
            .write(0, b"abcd", DiskCache::now())
            .unwrap();
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key.clone(),
            version(16),
            None,
            PlaybackConfig::default(),
        )
        .unwrap();
        let mut bytes = [0; 4];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"abcd");
        assert_eq!(
            source.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        source.seek(SeekFrom::Start(0)).unwrap();
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"abcd");
        assert!(source.seek(SeekFrom::End(1)).is_err());
        source.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(source.read(&mut bytes).unwrap(), 0);
        assert!(
            cache
                .availability(&key, DiskCache::now())
                .unwrap()
                .requires_validation
        );
    }

    #[test]
    fn partially_cached_audio_decodes_then_reports_offline_hole_not_track_end() {
        let bytes = wav(200_000);
        let (_dir, cache, key) = cache(8192);
        cache
            .admit(&key, bytes.len() as u64, DiskCache::now())
            .unwrap();
        cache
            .lease(&key, DiskCache::now())
            .unwrap()
            .write(0, &bytes[..8192], DiskCache::now())
            .unwrap();
        let (source, _) = ProgressiveSource::open(
            cache,
            key,
            version(bytes.len()),
            None,
            PlaybackConfig::default(),
        )
        .unwrap();
        let mut decoder =
            symphonium::AudioDecoder::open_source(Box::new(source), Some("wav")).unwrap();
        let mut decoded = Vec::new();
        decoder
            .decode_next(|samples| decoded.extend_from_slice(samples))
            .unwrap()
            .unwrap();
        assert_eq!(decoded[0], f32::from(sample(0)) / 32768.0);
        for _ in 0..20 {
            match decoder.decode_next(|_| {}) {
                Ok(Some(_)) => {}
                Ok(None) => panic!("an offline hole was misreported as EOF"),
                Err(symphonium::player::PlayerError::Source(error)) => {
                    assert_eq!(error.kind(), io::ErrorKind::NotConnected);
                    return;
                }
                Err(error) => panic!("unexpected error: {error}"),
            }
        }
        panic!("decoder did not encounter the offline hole");
    }

    #[test]
    fn transient_retry_is_bounded_and_publishes_only_successful_bytes() {
        let transport = SlowTransport::new(vec![42; 128]);
        transport.failures.store(2, Ordering::SeqCst);
        let (_dir, cache, key) = cache(128);
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key,
            version(128),
            Some(transport.clone()),
            PlaybackConfig {
                chunk_bytes: 32,
                ..Default::default()
            },
        )
        .unwrap();
        let mut bytes = [0; 32];
        source.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [42; 32]);
        assert_eq!(transport.calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.used_bytes().unwrap(), 32);
    }

    #[test]
    fn cancellation_and_deadline_interrupt_network_and_do_not_publish() {
        for cancel in [true, false] {
            let transport = Arc::new(SlowTransport {
                delay: Duration::from_secs(10),
                ..SlowTransport::new(vec![1; 32]).as_ref().clone_for_test()
            });
            let (_dir, cache, key) = cache(32);
            let (mut source, control) = ProgressiveSource::open(
                cache.clone(),
                key,
                version(32),
                Some(transport),
                PlaybackConfig {
                    read_timeout: Duration::from_millis(100),
                    ..Default::default()
                },
            )
            .unwrap();
            let stopper = if cancel {
                Some(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(20));
                    control.cancel();
                }))
            } else {
                None
            };
            let start = Instant::now();
            let error = source.read(&mut [0; 1]).unwrap_err();
            assert_eq!(
                error.kind(),
                if cancel {
                    io::ErrorKind::Other
                } else {
                    io::ErrorKind::TimedOut
                }
            );
            assert!(start.elapsed() < Duration::from_secs(1));
            assert_eq!(cache.used_bytes().unwrap(), 0);
            if let Some(stopper) = stopper {
                stopper.join().unwrap();
            }
        }
    }

    impl SlowTransport {
        fn clone_for_test(&self) -> Self {
            Self {
                bytes: self.bytes.clone(),
                downloaded: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                failures: AtomicUsize::new(0),
                delay: self.delay,
                changed: self.changed,
            }
        }
    }

    #[test]
    fn superseding_request_cancels_old_generation_without_publishing() {
        let mut slow = SlowTransport::new(vec![1; 32]).as_ref().clone_for_test();
        slow.delay = Duration::from_secs(10);
        let (_dir, cache, key) = cache(32);
        let (mut source, control) = ProgressiveSource::open(
            cache.clone(),
            key,
            version(32),
            Some(Arc::new(slow)),
            PlaybackConfig::default(),
        )
        .unwrap();
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            control.supersede();
        });
        assert!(source.read(&mut [0; 1]).is_err());
        stopper.join().unwrap();
        assert_eq!(cache.used_bytes().unwrap(), 0);
    }

    #[test]
    fn version_change_invalidates_and_never_splices_bytes() {
        let mut changed = SlowTransport::new(vec![1; 32]).as_ref().clone_for_test();
        changed.changed = true;
        let (_dir, cache, key) = cache(32);
        cache.admit(&key, 32, DiskCache::now()).unwrap();
        cache
            .lease(&key, DiskCache::now())
            .unwrap()
            .write(0, &[7; 8], DiskCache::now())
            .unwrap();
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key.clone(),
            version(32),
            Some(Arc::new(changed)),
            PlaybackConfig::default(),
        )
        .unwrap();
        let mut old = [0; 8];
        source.read_exact(&mut old).unwrap();
        assert_eq!(old, [7; 8]);
        assert!(source.read(&mut [0; 1]).is_err());
        assert_eq!(cache.used_bytes().unwrap(), 8);
        assert_eq!(
            cache.availability(&key, DiskCache::now()).unwrap().state,
            CacheState::Invalidated
        );
    }

    #[test]
    fn capacity_exhaustion_is_explicit_and_never_overruns_budget() {
        let transport = SlowTransport::new(vec![1; 32]);
        let (_dir, cache, key) = cache(8);
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key,
            version(32),
            Some(transport),
            PlaybackConfig::default(),
        )
        .unwrap();
        let error = source.read(&mut [0; 1]).unwrap_err();
        let error = error
            .get_ref()
            .unwrap()
            .downcast_ref::<PlaybackError>()
            .unwrap();
        assert!(matches!(
            error,
            PlaybackError::Cache(CacheError::Capacity { .. })
        ));
        assert_eq!(cache.used_bytes().unwrap(), 0);
    }

    #[test]
    fn rotates_a_file_larger_than_budget_and_refetches_retired_seek_bytes() {
        let bytes: Vec<u8> = (0..=255).collect();
        let transport = SlowTransport::new(bytes.clone());
        let (_dir, cache, key) = cache(64);
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key.clone(),
            version(bytes.len()),
            Some(transport.clone()),
            PlaybackConfig {
                chunk_bytes: 32,
                ..Default::default()
            },
        )
        .unwrap();
        let mut played = vec![0; bytes.len()];
        source.read_exact(&mut played).unwrap();
        assert_eq!(played, bytes);
        assert!(cache.used_bytes().unwrap() <= 64);
        let coverage = cache.availability(&key, DiskCache::now()).unwrap();
        assert_eq!(coverage.state, CacheState::Partial);
        assert!(!coverage.ranges.iter().any(|range| range.contains(&0)));
        assert_eq!(source.read(&mut [0; 1]).unwrap(), 0);
        let before = transport.calls.load(Ordering::SeqCst);
        source.seek(SeekFrom::Start(0)).unwrap();
        let mut sought = [0; 32];
        source.read_exact(&mut sought).unwrap();
        assert_eq!(&sought, &bytes[..32]);
        assert!(transport.calls.load(Ordering::SeqCst) > before);
        assert!(cache.used_bytes().unwrap() <= 64);
    }

    struct TestResolver {
        url: reqwest::Url,
        version: RemoteVersion,
        resolutions: AtomicUsize,
        checks: AtomicUsize,
        change_at_check: AtomicUsize,
    }

    impl DownloadResolver for TestResolver {
        fn version(&self) -> ResolveFuture<'_, RemoteVersion> {
            Box::pin(async {
                let check = self.checks.fetch_add(1, Ordering::SeqCst);
                let mut version = self.version.clone();
                if check >= self.change_at_check.load(Ordering::SeqCst) {
                    version.generation = "v2".into();
                }
                Ok(version)
            })
        }

        fn url(&self) -> ResolveFuture<'_, reqwest::Url> {
            Box::pin(async {
                self.resolutions.fetch_add(1, Ordering::SeqCst);
                Ok(self.url.clone())
            })
        }
    }

    fn http_transport(
        server: &MockServer,
        size: usize,
        changed: bool,
    ) -> (GraphTransport, Arc<TestResolver>) {
        let resolver = Arc::new(TestResolver {
            url: format!("{}/download?signed=mock-secret", server.uri())
                .parse()
                .unwrap(),
            version: version(size),
            resolutions: AtomicUsize::new(0),
            checks: AtomicUsize::new(0),
            change_at_check: AtomicUsize::new(if changed { 1 } else { usize::MAX }),
        });
        let transport = GraphTransport {
            resolver: resolver.clone(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            signed_url: tokio::sync::Mutex::new(None),
        };
        (transport, resolver)
    }

    #[tokio::test]
    async fn default_ranges_amortize_metadata_and_reuse_signed_url_with_exact_bytes() {
        let server = MockServer::start().await;
        let bytes: Vec<u8> = (0..2 * 1024 * 1024 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let size = bytes.len();
        let ranges = [
            0..1024 * 1024,
            1024 * 1024..2 * 1024 * 1024,
            2 * 1024 * 1024..size,
        ];
        for range in &ranges {
            Mock::given(method("GET"))
                .and(path("/download"))
                .and(header(
                    "range",
                    format!("bytes={}-{}", range.start, range.end - 1),
                ))
                .respond_with(
                    ResponseTemplate::new(206)
                        .insert_header(
                            "content-range",
                            format!("bytes {}-{}/{size}", range.start, range.end - 1),
                        )
                        .set_body_bytes(bytes[range.clone()].to_vec()),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let (transport, resolver) = http_transport(&server, size, false);
        let expected = bytes.clone();
        tokio::task::spawn_blocking(move || {
            let (_dir, cache, key) = cache(size as u64);
            let (mut source, _) = ProgressiveSource::open(
                cache.clone(),
                key,
                version(size),
                Some(Arc::new(transport)),
                PlaybackConfig::default(),
            )
            .unwrap();
            let mut first = [0; 1];
            source.read_exact(&mut first).unwrap();
            assert_eq!(first[0], expected[0]);
            assert_eq!(cache.used_bytes().unwrap(), 1024 * 1024);
            // An uncached seek fetches just its range, then a cached seek is free.
            source
                .seek(SeekFrom::Start((2 * 1024 * 1024) as u64))
                .unwrap();
            let mut tail = [0; 123];
            source.read_exact(&mut tail).unwrap();
            assert_eq!(tail, expected[2 * 1024 * 1024..]);
            source.seek(SeekFrom::Start(0)).unwrap();
            let mut played = vec![0; size];
            source.read_exact(&mut played).unwrap();
            assert_eq!(played, expected);
            assert_eq!(cache.used_bytes().unwrap(), size as u64);
        })
        .await
        .unwrap();
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.checks.load(Ordering::SeqCst), 6);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn reused_url_revalidates_generation_and_never_publishes_changed_range() {
        let server = MockServer::start().await;
        for (range, body) in [("0-3", b"abcd"), ("4-7", b"efgh")] {
            Mock::given(method("GET"))
                .and(path("/download"))
                .and(header("range", format!("bytes={range}")))
                .respond_with(
                    ResponseTemplate::new(206)
                        .insert_header("content-range", format!("bytes {range}/12"))
                        .set_body_bytes(body.to_vec()),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let (transport, resolver) = http_transport(&server, 12, false);
        resolver.change_at_check.store(3, Ordering::SeqCst);
        tokio::task::spawn_blocking(move || {
            let (_dir, cache, key) = cache(12);
            let (mut source, _) = ProgressiveSource::open(
                cache.clone(),
                key.clone(),
                version(12),
                Some(Arc::new(transport)),
                PlaybackConfig {
                    chunk_bytes: 4,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut first = [0; 4];
            source.read_exact(&mut first).unwrap();
            assert_eq!(&first, b"abcd");
            let error = source.read(&mut [0; 4]).unwrap_err();
            assert!(matches!(
                error.get_ref().unwrap().downcast_ref::<PlaybackError>(),
                Some(PlaybackError::VersionChanged)
            ));
            assert_eq!(cache.used_bytes().unwrap(), 4);
            assert_eq!(
                cache.availability(&key, DiskCache::now()).unwrap().state,
                CacheState::Invalidated
            );
        })
        .await
        .unwrap();
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.checks.load(Ordering::SeqCst), 4);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn aged_url_is_resolved_again_before_download() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 0-3/12")
                    .set_body_bytes(b"abcd".to_vec()),
            )
            .expect(2)
            .mount(&server)
            .await;
        let (transport, resolver) = http_transport(&server, 12, false);
        let cancellation = CancellationToken::new();
        assert_eq!(
            transport
                .fetch(&version(12), 0..4, &cancellation)
                .await
                .unwrap(),
            b"abcd"
        );
        transport.signed_url.lock().await.as_mut().unwrap().1 = Instant::now() - SIGNED_URL_MAX_AGE;
        assert_eq!(
            transport
                .fetch(&version(12), 0..4, &cancellation)
                .await
                .unwrap(),
            b"abcd"
        );
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 2);
        assert_eq!(resolver.checks.load(Ordering::SeqCst), 4);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn http_206_validates_exact_range_size_and_unauthenticated_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .and(header("range", "bytes=4-7"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 4-7/12")
                    .set_body_bytes(b"efgh".to_vec()),
            )
            .mount(&server)
            .await;
        let (transport, _) = http_transport(&server, 12, false);
        assert_eq!(
            transport
                .fetch(&version(12), 4..8, &CancellationToken::new())
                .await
                .unwrap(),
            b"efgh"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests[0].headers.get("authorization").is_none());
        assert!(requests[0].headers.get("cookie").is_none());
    }

    #[tokio::test]
    async fn http_200_fallback_discards_byte_zero_prefix_without_full_file_staging() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abcdefghijkl".to_vec()))
            .mount(&server)
            .await;
        let (transport, _) = http_transport(&server, 12, false);
        assert_eq!(
            transport
                .fetch(&version(12), 4..8, &CancellationToken::new())
                .await
                .unwrap(),
            b"efgh"
        );
    }

    #[tokio::test]
    async fn expired_signed_url_is_resolved_once_more_then_bounded() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let (transport, resolver) = http_transport(&server, 12, false);
        assert!(matches!(
            transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await,
            Err(PlaybackError::Expired)
        ));
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 2);
        assert!(transport.signed_url.lock().await.is_none());
        assert!(matches!(
            transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await,
            Err(PlaybackError::Expired)
        ));
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 4);
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn expired_url_refresh_recovers_without_changing_generation() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let responses = calls.clone();
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(move |_: &wiremock::Request| {
                if responses.fetch_add(1, Ordering::SeqCst) == 0 {
                    ResponseTemplate::new(403)
                } else {
                    ResponseTemplate::new(206)
                        .insert_header("content-range", "bytes 0-3/12")
                        .set_body_bytes(b"abcd".to_vec())
                }
            })
            .mount(&server)
            .await;
        let (transport, resolver) = http_transport(&server, 12, false);
        assert_eq!(
            transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await
                .unwrap(),
            b"abcd"
        );
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn transient_exhaustion_is_not_eof_and_does_not_publish() {
        let transport = SlowTransport::new(vec![1; 32]);
        transport.failures.store(10, Ordering::SeqCst);
        let (_dir, cache, key) = cache(32);
        let (mut source, _) = ProgressiveSource::open(
            cache.clone(),
            key,
            version(32),
            Some(transport.clone()),
            PlaybackConfig {
                retries: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let error = source.read(&mut [0; 1]).unwrap_err();
        assert!(matches!(
            error.get_ref().unwrap().downcast_ref::<PlaybackError>(),
            Some(PlaybackError::Network)
        ));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(cache.used_bytes().unwrap(), 0);
    }

    #[test]
    fn fetch_state_reports_stall_then_ready_without_claiming_playback() {
        let mut slow = SlowTransport::new(vec![1; 32]).as_ref().clone_for_test();
        slow.delay = Duration::from_millis(100);
        let (_dir, cache, key) = cache(32);
        let (mut source, control) = ProgressiveSource::open(
            cache,
            key,
            version(32),
            Some(Arc::new(slow)),
            PlaybackConfig::default(),
        )
        .unwrap();
        let reader = thread::spawn(move || {
            source.read_exact(&mut [0; 1]).unwrap();
            source
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while control.state() == FetchState::Idle && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(control.state(), FetchState::Fetching);
        let _source = reader.join().unwrap();
        assert_eq!(control.state(), FetchState::Ready);
    }

    #[tokio::test]
    async fn http_malformed_range_or_generation_change_is_not_published() {
        for changed in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/download"))
                .respond_with(
                    ResponseTemplate::new(206)
                        .insert_header(
                            "content-range",
                            if changed {
                                "bytes 0-3/12"
                            } else {
                                "bytes 0-3/13"
                            },
                        )
                        .set_body_bytes(b"abcd".to_vec()),
                )
                .mount(&server)
                .await;
            let (transport, _) = http_transport(&server, 12, changed);
            let result = transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await;
            assert!(if changed {
                matches!(result, Err(PlaybackError::VersionChanged))
            } else {
                matches!(result, Err(PlaybackError::InvalidResponse))
            });
        }
    }

    #[tokio::test]
    async fn http_cancellation_interrupts_a_stalled_download() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let responses = calls.clone();
        Mock::given(method("GET"))
            .and(path("/download"))
            .respond_with(move |_: &wiremock::Request| {
                let response = ResponseTemplate::new(206)
                    .insert_header("content-range", "bytes 0-3/12")
                    .set_body_bytes(b"abcd".to_vec());
                if responses.fetch_add(1, Ordering::SeqCst) == 1 {
                    response.set_delay(Duration::from_secs(10))
                } else {
                    response
                }
            })
            .mount(&server)
            .await;
        let (transport, resolver) = http_transport(&server, 12, false);
        assert_eq!(
            transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await
                .unwrap(),
            b"abcd"
        );
        let cancellation = CancellationToken::new();
        let cancel = cancellation.clone();
        let observed = calls.clone();
        let started = Instant::now();
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(1);
            while observed.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            cancel.cancel();
        });
        assert!(matches!(
            transport.fetch(&version(12), 0..4, &cancellation).await,
            Err(PlaybackError::Cancelled)
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.checks.load(Ordering::SeqCst), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            transport
                .fetch(&version(12), 0..4, &CancellationToken::new())
                .await
                .unwrap(),
            b"abcd"
        );
        assert_eq!(resolver.resolutions.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.checks.load(Ordering::SeqCst), 5);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }
}
