use super::*;

struct Fixture(PathBuf, Option<tempfile::TempDir>);

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("music-minder-cache-tests-")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        Self(directory.path().to_path_buf(), Some(directory))
    }

    fn config(&self, max_bytes: u64, max_age_seconds: u64) -> CacheConfig {
        CacheConfig {
            root: self.0.clone(),
            max_bytes,
            max_age_seconds,
        }
    }

    fn open(&self, max_bytes: u64, max_age_seconds: u64) -> DiskCache {
        DiskCache::open(self.config(max_bytes, max_age_seconds), 0).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.1.take().unwrap().close().unwrap();
    }
}

fn key(item: &str, generation: &str) -> CacheKey {
    CacheKey::new("account", "drive", item, generation).unwrap()
}

fn put(cache: &DiskCache, key: &CacheKey, bytes: &[u8], now: u64) {
    cache.admit(key, bytes.len() as u64, now).unwrap();
    cache.lease(key, now).unwrap().write(0, bytes, now).unwrap();
}

#[test]
fn cache_ownership_subprocess() {
    let Some(root) = std::env::var_os("MUSIC_MINDER_TEST_CACHE_ROOT") else {
        return;
    };
    let result = DiskCache::open(CacheConfig::new(PathBuf::from(root)), 0);
    if std::env::var_os("MUSIC_MINDER_TEST_CACHE_OPEN").is_some() {
        let cache = result.unwrap();
        let lease = cache.lease(&key("track", "v1"), 0).unwrap();
        let mut bytes = [0; 4];
        assert_eq!(lease.read_at(0, &mut bytes, 0).unwrap(), 4);
        assert_eq!(&bytes, b"abcd");
    } else {
        assert!(matches!(result, Err(CacheError::AlreadyOpen)));
    }
}

#[test]
fn exclusive_process_owner_precedes_recovery_and_survives_handles_and_leases() {
    let fixture = Fixture::new();
    let cache = fixture.open(8, 100);
    let key = key("track", "v1");
    put(&cache, &key, b"abcd", 0);
    let clone = cache.clone();
    let lease = cache.lease(&key, 0).unwrap();
    let pending = manifest_path(&fixture.0, 999).with_extension("pending");
    fs::write(&pending, b"live unpublished data").unwrap();
    let run_child = |can_open| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cloud::cache::tests::cache_ownership_subprocess",
                "--nocapture",
            ])
            .env("MUSIC_MINDER_TEST_CACHE_ROOT", &fixture.0)
            .env_remove("MUSIC_MINDER_TEST_CACHE_OPEN");
        if can_open {
            command.env("MUSIC_MINDER_TEST_CACHE_OPEN", "1");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "child failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    };
    drop(cache);
    run_child(false);
    assert_eq!(fs::read(&pending).unwrap(), b"live unpublished data");
    drop(clone);
    run_child(false);
    assert_eq!(fs::read(&pending).unwrap(), b"live unpublished data");
    let mut bytes = [0; 4];
    lease.read_at(0, &mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"abcd");
    drop(lease);
    run_child(true);
    assert!(!pending.exists());
    assert!(fixture.0.join(LOCK_FILENAME).is_file());
    let reopened = fixture.open(8, 100);
    assert_eq!(reopened.used_bytes().unwrap(), 4);
}

