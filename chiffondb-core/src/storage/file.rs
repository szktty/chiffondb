use std::collections::HashSet;
use std::fs::{File, OpenOptions as FsOpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::GraphError;
use crate::storage::buffer::PageCache;
use crate::storage::page::PAGE_SIZE;
use crate::storage::page_directory::PageDirectory;
use crate::storage::property::FREE_PAGE_MARKER;
use crate::storage::wal::{wal_path, WalFile};

/// Default in-memory page-cache budget for file-backed databases.
///
/// 4 MiB ≈ 1024 pages. Larger than SQLite's ~2 MiB default to suit an embedded
/// graph workload while still keeping the footprint small and bounded.
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 4 * 1024 * 1024;

/// Tunable options for opening or creating a database.
///
/// Shaped as a struct so future settings can be added as fields without breaking
/// callers (cf. sled's `Config`, SQLite's `open_v2`).
#[derive(Debug, Clone)]
pub struct OpenOptions {
    /// Upper bound on the page cache's in-memory footprint, in bytes.
    /// Converted to a page count via `max_memory_bytes / PAGE_SIZE`.
    pub max_memory_bytes: usize,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
        }
    }
}

impl OpenOptions {
    /// Number of pages the cache may hold for the given memory budget (at least 1).
    pub fn cache_capacity(&self) -> usize {
        (self.max_memory_bytes / PAGE_SIZE).max(1)
    }
}

/// Tracks canonical paths of file-backed databases currently open in this process.
/// Supplements the OS-level flock, which is unreliable within a single process on POSIX.
static OPEN_FILES: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn register_path(path: &Path) -> Result<(), GraphError> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    // Recover from a poisoned mutex rather than panicking (project rule: no unwrap): the guarded
    // HashSet stays consistent regardless of the panic that poisoned it.
    let mut guard = OPEN_FILES.lock().unwrap_or_else(|e| e.into_inner());
    let set = guard.get_or_insert_with(HashSet::new);
    if !set.insert(canonical) {
        return Err(GraphError::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "database file '{}' is already open in this process",
                path.display()
            ),
        )));
    }
    Ok(())
}

fn unregister_path(path: &Path) {
    if let Ok(mut guard) = OPEN_FILES.lock() {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(set) = guard.as_mut() {
            set.remove(&canonical);
        }
    }
}

pub const MAGIC: &[u8; 8] = b"CHIFFON\0";
/// On-disk format version. v2 added topology page counts at header offsets 40..48
/// (file-backed topology, Phase 2). v3 accompanies the product rename to ChiffonDB,
/// which also changed the magic from `TANABATA` to `CHIFFON\0`; old files are rejected.
/// v4 (variable-topology) adds the property page-directory root/len at offsets 48..56 and
/// makes property RIDs logical page numbers. v5 removes the now-vestigial segment-start fields
/// and the unused `page_directory_root` at offsets 16..32 (everything resolves through the
/// node/edge/property page directories), leaving 16..32 reserved. v6 adds the tier-1 label index
/// root at offset 16..20 (within that reserved range). v7 adds the tier-2 property index root at
/// offset 20..24. v8 changes the tier-2 index hash from `DefaultHasher` (not stable across Rust
/// releases) to a fixed FNV-1a, invalidating persisted index entries — old v7 files are rejected.
/// v9 adds the per-kind free-slot search hints at offsets 64..76. v10 (A-2 space reclaim) adds the
/// property free-page list head at offset 76..80 and grows the slotted-page header with a
/// `live_count` field (page format change), so old v9 property pages are rejected. A mismatch is
/// rejected by `FileHeader::deserialize` to avoid silently misreading an older layout.
/// v11 (change history, step 2) adds stable record ids: the next id at 24..32, the record-id
/// table directory at 80..88, and a `record_id` in the reserved bytes of node/edge records. Every
/// v11 change only fills bytes that v10 leaves zeroed, so a v10 file is upgraded in place
/// (`Database::upgrade_file`) instead of being rejected outright: `open` reports `NeedsUpgrade`.
/// Step 3 of the change history adds the change log and the transaction table (88..120), still
/// within v11 (develop-only v11 files written before it read those bytes as empty).
pub const VERSION: u32 = 11;

/// The one older version `Database::upgrade_file` converts from.
pub const UPGRADABLE_VERSION: u32 = 10;

/// Contents of the header page (Page 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    pub version: u32,
    /// Root page of the tier-1 label index (`0xFFFF_FFFF` = none yet). At offset 16..20, within
    /// the range freed in v5.
    pub label_index_root: u32,
    /// Root of the tier-2 property index bucket directory (`0xFFFF_FFFF` = none yet), offset
    /// 20..24. The rest of 16..32 (24..32) stays reserved.
    pub property_index_root: u32,
    pub schema_root: u32,
    /// Version number incremented on every schema change.
    pub schema_version: u32,
    /// Number of logical node pages in use. Doubles as the node page directory's mapped length
    /// (the directory's dense logical space is `0..node_page_count`).
    pub node_page_count: u32,
    /// Number of logical edge pages in use (= the edge page directory's mapped length).
    pub edge_page_count: u32,
    /// Root physical page of the property page directory (`0xFFFF_FFFF` = none yet).
    /// Property RIDs are logical page numbers resolved through this directory, so property
    /// pages no longer need a fixed contiguous range (design §3.4, variable-topology).
    pub property_dir_root: u32,
    /// Number of mapped logical property pages.
    pub property_dir_len: u32,
    /// Root physical page of the node page directory (`0xFFFF_FFFF` = none yet). Node logical
    /// pages resolve through this directory instead of a fixed interleaved segment, lifting the
    /// old ~2000-node cap (design §3.2, variable-topology). Mapped length = `node_page_count`.
    pub node_dir_root: u32,
    /// Root physical page of the edge page directory. Mapped length = `edge_page_count`.
    pub edge_dir_root: u32,
    /// Logical page number to start the free-slot search from, per kind (offsets 64..76). The
    /// slot allocators scan `hint..count` instead of `0..count`, making insertion amortized O(1)
    /// instead of O(n) per call. Invariant: pages below the hint were full when it was set (for
    /// property, "effectively full" = less than `HINT_FULL_THRESHOLD` free). The hint never
    /// affects correctness — only space efficiency — so it is read with a `min(_, count)` clamp
    /// and freely reset on rollback. `0` on a fresh DB (scan from the start, as before).
    pub node_first_free_page: u32,
    pub edge_first_free_page: u32,
    pub property_first_free_page: u32,
    /// Head of the property free-page list: the logical property page id of the first reusable
    /// (freed) page, or `NO_FREE_PAGE` if the list is empty (offset 76..80, A-2). Freed property
    /// pages stay mapped in the directory and form an intrusive stack (each free page stores the
    /// next free logical id in its body); `alloc_property_page` pops this list before appending, so
    /// deleted property space is reused instead of leaking. Header-truth, WAL-updated, reverts on
    /// rollback with the rest of the header — like the A-1 hints above.
    pub property_free_list_head: u32,
    /// Next stable record id to assign (offset 24..32, v11). `0` reads as "nothing assigned yet";
    /// ids start at 1. Reverts on rollback with the rest of the header, so ids assigned inside a
    /// rolled-back transaction are assigned again (accepted: no committed record ever held them).
    pub next_record_id: u64,
    /// Root physical page of the record-id table directory (`NO_DIR_ROOT` = none yet), 80..84.
    pub record_id_dir_root: u32,
    /// Mapped length of the record-id table directory, 84..88.
    pub record_id_dir_len: u32,
    /// Change-log page directory root (`NO_DIR_ROOT` = none yet), 88..92.
    pub log_dir_root: u32,
    /// Mapped length of the change-log page directory, 92..96.
    pub log_dir_len: u32,
    /// Bytes used in the change log, 96..104. Reverts on rollback, which drops the entries of
    /// a rolled-back transaction together with their pages.
    pub log_len: u64,
    /// Transaction table page directory root (`NO_DIR_ROOT` = none yet), 104..108.
    pub tx_dir_root: u32,
    /// Mapped length of the transaction table page directory, 108..112.
    pub tx_dir_len: u32,
    /// Number of committed transactions in the history (= the last sequence number), 112..120.
    pub tx_count: u64,
}

