//! Reopenable progressive input shared by CLI and GUI.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use soundstore::catalog::OneDriveIdentity;
use tokio_util::sync::CancellationToken;

use super::CloudTrack;
use super::cache::{CacheKey, DiskCache};
use super::playback::{
    GraphTransport, PlaybackConfig, PlaybackControl, ProgressiveSource, RemoteVersion,
};

/// A pinned, typed cloud source. Reopening never mixes content generations.
pub struct CloudSourceFactory {
    cache: DiskCache,
    key: CacheKey,
    version: RemoteVersion,
    transport: Option<Arc<dyn super::playback::RangeTransport>>,
    cancellation: CancellationToken,
    controls: Mutex<Vec<PlaybackControl>>,
    reader_epoch: AtomicU64,
}

impl CloudSourceFactory {
    /// Construct without probing/reading audio. Cache opening belongs on a worker.
    pub fn new(
        track: &CloudTrack,
        cache: DiskCache,
        graph: Option<Arc<onedrive::GraphClient>>,
        cancellation: CancellationToken,
    ) -> anyhow::Result<Self> {
        let generation = track
            .c_tag
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Sync this track to obtain its content version"))?;
        let size = track
            .size_bytes
            .and_then(|size| u64::try_from(size).ok())
            .ok_or_else(|| anyhow::anyhow!("Sync this track to obtain its content size"))?;
        Ok(Self {
            key: CacheKey::from_catalog(&track.identity, &generation)?,
            version: RemoteVersion { generation, size },
            transport: graph
                .map(|graph| {
                    GraphTransport::new(
                        graph,
                        track.identity.source.drive_id.clone(),
                        track.identity.item_id.clone(),
                    )
                    .map(|transport| {
                        Arc::new(transport) as Arc<dyn super::playback::RangeTransport>
                    })
                })
                .transpose()?,
            cache,
            cancellation,
            controls: Mutex::new(Vec::new()),
            reader_epoch: AtomicU64::new(0),
        })
    }

    /// Interrupt current readers (including network waits), retaining verified chunks.
    pub fn cancel(&self) {
        self.reader_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(controls) = self.controls.lock() {
            for control in controls.iter() {
                control.cancel();
            }
        }
    }
}

impl symphonium::player::SourceFactory for CloudSourceFactory {
    fn cancel(&self) {
        CloudSourceFactory::cancel(self);
    }
    fn open(
        &self,
    ) -> Result<Box<dyn symphonium::player::MediaSource>, symphonium::player::PlayerError> {
        let epoch = self.reader_epoch.load(Ordering::Acquire);
        if self.cancellation.is_cancelled() {
            return Err(symphonium::player::PlayerError::SourceRead(
                "Cloud source cancelled".into(),
            ));
        }
        let (reader, control) = ProgressiveSource::open(
            self.cache.clone(),
            self.key.clone(),
            self.version.clone(),
            self.transport.clone(),
            PlaybackConfig::default(),
        )
        .map_err(|error| symphonium::player::PlayerError::SourceRead(error.to_string()))?;
        let mut controls = self.controls.lock().map_err(|_| {
            symphonium::player::PlayerError::SourceRead("Cloud control unavailable".into())
        })?;
        if self.cancellation.is_cancelled() || epoch != self.reader_epoch.load(Ordering::Acquire) {
            control.cancel();
            return Err(symphonium::player::PlayerError::SourceRead(
                "Cloud source cancelled".into(),
            ));
        }
        for old in controls.drain(..) {
            old.cancel();
        }
        controls.push(control);
        Ok(Box::new(reader))
    }
}

/// Encode an application identity, not a path, for the engine's opaque identity field.
pub fn engine_identity(identity: &OneDriveIdentity) -> String {
    serde_json::to_string(identity).expect("OneDrive identity contains only strings")
}