#[test]
fn hole_planning_uses_metadata_but_consumption_and_recovery_verify_payload() {
    let fixture = Fixture::new();
    let config = fixture.config(8, 100);
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    let key = key("track", "v1");
    cache.admit(&key, 16, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    assert_eq!(lease.next_cached_offset(0).unwrap(), None);
    lease.write(0, b"abcd", 0).unwrap();
    lease.write(8, b"ijkl", 0).unwrap();
    let inner = cache.lock().unwrap();
    let chunk = &inner.manifest.entries[key.id()].chunks[0];
    fs::write(chunk_path(&inner.config.root, key.id(), chunk), b"wxyz").unwrap();
    drop(inner);

    assert_eq!(lease.next_cached_offset(4).unwrap(), Some(8));
    assert_eq!(lease.next_cached_offset(7).unwrap(), Some(8));
    assert_eq!(lease.next_cached_offset(8).unwrap(), None);
    assert_eq!(lease.next_cached_offset(16).unwrap(), None);
    assert!(matches!(
        lease.next_cached_offset(17),
        Err(CacheError::InvalidInput(_))
    ));
    assert!(matches!(
        lease.read_at(0, &mut [0; 4], 0),
        Err(CacheError::Corrupt(_))
    ));
    assert!(matches!(
        cache.availability(&key, 0),
        Err(CacheError::Corrupt(_))
    ));
    drop(lease);
    drop(cache);
    assert!(matches!(
        DiskCache::open(config, 0),
        Err(CacheError::Corrupt(_))
    ));
}

#[test]
fn coverage_holes_partial_reads_bounds_and_overlap() {
    let fixture = Fixture::new();
    let cache = fixture.open(8, 30);
    let key = key("../../display-name", "content-v1");
    cache.admit(&key, 12, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    lease.write(8, b"ijkl", 1).unwrap();
    assert_eq!(cache.used_bytes().unwrap(), 4);
    assert_eq!(
        cache.availability(&key, 1).unwrap().ranges,
        [Range { start: 8, end: 12 }]
    );
    let mut buffer = [0; 12];
    assert!(matches!(
        lease.read_at(0, &mut buffer, 1),
        Err(CacheError::MissingRange)
    ));
    lease.write(0, b"abcd", 2).unwrap();
    assert_eq!(lease.read_at(0, &mut buffer, 2).unwrap(), 4);
    assert_eq!(&buffer[..4], b"abcd");
    assert_eq!(lease.read_at(9, &mut buffer, 2).unwrap(), 3);
    assert_eq!(&buffer[..3], b"jkl");
    assert_eq!(lease.read_at(12, &mut buffer, 2).unwrap(), 0);
    assert!(matches!(
        lease.read_at(13, &mut buffer, 2),
        Err(CacheError::InvalidInput(_))
    ));
    assert!(matches!(
        lease.write(3, b"overlap", 2),
        Err(CacheError::Overlap)
    ));
    for (offset, bytes) in [(u64::MAX, &b"x"[..]), (12, &b"x"[..]), (0, &b""[..])] {
        assert!(matches!(
            lease.write(offset, bytes, 2),
            Err(CacheError::InvalidInput(_))
        ));
    }
    assert_eq!(
        cache.availability(&key, 2).unwrap().state,
        CacheState::Partial
    );
    assert_eq!(cache.used_bytes().unwrap(), 8);
    assert!(fs::read_dir(&fixture.0).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("display-name")
    }));
}

#[test]
fn contiguous_chunks_complete_and_freshness_requires_explicit_provider_check() {
    let fixture = Fixture::new();
    let cache = fixture.open(6, 10);
    let key = key("track", "generation");
    cache.admit(&key, 6, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    lease.write(3, b"def", 1).unwrap();
    lease.write(0, b"abc", 1).unwrap();
    let mut bytes = [0; 6];
    assert_eq!(lease.read_at(0, &mut bytes, 2).unwrap(), 6);
    assert_eq!(&bytes, b"abcdef");
    let availability = cache.availability(&key, 2).unwrap();
    assert_eq!(availability.state, CacheState::Complete);
    assert_eq!(availability.ranges, [Range { start: 0, end: 6 }]);
    assert!(availability.requires_validation);
    cache.validate_generation(&key, "generation", 6, 2).unwrap();
    assert!(!cache.availability(&key, 11).unwrap().requires_validation);
    assert!(cache.availability(&key, 12).unwrap().requires_validation);
    assert_eq!(cache.evict(12).unwrap(), 0);
    drop(lease);
    assert_eq!(cache.evict(12).unwrap(), 1);
}

#[test]
fn exact_cap_lru_and_oversized_admission_do_not_destroy_eligible_content() {
    let fixture = Fixture::new();
    let cache = fixture.open(6, 100);
    let a = key("a", "v1");
    let b = key("b", "v1");
    let c = key("c", "v1");
    put(&cache, &a, b"aaa", 1);
    put(&cache, &b, b"bbb", 2);
    // Touch a so b is the least-recently-used entry.
    drop(cache.lease(&a, 3).unwrap());
    cache.admit(&c, 7, 4).unwrap();
    let lease = cache.lease(&c, 4).unwrap();
    assert!(matches!(
        lease.write(0, b"1234567", 4),
        Err(CacheError::Capacity { .. })
    ));
    assert_eq!(cache.used_bytes().unwrap(), 6);
    assert_eq!(
        cache.availability(&a, 4).unwrap().state,
        CacheState::Complete
    );
    assert_eq!(
        cache.availability(&b, 4).unwrap().state,
        CacheState::Complete
    );
    lease.write(0, b"ccc", 4).unwrap();
    assert_eq!(cache.used_bytes().unwrap(), 6);
    assert_eq!(
        cache.availability(&b, 4).unwrap().state,
        CacheState::Missing
    );
    assert_eq!(
        cache.availability(&a, 4).unwrap().state,
        CacheState::Complete
    );
}

#[test]
fn active_pins_exhaust_capacity_and_survive_age_eviction() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 10);
    let a = key("a", "v1");
    let b = key("b", "v1");
    put(&cache, &a, b"aaaa", 0);
    let first_pin = cache.lease(&a, 0).unwrap();
    let second_pin = cache.lease(&a, 0).unwrap();
    cache.admit(&b, 4, 0).unwrap();
    let other = cache.lease(&b, 0).unwrap();
    assert_eq!(cache.evict(10).unwrap(), 0);
    assert!(matches!(
        other.write(0, b"b", 10),
        Err(CacheError::Capacity { available: 0, .. })
    ));
    drop(first_pin);
    assert!(matches!(
        other.write(0, b"b", 10),
        Err(CacheError::Capacity { .. })
    ));
    assert_eq!(cache.used_bytes().unwrap(), 4);
    drop(second_pin);
    other.write(0, b"b", 10).unwrap();
    assert_eq!(cache.used_bytes().unwrap(), 1);
    assert_eq!(
        cache.availability(&a, 10).unwrap().state,
        CacheState::Missing
    );
}