/// Header sentinel for "no page-directory root yet" (matches `PageDirectory::root`'s UNMAPPED).
pub const NO_DIR_ROOT: u32 = 0xFFFF_FFFF;

/// Header sentinel for "property free-page list is empty" (A-2). A real logical property page id
/// can never be `0xFFFF_FFFF` (that would need a ~16 TB file), so it's an unambiguous "no head".
pub const NO_FREE_PAGE: u32 = 0xFFFF_FFFF;

/// The page directories rooted in the header that are not topology or property pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxDir {
    RecordIds,
    ChangeLog,
    TxTable,
}

/// Selects which topology page directory (node or edge) a page-directory operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopologyKind {
    Node,
    Edge,
}

impl Default for FileHeader {
    fn default() -> Self {
        Self::new()
    }
}

impl FileHeader {
    pub fn new() -> Self {
        Self {
            version: VERSION,
            label_index_root: NO_DIR_ROOT,
            property_index_root: NO_DIR_ROOT,
            schema_root: 0,
            schema_version: 0,
            // Topology directories start empty; the first node/edge alloc maps logical page 0.
            node_page_count: 0,
            edge_page_count: 0,
            property_dir_root: NO_DIR_ROOT,
            property_dir_len: 0,
            node_dir_root: NO_DIR_ROOT,
            edge_dir_root: NO_DIR_ROOT,
            node_first_free_page: 0,
            edge_first_free_page: 0,
            property_first_free_page: 0,
            property_free_list_head: NO_FREE_PAGE,
            next_record_id: 1,
            record_id_dir_root: NO_DIR_ROOT,
            record_id_dir_len: 0,
            log_dir_root: NO_DIR_ROOT,
            log_dir_len: 0,
            log_len: 0,
            tx_dir_root: NO_DIR_ROOT,
            tx_dir_len: 0,
            tx_count: 0,
        }
    }

    pub fn serialize(&self) -> [u8; PAGE_SIZE] {
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&self.label_index_root.to_le_bytes());
        buf[20..24].copy_from_slice(&self.property_index_root.to_le_bytes());
        buf[24..32].copy_from_slice(&self.next_record_id.to_le_bytes());
        buf[32..36].copy_from_slice(&self.schema_root.to_le_bytes());
        buf[36..40].copy_from_slice(&self.schema_version.to_le_bytes());
        buf[40..44].copy_from_slice(&self.node_page_count.to_le_bytes());
        buf[44..48].copy_from_slice(&self.edge_page_count.to_le_bytes());
        buf[48..52].copy_from_slice(&self.property_dir_root.to_le_bytes());
        buf[52..56].copy_from_slice(&self.property_dir_len.to_le_bytes());
        buf[56..60].copy_from_slice(&self.node_dir_root.to_le_bytes());
        buf[60..64].copy_from_slice(&self.edge_dir_root.to_le_bytes());
        buf[64..68].copy_from_slice(&self.node_first_free_page.to_le_bytes());
        buf[68..72].copy_from_slice(&self.edge_first_free_page.to_le_bytes());
        buf[72..76].copy_from_slice(&self.property_first_free_page.to_le_bytes());
        buf[76..80].copy_from_slice(&self.property_free_list_head.to_le_bytes());
        buf[80..84].copy_from_slice(&self.record_id_dir_root.to_le_bytes());
        buf[84..88].copy_from_slice(&self.record_id_dir_len.to_le_bytes());
        buf[88..92].copy_from_slice(&self.log_dir_root.to_le_bytes());
        buf[92..96].copy_from_slice(&self.log_dir_len.to_le_bytes());
        buf[96..104].copy_from_slice(&self.log_len.to_le_bytes());
        buf[104..108].copy_from_slice(&self.tx_dir_root.to_le_bytes());
        buf[108..112].copy_from_slice(&self.tx_dir_len.to_le_bytes());
        buf[112..120].copy_from_slice(&self.tx_count.to_le_bytes());
        buf
    }

    pub fn deserialize(buf: &[u8; PAGE_SIZE]) -> Result<Self, GraphError> {
        Self::deserialize_with(buf, false)
    }

    /// Like `deserialize`, but with `accept_upgradable` a v10 header is read too (its v11 fields
    /// are zero there and are filled with their fresh-database defaults). Only the upgrade path
    /// passes `true`; the returned header keeps `version = 10` until the upgrade bumps it.
    pub fn deserialize_with(
        buf: &[u8; PAGE_SIZE],
        accept_upgradable: bool,
    ) -> Result<Self, GraphError> {
        if &buf[0..8] != MAGIC {
            return Err(GraphError::SchemaError("invalid magic number".to_string()));
        }
        let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        // Reject any version other than the current one. The on-disk format is not yet
        // stable (e.g. header offsets 40..48 changed meaning from "reserved" to topology
        // page counts), so an unrecognized version must error rather than be misread.
        if version == UPGRADABLE_VERSION && !accept_upgradable {
            return Err(GraphError::NeedsUpgrade { found: version });
        }
        if version != VERSION && !(version == UPGRADABLE_VERSION && accept_upgradable) {
            return Err(GraphError::UnsupportedVersion {
                found: version,
                supported: VERSION,
            });
        }
        let label_index_root = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        let property_index_root = u32::from_le_bytes(buf[20..24].try_into().unwrap());
        let mut word = [0u8; 8];
        word.copy_from_slice(&buf[24..32]);
        let next_record_id = u64::from_le_bytes(word).max(1);
        let schema_root = u32::from_le_bytes(buf[32..36].try_into().unwrap());
        let schema_version = u32::from_le_bytes(buf[36..40].try_into().unwrap());
        // node/edge page counts double as the topology directories' mapped lengths; 0 is valid
        // (a fresh database has empty directories until the first node/edge is allocated).
        let node_page_count = u32::from_le_bytes(buf[40..44].try_into().unwrap());
        let edge_page_count = u32::from_le_bytes(buf[44..48].try_into().unwrap());
        let property_dir_root = u32::from_le_bytes(buf[48..52].try_into().unwrap());
        let property_dir_len = u32::from_le_bytes(buf[52..56].try_into().unwrap());
        let node_dir_root = u32::from_le_bytes(buf[56..60].try_into().unwrap());
        let edge_dir_root = u32::from_le_bytes(buf[60..64].try_into().unwrap());
        let node_first_free_page = u32::from_le_bytes(buf[64..68].try_into().unwrap());
        let edge_first_free_page = u32::from_le_bytes(buf[68..72].try_into().unwrap());
        let property_first_free_page = u32::from_le_bytes(buf[72..76].try_into().unwrap());
        let property_free_list_head = u32::from_le_bytes(buf[76..80].try_into().unwrap());
        let (record_id_dir_root, record_id_dir_len) = if version == UPGRADABLE_VERSION {
            (NO_DIR_ROOT, 0)
        } else {
            let mut root = [0u8; 4];
            root.copy_from_slice(&buf[80..84]);
            let mut len = [0u8; 4];
            len.copy_from_slice(&buf[84..88]);
            (u32::from_le_bytes(root), u32::from_le_bytes(len))
        };
        let u32_at = |at: usize| {
            let mut word = [0u8; 4];
            word.copy_from_slice(&buf[at..at + 4]);
            u32::from_le_bytes(word)
        };
        let u64_at = |at: usize| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&buf[at..at + 8]);
            u64::from_le_bytes(word)
        };
        // Page 0 is the header, so a zero root can only mean "none": v10 files and v11 files
        // written before the change log existed leave these bytes zeroed.
        let dir_root = |at: usize| match u32_at(at) {
            0 => NO_DIR_ROOT,
            root => root,
        };
        let (log_dir_root, log_dir_len, log_len, tx_dir_root, tx_dir_len, tx_count) =
            if version == UPGRADABLE_VERSION {
                (NO_DIR_ROOT, 0, 0, NO_DIR_ROOT, 0, 0)
            } else {
                (
                    dir_root(88),
                    u32_at(92),
                    u64_at(96),
                    dir_root(104),
                    u32_at(108),
                    u64_at(112),
                )
            };
        Ok(Self {
            version,
            label_index_root,
            property_index_root,
            schema_root,
            schema_version,
            node_page_count,
            edge_page_count,
            property_dir_root,
            property_dir_len,
            node_dir_root,
            edge_dir_root,
            node_first_free_page,
            edge_first_free_page,
            property_first_free_page,
            property_free_list_head,
            next_record_id,
            record_id_dir_root,
            record_id_dir_len,
            log_dir_root,
            log_dir_len,
            log_len,
            tx_dir_root,
            tx_dir_len,
            tx_count,
        })
    }
}