/// Adapt typed cloud input to the engine without inventing a local locator.
pub fn queue_source(
    track: &CloudTrack,
    factory: Arc<CloudSourceFactory>,
) -> symphonium::player::RemoteSource {
    symphonium::player::RemoteSource {
        identity: engine_identity(&track.identity),
        extension: track
            .title
            .as_deref()
            .and_then(|title| title.rsplit_once('.'))
            .map(|(_, extension)| extension.to_owned()),
        factory,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundstore::catalog::{CloudItemState, OneDriveSource, SourceIdentity};
    use std::io::{Read, Seek, SeekFrom};
    use symphonium::player::SourceFactory;

    fn track() -> CloudTrack {
        CloudTrack {
            identity: OneDriveIdentity {
                source: OneDriveSource {
                    account_namespace: "account".into(),
                    drive_id: "drive".into(),
                },
                item_id: "7".into(),
            },
            display_path: None,
            title: Some("track.wav".into()),
            size_bytes: Some(100),
            state: CloudItemState::Available,
            c_tag: Some("generation".into()),
        }
    }

    #[test]
    fn cloud_queue_identity_cannot_collide_with_local_track_or_become_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(
            super::super::cache::CacheConfig::new(directory.path().to_owned()),
            DiskCache::now(),
        )
        .unwrap();
        let track = track();
        let cancellation = CancellationToken::new();
        let factory =
            Arc::new(CloudSourceFactory::new(&track, cache, None, cancellation.clone()).unwrap());
        let remote = queue_source(&track, factory.clone());
        let mut queue = symphonium::player::PlayQueue::new();
        queue.add(symphonium::player::QueueItem::from_path(
            std::path::PathBuf::from("local.wav"),
        ));
        queue.add(symphonium::player::QueueItem::from_source(
            remote,
            Default::default(),
        ));
        assert!(queue.skip_forward().unwrap().path.is_some());
        let item = queue.skip_forward().unwrap();
        assert!(item.path.is_none());
        assert_eq!(
            item.source.as_ref().unwrap().identity,
            engine_identity(&track.identity)
        );
        assert_ne!(
            SourceIdentity::Local { track_id: 7 },
            SourceIdentity::OneDrive(track.identity)
        );
        assert!(queue.previous().unwrap().path.is_some());
        cancellation.cancel();
        assert!(factory.open().is_err());
    }

    #[test]
    fn cloud_source_reopens_from_cached_ranges_and_advances_as_pathless_queue_item() {
        let directory = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(
            super::super::cache::CacheConfig::new(directory.path().to_owned()),
            DiskCache::now(),
        )
        .unwrap();
        let track = track();
        let bytes = wav_bytes();
        let key = CacheKey::from_catalog(&track.identity, "generation").unwrap();
        cache
            .admit(&key, bytes.len() as u64, DiskCache::now())
            .unwrap();
        cache
            .lease(&key, DiskCache::now())
            .unwrap()
            .write(0, &bytes, DiskCache::now())
            .unwrap();

        let factory = Arc::new(
            CloudSourceFactory::new(
                &CloudTrack {
                    size_bytes: Some(bytes.len() as i64),
                    ..track.clone()
                },
                cache,
                None,
                CancellationToken::new(),
            )
            .unwrap(),
        );
        let mut first = factory.open().unwrap();
        let mut header = [0; 12];
        first.read_exact(&mut header).unwrap();
        assert_eq!(&header[..4], b"RIFF");

        let mut reopened = factory.open().unwrap();
        reopened.seek(SeekFrom::Start(44)).unwrap();
        let mut sample = [0; 2];
        reopened.read_exact(&mut sample).unwrap();
        assert_eq!(i16::from_le_bytes(sample), 1);

        let remote = queue_source(&track, factory.clone());
        let mut queue = symphonium::player::PlayQueue::new();
        queue.add(symphonium::player::QueueItem::from_path(
            std::path::PathBuf::from("local.wav"),
        ));
        queue.add(symphonium::player::QueueItem::from_source(
            remote,
            Default::default(),
        ));
        queue.add(symphonium::player::QueueItem::from_source(
            symphonium::player::RemoteSource {
                identity: "second-remote-item".into(),
                extension: Some("wav".into()),
                factory,
            },
            Default::default(),
        ));
        assert!(queue.skip_forward().unwrap().path.is_some());
        assert!(queue.skip_forward().unwrap().path.is_none());
        let second = queue.skip_forward().unwrap();
        assert!(second.path.is_none());
        assert_eq!(
            second.source.as_ref().unwrap().identity,
            "second-remote-item"
        );
        assert!(queue.previous().unwrap().path.is_none());
    }

    fn wav_bytes() -> Vec<u8> {
        let samples = 32_u32;
        let mut bytes = Vec::with_capacity((44 + samples * 2) as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1000_u32.to_le_bytes());
        bytes.extend_from_slice(&2000_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples * 2).to_le_bytes());
        for sample in 1_i16..=32 {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn factory_cancel_interrupts_pending_read_without_publishing_and_can_reopen() {
        use super::super::playback::{FetchFuture, PlaybackError, RangeTransport};
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        struct PendingTransport(AtomicBool);
        impl RangeTransport for PendingTransport {
            fn fetch<'a>(
                &'a self,
                _: &'a RemoteVersion,
                _: std::ops::Range<u64>,
                cancellation: &'a CancellationToken,
            ) -> FetchFuture<'a> {
                Box::pin(async move {
                    self.0.store(true, Ordering::Release);
                    cancellation.cancelled().await;
                    Err(PlaybackError::Cancelled)
                })
            }
        }

        let directory = tempfile::tempdir_in(".").unwrap();
        let cache = DiskCache::open(
            super::super::cache::CacheConfig::new(directory.path().to_owned()),
            DiskCache::now(),
        )
        .unwrap();
        let transport = Arc::new(PendingTransport(AtomicBool::new(false)));
        let mut factory =
            CloudSourceFactory::new(&track(), cache.clone(), None, CancellationToken::new())
                .unwrap();
        factory.transport = Some(transport.clone());
        let factory = Arc::new(factory);
        let mut reader = factory.open().unwrap();
        let pending = std::thread::spawn(move || {
            let mut bytes = [0xaa; 4];
            let result = reader.read_exact(&mut bytes);
            (result, bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !transport.0.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(transport.0.load(Ordering::Acquire));
        let cancelled_at = Instant::now();
        factory.cancel();
        let (result, bytes) = pending.join().unwrap();
        let elapsed = cancelled_at.elapsed();
        let cancellation_bound = Duration::from_secs(1);
        eprintln!(
            "Factory pending-read cancellation: {elapsed:?}; asserted bound: {cancellation_bound:?}; configured read deadline: {:?}",
            PlaybackConfig::default().read_timeout
        );
        assert!(
            elapsed < cancellation_bound,
            "Factory cancellation exceeded {cancellation_bound:?}: {elapsed:?}"
        );
        assert!(result.is_err());
        assert_eq!(bytes, [0xaa; 4]);
        assert!(
            cache
                .availability(&factory.key, DiskCache::now())
                .unwrap()
                .ranges
                .is_empty()
        );
        assert!(factory.open().is_ok());
    }
}