#[test]
fn invalidation_never_splices_generations_even_when_pinned() {
    let fixture = Fixture::new();
    let cache = fixture.open(8, 100);
    let old = key("track", "old");
    let new = key("track", "new");
    cache.admit(&old, 4, 0).unwrap();
    let old_lease = cache.lease(&old, 0).unwrap();
    old_lease.write(0, b"ab", 0).unwrap();
    assert!(matches!(
        cache.validate_generation(&old, "new", 4, 1),
        Err(CacheError::StaleGeneration)
    ));
    assert_eq!(
        cache.availability(&old, 1).unwrap().state,
        CacheState::Invalidated
    );
    assert!(matches!(
        cache.lease(&old, 1),
        Err(CacheError::StaleGeneration)
    ));
    assert!(matches!(
        old_lease.write(2, b"cd", 1),
        Err(CacheError::StaleGeneration)
    ));
    let mut bytes = [0; 4];
    assert_eq!(old_lease.read_at(0, &mut bytes, 1).unwrap(), 2);
    assert_eq!(&bytes[..2], b"ab");
    put(&cache, &new, b"WXYZ", 1);
    assert_eq!(
        cache.availability(&new, 1).unwrap().state,
        CacheState::Complete
    );
    assert_eq!(cache.evict(1).unwrap(), 0);
    drop(old_lease);
    assert_eq!(cache.evict(1).unwrap(), 1);
    assert_eq!(
        cache.availability(&old, 1).unwrap().state,
        CacheState::Missing
    );
}

#[test]
fn size_change_invalidates_and_unknown_size_or_generation_is_rejected() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("track", "v1");
    cache.admit(&key, 4, 0).unwrap();
    assert!(matches!(
        cache.validate_generation(&key, "v1", 5, 0),
        Err(CacheError::StaleGeneration)
    ));
    assert!(matches!(
        cache.admit(&key, 5, 0),
        Err(CacheError::StaleGeneration)
    ));
    assert!(matches!(
        CacheKey::new("a", "d", "i", ""),
        Err(CacheError::InvalidInput(_))
    ));
    assert!(matches!(
        cache.admit(
            &super::CacheKey::new("a", "d", "i", "v1").unwrap(),
            u64::MAX,
            0
        ),
        Err(CacheError::InvalidInput(_))
    ));
}