// ---- Storage backend ----

/// The storage engine. Supports both file and in-memory backends.
enum StorageBackend {
    /// File backend: writes go through the WAL; checkpoint on flush.
    File {
        file: File,
        db_path: PathBuf,
        wal: WalFile,
        /// Bounded in-memory page cache. Reads are served from here when hot,
        /// keeping the resident footprint independent of database size.
        cache: Box<PageCache>,
        /// Exclusive advisory lock held for the lifetime of this DatabaseFile.
        /// Prevents two processes from opening the same .chiffon simultaneously.
        _lock: File,
    },
    /// Memory backend: writes directly into a Vec<u8>. No WAL or flush needed.
    Memory { data: Vec<u8> },
}

impl Drop for StorageBackend {
    fn drop(&mut self) {
        if let StorageBackend::File { db_path, .. } = self {
            unregister_path(db_path);
        }
    }
}

impl StorageBackend {
    fn read_page(&mut self, page_id: u32) -> Result<[u8; PAGE_SIZE], GraphError> {
        match self {
            StorageBackend::File {
                file, wal, cache, ..
            } => {
                // Read priority: bounded cache → WAL (durable, uncheckpointed) → main file.
                if let Some(cached) = cache.get(page_id) {
                    return Ok(cached);
                }
                let data = if let Some(from_wal) = wal.read(page_id)? {
                    from_wal
                } else {
                    let offset = page_id as u64 * PAGE_SIZE as u64;
                    file.seek(SeekFrom::Start(offset))?;
                    let mut buf = [0u8; PAGE_SIZE];
                    file.read_exact(&mut buf)?;
                    buf
                };
                // The loaded page matches its durable copy, so cache it clean. A clean
                // insert can only evict another clean page, so there is never a victim
                // to persist; we drop the (always-None) return explicitly.
                let victim = cache.put(page_id, data, false);
                debug_assert!(victim.is_none());
                Ok(data)
            }
            StorageBackend::Memory { data } => {
                let offset = page_id as usize * PAGE_SIZE;
                if offset + PAGE_SIZE > data.len() {
                    return Err(GraphError::StorageCorrupted(page_id));
                }
                let mut buf = [0u8; PAGE_SIZE];
                buf.copy_from_slice(&data[offset..offset + PAGE_SIZE]);
                Ok(buf)
            }
        }
    }

    fn write_page(&mut self, page_id: u32, page: &[u8; PAGE_SIZE]) -> Result<(), GraphError> {
        match self {
            StorageBackend::File { wal, cache, .. } => {
                // Write-through to the WAL keeps every write durable immediately, so the
                // cached copy is always backed by the WAL file and can be evicted freely.
                wal.write(page_id, page)?;
                let victim = cache.put(page_id, *page, false);
                debug_assert!(victim.is_none());
                Ok(())
            }
            StorageBackend::Memory { data } => {
                let offset = page_id as usize * PAGE_SIZE;
                if offset + PAGE_SIZE > data.len() {
                    return Err(GraphError::StorageCorrupted(page_id));
                }
                data[offset..offset + PAGE_SIZE].copy_from_slice(page);
                Ok(())
            }
        }
    }

    fn append_page(
        &mut self,
        page: &[u8; PAGE_SIZE],
        logical_page_count: u32,
    ) -> Result<(), GraphError> {
        match self {
            StorageBackend::File { wal, cache, .. } => {
                wal.write(logical_page_count, page)?;
                let victim = cache.put(logical_page_count, *page, false);
                debug_assert!(victim.is_none());
                Ok(())
            }
            StorageBackend::Memory { data } => {
                data.extend_from_slice(page);
                Ok(())
            }
        }
    }

    fn flush(&mut self, logical_page_count: u32) -> Result<(), GraphError> {
        match self {
            StorageBackend::File { file, wal, .. } => {
                if wal.is_empty() {
                    return Ok(());
                }
                // Pre-allocate file space for pages added via append_page.
                let file_len = file.seek(SeekFrom::End(0))?;
                let file_pages = (file_len / PAGE_SIZE as u64) as u32;
                if logical_page_count > file_pages {
                    let empty = [0u8; PAGE_SIZE];
                    for _ in file_pages..logical_page_count {
                        file.seek(SeekFrom::End(0))?;
                        file.write_all(&empty)?;
                    }
                }
                wal.checkpoint(file)
            }
            StorageBackend::Memory { .. } => Ok(()), // Memory is always up-to-date.
        }
    }

    fn wal_is_empty(&self) -> bool {
        match self {
            StorageBackend::File { wal, .. } => wal.is_empty(),
            StorageBackend::Memory { .. } => true,
        }
    }

    fn commit_wal(&mut self) -> Result<(), GraphError> {
        match self {
            StorageBackend::File { wal, .. } => wal.commit(),
            StorageBackend::Memory { .. } => Ok(()),
        }
    }
}

// ---- DatabaseFile ----

/// Snapshot of the mutable storage state used for transaction rollback.
pub struct FileSnapshot {
    /// WAL file length at snapshot time. Rollback truncates the WAL back to this
    /// offset, discarding every entry appended during the transaction.
    pub(crate) wal_len: u64,
    pub(crate) logical_page_count: u32,
    /// In-memory header at snapshot time. `restore` reverts the header *in full* on
    /// rollback, so the whole header is treated as transaction state and reverts in
    /// lockstep with the storage — keeping the header the single in-memory source of
    /// truth (e.g. topology page counts, schema_root/schema_version).
    ///
    /// Discipline: any field added to `FileHeader` must be safe to revert on rollback.
    /// Do not add fields that should survive a rollback (cumulative stats, last-access
    /// time, a global generation counter, etc.) without reworking this to revert
    /// selectively.
    pub(crate) header: FileHeader,
    pub(crate) memory_data: Option<Vec<u8>>,
}

/// Storage layer for a single database. Supports both file and in-memory backends.
pub struct DatabaseFile {
    backend: StorageBackend,
    pub header: FileHeader,
    /// Total logical page count, including pages pending in the WAL.
    logical_page_count: u32,
}

impl DatabaseFile {
    /// Creates a new DB file with default options. Returns an error if it already exists.
    pub fn create(path: &Path) -> Result<Self, GraphError> {
        Self::create_with_options(path, &OpenOptions::default())
    }

    /// Creates a new DB file with the given options.
    pub fn create_with_options(path: &Path, opts: &OpenOptions) -> Result<Self, GraphError> {
        register_path(path)?;
        match Self::create_inner(path, opts) {
            Ok(db) => Ok(db),
            Err(e) => {
                unregister_path(path);
                Err(e)
            }
        }
    }

    fn create_inner(path: &Path, opts: &OpenOptions) -> Result<Self, GraphError> {
        // Acquire lock before creating the .chiffon file so a failed lock leaves no empty file.
        let lock = acquire_lock(path)?;
        let mut file = FsOpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;

        let header = FileHeader::new();
        let header_bytes = header.serialize();
        file.write_all(&header_bytes)?;
        file.sync_all()?;

        let wp = wal_path(path);
        let wal = WalFile::open(&wp)?;

        Ok(Self {
            backend: StorageBackend::File {
                file,
                db_path: path.to_path_buf(),
                wal,
                cache: Box::new(PageCache::new(opts.cache_capacity())),
                _lock: lock,
            },
            header,
            logical_page_count: 1,
        })
    }

