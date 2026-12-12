use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Read, Write},
    sync::{
        Arc, Mutex, RwLock as StdRwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use cap_fs_ext::{
    DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt, OpenOptionsMaybeDirExt,
    OpenOptionsSyncExt,
};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};

use notarium_core::{
    epoch::{DataRoot, local_blob_shard},
    error::PortError,
    ids::{ContentDigest, SpaceId},
};

use crate::{
    blobs::{MAX_LOCAL_COMPRESSED_READ_BYTES, decode_zstd_verified},
    codec::internal_not_committed,
};

pub(crate) enum LocalBlobReadOutcome {
    Bytes(Vec<u8>),
    NotFound(String),
}

pub(super) enum LocalBlobOpenOutcome {
    Opened(cap_std::fs::File, u64),
    NotFound(String),
}

#[derive(Clone)]
pub struct DeferredLocalStaging {
    local: Arc<LocalBlobStore>,
    space_id: SpaceId,
    publication_id: String,
    compressed_frame: Arc<[u8]>,
    presynced: Option<Arc<Mutex<Option<PreparedLocalStagingEntry>>>>,
}

impl std::fmt::Debug for DeferredLocalStaging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredLocalStaging")
            .field("space_id", &self.space_id)
            .field("publication_id", &self.publication_id)
            .finish()
    }
}

impl DeferredLocalStaging {
    pub fn new(
        local: Arc<LocalBlobStore>,
        space_id: SpaceId,
        publication_id: String,
        compressed_frame: Arc<[u8]>,
    ) -> Self {
        Self {
            local,
            space_id,
            publication_id,
            compressed_frame,
            presynced: None,
        }
    }

    pub fn new_presynced(
        local: Arc<LocalBlobStore>,
        space_id: SpaceId,
        publication_id: String,
        compressed_frame: Arc<[u8]>,
        entry: PreparedLocalStagingEntry,
    ) -> Self {
        Self {
            local,
            space_id,
            publication_id,
            compressed_frame,
            presynced: Some(Arc::new(Mutex::new(Some(entry)))),
        }
    }

    pub fn take_presynced(&self) -> Option<PreparedLocalStagingEntry> {
        self.presynced
            .as_ref()
            .and_then(|m| m.lock().unwrap_or_else(|p| p.into_inner()).take())
    }

    pub fn dedup_unique(mut items: Vec<Self>) -> Vec<Self> {
        items.sort_unstable_by(|a, b| {
            a.space_id
                .as_str()
                .cmp(b.space_id.as_str())
                .then_with(|| a.publication_id.cmp(&b.publication_id))
        });
        items.dedup_by(|a, b| a.space_id == b.space_id && a.publication_id == b.publication_id);
        items
    }

    pub fn open_and_write_chunk(
        items: Vec<Self>,
    ) -> Result<Vec<PreparedLocalStagingEntry>, PortError> {
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let space_id = item.space_id;
            let publication_id = item.publication_id;
            let (item_dirs, temp_file) = item.local.stage_physical_file_deferred(
                &space_id,
                &publication_id,
                &item.compressed_frame,
            )?;
            entries.push(PreparedLocalStagingEntry {
                item_dirs,
                temp_file,
            });
        }
        Ok(entries)
    }
}

pub struct PreparedLocalStagingEntry {
    pub item_dirs: PendingDirSyncs,
    pub temp_file: Option<DeferredLocalTempFile>,
}

#[derive(Debug)]
struct PinnedDir {
    dir: Dir,
    identity: (u64, u64),
}

impl PinnedDir {
    fn new(dir: Dir) -> io::Result<Self> {
        // open_dir_nofollow can return O_PATH on Linux. Open "." through that
        // descriptor to get an fsync-capable handle to the very same directory.
        let file = dir.open_with(".", OpenOptions::new().read(true).maybe_dir(true))?;
        let metadata = file.metadata()?;
        Ok(Self {
            identity: (metadata.dev(), metadata.ino()),
            dir: Dir::from_std_file(file.into_std()),
        })
    }
    fn sync(&self) -> io::Result<()> {
        self.dir.try_clone()?.into_std_file().sync_all()
    }
}

pub struct DeferredLocalTempFile {
    staging_dir: Arc<PinnedDir>,
    shard_dir: Arc<PinnedDir>,
    free_slots: Arc<Mutex<Vec<u32>>>,
    op_gate: Arc<tokio::sync::RwLock<bool>>,
    open_session_id: Option<String>,
    slot: Option<u32>,
    tmp_file: Option<cap_std::fs::File>,
    tmp_name: String,
    tmp_unlinked: bool,
    #[cfg(test)]
    pub(super) fail_staging_unlink: bool,
    space_id: SpaceId,
    publication_id: String,
    file_name: String,
}

impl std::fmt::Debug for DeferredLocalTempFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredLocalTempFile")
            .field("file_name", &self.file_name)
            .finish()
    }
}

impl DeferredLocalTempFile {
    /// Wave A1: flushes blob data durability (`fdatasync` / `F_FULLFSYNC`) without mutating
    /// directory entries so concurrent `sync_data_only` calls coalesce into one journal commit.
    pub fn sync_data_only(&mut self) -> Result<(), PortError> {
        if let Some(file) = self.tmp_file.take() {
            sync_blob_file(&file)?;
            drop(file);
        }
        Ok(())
    }