#[test]
fn restart_recovers_verified_partial_bytes_discards_orphans_and_resets_pins() {
    let fixture = Fixture::new();
    let config = fixture.config(8, 100);
    let key = key("track", "v1");
    {
        let cache = DiskCache::open(config.clone(), 0).unwrap();
        cache.admit(&key, 8, 0).unwrap();
        let lease = cache.lease(&key, 0).unwrap();
        lease.write(4, b"efgh", 1).unwrap();
        cache.validate_generation(&key, "v1", 8, 1).unwrap();
        assert!(matches!(
            DiskCache::open(config.clone(), 1),
            Err(CacheError::AlreadyOpen)
        ));
    }
    let interrupted = manifest_path(&fixture.0, 999).with_extension("pending");
    let orphan = chunk_path(
        &fixture.0,
        CacheKey::new("account", "drive", "orphan", "v1")
            .unwrap()
            .id(),
        &Chunk {
            start: 0,
            end: 11,
            hash: digest(b"unpublished"),
            publication_revision: 0,
        },
    );
    fs::write(&interrupted, b"unfinished").unwrap();
    fs::write(&orphan, b"unpublished").unwrap();
    let cache = DiskCache::open(config.clone(), 2).unwrap();
    assert_eq!(cache.used_bytes().unwrap(), 4);
    let availability = cache.availability(&key, 2).unwrap();
    assert_eq!(availability.ranges, [Range { start: 4, end: 8 }]);
    assert!(!availability.requires_validation);
    assert!(!interrupted.exists());
    assert!(!orphan.exists());
    let lease = cache.lease(&key, 2).unwrap();
    let mut bytes = [0; 4];
    assert_eq!(lease.read_at(4, &mut bytes, 2).unwrap(), 4);
    assert_eq!(&bytes, b"efgh");
    drop(lease);
    drop(cache);
    let cache = DiskCache::open(config, 102).unwrap();
    assert_eq!(
        cache.availability(&key, 102).unwrap().state,
        CacheState::Missing
    );
}

#[test]
fn corrupt_metadata_and_chunk_bytes_are_explicit_errors() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("track", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    put(&cache, &key, b"abcd", 0);
    let inner = cache.lock().unwrap();
    let chunk = inner.manifest.entries[key.id()].chunks[0].clone();
    let chunk_file = chunk_path(&inner.config.root, key.id(), &chunk);
    let metadata_file = manifest_path(&inner.config.root, inner.manifest.revision);
    drop(inner);
    fs::write(&chunk_file, b"wxyz").unwrap();
    assert!(matches!(
        cache.availability(&key, 0),
        Err(CacheError::Corrupt(_))
    ));
    drop(cache);
    assert!(matches!(
        DiskCache::open(config.clone(), 0),
        Err(CacheError::Corrupt(_))
    ));
    fs::write(&chunk_file, b"abcd").unwrap();
    fs::write(&metadata_file, b"{invalid").unwrap();
    assert!(matches!(
        DiskCache::open(config, 0),
        Err(CacheError::Json(_))
    ));
}

#[test]
fn interrupted_publication_never_turns_orphan_chunks_into_verified_ranges() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("track", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    cache.admit(&key, 4, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    let inner = cache.lock().unwrap();
    let interrupted =
        manifest_path(&inner.config.root, inner.manifest.revision + 1).with_extension("pending");
    drop(inner);
    fs::write(interrupted, b"interrupted publication").unwrap();
    assert!(matches!(lease.write(0, b"abcd", 0), Err(CacheError::Io(_))));
    assert!(matches!(
        cache.availability(&key, 0),
        Err(CacheError::Corrupt(_))
    ));
    drop(lease);
    drop(cache);
    let recovered = DiskCache::open(config, 1).unwrap();
    let availability = recovered.availability(&key, 1).unwrap();
    assert_eq!(availability.state, CacheState::Partial);
    assert!(availability.ranges.is_empty());
    assert_eq!(recovered.used_bytes().unwrap(), 0);
}

#[test]
fn a_smaller_cap_after_restart_evicts_lru_without_overrun() {
    let fixture = Fixture::new();
    let a = key("a", "v1");
    let b = key("b", "v1");
    {
        let cache = fixture.open(6, 100);
        put(&cache, &a, b"aaa", 0);
        put(&cache, &b, b"bbb", 1);
    }
    let recovered = DiskCache::open(fixture.config(3, 100), 2).unwrap();
    assert_eq!(recovered.used_bytes().unwrap(), 3);
    assert_eq!(
        recovered.availability(&a, 2).unwrap().state,
        CacheState::Missing
    );
    assert_eq!(
        recovered.availability(&b, 2).unwrap().state,
        CacheState::Complete
    );
}

fn file_lengths(root: &Path) -> (u64, u64, usize) {
    let mut payload = 0;
    let mut metadata = 0;
    let mut manifests = 0;
    for file in fs::read_dir(root).unwrap() {
        let file = file.unwrap();
        let length = file.metadata().unwrap().len();
        if file.file_name().to_string_lossy().starts_with("manifest-") {
            metadata += length;
            manifests += 1;
        } else {
            payload += length;
        }
    }
    (payload, metadata, manifests)
}

#[test]
fn payload_budget_is_exact_while_metadata_is_separately_bounded() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("track", "v1");
    put(&cache, &key, b"abcd", 0);
    let (payload, metadata, manifests) = file_lengths(&fixture.0);
    assert_eq!(payload, 4);
    assert_eq!(cache.used_bytes().unwrap(), payload);
    // The documented payload budget is not falsely presented as an allocated-
    // disk-space quota: JSON is additional and cleanup retains one manifest.
    assert!(metadata > 0 && metadata <= MAX_MANIFEST_BYTES);
    assert!(payload + metadata > 4);
    assert_eq!(manifests, 1);
    let lease = cache.lease(&key, 0).unwrap();
    let other_key = super::CacheKey::new("account", "drive", "other", "v1").unwrap();
    cache.admit(&other_key, 1, 0).unwrap();
    let other = cache.lease(&other_key, 0).unwrap();
    assert!(matches!(
        other.write(0, b"x", 0),
        Err(CacheError::Capacity { available: 0, .. })
    ));
    assert_eq!(file_lengths(&fixture.0).0, 4);
    drop(lease);
}

