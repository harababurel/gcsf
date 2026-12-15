use super::drive_facade::{DriveClient, FlushFailure, ReadCacheLookup};
use super::{Config, DriveAttributes, File, FileId, FileManager};
use crate::DriveFacade;
use drive3;
use failure::{Error, err_msg};
use fuser::{
    AccessFlags, BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyStatfs, ReplyWrite, ReplyXattr, Request,
    WriteFlags,
};
use lru_time_cache::LruCache;
use std;
use std::clone::Clone;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

pub type Inode = u64;

const TRASH_INODE: Inode = 2;

/// Returns EROFS if filesystem is in read-only mode
macro_rules! reject_if_readonly {
    ($self:ident, $reply:ident) => {
        if $self.read_only {
            warn!("Rejecting write operation: filesystem is read-only");
            $reply.error(Errno::EROFS);
            return;
        } else if $self.shutting_down.load(Ordering::Acquire) {
            warn!("Rejecting write operation: filesystem is shutting down");
            $reply.error(Errno::EIO);
            return;
        }
    };
}

macro_rules! lock_state {
    ($self:ident, $reply:ident) => {
        match $self.state() {
            Ok(state) => state,
            Err(error) => {
                $reply.error(error);
                return;
            }
        }
    };
}

/// A weak-referenced per-key mutex table.
///
/// Allows concurrent FUSE workers to serialize I/O on the same file or chunk without holding the
/// global metadata lock, while automatically reclaiming idle entries as soon as no thread holds
/// an `Arc` for a key.
struct KeyedLockTable<K> {
    locks: Mutex<HashMap<K, Weak<Mutex<()>>>>,
}

impl<K: Eq + Hash> KeyedLockTable<K> {
    fn new() -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: K) -> Arc<Mutex<()>> {
        let mut table = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = table.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        // Periodically prune dead weak entries so memory stays bounded on large drives.
        if table.len() > 256 {
            table.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(()));
        table.insert(key, Arc::downgrade(&lock));
        lock
    }
}

/// Clears an `AtomicBool` flag on drop so early returns or errors never leave a background guard
/// stuck set.
struct AtomicFlagGuard<'a>(&'a AtomicBool);

impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// An empty FUSE file system. It can be used in a mounting test aimed to determine whether or
/// not the real file system can be mounted as well. If the test fails, the application can fail
/// early instead of wasting time constructing the real file system.
pub struct NullFs;
impl Filesystem for NullFs {}

struct GcsfState {
    manager: FileManager,
    statfs_cache: LruCache<String, u64>,
}

/// A FUSE file system which is linked to a Google Drive account.
pub struct Gcsf {
    /// Protects the in-memory file tree and caches. Never held across network I/O.
    state: Arc<Mutex<GcsfState>>,
    /// Per-DriveId lock serializing flushes, truncates, renames, and deletes on the same file.
    file_locks: Arc<KeyedLockTable<String>>,
    /// Per-`(DriveId, chunk_index)` lock deduplicating concurrent fetches of the same chunk.
    chunk_locks: Arc<KeyedLockTable<(String, u64)>>,
    /// Prevents concurrent `readdir` calls from issuing duplicate `changes.list` syncs.
    sync_in_progress: Arc<AtomicBool>,
    /// Serializes `statfs` refreshes without blocking metadata or read/write operations.
    statfs_lock: Arc<Mutex<()>>,
    read_only: bool,
    shutting_down: Arc<AtomicBool>,
}

/// A handle used by the mount process to stop writes and flush pending data safely.
pub struct GcsfControl {
    state: Arc<Mutex<GcsfState>>,
    shutting_down: Arc<AtomicBool>,
}

impl GcsfControl {
    /// Rejects future writes and flushes all operations accepted before shutdown began.
    pub fn begin_shutdown(&self) -> Result<(), Error> {
        self.shutting_down.store(true, Ordering::Release);
        self.flush_pending()
    }

    /// Flushes all pending file operations to Drive.
    pub fn flush_pending(&self) -> Result<(), Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| err_msg("Filesystem state lock was poisoned during shutdown"))?;
        state.manager.flush_all()
    }
}

const TTL: std::time::Duration = std::time::Duration::from_secs(1);

/// The extended attributes (name, value) exposing a file's Drive metadata. Attributes whose
/// value Drive does not provide for the file are omitted.
fn drive_xattrs(attributes: &DriveAttributes) -> Vec<(&'static str, &str)> {
    let content = &attributes.content;
    [
        ("user.gcsf.id", &attributes.id),
        ("user.gcsf.mime_type", &content.mime_type),
        ("user.gcsf.owner", &attributes.owners),
        ("user.gcsf.web_link", &attributes.web_link),
        ("user.gcsf.md5", &content.md5),
        ("user.gcsf.sha1", &content.sha1),
        ("user.gcsf.sha256", &content.sha256),
        ("user.gcsf.revision", &content.revision),
    ]
    .into_iter()
    .filter_map(|(name, value)| value.as_deref().map(|value| (name, value)))
    .collect()
}

/// The `listxattr` payload: every attribute name followed by a NUL byte.
fn xattr_name_list(attributes: &DriveAttributes) -> Vec<u8> {
    drive_xattrs(attributes)
        .into_iter()
        .flat_map(|(name, _)| name.bytes().chain(std::iter::once(0)))
        .collect()
}