    /// Opens an existing DB file with default options. Runs recovery if a WAL file is present.
    pub fn open(path: &Path) -> Result<Self, GraphError> {
        Self::open_with_options(path, &OpenOptions::default())
    }

    /// Opens an existing DB file with the given options.
    pub fn open_with_options(path: &Path, opts: &OpenOptions) -> Result<Self, GraphError> {
        Self::open_registered(path, opts, false)
    }

    /// Opens a file of the current version or of `UPGRADABLE_VERSION`, for the upgrade path only.
    /// The header keeps the on-disk version; nothing else may use a file opened this way.
    pub(crate) fn open_for_upgrade(path: &Path) -> Result<Self, GraphError> {
        Self::open_registered(path, &OpenOptions::default(), true)
    }

    fn open_registered(
        path: &Path,
        opts: &OpenOptions,
        accept_upgradable: bool,
    ) -> Result<Self, GraphError> {
        register_path(path)?;
        match Self::open_inner(path, opts, accept_upgradable) {
            Ok(db) => Ok(db),
            Err(e) => {
                unregister_path(path);
                Err(e)
            }
        }
    }

    fn open_inner(
        path: &Path,
        opts: &OpenOptions,
        accept_upgradable: bool,
    ) -> Result<Self, GraphError> {
        // Acquire an exclusive lock before reading, to prevent two processes from
        // opening the same file simultaneously.
        let lock = acquire_lock(path)?;

        let mut file = FsOpenOptions::new().read(true).write(true).open(path)?;

        let wp = wal_path(path);
        let mut wal = WalFile::open(&wp)?;

        // Checkpoint the WAL into the main file *before* reading the header. The header (page 0)
        // is updated through the WAL like any other page, so an uncheckpointed WAL may hold a
        // newer header than the main file. Reading page 0 first would load a stale header and
        // then the next write_header() would clobber the WAL's newer header, orphaning every
        // change made since the last flush (ARCHITECTURE.md's crash-recovery guarantee).
        if !wal.is_empty() {
            wal.checkpoint(&mut file)?;
        }

        file.seek(SeekFrom::Start(0))?;
        let mut buf = [0u8; PAGE_SIZE];
        file.read_exact(&mut buf)?;
        let header = FileHeader::deserialize_with(&buf, accept_upgradable)?;

        let file_len = file.seek(SeekFrom::End(0))?;
        let logical_page_count = (file_len / PAGE_SIZE as u64) as u32;

        Ok(Self {
            backend: StorageBackend::File {
                file,
                cache: Box::new(PageCache::new(opts.cache_capacity())),
                db_path: path.to_path_buf(),
                wal,
                _lock: lock,
            },
            header,
            logical_page_count,
        })
    }

    /// Creates an in-memory database that operates entirely without a file.
    pub fn create_in_memory() -> Result<Self, GraphError> {
        let header = FileHeader::new();
        let header_bytes = header.serialize();

        let mut data = Vec::with_capacity(PAGE_SIZE * 2);
        data.extend_from_slice(&header_bytes);

        Ok(Self {
            backend: StorageBackend::Memory { data },
            header,
            logical_page_count: 1,
        })
    }

    /// Reads the specified page.
    pub fn read_page(&mut self, page_id: u32) -> Result<[u8; PAGE_SIZE], GraphError> {
        self.backend.read_page(page_id)
    }

    /// Writes data to the specified page.
    pub fn write_page(&mut self, page_id: u32, data: &[u8; PAGE_SIZE]) -> Result<(), GraphError> {
        self.backend.write_page(page_id, data)
    }

    /// Appends a new page to the end of the file and returns its page ID.
    pub fn append_page(&mut self, data: &[u8; PAGE_SIZE]) -> Result<u32, GraphError> {
        let page_id = self.logical_page_count;
        self.backend.append_page(data, page_id)?;
        self.logical_page_count += 1;
        Ok(page_id)
    }

    /// Returns the total logical page count.
    pub fn page_count(&mut self) -> Result<u32, GraphError> {
        Ok(self.logical_page_count)
    }

    /// Checkpoints the WAL and syncs to disk (file backend only).
    pub fn flush(&mut self) -> Result<(), GraphError> {
        self.backend.flush(self.logical_page_count)
    }

    /// Marks every write so far as one committed unit: crash recovery replays the WAL only up
    /// to the last such mark. Cheap (no sync, no checkpoint); a no-op for the memory backend.
    pub fn commit_wal(&mut self) -> Result<(), GraphError> {
        self.backend.commit_wal()
    }

    /// Number of commit entries in the WAL (0 for the memory backend).
    #[cfg(test)]
    pub(crate) fn wal_commit_count_for_test(&mut self) -> usize {
        match &mut self.backend {
            StorageBackend::File { wal, .. } => wal.commit_count().unwrap_or(usize::MAX),
            StorageBackend::Memory { .. } => 0,
        }
    }

    /// Writes the header back to page 0.
    pub fn write_header(&mut self) -> Result<(), GraphError> {
        let buf = self.header.serialize();
        self.write_page(0, &buf)
    }

    // ---- Property page directory ----
    //
    // Property pages are addressed by logical page number, resolved to a physical page
    // through a `PageDirectory` whose root/len live in the header. This keeps property RIDs
    // stable while their physical pages may be interleaved with topology pages on the append
    // tail (design §3.4: property RID logicalization).

    // ---- Auxiliary page directories (record-id table, change log, transaction table) ----

    fn aux_dir_meta(&self, which: AuxDir) -> (u32, u32) {
        match which {
            AuxDir::RecordIds => (
                self.header.record_id_dir_root,
                self.header.record_id_dir_len,
            ),
            AuxDir::ChangeLog => (self.header.log_dir_root, self.header.log_dir_len),
            AuxDir::TxTable => (self.header.tx_dir_root, self.header.tx_dir_len),
        }
    }

    fn aux_dir(&self, which: AuxDir) -> PageDirectory {
        match self.aux_dir_meta(which) {
            (NO_DIR_ROOT, _) => PageDirectory::new(),
            (root, len) => PageDirectory::with_root(root, len as usize),
        }
    }

    /// Number of mapped logical pages of an auxiliary directory.
    pub fn aux_page_count(&self, which: AuxDir) -> usize {
        self.aux_dir_meta(which).1 as usize
    }

    /// Resolves a logical page of an auxiliary directory to its physical page id.
    pub fn resolve_aux_page(&mut self, which: AuxDir, logical: usize) -> Result<u32, GraphError> {
        let dir = self.aux_dir(which);
        dir.resolve(self, logical)?
            .ok_or(GraphError::StorageCorrupted(logical as u32))
    }

    /// Appends a page initialized with `data` to an auxiliary directory, returning its logical
    /// number.
    pub fn append_aux_page(
        &mut self,
        which: AuxDir,
        data: &[u8; PAGE_SIZE],
    ) -> Result<usize, GraphError> {
        let physical = self.append_page(data)?;
        let mut dir = self.aux_dir(which);
        let logical = dir.push(self, physical)?;
        let (root, len) = (dir.root(), dir.len() as u32);
        match which {
            AuxDir::RecordIds => {
                self.header.record_id_dir_root = root;
                self.header.record_id_dir_len = len;
            }
            AuxDir::ChangeLog => {
                self.header.log_dir_root = root;
                self.header.log_dir_len = len;
            }
            AuxDir::TxTable => {
                self.header.tx_dir_root = root;
                self.header.tx_dir_len = len;
            }
        }
        self.write_header()?;
        Ok(logical)
    }

    /// Number of mapped logical record-id table pages.
    pub fn record_id_page_count(&self) -> usize {
        self.aux_page_count(AuxDir::RecordIds)
    }