#[test]
fn pathological_record_counts_are_rejected_before_metadata_publication() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("track", "v1");
    put(&cache, &key, b"abcd", 0);
    let before = file_lengths(&fixture.0);
    let mut inner = cache.lock().unwrap();
    let empty_entry = Entry {
        generation: digest(b"v1"),
        size: 0,
        last_access: 0,
        validated_at: None,
        invalidated: false,
        chunks: Vec::new(),
        pins: 0,
    };
    let mut too_many_entries = inner.manifest.clone();
    for index in 0..MAX_ENTRIES {
        too_many_entries
            .entries
            .insert(digest(&(index as u64).to_le_bytes()), empty_entry.clone());
    }
    assert!(matches!(
        inner.commit(too_many_entries),
        Err(CacheError::MetadataLimit)
    ));
    let mut too_many_chunks = inner.manifest.clone();
    let entry = too_many_chunks.entries.get_mut(key.id()).unwrap();
    entry.size = MAX_CHUNKS as u64 + 1;
    entry.chunks = (0..=MAX_CHUNKS)
        .map(|start| Chunk {
            start: start as u64,
            end: start as u64 + 1,
            hash: digest(b"x"),
            publication_revision: 0,
        })
        .collect();
    assert!(matches!(
        inner.commit(too_many_chunks),
        Err(CacheError::MetadataLimit)
    ));
    drop(inner);
    assert_eq!(file_lengths(&fixture.0), before);
    assert_eq!(
        cache.availability(&key, 0).unwrap().state,
        CacheState::Complete
    );
}

#[test]
fn aggregate_serialized_metadata_limit_is_checked_before_any_file_is_created() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("track", "v1");
    put(&cache, &key, b"abcd", 0);
    let before = file_lengths(&fixture.0);
    let chunks: Vec<_> = (0..MAX_CHUNKS)
        .map(|start| Chunk {
            start: start as u64,
            end: start as u64 + 1,
            hash: digest(b"x"),
            publication_revision: 0,
        })
        .collect();
    let mut inner = cache.lock().unwrap();
    let mut next = inner.manifest.clone();
    // Each entry and chunk count is individually legal. Their aggregate JSON
    // must still be rejected; no corresponding payload files are ever created.
    for index in 0..32_u64 {
        next.entries.insert(
            digest(&index.to_le_bytes()),
            Entry {
                generation: digest(b"v1"),
                size: MAX_CHUNKS as u64,
                last_access: 0,
                validated_at: None,
                invalidated: false,
                chunks: chunks.clone(),
                pins: 0,
            },
        );
    }
    assert!(matches!(inner.commit(next), Err(CacheError::MetadataLimit)));
    drop(inner);
    assert_eq!(file_lengths(&fixture.0), before);
    assert_eq!(cache.used_bytes().unwrap(), 4);
}

#[test]
fn recovery_rejects_oversized_or_overpopulated_metadata_explicitly() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    let key = key("track", "v1");
    cache.admit(&key, 0, 0).unwrap();
    let inner = cache.lock().unwrap();
    let mut manifest = inner.manifest.clone();
    let path = manifest_path(&inner.config.root, manifest.revision);
    let empty_entry = manifest.entries[key.id()].clone();
    drop(inner);
    drop(cache);
    fs::write(&path, vec![b' '; MAX_MANIFEST_BYTES as usize + 1]).unwrap();
    assert!(matches!(
        DiskCache::open(config.clone(), 0),
        Err(CacheError::Corrupt(_))
    ));
    for index in 0..MAX_ENTRIES {
        manifest
            .entries
            .insert(digest(&(index as u64).to_le_bytes()), empty_entry.clone());
    }
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(matches!(
        DiskCache::open(config, 0),
        Err(CacheError::Corrupt(_))
    ));
}