    fn unlink_staging(&self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_staging_unlink {
            return Err(io::Error::other("injected staging unlink failure"));
        }
        self.staging_dir.dir.remove_file(&self.tmp_name)
    }

    /// Wave A2: records a positive crash-intent marker in `blobs/.staging` and
    /// links the synced inode without clobbering an existing publication.
    /// Only a new link belongs to this batch if it later rolls back.
    pub fn publish_into_place(mut self) -> Result<(SpaceId, String), PortError> {
        if let Some(file) = self.tmp_file.take() {
            sync_blob_file(&file)?;
            drop(file);
        }
        let inflight_name = inflight_marker_name(self.space_id.as_str(), &self.publication_id);
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut marker = self
            .staging_dir
            .dir
            .open_with(&inflight_name, &opts)
            .map_err(|err| internal_not_committed("local_cas_inflight_create", err.to_string()))?;
        if let Some(session_id) = self.open_session_id.as_deref()
            && let Err(err) = marker.write_all(session_id.as_bytes())
        {
            drop(marker);
            let _ = self.staging_dir.dir.remove_file(&inflight_name);
            return Err(internal_not_committed(
                "local_cas_inflight_write",
                err.to_string(),
            ));
        }
        drop(marker);
        if let Err(err) =
            self.staging_dir
                .dir
                .hard_link(&self.tmp_name, &self.shard_dir.dir, &self.file_name)
        {
            let _ = self.staging_dir.dir.remove_file(&inflight_name);
            return Err(internal_not_committed("local_cas_publish", err.to_string()));
        }
        // Retirement knows only the final name. Never commit a second link
        // in staging. Roll back our new link through its pinned directory,
        // retaining the crash marker if cleanup cannot be confirmed.
        if let Err(err) = self.unlink_staging() {
            if self
                .shard_dir
                .dir
                .remove_file(&self.file_name)
                .and_then(|()| self.shard_dir.sync())
                .is_ok()
            {
                let _ = self.staging_dir.dir.remove_file(&inflight_name);
            }
            return Err(internal_not_committed(
                "local_cas_unlink_tmp",
                err.to_string(),
            ));
        }
        self.tmp_unlinked = true;
        Ok((
            self.space_id.clone(),
            std::mem::take(&mut self.publication_id),
        ))
    }
}

impl Drop for DeferredLocalTempFile {
    fn drop(&mut self) {
        self.tmp_file.take();
        if !self.tmp_unlinked
            && let Ok(closed) = self.op_gate.try_read()
            && !*closed
        {
            let _ = self.staging_dir.dir.remove_file(&self.tmp_name);
        }
        if let Some(slot) = self.slot.take() {
            self.free_slots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(slot);
        }
    }
}

/// Directory barriers retain the exact parent object changed by the publication.
/// The path-only variant remains available for explicit callers.
#[derive(Clone, Debug, Default)]
pub struct PendingDirSyncs {
    dirs: BTreeMap<DirectoryKey, Option<Arc<PinnedDir>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DirectoryKey {
    path: String,
    identity: Option<(u64, u64)>,
}

pub(super) struct DirectoryBarrier {
    key: DirectoryKey,
    pinned: Option<Arc<PinnedDir>>,
}

impl DirectoryBarrier {
    pub(super) fn sync(self, store: &LocalBlobStore) -> Result<(), PortError> {
        if let Some(pinned) = self.pinned {
            let current = store.resolve_dir(&self.key.path, false)?;
            if current.identity != pinned.identity {
                return Err(internal_not_committed(
                    "local_cas_directory_replaced",
                    &self.key.path,
                ));
            }
            pinned
                .sync()
                .map_err(|e| internal_not_committed("local_cas_sync_dir", e.to_string()))
        } else {
            store.flush_single_dir(&self.key.path)
        }
    }
}

impl PartialEq for PendingDirSyncs {
    fn eq(&self, other: &Self) -> bool {
        self.dirs.keys().eq(other.dirs.keys())
    }
}
impl Eq for PendingDirSyncs {}

impl PendingDirSyncs {
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }
    pub fn insert(&mut self, rel_dir: impl Into<String>) {
        self.dirs.insert(
            DirectoryKey {
                path: rel_dir.into(),
                identity: None,
            },
            None,
        );
    }
    fn pin(&mut self, rel: &str, dir: &Arc<PinnedDir>) {
        self.dirs.insert(
            DirectoryKey {
                path: rel.to_owned(),
                identity: Some(dir.identity),
            },
            Some(Arc::clone(dir)),
        );
    }
    pub fn merge(&mut self, other: &Self) {
        self.dirs.extend(other.dirs.clone());
    }
    pub fn len(&self) -> usize {
        self.dirs.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.dirs.keys().map(|key| key.path.as_str())
    }
    pub fn without(&self, already_synced: &Self) -> Self {
        Self {
            dirs: self
                .dirs
                .iter()
                .filter(|(key, _)| !already_synced.dirs.contains_key(*key))
                .map(|(key, dir)| (key.clone(), dir.clone()))
                .collect(),
        }
    }
    pub(super) fn barriers(&self) -> impl Iterator<Item = DirectoryBarrier> + '_ {
        self.dirs.iter().map(|(key, pinned)| DirectoryBarrier {
            key: key.clone(),
            pinned: pinned.clone(),
        })
    }
}

const MAX_CACHED_SPACE_DIRS: usize = 264;