/// Answers an xattr request following the FUSE protocol: a `size` of 0 asks for the length of
/// the value, otherwise the value is returned if it fits in `size` bytes.
fn reply_xattr(reply: ReplyXattr, size: u32, value: &[u8]) {
    let Ok(len) = u32::try_from(value.len()) else {
        reply.error(Errno::E2BIG);
        return;
    };
    if size == 0 {
        reply.size(len);
    } else if len > size {
        reply.error(Errno::ERANGE);
    } else {
        reply.data(value);
    }
}

impl Gcsf {
    /// Constructs a Gcsf instance using a given Config.
    pub fn with_config(config: Config) -> Result<Self, Error> {
        let manager = FileManager::with_drive_facade(
            config.rename_identical_files(),
            config.add_extensions_to_special_files(),
            config.skip_trash(),
            config.sync_interval(),
            DriveFacade::new(&config),
        )?;
        Ok(Gcsf {
            state: Arc::new(Mutex::new(GcsfState {
                manager,
                statfs_cache: LruCache::<String, u64>::with_expiry_duration_and_capacity(
                    config.cache_statfs_seconds(),
                    2,
                ),
            })),
            file_locks: Arc::new(KeyedLockTable::new()),
            chunk_locks: Arc::new(KeyedLockTable::new()),
            sync_in_progress: Arc::new(AtomicBool::new(false)),
            statfs_lock: Arc::new(Mutex::new(())),
            read_only: config.read_only(),
            shutting_down: Arc::new(AtomicBool::new(false)),
        })
    }

    #[cfg(test)]
    fn from_manager_for_testing(manager: FileManager) -> Self {
        Gcsf {
            state: Arc::new(Mutex::new(GcsfState {
                manager,
                statfs_cache: LruCache::<String, u64>::with_expiry_duration_and_capacity(
                    std::time::Duration::from_secs(60),
                    2,
                ),
            })),
            file_locks: Arc::new(KeyedLockTable::new()),
            chunk_locks: Arc::new(KeyedLockTable::new()),
            sync_in_progress: Arc::new(AtomicBool::new(false)),
            statfs_lock: Arc::new(Mutex::new(())),
            read_only: false,
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns a handle that can freeze writes and flush pending data during unmount.
    pub fn control(&self) -> GcsfControl {
        GcsfControl {
            state: Arc::clone(&self.state),
            shutting_down: Arc::clone(&self.shutting_down),
        }
    }

    fn state(&self) -> Result<MutexGuard<'_, GcsfState>, Errno> {
        let state = self.state.lock().map_err(|_| {
            error!("Filesystem state lock was poisoned; refusing to continue");
            Errno::EIO
        })?;
        if self.shutting_down.load(Ordering::Acquire) {
            Err(Errno::EIO)
        } else {
            Ok(state)
        }
    }

    /// Reads `[offset, offset + size)` for `ino` without holding the global `state` lock across
    /// any network download.
    fn read_inode(&self, ino: u64, offset: usize, size: usize) -> Result<Vec<u8>, Errno> {
        let id = FileId::Inode(ino);

        // Step 1: Fast path — check cache and gather file metadata under a brief lock.
        let (drive_id, mime, remote_size, client, lookup) = {
            let mut state = self.state()?;
            let Some(file) = state.manager.get_file(&id) else {
                return Err(Errno::ENOENT);
            };
            let mime = file
                .drive_file
                .as_ref()
                .and_then(|f| f.mime_type.as_ref())
                .cloned();
            let Some(drive_id) = file.drive_id() else {
                return Err(Errno::EIO);
            };
            let remote_size = state.manager.drive_file_size(&id);
            let client = state.manager.df.client();
            let lookup = state.manager.df.lookup_read_cache(
                &drive_id,
                mime.as_deref(),
                remote_size,
                offset,
                size,
            );
            (drive_id, mime, remote_size, client, lookup)
        };

        match lookup {
            ReadCacheLookup::Hit(window) => Ok(window),
            ReadCacheLookup::NeedFullExport { generation } => {
                // Serialize full exports of the same file without blocking any other file.
                let file_lock = self.file_locks.get(drive_id.clone());
                let _file_guard = file_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                // Re-check cache in case another thread completed the export while we waited.
                {
                    let mut state = self.state()?;
                    if let ReadCacheLookup::Hit(window) = state.manager.df.lookup_read_cache(
                        &drive_id,
                        mime.as_deref(),
                        remote_size,
                        offset,
                        size,
                    ) {
                        return Ok(window);
                    }
                }

                // Network download happens completely outside `self.state`.
                let data = client.get_file_content(&drive_id, mime.clone()).map_err(|e| {
                    error!("read({}) export/download failed: {:?}", drive_id, e);
                    Errno::EIO
                })?;

                let mut state = self.state()?;
                state
                    .manager
                    .df
                    .insert_full_if_current(&drive_id, generation, data);
                match state.manager.df.lookup_read_cache(
                    &drive_id,
                    mime.as_deref(),
                    remote_size,
                    offset,
                    size,
                ) {
                    ReadCacheLookup::Hit(window) => Ok(window),
                    _ => Err(Errno::EIO),
                }
            }
            ReadCacheLookup::NeedChunks {
                generation,
                missing_chunks,
                ..
            } => {
                // Fetch each missing chunk via HTTP Range outside `self.state`, locking only that
                // specific `(drive_id, chunk_idx)` so different files (and different chunks of the
                // same file) can download concurrently without blocking metadata ops.
                for (chunk_idx, range_start, range_end_incl) in missing_chunks {
                    let chunk_lock = self.chunk_locks.get((drive_id.clone(), chunk_idx));
                    let _chunk_guard = chunk_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());

                    // Re-check whether another thread already fetched this chunk while we waited.
                    let already_cached = {
                        let mut state = self.state()?;
                        match state.manager.df.lookup_read_cache(
                            &drive_id,
                            mime.as_deref(),
                            remote_size,
                            range_start as usize,
                            1,
                        ) {
                            ReadCacheLookup::Hit(_) => true,
                            ReadCacheLookup::NeedChunks {
                                missing_chunks: still_missing,
                                ..
                            } => !still_missing.iter().any(|(idx, _, _)| *idx == chunk_idx),
                            ReadCacheLookup::NeedFullExport { .. } => false,
                        }
                    };
                    if already_cached {
                        continue;
                    }

                    let chunk_data = client
                        .download_range(&drive_id, range_start, range_end_incl)
                        .map_err(|e| {
                            error!(
                                "read({}) chunk {} ({}-{}) failed: {:?}",
                                drive_id, chunk_idx, range_start, range_end_incl, e
                            );
                            Errno::EIO
                        })?;

                    let mut state = self.state()?;
                    state.manager.df.insert_chunk_if_current(
                        &drive_id,
                        chunk_idx,
                        generation,
                        chunk_data,
                    );
                }

                let mut state = self.state()?;
                match state.manager.df.lookup_read_cache(
                    &drive_id,
                    mime.as_deref(),
                    remote_size,
                    offset,
                    size,
                ) {
                    ReadCacheLookup::Hit(window) => Ok(window),
                    _ => Err(Errno::EIO),
                }
            }
        }
    }