#[test]
fn failed_cleanup_stops_snapshot_growth_until_recovery() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    let key = key("track", "v1");
    put(&cache, &key, b"abcd", 0);
    let foreign = fixture.0.join("foreign-file");
    fs::write(&foreign, b"do not delete").unwrap();
    assert!(matches!(cache.lease(&key, 0), Err(CacheError::Corrupt(_))));
    let (_, metadata, manifests) = file_lengths(&fixture.0);
    assert!(manifests <= 2);
    assert!(metadata <= 2 * MAX_MANIFEST_BYTES);
    let before = file_lengths(&fixture.0);
    for _ in 0..3 {
        assert!(matches!(cache.lease(&key, 0), Err(CacheError::Corrupt(_))));
    }
    assert_eq!(file_lengths(&fixture.0), before);
    assert_eq!(fs::read(&foreign).unwrap(), b"do not delete");
    drop(cache);
    fs::remove_file(foreign).unwrap();
    let recovered = DiskCache::open(config, 1).unwrap();
    assert_eq!(file_lengths(&fixture.0).2, 1);
    assert_eq!(recovered.used_bytes().unwrap(), 4);
    assert_eq!(
        recovered.availability(&key, 1).unwrap().state,
        CacheState::Complete
    );
}

#[test]
fn forged_coverage_and_file_length_are_not_trusted() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("track", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    put(&cache, &key, b"abcd", 0);
    let inner = cache.lock().unwrap();
    let mut manifest = inner.manifest.clone();
    let path = manifest_path(&inner.config.root, manifest.revision);
    drop(inner);
    drop(cache);
    manifest.entries.get_mut(key.id()).unwrap().chunks[0].end = u64::MAX;
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(matches!(
        DiskCache::open(config.clone(), 0),
        Err(CacheError::Corrupt(_))
    ));
    manifest.entries.get_mut(key.id()).unwrap().chunks[0].end = 4;
    let chunk = &manifest.entries[key.id()].chunks[0];
    let chunk_file = chunk_path(&fixture.0, key.id(), chunk);
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::write(&chunk_file, b"ab").unwrap();
    assert!(matches!(
        DiskCache::open(config, 0),
        Err(CacheError::Corrupt(_))
    ));
}

#[cfg(unix)]
#[test]
fn chunk_symlinks_are_not_followed_and_deleted_items_keep_active_bytes() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("track", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    put(&cache, &key, b"abcd", 0);
    let lease = cache.lease(&key, 0).unwrap();
    cache.invalidate(&key).unwrap();
    assert!(matches!(
        cache.lease(&key, 0),
        Err(CacheError::StaleGeneration)
    ));
    assert_eq!(cache.evict(0).unwrap(), 0);
    let mut bytes = [0; 4];
    assert_eq!(lease.read_at(0, &mut bytes, 0).unwrap(), 4);
    let inner = cache.lock().unwrap();
    let chunk = inner.manifest.entries[key.id()].chunks[0].clone();
    let path = chunk_path(&inner.config.root, key.id(), &chunk);
    drop(inner);
    drop(lease);
    drop(cache);
    let external = fixture.0.with_extension("outside");
    fs::write(&external, b"abcd").unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(fs::canonicalize(&external).unwrap(), &path).unwrap();
    assert!(matches!(
        DiskCache::open(config, 0),
        Err(CacheError::Corrupt(_))
    ));
    assert_eq!(fs::read(&external).unwrap(), b"abcd");
    fs::remove_file(external).unwrap();
}

#[test]
fn concurrent_fetch_overlap_is_serialized_and_leases_keep_bytes_alive() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("track", "v1");
    cache.admit(&key, 4, 0).unwrap();
    let a = cache.lease(&key, 0).unwrap();
    let b = cache.lease(&key, 0).unwrap();
    let threads = [
        std::thread::spawn(move || a.write(0, b"abcd", 1)),
        std::thread::spawn(move || b.write(0, b"abcd", 1)),
    ];
    let results: Vec<_> = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(CacheError::Overlap)))
            .count(),
        1
    );
    assert_eq!(cache.used_bytes().unwrap(), 4);
}