fn is_fd_exhausted_io_err(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(23 | 24))
}

/// Capability-confined local immutable Zstd blob store (`LocalZstdV1`), keyed by `(space_id, publication_id)`.
pub struct LocalBlobStore {
    root_dir: Arc<PinnedDir>,
    free_staging_slots: Arc<Mutex<Vec<u32>>>,
    dir_cache: StdRwLock<HashMap<String, Arc<PinnedDir>>>,
    open_session_id: StdRwLock<Option<String>>,
    op_gate: Arc<tokio::sync::RwLock<bool>>,
    next_staging_seq: AtomicU64,
    staging_nonce: String,
}

impl std::fmt::Debug for LocalBlobStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalBlobStore").finish_non_exhaustive()
    }
}

impl LocalBlobStore {
    pub fn open(data_root: &DataRoot) -> Result<Self, PortError> {
        let store = Self::open_deferred_staging(data_root)?;
        store.clean_staging_orphans()?;
        Ok(store)
    }

    pub(crate) fn open_deferred_staging(data_root: &DataRoot) -> Result<Self, PortError> {
        std::fs::create_dir_all(data_root.root())
            .map_err(|err| internal_not_committed("local_cas_open_root_mkdir", err.to_string()))?;
        let root_dir = Dir::open_ambient_dir(data_root.root(), ambient_authority())
            .map_err(|err| internal_not_committed("local_cas_open_ambient_dir", err.to_string()))?;
        let staging_nonce = crate::codec::new_prefixed_hex_id("s_")?;

        Ok(Self {
            root_dir: Arc::new(
                PinnedDir::new(root_dir)
                    .map_err(|e| internal_not_committed("local_cas_root", e.to_string()))?,
            ),
            free_staging_slots: Arc::new(Mutex::new(Vec::with_capacity(64))),
            dir_cache: StdRwLock::new(HashMap::new()),
            open_session_id: StdRwLock::new(None),
            op_gate: Arc::new(tokio::sync::RwLock::new(false)),
            next_staging_seq: AtomicU64::new(0),
            staging_nonce,
        })
    }

    pub(crate) fn op_gate(&self) -> Arc<tokio::sync::RwLock<bool>> {
        Arc::clone(&self.op_gate)
    }

    pub(crate) fn set_open_session_id(&self, session_id: String) {
        *self
            .open_session_id
            .write()
            .unwrap_or_else(|p| p.into_inner()) = Some(session_id);
    }