    /// Flushes any pending writes for `drive_id` without holding the global `state` lock across
    /// the Drive upload. Caller must hold the per-file lock for `drive_id` (or call
    /// `flush_drive_id`, which acquires it).
    fn flush_drive_id_locked(&self, drive_id: &str) -> Result<(), FlushFailure> {
        let (operations, known_remote_size, client) = {
            let state = self.state().map_err(|_| FlushFailure {
                error: err_msg("Filesystem state unavailable during flush"),
                outcome_indeterminate: false,
            })?;
            let Some(ops) = state.manager.df.snapshot_pending_operations(drive_id) else {
                return Ok(());
            };
            let remote_size = state
                .manager
                .drive_file_size(&FileId::DriveId(drive_id.to_string()));
            let client = state.manager.df.client();
            (ops, remote_size, client)
        };

        let flushed_count = operations.len();
        let skip_base_download =
            DriveFacade::pending_ops_replace_entire_file(&operations, known_remote_size);

        // Network upload runs completely outside `self.state`.
        let (uploaded_data, uploaded_meta) =
            client.upload_flushed_content(drive_id, &operations, skip_base_download)?;
        let new_size = uploaded_data.len() as u64;

        let mut state = self.state().map_err(|_| FlushFailure {
            error: err_msg("Filesystem state unavailable after flush"),
            outcome_indeterminate: true,
        })?;
        state.manager.df.commit_flushed_operations(
            drive_id,
            flushed_count,
            uploaded_data,
            &uploaded_meta,
        );
        state
            .manager
            .set_drive_file_size(&FileId::DriveId(drive_id.to_string()), new_size);
        Ok(())
    }

    /// Flushes any pending writes for `ino` without holding `self.state` across network I/O.
    fn flush_inode(&self, ino: u64) -> Result<(), Error> {
        let drive_id = {
            let state = self
                .state()
                .map_err(|_| err_msg("Filesystem state unavailable"))?;
            let Some(drive_id) = state.manager.get_drive_id(&FileId::Inode(ino)) else {
                return Err(err_msg(format!(
                    "Cannot find drive id of {:?}",
                    FileId::Inode(ino)
                )));
            };
            if !state.manager.df.has_pending_writes(&drive_id) {
                return Ok(());
            }
            drive_id
        };

        let file_lock = self.file_locks.get(drive_id.clone());
        let _guard = file_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.flush_drive_id_locked(&drive_id)
            .map_err(|failure| failure.error)
    }

    /// Syncs remote Drive changes if `sync_interval` has elapsed, without holding `self.state`
    /// during the network call. If another thread is already syncing, returns immediately so
    /// concurrent `readdir` calls do not pile up behind it.
    fn maybe_sync_out_of_lock(&self) {
        let (client, token) = {
            let Ok(state) = self.state() else {
                return;
            };
            if !state.manager.should_sync() {
                return;
            }
            if self
                .sync_in_progress
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            (
                state.manager.df.client(),
                state.manager.df.peek_changes_token(),
            )
        };
        let _flag_guard = AtomicFlagGuard(&self.sync_in_progress);

        info!("Checking for changes and possibly applying them.");
        match client.get_all_changes_with_token(token) {
            Ok((changes, next_token)) => {
                if let Ok(mut state) = self.state()
                    && let Err(e) = state.manager.apply_changes(changes, next_token)
                {
                    debug!("Could not apply remote changes: {}", e);
                }
            }
            Err(e) => {
                debug!("Could not perform sync: {}", e);
            }
        }
    }