    /// Resolves a logical record-id table page to its physical page id.
    pub fn resolve_record_id_page(&mut self, logical: usize) -> Result<u32, GraphError> {
        self.resolve_aux_page(AuxDir::RecordIds, logical)
    }

    /// Appends a record-id table page initialized with `data`, returning its logical number.
    pub fn append_record_id_page(&mut self, data: &[u8; PAGE_SIZE]) -> Result<usize, GraphError> {
        self.append_aux_page(AuxDir::RecordIds, data)
    }

    /// Builds a `PageDirectory` view over the property directory from the header metadata.
    fn property_dir(&self) -> PageDirectory {
        if self.header.property_dir_root == NO_DIR_ROOT {
            PageDirectory::new()
        } else {
            PageDirectory::with_root(
                self.header.property_dir_root,
                self.header.property_dir_len as usize,
            )
        }
    }

    /// Persists the property directory metadata back into the header (through the WAL, so a
    /// crash without flush still recovers a consistent mapping).
    fn store_property_dir(&mut self, dir: &PageDirectory) -> Result<(), GraphError> {
        self.header.property_dir_root = dir.root();
        self.header.property_dir_len = dir.len() as u32;
        self.write_header()
    }

    /// Number of mapped logical property pages.
    pub fn property_page_count(&self) -> usize {
        self.header.property_dir_len as usize
    }

    /// Free-slot search hint for property pages, clamped to the current page count (see
    /// `topology_first_free_hint` for why the clamp is safe).
    pub fn property_first_free_hint(&self) -> usize {
        self.header
            .property_first_free_page
            .min(self.header.property_dir_len) as usize
    }

    /// Records the property free-slot search hint (persisted through the WAL).
    pub fn set_property_first_free_hint(&mut self, hint: usize) -> Result<(), GraphError> {
        self.header.property_first_free_page = hint as u32;
        self.write_header()
    }

    /// Resolves a logical property page number to its physical page id.
    pub fn resolve_property_page(&mut self, logical: usize) -> Result<u32, GraphError> {
        let dir = self.property_dir();
        dir.resolve(self, logical)?
            .ok_or(GraphError::StorageCorrupted(logical as u32))
    }

    /// Allocates a logical property page initialized with `data`, returning its logical number.
    ///
    /// Reuses a freed page from the property free-page list first (A-2): a popped page stays mapped
    /// at its old logical id, so this overwrites its physical page in place — no directory change.
    /// Only when the free-list is empty does it append a fresh physical page and map a new logical
    /// id. Callers are unchanged: they still just get back a logical number.
    pub fn alloc_property_page(&mut self, data: &[u8; PAGE_SIZE]) -> Result<usize, GraphError> {
        if let Some(logical) = self.pop_property_free_page()? {
            // The freed page is still mapped; overwrite its physical page with the real content.
            // This clears the free-page marker, since `data` is a genuine slotted/chain page.
            self.write_property_page(logical, data)?;
            return Ok(logical);
        }
        let physical = self.append_page(data)?;
        let mut dir = self.property_dir();
        let logical = dir.push(self, physical)?;
        self.store_property_dir(&dir)?;
        Ok(logical)
    }

    /// Head of the property free-page list (`None` if empty).
    fn property_free_list_head(&self) -> Option<usize> {
        let head = self.header.property_free_list_head;
        if head == NO_FREE_PAGE {
            None
        } else {
            Some(head as usize)
        }
    }

    /// Pushes logical property page `logical` onto the free-page list, stamping the page's free
    /// marker and linking it to the previous head (A-2). The page must no longer be referenced by
    /// any live RID before this is called (the caller frees the RID first).
    ///
    /// On-disk: the freed page's `slot_count` field (`[0..2]`) is set to `FREE_PAGE_MARKER` so the
    /// ordinary allocator scan skips it (`SlottedPage::is_valid()` rejects the marker), and the
    /// previous head logical id is stored in `[4..8]` as the intrusive "next free" link.
    pub fn free_property_page(&mut self, logical: usize) -> Result<(), GraphError> {
        let prev_head = self.header.property_free_list_head;
        let mut page = [0u8; PAGE_SIZE];
        page[0..2].copy_from_slice(&FREE_PAGE_MARKER.to_le_bytes());
        page[4..8].copy_from_slice(&prev_head.to_le_bytes());
        self.write_property_page(logical, &page)?;
        self.header.property_free_list_head = logical as u32;
        self.write_header()
    }

    /// Pops the head of the property free-page list, returning its logical id (`None` if empty).
    /// The returned page is still mapped in the directory; the caller overwrites its content.
    fn pop_property_free_page(&mut self) -> Result<Option<usize>, GraphError> {
        let Some(head) = self.property_free_list_head() else {
            return Ok(None);
        };
        let page = self.read_property_page(head)?;
        // Defensive: a head page must carry the free marker; if not, the list is corrupt — stop
        // reusing rather than clobber live data. Treat as empty (degrades to append, never wrong).
        let marker = u16::from_le_bytes(page[0..2].try_into().unwrap_or([0; 2]));
        if marker != FREE_PAGE_MARKER {
            self.header.property_free_list_head = NO_FREE_PAGE;
            self.write_header()?;
            return Ok(None);
        }
        let next = u32::from_le_bytes(page[4..8].try_into().unwrap_or([0xFF; 4]));
        self.header.property_free_list_head = next;
        self.write_header()?;
        Ok(Some(head))
    }

    /// Overwrites the physical page backing logical property page `logical`.
    pub fn write_property_page(
        &mut self,
        logical: usize,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), GraphError> {
        let physical = self.resolve_property_page(logical)?;
        self.write_page(physical, data)
    }

    /// Reads the physical page backing logical property page `logical`.
    pub fn read_property_page(&mut self, logical: usize) -> Result<[u8; PAGE_SIZE], GraphError> {
        let physical = self.resolve_property_page(logical)?;
        self.read_page(physical)
    }

    // ---- Topology page directories (node / edge) ----
    //
    // Node and edge logical pages resolve to physical pages through their own `PageDirectory`,
    // so topology pages need no fixed interleaved segment and can grow on the append tail next
    // to property pages. This is what lifts the old ~2000-node cap (design §3.2). The directory
    // root lives in the header; its mapped length reuses the existing `node_page_count` /
    // `edge_page_count` fields (single source of truth, no double-counting).

    fn topology_dir(&self, kind: TopologyKind) -> PageDirectory {
        let (root, len) = match kind {
            TopologyKind::Node => (self.header.node_dir_root, self.header.node_page_count),
            TopologyKind::Edge => (self.header.edge_dir_root, self.header.edge_page_count),
        };
        if root == NO_DIR_ROOT {
            PageDirectory::new()
        } else {
            PageDirectory::with_root(root, len as usize)
        }
    }

    fn store_topology_dir(
        &mut self,
        kind: TopologyKind,
        dir: &PageDirectory,
    ) -> Result<(), GraphError> {
        match kind {
            TopologyKind::Node => {
                self.header.node_dir_root = dir.root();
                self.header.node_page_count = dir.len() as u32;
            }
            TopologyKind::Edge => {
                self.header.edge_dir_root = dir.root();
                self.header.edge_page_count = dir.len() as u32;
            }
        }
        self.write_header()
    }

    /// Free-slot search hint for `kind`, clamped to the current page count. The clamp defends
    /// against a corrupt hint that exceeds `count` (which would make every alloc append a new
    /// page and silently grow the file); the hint never affects correctness, only where the scan
    /// starts, so clamping is always safe.
    pub fn topology_first_free_hint(&self, kind: TopologyKind) -> usize {
        let (hint, count) = match kind {
            TopologyKind::Node => (
                self.header.node_first_free_page,
                self.header.node_page_count,
            ),
            TopologyKind::Edge => (
                self.header.edge_first_free_page,
                self.header.edge_page_count,
            ),
        };
        hint.min(count) as usize
    }