    pub(crate) fn current_open_session_id(&self) -> Option<String> {
        self.open_session_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Sweeps orphan temp files left in `blobs/.staging` by an unrecovered crash,
    /// leaving `*.inflight` crash-intent markers intact for startup orphan GC.
    /// Invoked by `CanonicalRuntime` only AFTER SQLite/CAS pairing and orphan GC.
    pub(crate) fn clean_staging_orphans(&self) -> Result<(), PortError> {
        let staging = self.resolve_dir("blobs/.staging", true)?;
        let sdir = &staging.dir;
        for entry in sdir
            .entries()
            .map_err(|err| internal_not_committed("local_cas_read_staging", err.to_string()))?
        {
            let entry = entry
                .map_err(|err| internal_not_committed("local_cas_read_staging", err.to_string()))?;
            let kind = entry
                .file_type()
                .map_err(|err| internal_not_committed("local_cas_stat_staging", err.to_string()))?;
            if kind.is_file() {
                let file_name = entry.file_name();
                if file_name
                    .to_str()
                    .is_some_and(|name| name.ends_with(".inflight"))
                {
                    continue;
                }
                match sdir.remove_file(file_name) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(internal_not_committed(
                            "local_cas_clean_staging",
                            err.to_string(),
                        ));
                    }
                }
            }
        }
        staging
            .sync()
            .map_err(|e| internal_not_committed("local_cas_sync_staging", e.to_string()))?;
        Ok(())
    }

    /// Lists publications carrying positive crash-intent markers (`pub.<space>.<pub>.inflight`)
    /// under `blobs/.staging` along with the optional `open_session_id` recorded in each marker.
    pub(crate) fn list_inflight_publications(
        &self,
    ) -> Result<Vec<(SpaceId, String, Option<String>)>, PortError> {
        let staging = match self.open_dir("blobs/.staging", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_read_inflight_dir",
                    err.to_string(),
                ));
            }
        };
        let mut out = Vec::new();
        for entry in staging
            .dir
            .entries()
            .map_err(|err| internal_not_committed("local_cas_read_inflight", err.to_string()))?
        {
            let entry = entry.map_err(|err| {
                internal_not_committed("local_cas_read_inflight", err.to_string())
            })?;
            let kind = entry.file_type().map_err(|err| {
                internal_not_committed("local_cas_stat_inflight", err.to_string())
            })?;
            if !kind.is_file() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some((space_id, pub_id)) = parse_inflight_marker_name(&name) {
                let mut opts = cap_std::fs::OpenOptions::new();
                opts.read(true).follow(FollowSymlinks::No);
                let session_id = match staging.dir.open_with(&name, &opts) {
                    Ok(file) => {
                        let meta = file.metadata().map_err(|err| {
                            internal_not_committed("local_cas_stat_inflight", err.to_string())
                        })?;
                        if !meta.is_file() {
                            None
                        } else {
                            let mut raw = Vec::new();
                            file.take(128).read_to_end(&mut raw).map_err(|err| {
                                internal_not_committed("local_cas_read_inflight", err.to_string())
                            })?;
                            std::str::from_utf8(&raw)
                                .ok()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(internal_not_committed(
                            "local_cas_open_inflight",
                            err.to_string(),
                        ));
                    }
                };
                out.push((space_id, pub_id, session_id));
            }
        }
        Ok(out)
    }

    /// Removes resolved crash-intent markers from `blobs/.staging`.
    pub(crate) fn clear_inflight_markers(
        &self,
        publications: &[(SpaceId, String)],
        sync_dir: bool,
    ) -> Result<(), PortError> {
        if publications.is_empty() {
            return Ok(());
        }
        let staging = match self.open_dir("blobs/.staging", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_clear_inflight_dir",
                    err.to_string(),
                ));
            }
        };
        for (space_id, pub_id) in publications {
            let name = inflight_marker_name(space_id.as_str(), pub_id);
            match staging.dir.remove_file(&name) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(internal_not_committed(
                        "local_cas_clear_inflight",
                        err.to_string(),
                    ));
                }
            }
        }
        if sync_dir {
            staging.sync().map_err(|err| {
                internal_not_committed("local_cas_sync_inflight_dir", err.to_string())
            })?;
        }
        Ok(())
    }

    fn alloc_staging_slot(&self) -> u32 {
        if let Some(reused) = self
            .free_staging_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop()
        {
            return reused;
        }
        self.next_staging_seq.fetch_add(1, Ordering::Relaxed) as u32
    }

    pub fn clear_cached_dirs(&self) {
        self.dir_cache
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn evict_some_cached_dirs(&self, count: usize) {
        let mut w = self.dir_cache.write().unwrap_or_else(|p| p.into_inner());
        let keys: Vec<String> = w.keys().take(count).cloned().collect();
        for k in keys {
            w.remove(&k);
        }
    }

    // Verify each namespace entry against its already-open parent. Cached handles
    // are reusable only while that parent still names the same non-link inode.
    fn walk_dir(&self, rel: &str, create: bool) -> io::Result<Arc<PinnedDir>> {
        let mut parent = self.root_dir.clone();
        let mut path = String::new();
        if rel.is_empty() {
            return Ok(parent);
        }
        for component in rel.split('/') {
            if !safe_component(component) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid CAS path component",
                ));
            }
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(component);
            let cached = self
                .dir_cache
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .get(&path)
                .cloned();
            if let Some(cached) = cached {
                #[cfg(not(windows))]
                let metadata = parent.dir.symlink_metadata(component);
                #[cfg(windows)]
                let metadata = parent
                    .dir
                    .open_dir_nofollow(component)
                    .and_then(|dir| dir.dir_metadata());
                match metadata {
                    Ok(md) if !md.is_dir() => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "not a CAS directory",
                        ));
                    }
                    Ok(md) if (md.dev(), md.ino()) == cached.identity => {
                        parent = cached;
                        continue;
                    }
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            let child = match parent.dir.open_dir_nofollow(component) {
                Ok(child) => child,
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    match parent.dir.create_dir(component) {
                        Ok(()) => (),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(e) => return Err(e),
                    }
                    parent.dir.open_dir_nofollow(component)?
                }
                Err(e) => return Err(e),
            };
            let child = Arc::new(PinnedDir::new(child)?);
            if create {
                // A competing creator may have installed this name but not synced it.
                parent.sync()?;
                let mut cache = self.dir_cache.write().unwrap_or_else(|p| p.into_inner());
                if cache.len() >= MAX_CACHED_SPACE_DIRS {
                    let victims: Vec<_> = cache.keys().take(64).cloned().collect();
                    for key in victims {
                        cache.remove(&key);
                    }
                }
                cache.insert(path.clone(), child.clone());
            }
            parent = child;
        }
        Ok(parent)
    }

    fn open_dir(&self, rel: &str, create: bool) -> io::Result<Arc<PinnedDir>> {
        match self.walk_dir(rel, create) {
            Err(e) if is_fd_exhausted_io_err(&e) => {
                self.evict_some_cached_dirs(128);
                self.walk_dir(rel, create)
            }
            result => result,
        }
    }

    fn resolve_dir(&self, rel: &str, create: bool) -> Result<Arc<PinnedDir>, PortError> {
        self.open_dir(rel, create)
            .map_err(|e| internal_not_committed("local_cas_open_dir", format!("{rel}: {e}")))
    }

    /// Enumerates physical `.zst` publication files present under `blobs/<space>/<aa>/<pub_id>.zst`
    /// without following symlinks, returning `(space_id, publication_id)` for startup orphan sweep.
    /// Propagates filesystem/permission errors fail-closed (an incomplete scan is never emptiness).
    pub fn list_all_publications(&self) -> Result<Vec<(SpaceId, String)>, PortError> {
        let blobs_dir = match self.open_dir("blobs", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_scan_blobs_dir",
                    err.to_string(),
                ));
            }
        };
        collect_publications_in_dir(&blobs_dir.dir, false)
    }

    /// Returns true if `blobs/` contains at least one physical `.zst` publication file
    /// without loading the entire catalog into memory.
    /// Propagates filesystem/permission errors fail-closed.
    pub fn has_any_publications(&self) -> Result<bool, PortError> {
        let blobs_dir = match self.open_dir("blobs", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_probe_blobs_dir",
                    err.to_string(),
                ));
            }
        };
        Ok(!collect_publications_in_dir(&blobs_dir.dir, true)?.is_empty())
    }

    /// Read-only pre-open check used before bootstrapping a fresh SQLite file so
    /// an existing CAS directory is never paired with an empty database or touched.
    pub fn has_existing_cas_state(data_root: &DataRoot) -> Result<bool, PortError> {
        let root_dir = match Dir::open_ambient_dir(data_root.root(), ambient_authority()) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_preopen_root",
                    err.to_string(),
                ));
            }
        };
        let blobs_dir = match root_dir.open_dir_nofollow("blobs") {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_preopen_blobs",
                    err.to_string(),
                ));
            }
        };
        match blobs_dir.symlink_metadata(".pairing.json") {
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_preopen_pairing_stat",
                    err.to_string(),
                ));
            }
        }
        Ok(!collect_publications_in_dir(&blobs_dir, true)?.is_empty())
    }

    pub fn read_pairing_identity(
        &self,
    ) -> Result<Option<crate::schema::LocalCasPairingIdentity>, PortError> {
        let blobs_dir = match self.open_dir("blobs", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_pairing_dir",
                    err.to_string(),
                ));
            }
        };
        let meta = match blobs_dir.dir.symlink_metadata(".pairing.json") {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_pairing_stat",
                    err.to_string(),
                ));
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(internal_not_committed(
                "local_cas_pairing_symlink_rejected",
                "refusing non-regular blobs/.pairing.json",
            ));
        }
        if meta.len() > 4096 {
            return Err(internal_not_committed(
                "local_cas_pairing_corrupt",
                "blobs/.pairing.json exceeds maximum length",
            ));
        }
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.read(true).follow(FollowSymlinks::No);
        let file = blobs_dir
            .dir
            .open_with(".pairing.json", &opts)
            .map_err(|err| internal_not_committed("local_cas_pairing_open", err.to_string()))?;
        let opened_meta = file
            .metadata()
            .map_err(|err| internal_not_committed("local_cas_pairing_stat", err.to_string()))?;
        if !opened_meta.is_file() {
            return Err(internal_not_committed(
                "local_cas_pairing_symlink_rejected",
                "refusing non-regular blobs/.pairing.json",
            ));
        }
        let mut raw = Vec::with_capacity(opened_meta.len().min(4096) as usize);
        file.take(4097)
            .read_to_end(&mut raw)
            .map_err(|err| internal_not_committed("local_cas_pairing_read", err.to_string()))?;
        if raw.len() > 4096 {
            return Err(internal_not_committed(
                "local_cas_pairing_corrupt",
                "blobs/.pairing.json exceeds maximum length",
            ));
        }
        let parsed: crate::schema::LocalCasPairingIdentity = serde_json::from_slice(&raw)
            .map_err(|err| internal_not_committed("local_cas_pairing_corrupt", err.to_string()))?;
        if parsed.version != 1 {
            return Err(internal_not_committed(
                "local_cas_pairing_corrupt",
                format!("unsupported local CAS pairing version {}", parsed.version),
            ));
        }
        Ok(Some(parsed))
    }

    /// Verifies in O(1) extra memory that every `(space_id, pub_id)` exists as a
    /// regular `.zst` publication file on disk without following symlinks.
    pub fn verify_publications_on_disk(
        &self,
        pubs: &[(SpaceId, String)],
    ) -> Result<bool, PortError> {
        let blobs_dir = match self.open_dir("blobs", false) {
            Ok(dir) => dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(pubs.is_empty()),
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_pairing_dir",
                    err.to_string(),
                ));
            }
        };
        for (space_id, pub_id) in pubs {
            if !safe_component(pub_id) {
                return Ok(false);
            }
            let space_name = space_id.as_str();
            let space_dir = match blobs_dir.dir.open_dir_nofollow(space_name) {
                Ok(dir) => dir,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => {
                    return Err(internal_not_committed(
                        "local_cas_scan_open_space",
                        format!("{space_name}: {err}"),
                    ));
                }
            };
            let shard_name = local_blob_shard(pub_id);
            let shard_dir = match space_dir.open_dir_nofollow(&shard_name) {
                Ok(dir) => dir,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => {
                    return Err(internal_not_committed(
                        "local_cas_scan_open_shard",
                        format!("{space_name}/{shard_name}: {err}"),
                    ));
                }
            };
            let file_name = format!("{pub_id}.zst");
            let meta = match shard_dir.symlink_metadata(&file_name) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(err) => {
                    return Err(internal_not_committed(
                        "local_cas_scan_file_stat",
                        format!("{space_name}/{shard_name}/{file_name}: {err}"),
                    ));
                }
            };
            if meta.file_type().is_symlink() {
                return Err(internal_not_committed(
                    "local_cas_scan_symlink_rejected",
                    format!("{space_name}/{shard_name}/{file_name}"),
                ));
            }
            if !meta.is_file() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn write_pairing_identity(
        &self,
        pairing: &crate::schema::LocalCasPairingIdentity,
    ) -> Result<(), PortError> {
        let blobs_dir = self.resolve_dir("blobs", true)?;
        let staging_dir = self.resolve_dir("blobs/.staging", true)?;
        let bytes = serde_json::to_vec(pairing)
            .map_err(|err| internal_not_committed("local_cas_pairing_encode", err.to_string()))?;
        let slot = self.alloc_staging_slot();
        let tmp_name = format!("pairing_{}_{slot:x}.tmp", self.staging_nonce);
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut file = staging_dir
            .dir
            .open_with(&tmp_name, &opts)
            .map_err(|err| internal_not_committed("local_cas_pairing_tmp", err.to_string()))?;
        if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = staging_dir.dir.remove_file(&tmp_name);
            return Err(internal_not_committed(
                "local_cas_pairing_write",
                err.to_string(),
            ));
        }
        drop(file);
        staging_dir
            .dir
            .rename(&tmp_name, &blobs_dir.dir, ".pairing.json")
            .map_err(|err| {
                let _ = staging_dir.dir.remove_file(&tmp_name);
                internal_not_committed("local_cas_pairing_rename", err.to_string())
            })?;
        blobs_dir
            .sync()
            .map_err(|err| internal_not_committed("local_cas_pairing_sync", err.to_string()))?;
        Ok(())
    }

    /// Writes `compressed_frame` to a same-filesystem temp file, flushes data durability,
    /// atomically publishes `blobs/<space>/<aa>/<pub_id>.zst`, and returns directories to `fsync` before SQL commit.
    pub fn stage_physical_file(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        compressed_frame: &[u8],
    ) -> Result<PendingDirSyncs, PortError> {
        let (pending, temp) =
            self.stage_physical_file_deferred(space_id, publication_id, compressed_frame)?;
        if let Some(temp) = temp {
            temp.publish_into_place()?;
        }
        Ok(pending)
    }

    /// Writes `compressed_frame` to a same-filesystem `.staging/` temp file so `WriteBatchActor`
    /// can coalesce file and directory syncs across a batch before SQL commit.
    pub fn stage_physical_file_deferred(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        compressed_frame: &[u8],
    ) -> Result<(PendingDirSyncs, Option<DeferredLocalTempFile>), PortError> {
        validate_safe_component(space_id.as_str())?;
        validate_safe_component(publication_id)?;
        let shard = local_blob_shard(publication_id);
        let shard_rel = format!("blobs/{}/{shard}", space_id.as_str());
        let file_name = format!("{publication_id}.zst");

        let mut pending = PendingDirSyncs::default();
        let shard_dir = self.resolve_dir(&shard_rel, true)?;
        pending.pin(&shard_rel, &shard_dir);

        match shard_dir.dir.symlink_metadata(&file_name) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(internal_not_committed(
                        "local_cas_symlink_rejected",
                        format!("refusing non-regular CAS entry at {shard_rel}/{file_name}"),
                    ));
                }
                return Err(internal_not_committed(
                    "local_cas_target_exists",
                    format!("refusing overwrite of immutable CAS entry at {shard_rel}/{file_name}"),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(internal_not_committed(
                    "local_cas_target_stat",
                    err.to_string(),
                ));
            }
        }

        let staging_dir = self.resolve_dir("blobs/.staging", true)?;
        let mut slot = self.alloc_staging_slot();
        let mut tmp_name = format!("{}_{slot:x}.tmp", self.staging_nonce);

        let mut opts = cap_std::fs::OpenOptions::new();
        opts.write(true).create_new(true).follow(FollowSymlinks::No);
        let mut tmp_file = match staging_dir.dir.open_with(&tmp_name, &opts) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                slot = self.next_staging_seq.fetch_add(1, Ordering::Relaxed) as u32;
                tmp_name = format!("{}_{slot:x}.tmp", self.staging_nonce);
                staging_dir
                    .dir
                    .open_with(&tmp_name, &opts)
                    .map_err(|e| internal_not_committed("local_cas_open_tmp", e.to_string()))?
            }
            Err(err) if is_fd_exhausted_io_err(&err) => {
                self.evict_some_cached_dirs(64);
                match staging_dir.dir.open_with(&tmp_name, &opts) {
                    Ok(f) => f,
                    Err(e2) => {
                        self.free_staging_slots
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(slot);
                        return Err(internal_not_committed("local_cas_open_tmp", e2.to_string()));
                    }
                }
            }
            Err(err) => {
                self.free_staging_slots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(slot);
                return Err(internal_not_committed(
                    "local_cas_open_tmp",
                    err.to_string(),
                ));
            }
        };
        if let Err(err) = tmp_file.write_all(compressed_frame) {
            drop(tmp_file);
            let _ = staging_dir.dir.remove_file(&tmp_name);
            self.free_staging_slots
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(slot);
            return Err(internal_not_committed(
                "local_cas_write_tmp",
                err.to_string(),
            ));
        }

        pending.pin("blobs/.staging", &staging_dir);
        Ok((
            pending,
            Some(DeferredLocalTempFile {
                staging_dir,
                shard_dir,
                free_slots: Arc::clone(&self.free_staging_slots),
                op_gate: self.op_gate(),
                open_session_id: self.current_open_session_id(),
                slot: Some(slot),
                tmp_file: Some(tmp_file),
                tmp_name,
                tmp_unlinked: false,
                #[cfg(test)]
                fail_staging_unlink: false,
                space_id: space_id.clone(),
                publication_id: publication_id.to_owned(),
                file_name,
            }),
        ))
    }

    /// Reads `blobs/<space>/<aa>/<pub_id>.zst` without following symlinks and verifies Zstd + length + `BLAKE3`.
    pub fn read_verified(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        expected_digest: ContentDigest,
        expected_raw_size: u64,
    ) -> Result<Vec<u8>, PortError> {
        match self.read_verified_or_not_found(
            space_id,
            publication_id,
            expected_digest,
            expected_raw_size,
        )? {
            LocalBlobReadOutcome::Bytes(bytes) => Ok(bytes),
            LocalBlobReadOutcome::NotFound(detail) => {
                Err(internal_not_committed("local_cas_read_stat", detail))
            }
        }
    }

    pub(crate) fn read_verified_or_not_found(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
        expected_digest: ContentDigest,
        expected_raw_size: u64,
    ) -> Result<LocalBlobReadOutcome, PortError> {
        let (mut file, len) = match self.open_compressed(space_id, publication_id)? {
            LocalBlobOpenOutcome::Opened(file, len) => (file, len),
            LocalBlobOpenOutcome::NotFound(detail) => {
                return Ok(LocalBlobReadOutcome::NotFound(detail));
            }
        };
        let len = usize::try_from(len).map_err(|_| {
            internal_not_committed("local_cas_read_too_large", "blob exceeds usize")
        })?;
        let mut compressed = vec![0u8; len];
        file.read_exact(&mut compressed)
            .map_err(|err| internal_not_committed("local_cas_read_bytes", err.to_string()))?;
        Ok(LocalBlobReadOutcome::Bytes(decode_zstd_verified(
            &compressed,
            None,
            expected_raw_size,
            expected_digest,
        )?))
    }

    pub(super) fn open_compressed(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
    ) -> Result<LocalBlobOpenOutcome, PortError> {
        validate_safe_component(space_id.as_str())?;
        validate_safe_component(publication_id)?;
        let shard = local_blob_shard(publication_id);
        let shard_rel = format!("blobs/{}/{shard}", space_id.as_str());
        let file_name = format!("{publication_id}.zst");

        let shard = match self.open_dir(&shard_rel, false) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(LocalBlobOpenOutcome::NotFound(format!("{shard_rel}: {e}")));
            }
            Err(e) => {
                return Err(internal_not_committed(
                    "local_cas_open_dir",
                    format!("{shard_rel}: {e}"),
                ));
            }
        };
        self.read_from_dir(&shard, &file_name)
    }

    fn read_from_dir(
        &self,
        shard: &PinnedDir,
        name: &str,
    ) -> Result<LocalBlobOpenOutcome, PortError> {
        let options = &mut OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No).nonblock(true);
        // Reject non-regular files before open (in particular FIFOs), then verify
        // the descriptor actually opened, independently of the directory entry.
        let stat = match shard.dir.symlink_metadata(name) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(LocalBlobOpenOutcome::NotFound(e.to_string()));
            }
            Err(e) => {
                return Err(internal_not_committed("local_cas_read_stat", e.to_string()));
            }
        };
        if !stat.is_file() {
            return Err(internal_not_committed(
                "corrupt_local_blob_nonregular",
                name,
            ));
        }
        let file = match match shard.dir.open_with(name, options) {
            Err(e) if is_fd_exhausted_io_err(&e) => {
                self.evict_some_cached_dirs(64);
                shard.dir.open_with(name, options)
            }
            result => result,
        } {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(LocalBlobOpenOutcome::NotFound(e.to_string()));
            }
            Err(e) => {
                return Err(internal_not_committed("local_cas_read_open", e.to_string()));
            }
        };
        let meta = file
            .metadata()
            .map_err(|e| internal_not_committed("local_cas_read_stat", e.to_string()))?;
        if !meta.is_file() {
            return Err(internal_not_committed(
                "corrupt_local_blob_nonregular",
                name,
            ));
        }
        if meta.len() > MAX_LOCAL_COMPRESSED_READ_BYTES {
            return Err(internal_not_committed(
                "local_cas_read_too_large",
                format!(
                    "blob compressed size {} exceeds ceiling {MAX_LOCAL_COMPRESSED_READ_BYTES}",
                    meta.len()
                ),
            ));
        }
        Ok(LocalBlobOpenOutcome::Opened(file, meta.len()))
    }

    /// Deletes `blobs/<space>/<aa>/<pub_id>.zst` and syncs the shard directory.
    pub fn delete_physical_file(
        &self,
        space_id: &SpaceId,
        publication_id: &str,
    ) -> Result<(), PortError> {
        validate_safe_component(space_id.as_str())?;
        validate_safe_component(publication_id)?;
        let shard = local_blob_shard(publication_id);
        let shard_rel = format!("blobs/{}/{shard}", space_id.as_str());
        self.unlink_and_sync(&shard_rel, &format!("{publication_id}.zst"))
    }

    fn unlink_and_sync(&self, parent: &str, name: &str) -> Result<(), PortError> {
        // The durable target is valid. The filesystem can become available again
        // after a mount, permission, non-regular entry, or sync problem is repaired.
        let blocked = |tag, detail: String| {
            crate::codec::unavailable_retryable(tag, detail, std::time::Duration::from_millis(250))
        };
        let dir = match self.open_dir(parent, false) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(blocked("local_cas_delete_dir", e.to_string()));
            }
        };
        match dir.dir.symlink_metadata(name) {
            Ok(md) if !md.is_file() => {
                return Err(blocked("local_cas_nonregular_entry", name.to_owned()));
            }
            Ok(_) => match dir.dir.remove_file(name) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => {
                    return Err(blocked("local_cas_unlink_failed", e.to_string()));
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => {
                return Err(blocked("local_cas_delete_stat", e.to_string()));
            }
        }
        dir.sync()
            .map_err(|e| blocked("local_cas_sync_dir", e.to_string()))
    }

    pub fn flush_single_dir(&self, rel: &str) -> Result<(), PortError> {
        self.resolve_dir(rel, false)?
            .sync()
            .map_err(|e| internal_not_committed("local_cas_sync_dir", e.to_string()))
    }

    pub fn flush_dir_syncs(&self, pending: &PendingDirSyncs) -> Result<(), PortError> {
        for barrier in pending.barriers() {
            barrier.sync(self)?;
        }
        Ok(())
    }
}