    /// Removes (permanently deletes or moves to Trash) a file or empty directory identified by
    /// `drive_id`, running all Drive API calls outside `self.state`.
    fn remove_file_out_of_lock(
        &self,
        drive_id: String,
        trashed: bool,
        skip_trash: bool,
        client: DriveClient,
    ) -> Result<(), Error> {
        let file_lock = self.file_locks.get(drive_id.clone());
        let _guard = file_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let file_id = FileId::DriveId(drive_id.clone());
        if trashed || skip_trash {
            match client.delete_permanently(&drive_id) {
                Ok(true) => {
                    let mut state = self
                        .state()
                        .map_err(|_| err_msg("Filesystem state unavailable"))?;
                    if state.manager.contains(&file_id) {
                        state.manager.delete_locally(&file_id)?;
                    }
                    Ok(())
                }
                Ok(false) => Err(err_msg("Drive did not confirm permanent deletion")),
                Err(e) => Err(e),
            }
        } else {
            self.flush_drive_id_locked(&drive_id)
                .map_err(|failure| failure.error)?;
            client.move_to_trash(&drive_id)?;
            let mut state = self
                .state()
                .map_err(|_| err_msg("Filesystem state unavailable"))?;
            if state.manager.contains(&file_id) {
                state.manager.move_file_to_trash(&file_id, false)?;
            }
            Ok(())
        }
    }
}

impl Filesystem for Gcsf {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let state = lock_state!(self, reply);
        let id = FileId::ParentAndName {
            parent: parent.0,
            name: name.to_string(),
        };