    /// Records the free-slot search hint for `kind` (persisted through the WAL, so it reverts with
    /// the data on rollback).
    pub fn set_topology_first_free_hint(
        &mut self,
        kind: TopologyKind,
        hint: usize,
    ) -> Result<(), GraphError> {
        let hint = hint as u32;
        match kind {
            TopologyKind::Node => self.header.node_first_free_page = hint,
            TopologyKind::Edge => self.header.edge_first_free_page = hint,
        }
        self.write_header()
    }

    /// Resolves a logical topology page number to its physical page id.
    pub fn resolve_topology_page(
        &mut self,
        kind: TopologyKind,
        logical: usize,
    ) -> Result<u32, GraphError> {
        let dir = self.topology_dir(kind);
        dir.resolve(self, logical)?
            .ok_or(GraphError::StorageCorrupted(logical as u32))
    }

    /// Allocates a fresh physical topology page initialized with `data`, maps it into the
    /// node/edge directory, and returns the assigned logical page number.
    pub fn alloc_topology_page(
        &mut self,
        kind: TopologyKind,
        data: &[u8; PAGE_SIZE],
    ) -> Result<usize, GraphError> {
        let physical = self.append_page(data)?;
        let mut dir = self.topology_dir(kind);
        let logical = dir.push(self, physical)?;
        self.store_topology_dir(kind, &dir)?;
        Ok(logical)
    }

    /// Overwrites the physical page backing logical topology page `logical`.
    pub fn write_topology_page(
        &mut self,
        kind: TopologyKind,
        logical: usize,
        data: &[u8; PAGE_SIZE],
    ) -> Result<(), GraphError> {
        let physical = self.resolve_topology_page(kind, logical)?;
        self.write_page(physical, data)
    }

    /// Reads the physical page backing logical topology page `logical`.
    pub fn read_topology_page(
        &mut self,
        kind: TopologyKind,
        logical: usize,
    ) -> Result<[u8; PAGE_SIZE], GraphError> {
        let physical = self.resolve_topology_page(kind, logical)?;
        self.read_page(physical)
    }

    /// Returns the WAL file path (file backend only; intended for tests).
    pub fn wal_path(&self) -> Option<PathBuf> {
        match &self.backend {
            StorageBackend::File { db_path, .. } => Some(wal_path(db_path)),
            StorageBackend::Memory { .. } => None,
        }
    }

    /// Returns true if the WAL is empty (intended for tests).
    pub fn wal_is_empty(&self) -> bool {
        self.backend.wal_is_empty()
    }

    /// Returns true if this database uses the in-memory backend.
    pub fn is_in_memory(&self) -> bool {
        matches!(self.backend, StorageBackend::Memory { .. })
    }

    /// Returns `(resident_pages, capacity)` for the file backend's page cache.
    /// Returns `None` for the memory backend (which holds everything resident).
    /// Intended for diagnostics and memory-footprint benchmarks.
    pub fn cache_stats(&self) -> Option<(usize, usize)> {
        match &self.backend {
            StorageBackend::File { cache, .. } => Some((cache.len(), cache.capacity())),
            StorageBackend::Memory { .. } => None,
        }
    }

    /// Takes a snapshot of the mutable storage state for transaction rollback.
    pub fn snapshot(&self) -> FileSnapshot {
        match &self.backend {
            StorageBackend::File { wal, .. } => FileSnapshot {
                wal_len: wal.current_len(),
                logical_page_count: self.logical_page_count,
                header: self.header.clone(),
                memory_data: None,
            },
            StorageBackend::Memory { data } => FileSnapshot {
                wal_len: 0,
                logical_page_count: self.logical_page_count,
                header: self.header.clone(),
                memory_data: Some(data.clone()),
            },
        }
    }

    /// Restores mutable storage state from a snapshot (discards writes since the snapshot).
    /// For the file backend, truncates the WAL file back to its snapshot length so that
    /// rolled-back entries are neither read nor replayed on a subsequent crash recovery,
    /// and invalidates the page cache (which may hold post-snapshot writes).
    pub fn restore(&mut self, snap: FileSnapshot) {
        self.logical_page_count = snap.logical_page_count;
        self.header = snap.header;
        match &mut self.backend {
            StorageBackend::File { wal, cache, .. } => {
                // Drop cached pages first: any of them may reflect a write made after
                // the snapshot, so reads must fall back to the truncated WAL / main file.
                cache.clear();
                // Best-effort: if the truncate fails we still have the correct logical
                // state, so only the crash-recovery path could surface stale entries.
                let _ = wal.truncate_to(snap.wal_len);
            }
            StorageBackend::Memory { data } => {
                if let Some(saved) = snap.memory_data {
                    *data = saved;
                }
            }
        }
    }
}

/// Returns the lock-file path for a database path (e.g. `foo.chiffon` → `foo.chiffon-lock`).
fn lock_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.to_path_buf();
    let name = p
        .file_name()
        .map(|n| format!("{}-lock", n.to_string_lossy()))
        .unwrap_or_else(|| "db-lock".to_string());
    p.set_file_name(name);
    p
}