fn collect_publications_in_dir(
    blobs_dir: &Dir,
    stop_at_first: bool,
) -> Result<Vec<(SpaceId, String)>, PortError> {
    let spaces = blobs_dir
        .entries()
        .map_err(|err| internal_not_committed("local_cas_scan_spaces", err.to_string()))?;
    let mut out = Vec::new();
    for space_entry in spaces {
        let space_entry = space_entry
            .map_err(|err| internal_not_committed("local_cas_scan_space_entry", err.to_string()))?;
        let Ok(space_name) = space_entry.file_name().into_string() else {
            continue;
        };
        if space_name.starts_with('.') || !safe_component(&space_name) {
            continue;
        }
        let Ok(space_id) = SpaceId::parse(&space_name) else {
            continue;
        };
        let space_dir = blobs_dir.open_dir_nofollow(&space_name).map_err(|err| {
            internal_not_committed("local_cas_scan_open_space", format!("{space_name}: {err}"))
        })?;
        let shards = space_dir.entries().map_err(|err| {
            internal_not_committed("local_cas_scan_shards", format!("{space_name}: {err}"))
        })?;
        for shard_entry in shards {
            let shard_entry = shard_entry.map_err(|err| {
                internal_not_committed("local_cas_scan_shard_entry", format!("{space_name}: {err}"))
            })?;
            let Ok(shard_name) = shard_entry.file_name().into_string() else {
                continue;
            };
            if shard_name.len() != 2 || !shard_name.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let shard_dir = space_dir.open_dir_nofollow(&shard_name).map_err(|err| {
                internal_not_committed(
                    "local_cas_scan_open_shard",
                    format!("{space_name}/{shard_name}: {err}"),
                )
            })?;
            let files = shard_dir.entries().map_err(|err| {
                internal_not_committed(
                    "local_cas_scan_files",
                    format!("{space_name}/{shard_name}: {err}"),
                )
            })?;
            for file_entry in files {
                let file_entry = file_entry.map_err(|err| {
                    internal_not_committed(
                        "local_cas_scan_file_entry",
                        format!("{space_name}/{shard_name}: {err}"),
                    )
                })?;
                let Ok(file_name) = file_entry.file_name().into_string() else {
                    continue;
                };
                let Some(pub_id) = file_name.strip_suffix(".zst") else {
                    continue;
                };
                if !safe_component(pub_id) || local_blob_shard(pub_id) != shard_name {
                    continue;
                }
                let meta = shard_dir.symlink_metadata(&file_name).map_err(|err| {
                    internal_not_committed(
                        "local_cas_scan_file_stat",
                        format!("{space_name}/{shard_name}/{file_name}: {err}"),
                    )
                })?;
                if meta.file_type().is_symlink() {
                    return Err(internal_not_committed(
                        "local_cas_scan_symlink_rejected",
                        format!("{space_name}/{shard_name}/{file_name}"),
                    ));
                }
                if !meta.is_file() {
                    continue;
                }
                out.push((space_id.clone(), pub_id.to_owned()));
                if stop_at_first {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

fn inflight_marker_name(space_id: &str, publication_id: &str) -> String {
    format!("pub.{space_id}.{publication_id}.inflight")
}

fn parse_inflight_marker_name(name: &str) -> Option<(SpaceId, String)> {
    let rest = name.strip_prefix("pub.")?.strip_suffix(".inflight")?;
    let (space_str, pub_id) = rest.split_once('.')?;
    if pub_id.contains('.') || !safe_component(space_str) || !safe_component(pub_id) {
        return None;
    }
    let space_id = SpaceId::parse(space_str).ok()?;
    Some((space_id, pub_id.to_owned()))
}

fn safe_component(comp: &str) -> bool {
    !comp.is_empty() && comp != "." && comp != ".." && !comp.contains(['/', '\\', '\0'])
}

fn validate_safe_component(comp: &str) -> Result<(), PortError> {
    if safe_component(comp) {
        Ok(())
    } else {
        Err(internal_not_committed(
            "local_cas_invalid_path_component",
            comp,
        ))
    }
}

fn sync_blob_file(file: &cap_std::fs::File) -> Result<(), PortError> {
    #[cfg(target_os = "macos")]
    {
        // On macOS, std::fs::File::sync_all issues fcntl(F_FULLFSYNC) for true media durability.
        file.sync_all()
            .map_err(|err| internal_not_committed("local_cas_fullfsync", err.to_string()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_data()
            .map_err(|err| internal_not_committed("local_cas_fdatasync", err.to_string()))
    }
}