        match state.manager.get_file(&id) {
            Some(file) => {
                reply.entry(&TTL, &file.attr, Generation(0));
            }
            None => {
                reply.error(Errno::ENOENT);
            }
        };
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let state = lock_state!(self, reply);
        match state.manager.get_file(&FileId::Inode(ino.0)) {
            Some(file) => {
                reply.attr(&TTL, &file.attr);
            }
            None => {
                reply.error(Errno::ENOENT);
            }
        };
    }

    fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        let state = lock_state!(self, reply);
        if !state.manager.contains(&FileId::Inode(ino.0)) {
            reply.error(Errno::ENOENT);
        } else if self.read_only && mask.contains(AccessFlags::W_OK) {
            reply.error(Errno::EROFS);
        } else {
            reply.ok();
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let state = lock_state!(self, reply);
        let id = FileId::Inode(ino.0);
        if !state.manager.contains(&id) {
            reply.error(Errno::ENOENT);
            return;
        }
        let attributes = state.manager.drive_attributes(&id).unwrap_or_default();
        let value = drive_xattrs(&attributes)
            .into_iter()
            .find(|(xattr_name, _)| OsStr::new(xattr_name) == name)
            .map(|(_, value)| value);
        match value {
            Some(value) => reply_xattr(reply, size, value.as_bytes()),
            None => reply.error(Errno::NO_XATTR),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let state = lock_state!(self, reply);
        let id = FileId::Inode(ino.0);
        if !state.manager.contains(&id) {
            reply.error(Errno::ENOENT);
            return;
        }
        let attributes = state.manager.drive_attributes(&id).unwrap_or_default();
        reply_xattr(reply, size, &xattr_name_list(&attributes));
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Ok(offset) = usize::try_from(offset) else {
            reply.error(Errno::EOVERFLOW);
            return;
        };
        match self.read_inode(ino.0, offset, size as usize) {
            Ok(data) => reply.data(&data),
            Err(errno) => reply.error(errno),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        reject_if_readonly!(self, reply);
        let Ok(offset) = usize::try_from(offset) else {
            reply.error(Errno::EOVERFLOW);
            return;
        };
        let Some(end) = offset.checked_add(data.len()) else {
            reply.error(Errno::EOVERFLOW);
            return;
        };
        let id = FileId::Inode(ino.0);
        let synchronous = flags.0 & (libc::O_SYNC | libc::O_DSYNC) != 0;

        if !synchronous {
            let mut state = lock_state!(self, reply);
            if !state.manager.contains(&id) {
                reply.error(Errno::ENOENT);
                return;
            }
            if let Err(error) = state.manager.write(&id, offset, data) {
                error!("write: {}", error);
                reply.error(Errno::EIO);
                return;
            }
            let Some(file) = state.manager.get_mut_file(&id) else {
                reply.error(Errno::EIO);
                return;
            };
            file.attr.size = file.attr.size.max(end as u64);
            file.attr.blocks = file.attr.size.div_ceil(512);
            reply.written(data.len() as u32);
            return;
        }

        // Synchronous write (`O_SYNC`/`O_DSYNC`): serialize on the file's I/O lock and run the
        // Drive flush outside `self.state`.
        let drive_id = {
            let state = lock_state!(self, reply);
            if !state.manager.contains(&id) {
                reply.error(Errno::ENOENT);
                return;
            }
            let Some(drive_id) = state.manager.get_drive_id(&id) else {
                reply.error(Errno::EIO);
                return;
            };
            drive_id
        };

        let file_lock = self.file_locks.get(drive_id.clone());
        let _guard = file_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let operation_index = {
            let mut state = lock_state!(self, reply);
            let idx = state.manager.df.pending_operation_count(&drive_id);
            if let Err(error) = state.manager.df.write(drive_id.clone(), offset, data) {
                error!("write: {}", error);
                reply.error(Errno::EIO);
                return;
            }
            idx
        };

        if let Err(failure) = self.flush_drive_id_locked(&drive_id) {
            if !failure.outcome_indeterminate
                && let Ok(mut state) = self.state()
            {
                state
                    .manager
                    .df
                    .rollback_pending_operation(&drive_id, operation_index);
            }
            error!("write: {}", failure.error);
            reply.error(Errno::EIO);
            return;
        }

        let mut state = lock_state!(self, reply);
        let Some(file) = state.manager.get_mut_file(&id) else {
            reply.error(Errno::EIO);
            return;
        };
        file.attr.size = file.attr.size.max(end as u64);
        file.attr.blocks = file.attr.size.div_ceil(512);
        reply.written(data.len() as u32);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.maybe_sync_out_of_lock();

        let state = lock_state!(self, reply);
        let mut curr_offs = offset.saturating_add(1);
        match state.manager.get_children(&FileId::Inode(ino.0)) {
            Some(children) => {
                let skip = usize::try_from(offset).unwrap_or(usize::MAX);
                for child in children.iter().skip(skip) {
                    if reply.add(child.attr.ino, curr_offs, child.kind(), child.name()) {
                        break;
                    } else {
                        curr_offs += 1;
                    }
                }
                reply.ok();
            }
            None => {
                reply.error(Errno::ENOENT);
            }
        };
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        reject_if_readonly!(self, reply);
        #[cfg(target_os = "linux")]
        let flags_supported = flags.is_empty() || flags == RenameFlags::RENAME_NOREPLACE;
        #[cfg(not(target_os = "linux"))]
        let flags_supported = flags.is_empty();
        if !flags_supported {
            reply.error(Errno::EINVAL);
            return;
        }
        let (Some(name), Some(newname)) = (name.to_str(), newname.to_str()) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let parent = parent.0;
        let newparent = newparent.0;
        let name = name.to_string();
        let newname = newname.to_string();

        let (inode, drive_id, target_parent_drive_id, client) = {
            let state = lock_state!(self, reply);
            let Some(inode) = state
                .manager
                .get_inode(&FileId::ParentAndName { parent, name })
            else {
                reply.error(Errno::ENOENT);
                return;
            };
            let destination = FileId::ParentAndName {
                parent: newparent,
                name: newname.clone(),
            };
            if let Some(destination_inode) = state.manager.get_inode(&destination) {
                if destination_inode == inode {
                    reply.ok();
                } else {
                    // Replacing a Drive object cannot be made atomic. Fail safely rather
                    // than creating two entries with the same POSIX name.
                    reply.error(Errno::EEXIST);
                }
                return;
            }
            let Some(drive_id) = state.manager.get_drive_id(&FileId::Inode(inode)) else {
                reply.error(Errno::EIO);
                return;
            };
            let target_parent_drive_id = if newparent == TRASH_INODE {
                None
            } else {
                match state.manager.get_drive_id(&FileId::Inode(newparent)) {
                    Some(pid) => Some(pid),
                    None => {
                        reply.error(Errno::EIO);
                        return;
                    }
                }
            };
            (inode, drive_id, target_parent_drive_id, state.manager.df.client())
        };

        let file_lock = self.file_locks.get(drive_id.clone());
        let _guard = file_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let result = if newparent == TRASH_INODE {
            self.flush_drive_id_locked(&drive_id)
                .map_err(|failure| failure.error)
                .and_then(|()| client.move_to_trash_with_name(&drive_id, &newname))
                .and_then(|()| {
                    let mut state = self
                        .state()
                        .map_err(|_| err_msg("Filesystem state unavailable"))?;
                    state
                        .manager
                        .rename_and_move_to_trash_locally(&FileId::Inode(inode), newname)
                })
        } else {
            let parent_drive_id = target_parent_drive_id.unwrap();
            client
                .move_to(&drive_id, &parent_drive_id, &newname)
                .and_then(|_| {
                    let mut state = self
                        .state()
                        .map_err(|_| err_msg("Filesystem state unavailable"))?;
                    state
                        .manager
                        .rename_locally(&FileId::Inode(inode), newparent, newname)
                })
        };

        match result {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("{:?}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        _fh: Option<FileHandle>,
        crtime: Option<std::time::SystemTime>,
        chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        reject_if_readonly!(self, reply);
        let id = FileId::Inode(ino.0);

        if let Some(new_size) = size {
            let Ok(new_size_usize) = usize::try_from(new_size) else {
                reply.error(Errno::EOVERFLOW);
                return;
            };
            let drive_id = {
                let state = lock_state!(self, reply);
                if !state.manager.contains(&id) {
                    error!("setattr: could not find inode={} in the file tree", ino.0);
                    reply.error(Errno::ENOENT);
                    return;
                }
                let Some(drive_id) = state.manager.get_drive_id(&id) else {
                    reply.error(Errno::EIO);
                    return;
                };
                drive_id
            };

            let file_lock = self.file_locks.get(drive_id.clone());
            let _guard = file_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let operation_index = {
                let mut state = lock_state!(self, reply);
                let idx = state.manager.df.pending_operation_count(&drive_id);
                state.manager.df.truncate(drive_id.clone(), new_size_usize);
                idx
            };

            if let Err(failure) = self.flush_drive_id_locked(&drive_id) {
                if !failure.outcome_indeterminate
                    && let Ok(mut state) = self.state()
                {
                    state
                        .manager
                        .df
                        .rollback_pending_operation(&drive_id, operation_index);
                }
                error!("setattr: could not stage truncate: {}", failure.error);
                reply.error(Errno::EIO);
                return;
            }
        }

        let mut state = lock_state!(self, reply);
        if !state.manager.contains(&id) {
            error!("setattr: could not find inode={} in the file tree", ino.0);
            reply.error(Errno::ENOENT);
            return;
        }

        let Some(file) = state.manager.get_mut_file(&id) else {
            reply.error(Errno::EIO);
            return;
        };

        let new_attr = FileAttr {
            ino: file.attr.ino,
            kind: file.attr.kind,
            size: size.unwrap_or(file.attr.size),
            blocks: size.unwrap_or(file.attr.size).div_ceil(512),
            blksize: file.attr.blksize,
            atime: match atime.unwrap_or(fuser::TimeOrNow::SpecificTime(file.attr.atime)) {
                fuser::TimeOrNow::SpecificTime(t) => t,
                fuser::TimeOrNow::Now => std::time::SystemTime::now(),
            },
            mtime: match mtime.unwrap_or(fuser::TimeOrNow::SpecificTime(file.attr.mtime)) {
                fuser::TimeOrNow::SpecificTime(t) => t,
                fuser::TimeOrNow::Now => std::time::SystemTime::now(),
            },
            ctime: chgtime.unwrap_or(file.attr.ctime),
            crtime: crtime.unwrap_or(file.attr.crtime),
            perm: file.attr.perm,
            nlink: file.attr.nlink,
            uid: uid.unwrap_or(file.attr.uid),
            gid: gid.unwrap_or(file.attr.gid),
            rdev: file.attr.rdev,
            flags: flags.map_or(file.attr.flags, |flags| flags.bits()),
        };

        file.attr = new_attr;
        reply.attr(&TTL, &file.attr);
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        reject_if_readonly!(self, reply);
        let Some(filename) = name.to_str().map(str::to_string) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let parent = parent.0;

        let (parent_drive_id, client) = {
            let state = lock_state!(self, reply);
            if !state.manager.contains(&FileId::Inode(parent)) {
                error!(
                    "create: could not find parent inode={} in the file tree",
                    parent
                );
                reply.error(Errno::ENOENT);
                return;
            }
            if state.manager.contains(&FileId::ParentAndName {
                parent,
                name: filename.clone(),
            }) {
                error!(
                    "create: file {:?} of parent(inode={}) already exists",
                    name, parent
                );
                reply.error(Errno::EEXIST);
                return;
            }
            let Some(parent_drive_id) = state.manager.get_drive_id(&FileId::Inode(parent)) else {
                reply.error(Errno::EIO);
                return;
            };
            (parent_drive_id, state.manager.df.client())
        };

        let template = drive3::api::File {
            name: Some(filename.clone()),
            mime_type: None,
            parents: Some(vec![parent_drive_id.clone()]),
            ..Default::default()
        };

        // Drive API create runs outside `self.state`.
        let created = match client.create(&template) {
            Ok(file) => file,
            Err(e) => {
                error!("create: {}", e);
                reply.error(Errno::EIO);
                return;
            }
        };
        let Some(drive_id) = created.id.clone() else {
            error!("create: Drive created a file without an id");
            reply.error(Errno::EIO);
            return;
        };

        let mut state = lock_state!(self, reply);
        if state.manager.contains(&FileId::ParentAndName {
            parent,
            name: filename.clone(),
        }) {
            drop(state);
            let _ = client.delete_permanently(&drive_id);
            reply.error(Errno::EEXIST);
            return;
        }

        let file = File {
            name: filename.clone(),
            attr: FileAttr {
                ino: INodeNo(state.manager.next_available_inode()),
                kind: FileType::RegularFile,
                size: 0,
                blocks: 0,
                blksize: 512,
                atime: std::time::SystemTime::now(),
                mtime: std::time::SystemTime::now(),
                ctime: std::time::SystemTime::now(),
                crtime: std::time::SystemTime::now(),
                perm: 0o744,
                nlink: 0,
                uid: req.uid(),
                gid: req.gid(),
                rdev: 0,
                flags: 0,
            },
            identical_name_id: None,
            drive_file: Some(drive3::api::File {
                id: Some(drive_id.clone()),
                name: Some(filename),
                mime_type: created.mime_type.clone(),
                size: Some(0),
                parents: Some(vec![parent_drive_id]),
                owners: created.owners.clone(),
                web_view_link: created.web_view_link.clone(),
                ..Default::default()
            }),
        };

        let attr = file.attr;
        state.manager.df.record_created_content(drive_id.clone(), &created);
        match state.manager.add_file_locally(file, Some(FileId::Inode(parent))) {
            Ok(()) => {
                reply.created(
                    &TTL,
                    &attr,
                    Generation(0),
                    FileHandle(0),
                    FopenFlags::empty(),
                );
            }
            Err(e) => {
                drop(state);
                let _ = client.delete_permanently(&drive_id);
                error!("create: {}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reject_if_readonly!(self, reply);
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let id = FileId::ParentAndName {
            parent: parent.0,
            name: name.to_string(),
        };

        let (drive_id, trashed, skip_trash, client) = {
            let state = lock_state!(self, reply);
            let Some(file) = state.manager.get_file(&id) else {
                reply.error(Errno::ENOENT);
                return;
            };
            if file.kind() == FileType::Directory {
                reply.error(Errno::EISDIR);
                return;
            }
            let Some(drive_id) = file.drive_id() else {
                reply.error(Errno::EIO);
                return;
            };
            (
                drive_id,
                file.is_trashed(),
                state.manager.skip_trash,
                state.manager.df.client(),
            )
        };

        match self.remove_file_out_of_lock(drive_id, trashed, skip_trash, client) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("{:?}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn forget(&self, _req: &Request, _ino: INodeNo, _nlookup: u64) {}

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        reject_if_readonly!(self, reply);
        let Some(dirname) = name.to_str().map(str::to_string) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let parent = parent.0;

        let (parent_drive_id, client) = {
            let state = lock_state!(self, reply);
            if !state.manager.contains(&FileId::Inode(parent)) {
                error!(
                    "mkdir: could not find parent inode={} in the file tree",
                    parent
                );
                reply.error(Errno::ENOENT);
                return;
            }
            if state.manager.contains(&FileId::ParentAndName {
                parent,
                name: dirname.clone(),
            }) {
                error!(
                    "mkdir: file {:?} of parent(inode={}) already exists",
                    name, parent
                );
                reply.error(Errno::EEXIST);
                return;
            }
            let Some(parent_drive_id) = state.manager.get_drive_id(&FileId::Inode(parent)) else {
                reply.error(Errno::EIO);
                return;
            };
            (parent_drive_id, state.manager.df.client())
        };

        let template = drive3::api::File {
            name: Some(dirname.clone()),
            mime_type: Some("application/vnd.google-apps.folder".to_string()),
            parents: Some(vec![parent_drive_id.clone()]),
            ..Default::default()
        };

        let created = match client.create(&template) {
            Ok(dir) => dir,
            Err(e) => {
                error!("mkdir: {}", e);
                reply.error(Errno::EIO);
                return;
            }
        };
        let Some(drive_id) = created.id.clone() else {
            error!("mkdir: Drive created a folder without an id");
            reply.error(Errno::EIO);
            return;
        };

        let mut state = lock_state!(self, reply);
        if state.manager.contains(&FileId::ParentAndName {
            parent,
            name: dirname.clone(),
        }) {
            drop(state);
            let _ = client.delete_permanently(&drive_id);
            reply.error(Errno::EEXIST);
            return;
        }

        let dir = File {
            name: dirname.clone(),
            attr: FileAttr {
                ino: INodeNo(state.manager.next_available_inode()),
                kind: FileType::Directory,
                size: 512,
                blocks: 1,
                atime: std::time::SystemTime::now(),
                mtime: std::time::SystemTime::now(),
                ctime: std::time::SystemTime::now(),
                crtime: std::time::SystemTime::now(),
                blksize: 512,
                perm: 0o644,
                nlink: 0,
                uid: 0,
                gid: 0,
                rdev: 0,
                flags: 0,
            },
            identical_name_id: None,
            drive_file: Some(drive3::api::File {
                id: Some(drive_id.clone()),
                name: Some(dirname),
                mime_type: Some("application/vnd.google-apps.folder".to_string()),
                parents: Some(vec![parent_drive_id]),
                owners: created.owners.clone(),
                web_view_link: created.web_view_link.clone(),
                ..Default::default()
            }),
        };

        let attr = dir.attr;
        state.manager.df.record_created_content(drive_id.clone(), &created);
        match state.manager.add_file_locally(dir, Some(FileId::Inode(parent))) {
            Ok(()) => {
                reply.entry(&TTL, &attr, Generation(0));
            }
            Err(e) => {
                drop(state);
                let _ = client.delete_permanently(&drive_id);
                error!("mkdir: {}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        reject_if_readonly!(self, reply);
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let id = FileId::ParentAndName {
            parent: parent.0,
            name: name.to_string(),
        };

        let (drive_id, trashed, skip_trash, client) = {
            let state = lock_state!(self, reply);
            let Some(file) = state.manager.get_file(&id) else {
                reply.error(Errno::ENOENT);
                return;
            };
            if file.kind() != FileType::Directory {
                reply.error(Errno::ENOTDIR);
                return;
            }
            if state
                .manager
                .get_children(&id)
                .is_some_and(|children| !children.is_empty())
            {
                reply.error(Errno::ENOTEMPTY);
                return;
            }
            let Some(drive_id) = file.drive_id() else {
                reply.error(Errno::EIO);
                return;
            };
            (
                drive_id,
                file.is_trashed(),
                state.manager.skip_trash,
                state.manager.df.client(),
            )
        };

        match self.remove_file_out_of_lock(drive_id, trashed, skip_trash, client) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("{:?}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        if self.read_only {
            // In read-only mode, there are no pending writes, so flush is a no-op
            reply.ok();
            return;
        }
        match self.flush_inode(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("{:?}", e);
                reply.error(Errno::EIO);
            }
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if self.read_only {
            reply.ok();
            return;
        }
        match self.flush_inode(ino.0) {
            Ok(()) => reply.ok(),
            Err(error) => {
                error!("fsync: {:?}", error);
                reply.error(Errno::EIO);
            }
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if self.read_only {
            reply.ok();
            return;
        }
        match self.flush_inode(ino.0) {
            Ok(()) => reply.ok(),
            Err(error) => {
                error!("release: {:?}", error);
                reply.error(Errno::EIO);
            }
        }
    }

    fn destroy(&mut self) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                error!("Filesystem state is poisoned; attempting a final flush anyway");
                poisoned.into_inner()
            }
        };
        if let Err(error) = state.manager.flush_all() {
            let message = format!(
                "Could not flush all pending writes during unmount: {}",
                error
            );
            error!("{}", message);
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let cached_or_client = {
            let mut state = lock_state!(self, reply);
            if state.statfs_cache.contains_key("size") && state.statfs_cache.contains_key("capacity")
            {
                let size = state.statfs_cache.get("size").unwrap_or(&0).to_owned();
                let capacity = state.statfs_cache.get("capacity").unwrap_or(&0).to_owned();
                Ok((size, capacity, state.manager.files.len() as u64))
            } else {
                Err(state.manager.df.client())
            }
        };

        let (size, capacity, file_count) = match cached_or_client {
            Ok(values) => values,
            Err(client) => {
                let _statfs_guard = self
                    .statfs_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let (size, capacity) = client.size_and_capacity().unwrap_or((0, Some(0)));
                let capacity = capacity.unwrap_or(i64::MAX as u64);
                let mut state = lock_state!(self, reply);
                state.statfs_cache.insert("size".to_string(), size);
                state.statfs_cache.insert("capacity".to_string(), capacity);
                (size, capacity, state.manager.files.len() as u64)
            }
        };

        let bsize: u32 = 512;
        let blocks: u64 =
            capacity / (bsize as u64) + if capacity % (bsize as u64) > 0 { 1 } else { 0 };
        let bfree: u64 = capacity.saturating_sub(size) / (bsize as u64);

        reply.statfs(
            /* blocks:*/ blocks,
            /* bfree: */ bfree,
            /* bavail: */ bfree,
            /* files: */ u64::MAX,
            /* ffree: */ u64::MAX - file_count,
            /* bsize: */ bsize,
            /* namelen: */ 1024,
            /* frsize: */ bsize,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Gcsf, drive_xattrs, xattr_name_list};
    use crate::gcsf::{ContentMetadata, DriveAttributes, DriveFacade, File, FileId, FileManager};
    use fuser::{FileAttr, FileType, INodeNo};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};

    #[test]
    fn xattrs_expose_all_available_metadata() {
        let attributes = DriveAttributes {
            id: Some("id".to_string()),
            owners: Some("me@example.com".to_string()),
            web_link: Some("https://example.com/id".to_string()),
            content: ContentMetadata {
                md5: Some("md5".to_string()),
                sha1: Some("sha1".to_string()),
                sha256: Some("sha256".to_string()),
                revision: Some("revision".to_string()),
                mime_type: Some("application/zip".to_string()),
            },
        };
        assert_eq!(
            drive_xattrs(&attributes),
            vec![
                ("user.gcsf.id", "id"),
                ("user.gcsf.mime_type", "application/zip"),
                ("user.gcsf.owner", "me@example.com"),
                ("user.gcsf.web_link", "https://example.com/id"),
                ("user.gcsf.md5", "md5"),
                ("user.gcsf.sha1", "sha1"),
                ("user.gcsf.sha256", "sha256"),
                ("user.gcsf.revision", "revision"),
            ]
        );
        assert_eq!(
            xattr_name_list(&attributes),
            b"user.gcsf.id\0user.gcsf.mime_type\0user.gcsf.owner\0user.gcsf.web_link\0\
              user.gcsf.md5\0user.gcsf.sha1\0user.gcsf.sha256\0user.gcsf.revision\0"
        );
    }

    #[test]
    fn xattrs_omit_missing_metadata() {
        let md5_only = DriveAttributes {
            content: ContentMetadata {
                md5: Some("abc".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(drive_xattrs(&md5_only), vec![("user.gcsf.md5", "abc")]);
        assert_eq!(xattr_name_list(&md5_only), b"user.gcsf.md5\0");

        assert!(drive_xattrs(&DriveAttributes::default()).is_empty());
        assert!(xattr_name_list(&DriveAttributes::default()).is_empty());
    }

    #[test]
    fn slow_download_does_not_block_metadata_lookups() {
        // Simulates the exact deadlock that previously froze tmux/eza/t3code:
        // Thread 1 starts a slow range download on a file while Thread 2 queries metadata
        // (`get_file` / `getattr` equivalent). Thread 2 must complete immediately without waiting
        // for Thread 1's HTTP response.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let request_received = Arc::new(Barrier::new(2));
        let release_response = Arc::new(Barrier::new(2));

        let srv_received = Arc::clone(&request_received);
        let srv_release = Arc::clone(&release_response);
        let server_handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).unwrap();
            srv_received.wait();
            srv_release.wait();
            let body = b"0123456789abcdef";
            let resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-15/16\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
            stream.flush().unwrap();
        });

        let mut manager = FileManager::new_for_testing(false);
        manager.df = DriveFacade::new_for_testing_with_local_server(
            format!("http://{}", addr),
            16,
            64,
            Duration::from_secs(5),
        );
        manager
            .add_test_file(
                File {
                    name: "stems.zip".to_string(),
                    attr: FileAttr {
                        ino: INodeNo(10),
                        size: 16,
                        blocks: 1,
                        blksize: 512,
                        atime: SystemTime::UNIX_EPOCH,
                        mtime: SystemTime::UNIX_EPOCH,
                        ctime: SystemTime::UNIX_EPOCH,
                        crtime: SystemTime::UNIX_EPOCH,
                        kind: FileType::RegularFile,
                        perm: 0o644,
                        nlink: 1,
                        uid: 1000,
                        gid: 1000,
                        rdev: 0,
                        flags: 0,
                    },
                    identical_name_id: None,
                    drive_file: Some(drive3::api::File {
                        id: Some("slow-zip-id".to_string()),
                        name: Some("stems.zip".to_string()),
                        size: Some(16),
                        mime_type: Some("application/zip".to_string()),
                        ..Default::default()
                    }),
                },
                1,
            )
            .unwrap();

        let fs = Arc::new(Gcsf::from_manager_for_testing(manager));
        let fs_reader = Arc::clone(&fs);
        let reader_handle = thread::spawn(move || fs_reader.read_inode(10, 0, 16));

        // Wait until the HTTP Range request is actively in-flight on the server.
        request_received.wait();

        // Metadata lookup on the filesystem MUST succeed immediately (not blocked by download!).
        let start = Instant::now();
        {
            let state = fs.state().unwrap();
            let file = state
                .manager
                .get_file(&FileId::ParentAndName {
                    parent: 1,
                    name: "stems.zip".to_string(),
                })
                .unwrap();
            assert_eq!(file.attr.size, 16);
        }
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "metadata lookup was blocked by in-flight download: {:?}",
            start.elapsed()
        );

        // Now let the server respond and confirm the read completes cleanly.
        release_response.wait();
        let data = reader_handle.join().unwrap().unwrap();
        assert_eq!(data, b"0123456789abcdef");
        server_handle.join().unwrap();
    }
}