#[tokio::test]
async fn blocking_pool_adapter_and_empty_content() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("empty", "v1");
    cache
        .blocking({
            let key = key.clone();
            move |cache| cache.admit(&key, 0, 0)
        })
        .await
        .unwrap();
    assert_eq!(
        cache.availability(&key, 0).unwrap().state,
        CacheState::Complete
    );
    let lease = cache.lease(&key, 0).unwrap();
    assert_eq!(lease.read_at(0, &mut [0], 0).unwrap(), 0);
    assert!(cache.availability(&key, 0).unwrap().requires_validation);
}

#[test]
fn rotating_write_uses_oldest_downloaded_chunks_and_retired_offsets_are_holes() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("long", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    cache.admit(&key, 10, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    lease.write(4, b"ef", 0).unwrap();
    lease.write(0, b"ab", 0).unwrap();
    assert!(matches!(
        lease.write(2, b"cd", 2),
        Err(CacheError::Capacity { .. })
    ));
    lease.write_rotating(2, b"cd", 2).unwrap();
    assert_eq!(cache.used_bytes().unwrap(), 4);
    assert_eq!(file_lengths(&fixture.0).0, 4);
    assert_eq!(
        cache.availability(&key, 2).unwrap().ranges,
        [Range { start: 0, end: 4 }]
    );
    let mut buffer = [0; 4];
    assert_eq!(lease.read_at(0, &mut buffer, 2).unwrap(), 4);
    assert_eq!(&buffer, b"abcd");
    assert!(matches!(
        lease.read_at(4, &mut buffer, 2),
        Err(CacheError::MissingRange)
    ));
    lease.write_rotating(6, b"gh", 3).unwrap();
    assert_eq!(cache.availability(&key, 3).unwrap().ranges, [2..4, 6..8]);
    drop(lease);
    drop(cache);
    let recovered = DiskCache::open(config, 4).unwrap();
    assert_eq!(
        recovered.availability(&key, 4).unwrap().ranges,
        [2..4, 6..8]
    );
    assert_eq!(
        recovered.availability(&key, 4).unwrap().state,
        CacheState::Partial
    );
}

#[test]
fn rotating_write_requires_sole_pin_only_when_retiring_and_never_touches_other_pins() {
    let fixture = Fixture::new();
    let cache = fixture.open(4, 100);
    let key = key("long", "v1");
    cache.admit(&key, 6, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    let second = cache.lease(&key, 0).unwrap();
    lease.write_rotating(0, b"ab", 0).unwrap();
    lease.write_rotating(2, b"cd", 1).unwrap();
    assert!(matches!(
        lease.write_rotating(4, b"ef", 2),
        Err(CacheError::RetirementPinned)
    ));
    assert_eq!(
        cache.availability(&key, 2).unwrap().ranges,
        [Range { start: 0, end: 4 }]
    );
    assert_eq!(cache.used_bytes().unwrap(), 4);
    drop(second);
    lease.write_rotating(4, b"ef", 2).unwrap();
    assert_eq!(
        cache.availability(&key, 2).unwrap().ranges,
        [Range { start: 2, end: 6 }]
    );
    drop(lease);
    drop(cache);

    let cache = fixture.open(4, 100);
    let other_key = super::CacheKey::new("account", "drive", "other", "v1").unwrap();
    cache.evict(102).unwrap();
    cache.admit(&key, 6, 102).unwrap();
    let lease = cache.lease(&key, 102).unwrap();
    lease.write(0, b"a", 102).unwrap();
    put(&cache, &other_key, b"xyz", 102);
    let other = cache.lease(&other_key, 102).unwrap();
    assert!(matches!(
        lease.write_rotating(1, b"bc", 102),
        Err(CacheError::Capacity { available: 1, .. })
    ));
    assert_eq!(
        cache.availability(&key, 102).unwrap().ranges,
        [Range { start: 0, end: 1 }]
    );
    assert_eq!(
        cache.availability(&other_key, 102).unwrap().state,
        CacheState::Complete
    );
    assert_eq!(cache.used_bytes().unwrap(), 4);
    drop(other);
    lease.write_rotating(1, b"bc", 102).unwrap();
    assert_eq!(
        cache.availability(&key, 102).unwrap().ranges,
        [Range { start: 0, end: 3 }]
    );
    assert_eq!(
        cache.availability(&other_key, 102).unwrap().state,
        CacheState::Missing
    );
}

#[test]
fn rotating_rejects_oversize_overlap_bounds_and_generation_change_without_retirement() {
    let fixture = Fixture::new();
    let cache = fixture.open(2, 100);
    let key = key("long", "v1");
    cache.admit(&key, 10, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    lease.write(0, b"ab", 0).unwrap();
    assert!(matches!(
        lease.write_rotating(2, b"cde", 1),
        Err(CacheError::Capacity { .. })
    ));
    assert!(matches!(
        lease.write_rotating(1, b"cd", 1),
        Err(CacheError::Overlap)
    ));
    assert!(matches!(
        lease.write_rotating(u64::MAX, b"x", 1),
        Err(CacheError::InvalidInput(_))
    ));
    assert_eq!(
        cache.availability(&key, 1).unwrap().ranges,
        [Range { start: 0, end: 2 }]
    );
    assert_eq!(file_lengths(&fixture.0).0, 2);
    cache.invalidate(&key).unwrap();
    assert!(matches!(
        lease.write_rotating(2, b"cd", 1),
        Err(CacheError::StaleGeneration)
    ));
    let mut bytes = [0; 2];
    assert_eq!(lease.read_at(0, &mut bytes, 1).unwrap(), 2);
    assert_eq!(&bytes, b"ab");
}

#[test]
fn rolling_retirement_committed_before_interruption_recovers_only_remaining_bytes() {
    let fixture = Fixture::new();
    let config = fixture.config(4, 100);
    let key = key("long", "v1");
    let cache = DiskCache::open(config.clone(), 0).unwrap();
    cache.admit(&key, 6, 0).unwrap();
    let lease = cache.lease(&key, 0).unwrap();
    lease.write(0, b"ab", 0).unwrap();
    lease.write(2, b"cd", 1).unwrap();
    cache
        .lock()
        .unwrap()
        .retire_for_write(
            key.id(),
            &Chunk {
                start: 4,
                end: 6,
                hash: digest(b"ef"),
                publication_revision: 0,
            },
            2,
        )
        .unwrap();
    assert_eq!(file_lengths(&fixture.0).0, 2);
    drop(lease);
    drop(cache);
    let recovered = DiskCache::open(config, 3).unwrap();
    assert_eq!(
        recovered.availability(&key, 3).unwrap().ranges,
        [Range { start: 2, end: 4 }]
    );
    let lease = recovered.lease(&key, 3).unwrap();
    let mut bytes = [0; 2];
    assert!(matches!(
        lease.read_at(0, &mut bytes, 3),
        Err(CacheError::MissingRange)
    ));
    assert!(matches!(
        lease.read_at(4, &mut bytes, 3),
        Err(CacheError::MissingRange)
    ));
    assert_eq!(lease.read_at(2, &mut bytes, 3).unwrap(), 2);
    assert_eq!(&bytes, b"cd");
}

#[test]
fn rotating_write_crosses_chunk_count_limit_without_unbounded_metadata() {
    let fixture = Fixture::new();
    let cache = fixture.open(MAX_CHUNKS as u64 + 1, 100);
    let key = key("very-long", "v1");
    cache.admit(&key, MAX_CHUNKS as u64 + 1, 0).unwrap();
    {
        let mut inner = cache.lock().unwrap();
        let mut next = inner.manifest.clone();
        let entry = next.entries.get_mut(key.id()).unwrap();
        for start in 0..MAX_CHUNKS as u64 {
            let chunk = Chunk {
                start,
                end: start + 1,
                hash: digest(b"x"),
                publication_revision: 0,
            };
            fs::write(chunk_path(&inner.config.root, key.id(), &chunk), b"x").unwrap();
            entry.chunks.push(chunk);
        }
        inner.commit(next).unwrap();
    }
    let lease = cache.lease(&key, 0).unwrap();
    assert!(matches!(
        lease.write(MAX_CHUNKS as u64, b"y", 0),
        Err(CacheError::MetadataLimit)
    ));
    lease
        .write_rotating(MAX_CHUNKS as u64, b"y", MAX_CHUNKS as u64)
        .unwrap();
    assert_eq!(cache.used_bytes().unwrap(), MAX_CHUNKS as u64);
    assert_eq!(file_lengths(&fixture.0).0, MAX_CHUNKS as u64);
    assert!(file_lengths(&fixture.0).1 <= MAX_MANIFEST_BYTES);
    assert_eq!(
        cache.availability(&key, 0).unwrap().ranges,
        [Range {
            start: 1,
            end: MAX_CHUNKS as u64 + 1,
        }]
    );
    let mut bytes = [0; 1];
    assert!(matches!(
        lease.read_at(0, &mut bytes, 0),
        Err(CacheError::MissingRange)
    ));
    assert_eq!(lease.read_at(MAX_CHUNKS as u64, &mut bytes, 0).unwrap(), 1);
    assert_eq!(&bytes, b"y");
}