/// Opens (or creates) the lock file and acquires an exclusive non-blocking lock.
/// Returns `Err` if another process already holds the lock.
fn acquire_lock(db_path: &Path) -> Result<File, GraphError> {
    let lp = lock_path(db_path);
    let f = FsOpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lp)?;
    f.try_lock().map_err(|e| {
        let io_err: std::io::Error = e.into();
        if io_err.kind() == std::io::ErrorKind::WouldBlock {
            GraphError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "database file '{}' is already open by another process",
                    db_path.display()
                ),
            ))
        } else {
            GraphError::Io(io_err)
        }
    })?;
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_db_path(dir: &TempDir) -> PathBuf {
        dir.path().join("test.chiffon")
    }

    #[test]
    fn reopen_after_drop_succeeds() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let _db = DatabaseFile::create(&path).unwrap();
        }
        // After drop, the same process must be able to reopen the file.
        let db2 = DatabaseFile::open(&path);
        assert!(
            db2.is_ok(),
            "reopen after drop should succeed: {:?}",
            db2.err()
        );
    }

    #[test]
    fn open_while_open_same_process_fails() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let _db1 = DatabaseFile::create(&path).unwrap();
        let result = DatabaseFile::open(&path);
        assert!(result.is_err(), "opening an already-open file should fail");
    }

    #[test]
    fn lock_path_is_extension_agnostic() {
        assert_eq!(
            lock_path(Path::new("/tmp/mydb.rinne")),
            PathBuf::from("/tmp/mydb.rinne-lock")
        );
        assert_eq!(
            lock_path(Path::new("/tmp/mydb")),
            PathBuf::from("/tmp/mydb-lock")
        );
    }

    // Embedders ship databases under their own extension; nothing may assume `.chiffon`.
    #[test]
    fn non_chiffon_extension_works_end_to_end() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.rinne");

        {
            let db = DatabaseFile::create(&path).unwrap();
            assert_eq!(db.wal_path(), Some(dir.path().join("test.rinne-wal")));
            assert!(dir.path().join("test.rinne-wal").exists());
            assert!(dir.path().join("test.rinne-lock").exists());
            assert!(!dir.path().join("test.chiffon-wal").exists());
            assert!(!dir.path().join("test.chiffon-lock").exists());

            // The lock derived from the custom name still excludes a second opener.
            assert!(DatabaseFile::open(&path).is_err());
        }

        let db = DatabaseFile::open(&path).unwrap();
        assert_eq!(db.header.version, VERSION);
    }

    #[test]
    fn create_and_reopen_reads_correct_header() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        {
            let db = DatabaseFile::create(&path).unwrap();
            assert_eq!(db.header.version, VERSION);
        }

        let db = DatabaseFile::open(&path).unwrap();
        assert_eq!(db.header.version, VERSION);
        // A fresh database has empty page directories (no roots, zero logical pages).
        assert_eq!(db.header.node_dir_root, NO_DIR_ROOT);
        assert_eq!(db.header.edge_dir_root, NO_DIR_ROOT);
        assert_eq!(db.header.property_dir_root, NO_DIR_ROOT);
        assert_eq!(db.header.node_page_count, 0);
        assert_eq!(db.header.edge_page_count, 0);
        assert_eq!(db.header.property_dir_len, 0);
    }

    #[test]
    fn open_invalid_magic_returns_error() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(b"INVALID!");
            f.write_all(&buf).unwrap();
        }

        assert!(DatabaseFile::open(&path).is_err());
    }

    #[test]
    fn open_unsupported_version_returns_error() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        // Valid magic but a version we do not support (current VERSION + 1).
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&(VERSION + 1).to_le_bytes());
            f.write_all(&buf).unwrap();
        }

        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, VERSION + 1);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion, got error {e:?}"),
            Ok(_) => panic!("expected UnsupportedVersion, but open succeeded"),
        }
    }

    #[test]
    fn open_legacy_v1_returns_error_without_misreading() {
        // The core purpose of the version check: a pre-Phase-2 v1 file (offsets 40..48
        // meant "reserved", not topology page counts) must be rejected rather than
        // silently misread under the v2 layout. Magic matches and the segment fields look
        // plausible, so only the version guard stands between this file and a misread.
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&1u32.to_le_bytes()); // legacy v1
                                                             // Plausible-looking legacy segment-start bytes at the old offsets 16..24; only the
                                                             // version guard should stand between this file and a misread.
            buf[16..20].copy_from_slice(&1u32.to_le_bytes());
            buf[20..24].copy_from_slice(&64u32.to_le_bytes());
            f.write_all(&buf).unwrap();
        }

        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 1);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v1, got error {e:?}"),
            Ok(_) => panic!("v1 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v6() {
        // v7 added the property-index root at 20..24; a v6 file would be misread under the v7
        // layout, so the version guard must reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&6u32.to_le_bytes()); // previous version v6
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 6);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v6, got {e:?}"),
            Ok(_) => panic!("v6 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v8() {
        // v9 adds the free-slot hints at 64..76; a v8 file has zeros there, but the version guard
        // must still reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&8u32.to_le_bytes()); // previous version v8
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 8);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v8, got {e:?}"),
            Ok(_) => panic!("v8 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v9() {
        // v10 (A-2) adds the property free-list head at 76..80 and grows the slotted-page header
        // with live_count; a v9 file's property pages would be misread, so the version guard must
        // reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&9u32.to_le_bytes()); // previous version v9
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 9);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v9, got {e:?}"),
            Ok(_) => panic!("v9 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v7() {
        // v8 changed the tier-2 index hash (DefaultHasher → FNV-1a), invalidating a v7 file's
        // persisted index; the version guard must reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&7u32.to_le_bytes()); // previous version v7
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 7);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v7, got {e:?}"),
            Ok(_) => panic!("v7 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v5() {
        // v6 added the label-index root at 16..20; a v5 file has garbage/zero there under the v6
        // layout, so the version guard must reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&5u32.to_le_bytes()); // previous version v5
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 5);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v5, got {e:?}"),
            Ok(_) => panic!("v5 file was not rejected — silent misread risk"),
        }
    }

    #[test]
    fn open_rejects_previous_version_v4() {
        // v5 removed the segment-start fields at offsets 16..32; a v4 file would be misread under
        // the v5 layout, so the version guard must reject it (no backward compat, design §0).
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        {
            let mut f = FsOpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            let mut buf = [0u8; PAGE_SIZE];
            buf[0..8].copy_from_slice(MAGIC);
            buf[8..12].copy_from_slice(&4u32.to_le_bytes()); // previous version v4
            f.write_all(&buf).unwrap();
        }
        match DatabaseFile::open(&path) {
            Err(GraphError::UnsupportedVersion { found, supported }) => {
                assert_eq!(found, 4);
                assert_eq!(supported, VERSION);
            }
            Err(e) => panic!("expected UnsupportedVersion for v4, got {e:?}"),
            Ok(_) => panic!("v4 file was not rejected — silent misread risk"),
        }
    }

    /// Everything past the last field (120..) is reserved: `serialize` must leave it zeroed, and
    /// `deserialize` must ignore whatever sits there so stray bytes can never leak into a field.
    #[test]
    fn header_reserved_range_is_zeroed_and_ignored_on_read() {
        let header = FileHeader::new();
        let buf = header.serialize();
        assert!(
            buf[120..].iter().all(|&b| b == 0),
            "serialize must leave the reserved 120.. range zeroed"
        );

        let mut tampered = header.serialize();
        for b in &mut tampered[120..] {
            *b = 0xAB;
        }
        let restored = FileHeader::deserialize(&tampered).unwrap();
        assert_eq!(
            header, restored,
            "deserialize must ignore the reserved range, not leak it into a field"
        );
    }

    #[test]
    fn header_v11_fields_roundtrip() {
        let mut header = FileHeader::new();
        assert_eq!(header.next_record_id, 1);
        header.next_record_id = 0x0102_0304_0506_0708;
        header.record_id_dir_root = 12;
        header.record_id_dir_len = 3;
        header.log_dir_root = 14;
        header.log_dir_len = 2;
        header.log_len = 0x1122_3344_5566;
        header.tx_dir_root = 15;
        header.tx_dir_len = 1;
        header.tx_count = 0x7788;
        assert_eq!(
            FileHeader::deserialize(&header.serialize()).unwrap(),
            header
        );
    }

    #[test]
    fn v10_header_needs_upgrade_and_reads_with_defaults_for_upgrade() {
        let mut buf = FileHeader::new().serialize();
        buf[8..12].copy_from_slice(&UPGRADABLE_VERSION.to_le_bytes());
        // v10 leaves 24..32 and 80..88 zeroed.
        buf[24..32].fill(0);
        buf[80..88].fill(0);
        assert!(matches!(
            FileHeader::deserialize(&buf),
            Err(GraphError::NeedsUpgrade { found: 10 })
        ));
        let header = FileHeader::deserialize_with(&buf, true).unwrap();
        assert_eq!(header.version, UPGRADABLE_VERSION);
        assert_eq!(header.next_record_id, 1);
        assert_eq!(header.record_id_dir_root, NO_DIR_ROOT);
        assert_eq!(header.record_id_dir_len, 0);
        assert_eq!(header.log_dir_root, NO_DIR_ROOT);
        assert_eq!(header.tx_dir_root, NO_DIR_ROOT);
    }

    #[test]
    fn zeroed_history_fields_read_as_empty() {
        let mut buf = FileHeader::new().serialize();
        buf[88..120].fill(0);
        let header = FileHeader::deserialize(&buf).unwrap();
        assert_eq!(header, FileHeader::new());
    }

    #[test]
    fn write_and_read_page() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        let mut db = DatabaseFile::create(&path).unwrap();
        let mut data = [0u8; PAGE_SIZE];
        data[0] = 0xDE;
        data[PAGE_SIZE - 1] = 0xAD;
        let pid = db.append_page(&data).unwrap();

        let read_back = db.read_page(pid).unwrap();
        assert_eq!(read_back[0], 0xDE);
        assert_eq!(read_back[PAGE_SIZE - 1], 0xAD);
    }

    #[test]
    fn page_count_correct_after_appends() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        let mut db = DatabaseFile::create(&path).unwrap();
        let initial = db.page_count().unwrap();
        let empty = [0u8; PAGE_SIZE];
        db.append_page(&empty).unwrap();
        db.append_page(&empty).unwrap();
        assert_eq!(db.page_count().unwrap(), initial + 2);
    }

    #[test]
    fn flush_checkpoints_wal_to_db() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        let pid;
        {
            let mut db = DatabaseFile::create(&path).unwrap();
            let mut data = [0u8; PAGE_SIZE];
            data[0] = 0x99;
            pid = db.append_page(&data).unwrap();
            db.flush().unwrap();
            assert!(db.wal_is_empty());
            // db dropped here, releasing the lock
        }

        let mut db2 = DatabaseFile::open(&path).unwrap();
        let read_back = db2.read_page(pid).unwrap();
        assert_eq!(read_back[0], 0x99);
    }

    #[test]
    fn crash_recovery_via_wal() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);

        let pid;
        {
            let mut db = DatabaseFile::create(&path).unwrap();
            let mut data = [0u8; PAGE_SIZE];
            data[0] = 0x77;
            pid = db.append_page(&data).unwrap();
            // Committed to the WAL but not flushed (checkpointed).
            db.commit_wal().unwrap();
        }

        let wp = wal_path(&path);
        assert!(wp.exists());

        let mut db2 = DatabaseFile::open(&path).unwrap();
        let read_back = db2.read_page(pid).unwrap();
        assert_eq!(read_back[0], 0x77);
        assert!(db2.wal_is_empty());
    }

    // ---- In-memory backend tests ----

    #[test]
    fn in_memory_write_and_read() {
        let mut db = DatabaseFile::create_in_memory().unwrap();
        assert!(db.is_in_memory());

        let mut data = [0u8; PAGE_SIZE];
        data[0] = 0xAB;
        let pid = db.append_page(&data).unwrap();

        let read_back = db.read_page(pid).unwrap();
        assert_eq!(read_back[0], 0xAB);
    }

    #[test]
    fn in_memory_header_roundtrip() {
        let mut db = DatabaseFile::create_in_memory().unwrap();
        db.header.schema_root = 42;
        db.write_header().unwrap();

        // Re-read the header and verify.
        let buf = db.read_page(0).unwrap();
        let header = FileHeader::deserialize(&buf).unwrap();
        assert_eq!(header.schema_root, 42);
    }

    #[test]
    fn in_memory_page_count() {
        let mut db = DatabaseFile::create_in_memory().unwrap();
        assert_eq!(db.page_count().unwrap(), 1);
        let empty = [0u8; PAGE_SIZE];
        db.append_page(&empty).unwrap();
        db.append_page(&empty).unwrap();
        assert_eq!(db.page_count().unwrap(), 3);
    }

    #[test]
    fn in_memory_flush_is_noop() {
        let mut db = DatabaseFile::create_in_memory().unwrap();
        let empty = [0u8; PAGE_SIZE];
        db.append_page(&empty).unwrap();
        // flush should succeed without error (no-op for memory backend).
        db.flush().unwrap();
    }

    // ---- Bounded page cache ----

    // A 1-page cache forces an eviction on essentially every distinct read/write,
    // so these tests exercise the read fall-through (cache → WAL → main file).

    fn tiny_cache_opts() -> OpenOptions {
        // 1 page worth of memory → capacity 1.
        OpenOptions {
            max_memory_bytes: PAGE_SIZE,
        }
    }

    fn distinct_page(byte: u8) -> [u8; PAGE_SIZE] {
        let mut p = [0u8; PAGE_SIZE];
        p[0] = byte;
        p[PAGE_SIZE - 1] = byte;
        p
    }

    #[test]
    fn cache_capacity_from_memory_budget() {
        let opts = OpenOptions {
            max_memory_bytes: PAGE_SIZE * 10,
        };
        assert_eq!(opts.cache_capacity(), 10);
        // Always at least one page, even for a tiny budget.
        assert_eq!(
            OpenOptions {
                max_memory_bytes: 0
            }
            .cache_capacity(),
            1
        );
    }

    #[test]
    fn reads_correct_after_eviction_from_wal() {
        // With a 1-page cache, writing many pages then reading them back must still
        // return correct data: evicted pages are served from the WAL file.
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let mut db = DatabaseFile::create_with_options(&path, &tiny_cache_opts()).unwrap();

        let mut pids = Vec::new();
        for i in 0..32u8 {
            pids.push(db.append_page(&distinct_page(i)).unwrap());
        }
        // Not flushed: pages live in the WAL, not the main file.
        for (i, &pid) in pids.iter().enumerate() {
            let p = db.read_page(pid).unwrap();
            assert_eq!(p[0], i as u8);
            assert_eq!(p[PAGE_SIZE - 1], i as u8);
        }
    }

    #[test]
    fn reads_correct_after_eviction_from_main_file() {
        // After a checkpoint the pages are in the main file; a tiny cache must still
        // serve them correctly via the main-file fall-through.
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let mut pids = Vec::new();
        {
            let mut db = DatabaseFile::create_with_options(&path, &tiny_cache_opts()).unwrap();
            for i in 0..32u8 {
                pids.push(db.append_page(&distinct_page(i)).unwrap());
            }
            db.flush().unwrap();
            assert!(db.wal_is_empty());
            for (i, &pid) in pids.iter().enumerate() {
                assert_eq!(db.read_page(pid).unwrap()[0], i as u8);
            }
        }
        // Reopen with a tiny cache and verify durability + fall-through still hold.
        let mut db2 = DatabaseFile::open_with_options(&path, &tiny_cache_opts()).unwrap();
        for (i, &pid) in pids.iter().enumerate() {
            assert_eq!(db2.read_page(pid).unwrap()[PAGE_SIZE - 1], i as u8);
        }
    }

    #[test]
    fn overwrite_then_read_is_latest_under_tiny_cache() {
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let mut db = DatabaseFile::create_with_options(&path, &tiny_cache_opts()).unwrap();

        let pid = db.append_page(&distinct_page(1)).unwrap();
        // Evict pid by touching another page, then overwrite pid.
        let _other = db.append_page(&distinct_page(2)).unwrap();
        db.write_page(pid, &distinct_page(9)).unwrap();
        // Evict again, then read: must see the latest value 9.
        let _other2 = db.append_page(&distinct_page(3)).unwrap();
        assert_eq!(db.read_page(pid).unwrap()[0], 9);
    }

    #[test]
    fn cache_is_populated_and_bounded() {
        // Guards against the cache silently doing nothing: after writing and reading
        // many pages, occupancy must be non-zero and capped at capacity.
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let mut db = DatabaseFile::create_with_options(&path, &tiny_cache_opts()).unwrap();
        let (_, cap) = db.cache_stats().unwrap();
        assert_eq!(cap, 1);

        let mut pids = Vec::new();
        for i in 0..16u8 {
            pids.push(db.append_page(&distinct_page(i)).unwrap());
        }
        for &pid in &pids {
            let _ = db.read_page(pid).unwrap();
        }
        let (resident, cap) = db.cache_stats().unwrap();
        assert!(resident >= 1, "cache must hold at least the last read page");
        assert!(resident <= cap, "resident pages must not exceed capacity");
    }

    #[test]
    fn rollback_via_wal_truncate_discards_writes() {
        // snapshot() + restore() must discard post-snapshot writes even when those
        // writes have been evicted from the page cache.
        let dir = TempDir::new().unwrap();
        let path = make_db_path(&dir);
        let mut db = DatabaseFile::create_with_options(&path, &tiny_cache_opts()).unwrap();

        let pid = db.append_page(&distinct_page(1)).unwrap();
        db.flush().unwrap(); // page 1 is now durable in the main file

        let snap = db.snapshot();
        // Make several writes (overflowing the 1-page cache) after the snapshot.
        db.write_page(pid, &distinct_page(7)).unwrap();
        let extra = db.append_page(&distinct_page(8)).unwrap();
        assert_eq!(db.read_page(pid).unwrap()[0], 7);

        db.restore(snap);
        // pid reverts to its pre-snapshot value, and the appended page is gone from the WAL.
        assert_eq!(db.read_page(pid).unwrap()[0], 1);
        assert!(!db.backend_wal_contains(extra));
    }

    // Test-only helper to assert WAL membership after rollback.
    impl DatabaseFile {
        fn backend_wal_contains(&self, page_id: u32) -> bool {
            match &self.backend {
                StorageBackend::File { wal, .. } => wal.contains(page_id),
                StorageBackend::Memory { .. } => false,
            }
        }
    }
}
