/// WAL (Write-Ahead Log) implementation.
///
/// Design:
/// - Writes are appended to .chiffon-wal instead of being written directly to .chiffon.
/// - The WAL keeps only a small index (page_id → byte offset of the latest entry)
///   in memory; the page data itself lives in the WAL file. The hot page data is
///   cached separately by the bounded `PageCache`, so the WAL never holds an
///   unbounded amount of page bytes in memory.
/// - On read, the WAL returns the latest entry for a page_id by seeking to its
///   offset in the file. It takes priority over the main file.
/// - On checkpoint (flush), WAL pages are written back to the main file, sync_all
///   is called, and the WAL is cleared.
/// - On open, if a WAL file exists, recovery is performed (the index is rebuilt).
///
/// WAL entry format (fixed 4104 bytes):
///   [0..4]    page_id: u32 LE
///   [4..8]    checksum: u32 LE
///   [8..4104] data: [u8; PAGE_SIZE]
///
/// Format 2 (current) adds commit boundaries:
/// - The first entry of a non-empty WAL is a *format* entry (`page_id = FORMAT_PAGE_ID`).
/// - A *commit* entry (`page_id = COMMIT_PAGE_ID`) closes a committed unit of work.
/// - Recovery replays only the entries up to the last commit entry and truncates the rest,
///   so a crash mid-operation (or mid-transaction) leaves no partial changes behind.
/// - Every format-2 entry uses `checksum_v2`. It never matches the format-1 checksum, so a
///   format-1 reader (an older ChiffonDB) stops at the very first entry and treats a
///   format-2 WAL as empty instead of misapplying the special entries as pages.
///
/// A format-1 WAL (no format entry; left by an older ChiffonDB) has no boundaries; it is
/// replayed in full, as the older version would have done.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::GraphError;
use crate::storage::page::PAGE_SIZE;

pub const WAL_ENTRY_SIZE: usize = 4 + 4 + PAGE_SIZE; // page_id + checksum + data

/// `page_id` of the format entry that starts a format-2 WAL.
const FORMAT_PAGE_ID: u32 = u32::MAX - 1;
/// `page_id` of a commit entry.
const COMMIT_PAGE_ID: u32 = u32::MAX;
const FORMAT_MAGIC: &[u8; 8] = b"CHWAL\0\0\0";
const FORMAT_VERSION: u32 = 2;
/// Mixed into the format-2 checksum. Besides keeping format-1 readers away, a non-zero seed
/// makes an all-zero entry (a hole left by a torn write) fail the check; with the format-1
/// checksum such an entry is "valid" and would overwrite page 0 with zeros.
const CHECKSUM_V2_SEED: u32 = 0x5A17_C0DE;

/// Format-1 entry checksum (simple additive sum).
fn checksum(page_id: u32, data: &[u8; PAGE_SIZE]) -> u32 {
    let mut sum: u32 = page_id;
    for &b in data.iter() {
        sum = sum.wrapping_add(b as u32);
    }
    sum
}

/// Format-2 entry checksum. Always differs from `checksum` for the same entry.
fn checksum_v2(page_id: u32, data: &[u8; PAGE_SIZE]) -> u32 {
    checksum(page_id, data) ^ CHECKSUM_V2_SEED
}

/// How `load_index` treats entries after the last commit entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadMode {
    /// Crash recovery: keep only committed entries and truncate the uncommitted tail.
    Recover,
    /// In-process rebuild (rollback): keep every valid entry. Entries of a transaction that is
    /// still open are uncommitted but live, and must stay readable.
    All,
}

/// Manages the WAL file (.chiffon-wal).
///
/// Only an index (`page_id → byte offset`) is kept in memory; page data is read
/// from the file on demand. This keeps WAL memory bounded by the number of
/// distinct dirty pages rather than by their total byte size.
pub struct WalFile {
    file: File,
    path: PathBuf,
    /// page_id → byte offset of the latest entry for that page in the WAL file.
    offsets: HashMap<u32, u64>,
    /// Total bytes currently in the WAL file (offset for the next append).
    len: u64,
    /// True when page entries were appended after the last commit entry.
    uncommitted: bool,
}

impl WalFile {
    /// Opens the WAL file (creates it if it does not exist) and recovers it: the index is
    /// rebuilt from the committed entries and an uncommitted tail is truncated away.
    pub fn open(wal_path: &Path) -> Result<Self, GraphError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(wal_path)?;
        let mut wal = Self {
            file,
            path: wal_path.to_path_buf(),
            offsets: HashMap::new(),
            len: 0,
            uncommitted: false,
        };
        wal.load_index(LoadMode::Recover)?;
        Ok(wal)
    }

    /// Returns true if the WAL contains an entry for the given page_id.
    pub fn contains(&self, page_id: u32) -> bool {
        self.offsets.contains_key(&page_id)
    }

    /// Reads the latest data for the given page_id from the WAL file.
    pub fn read(&mut self, page_id: u32) -> Result<Option<[u8; PAGE_SIZE]>, GraphError> {
        let Some(&offset) = self.offsets.get(&page_id) else {
            return Ok(None);
        };
        self.file.seek(SeekFrom::Start(offset))?;
        let mut entry = [0u8; WAL_ENTRY_SIZE];
        self.file.read_exact(&mut entry)?;
        let data: [u8; PAGE_SIZE] = entry[8..WAL_ENTRY_SIZE]
            .try_into()
            .map_err(|_| GraphError::StorageCorrupted(page_id))?;
        Ok(Some(data))
    }

    /// Appends a page entry to the WAL file and records its offset.
    pub fn write(&mut self, page_id: u32, data: &[u8; PAGE_SIZE]) -> Result<(), GraphError> {
        if page_id >= FORMAT_PAGE_ID {
            return Err(GraphError::StorageCorrupted(page_id));
        }
        if self.len == 0 {
            self.append_format_entry()?;
        }
        let offset = self.append_entry(page_id, data)?;
        self.offsets.insert(page_id, offset);
        self.uncommitted = true;
        Ok(())
    }

    /// Appends a commit entry, making every page entry before it survive crash recovery.
    /// A no-op when nothing was written since the last commit. Not synced: durability of a
    /// commit is "best effort until the next checkpoint", but its atomicity is guaranteed.
    pub fn commit(&mut self) -> Result<(), GraphError> {
        if !self.uncommitted {
            return Ok(());
        }
        self.append_entry(COMMIT_PAGE_ID, &[0u8; PAGE_SIZE])?;
        self.uncommitted = false;
        Ok(())
    }

    /// Returns true if the WAL has no page entries.
    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty()
    }

    /// Returns the page_ids currently recorded in the WAL.
    pub fn page_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.offsets.keys().copied()
    }

    /// Returns the current byte length of the WAL file (used for rollback snapshots).
    pub fn current_len(&self) -> u64 {
        self.len
    }

    /// Counts the commit entries in the file.
    #[cfg(test)]
    pub(crate) fn commit_count(&mut self) -> Result<usize, GraphError> {
        let mut count = 0;
        let mut offset = 0;
        while let Some((page_id, _, _)) = self.read_entry_at(offset)? {
            if page_id == COMMIT_PAGE_ID {
                count += 1;
            }
            offset += WAL_ENTRY_SIZE as u64;
        }
        Ok(count)
    }

    /// Writes all pending WAL pages back to the main file, syncs, and clears the WAL.
    ///
    /// The WAL is committed and synced first: a crash while the main file is being written
    /// must find the whole WAL committed on disk, so recovery can redo the checkpoint.
    pub fn checkpoint(&mut self, db_file: &mut File) -> Result<(), GraphError> {
        self.commit()?;
        self.file.sync_data()?;
        // Collect offsets first to avoid borrowing self while reading from the file.
        let entries: Vec<(u32, u64)> = self.offsets.iter().map(|(&p, &o)| (p, o)).collect();
        for (page_id, offset) in entries {
            self.file.seek(SeekFrom::Start(offset))?;
            let mut entry = [0u8; WAL_ENTRY_SIZE];
            self.file.read_exact(&mut entry)?;
            let data = &entry[8..WAL_ENTRY_SIZE];
            let db_offset = page_id as u64 * PAGE_SIZE as u64;
            db_file.seek(SeekFrom::Start(db_offset))?;
            db_file.write_all(data)?;
        }
        // Sync the main file to physical disk
        db_file.sync_all()?;

        // Clear the WAL file by truncating it
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.sync_all()?;
        self.offsets.clear();
        self.len = 0;
        self.uncommitted = false;
        Ok(())
    }

    /// Truncates the WAL file back to `target_len` bytes and rebuilds the index from
    /// the remaining entries. Called on rollback to discard entries written after a
    /// snapshot was taken.
    ///
    /// This works because the WAL is append-only: every entry written after the
    /// snapshot lies beyond `target_len`, and rebuilding the index from the prefix
    /// restores the page→offset map (and thus the latest pre-snapshot value of each
    /// page) exactly. The prefix may end inside an open transaction (a nested snapshot),
    /// so its uncommitted entries are kept.
    pub fn truncate_to(&mut self, target_len: u64) -> Result<(), GraphError> {
        self.file.set_len(target_len)?;
        self.file.sync_all()?;
        self.load_index(LoadMode::All)
    }

    /// Deletes the WAL file (call after a completed checkpoint if it is no longer needed).
    pub fn remove(self) -> Result<(), GraphError> {
        drop(self.file);
        std::fs::remove_file(&self.path)?;
        Ok(())
    }

    fn append_format_entry(&mut self) -> Result<(), GraphError> {
        let mut data = [0u8; PAGE_SIZE];
        data[0..8].copy_from_slice(FORMAT_MAGIC);
        data[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        self.append_entry(FORMAT_PAGE_ID, &data)?;
        Ok(())
    }

    /// Appends one format-2 entry and returns its offset.
    fn append_entry(&mut self, page_id: u32, data: &[u8; PAGE_SIZE]) -> Result<u64, GraphError> {
        let mut entry = [0u8; WAL_ENTRY_SIZE];
        entry[0..4].copy_from_slice(&page_id.to_le_bytes());
        entry[4..8].copy_from_slice(&checksum_v2(page_id, data).to_le_bytes());
        entry[8..WAL_ENTRY_SIZE].copy_from_slice(data);

        let offset = self.len;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&entry)?;
        self.len += WAL_ENTRY_SIZE as u64;
        Ok(offset)
    }

    /// Reads the entry at `offset` as `(page_id, stored checksum, data)`, or `None` at end of
    /// file (including a torn, shorter-than-an-entry tail).
    fn read_entry_at(
        &mut self,
        offset: u64,
    ) -> Result<Option<(u32, u32, [u8; PAGE_SIZE])>, GraphError> {
        self.file.seek(SeekFrom::Start(offset))?;
        let mut entry = [0u8; WAL_ENTRY_SIZE];
        match self.file.read_exact(&mut entry) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(GraphError::Io(e)),
        }
        let mut word = [0u8; 4];
        word.copy_from_slice(&entry[0..4]);
        let page_id = u32::from_le_bytes(word);
        word.copy_from_slice(&entry[4..8]);
        let stored_cs = u32::from_le_bytes(word);
        let mut data = [0u8; PAGE_SIZE];
        data.copy_from_slice(&entry[8..WAL_ENTRY_SIZE]);
        Ok(Some((page_id, stored_cs, data)))
    }

    /// Rebuilds the index from the file (called on open and on rollback).
    /// An entry with an invalid checksum stops the scan (treated as a partial trailing write).
    fn load_index(&mut self, mode: LoadMode) -> Result<(), GraphError> {
        self.offsets.clear();
        self.len = 0;
        self.uncommitted = false;

        let first = self.read_entry_at(0)?;
        let is_format2 = matches!(
            &first,
            Some((pid, cs, data)) if *pid == FORMAT_PAGE_ID
                && *cs == checksum_v2(*pid, data)
                && &data[0..8] == FORMAT_MAGIC
        );
        if !is_format2 {
            return self.load_format1_index();
        }

        let entry_size = WAL_ENTRY_SIZE as u64;
        let mut committed: HashMap<u32, u64> = HashMap::new();
        let mut committed_len = entry_size;
        let mut pending: HashMap<u32, u64> = HashMap::new();
        let mut offset = entry_size;
        while let Some((page_id, stored_cs, data)) = self.read_entry_at(offset)? {
            if stored_cs != checksum_v2(page_id, &data) {
                break;
            }
            if page_id == COMMIT_PAGE_ID {
                committed.extend(pending.drain());
                committed_len = offset + entry_size;
            } else if page_id < FORMAT_PAGE_ID {
                pending.insert(page_id, offset);
            } else {
                // `write` never produces a second format entry; stop as on corruption.
                break;
            }
            offset += entry_size;
        }

        match mode {
            LoadMode::Recover => {
                // Nothing committed: drop the format entry too, so the WAL reads as empty.
                let keep = if committed.is_empty() {
                    0
                } else {
                    committed_len
                };
                if self.file.metadata()?.len() != keep {
                    self.file.set_len(keep)?;
                    self.file.sync_all()?;
                }
                self.offsets = committed;
                self.len = keep;
            }
            LoadMode::All => {
                self.uncommitted = !pending.is_empty();
                committed.extend(pending);
                self.offsets = committed;
                self.len = offset;
            }
        }
        Ok(())
    }

    /// Loads a format-1 WAL (no commit boundaries): every valid entry is replayed.
    fn load_format1_index(&mut self) -> Result<(), GraphError> {
        let mut offset: u64 = 0;
        while let Some((page_id, stored_cs, data)) = self.read_entry_at(offset)? {
            if stored_cs != checksum(page_id, &data) {
                // A partial trailing write corrupts everything after it; stop here.
                break;
            }
            self.offsets.insert(page_id, offset);
            offset += WAL_ENTRY_SIZE as u64;
        }
        self.len = offset;
        // Bytes after the valid prefix are garbage; entries appended after them would be
        // hidden behind the corruption on the next load.
        if self.file.metadata()?.len() != offset {
            self.file.set_len(offset)?;
        }
        // `DatabaseFile::open` checkpoints a non-empty WAL right away, so a format-1 WAL is
        // never appended to. Marking it uncommitted keeps `commit` honest if it ever were.
        self.uncommitted = !self.offsets.is_empty();
        Ok(())
    }
}

/// Derives the WAL path from the database path (e.g. `foo.chiffon` → `foo.chiffon-wal`).
pub fn wal_path(db_path: &Path) -> PathBuf {
    let mut p = db_path.to_path_buf();
    let name = p
        .file_name()
        .map(|n| format!("{}-wal", n.to_string_lossy()))
        .unwrap_or_else(|| "db-wal".to_string());
    p.set_file_name(name);
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_wal(dir: &TempDir) -> WalFile {
        let path = dir.path().join("test.chiffon-wal");
        WalFile::open(&path).unwrap()
    }

    #[test]
    fn write_and_read_back() {
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);

        let mut data = [0u8; PAGE_SIZE];
        data[0] = 0xAB;
        data[4095] = 0xCD;

        wal.write(42, &data).unwrap();
        assert!(wal.contains(42));
        let read = wal.read(42).unwrap().unwrap();
        assert_eq!(read[0], 0xAB);
        assert_eq!(read[4095], 0xCD);
    }

    #[test]
    fn latest_write_wins() {
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);

        let mut data1 = [0u8; PAGE_SIZE];
        data1[0] = 1;
        let mut data2 = [0u8; PAGE_SIZE];
        data2[0] = 2;

        wal.write(0, &data1).unwrap();
        wal.write(0, &data2).unwrap();
        assert_eq!(wal.read(0).unwrap().unwrap()[0], 2);
    }

    #[test]
    fn persist_and_reopen_recovers_entries() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");

        let mut data = [0u8; PAGE_SIZE];
        data[10] = 0xFF;
        {
            let mut wal = WalFile::open(&wal_path).unwrap();
            wal.write(5, &data).unwrap();
            wal.commit().unwrap();
        }

        // Verify entries are restored after reopen
        let mut wal2 = WalFile::open(&wal_path).unwrap();
        assert!(wal2.contains(5));
        assert_eq!(wal2.read(5).unwrap().unwrap()[10], 0xFF);
    }

    fn page(byte: u8) -> [u8; PAGE_SIZE] {
        let mut data = [0u8; PAGE_SIZE];
        data[0] = byte;
        data
    }

    #[test]
    fn recovery_drops_entries_after_last_commit() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");
        let committed_len;
        {
            let mut wal = WalFile::open(&wal_path).unwrap();
            wal.write(1, &page(1)).unwrap();
            wal.commit().unwrap();
            committed_len = wal.current_len();
            // A crash in the middle of the next unit: page 1 rewritten, page 2 added.
            wal.write(1, &page(9)).unwrap();
            wal.write(2, &page(2)).unwrap();
        }

        let mut wal = WalFile::open(&wal_path).unwrap();
        assert_eq!(wal.read(1).unwrap().unwrap()[0], 1);
        assert!(!wal.contains(2));
        // The uncommitted tail is gone from the file, so later appends follow the commit.
        assert_eq!(wal.current_len(), committed_len);
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), committed_len);
    }

    #[test]
    fn recovery_without_any_commit_is_empty() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");
        {
            let mut wal = WalFile::open(&wal_path).unwrap();
            wal.write(3, &page(3)).unwrap();
        }
        let wal = WalFile::open(&wal_path).unwrap();
        assert!(wal.is_empty());
        assert_eq!(wal.current_len(), 0);
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);
    }

    #[test]
    fn commit_without_writes_is_a_no_op() {
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);
        wal.commit().unwrap();
        assert_eq!(wal.current_len(), 0);
        wal.write(1, &page(1)).unwrap();
        wal.commit().unwrap();
        let len = wal.current_len();
        wal.commit().unwrap();
        assert_eq!(wal.current_len(), len);
    }

    #[test]
    fn rollback_inside_uncommitted_unit_keeps_earlier_uncommitted_entries() {
        // A nested snapshot taken mid-transaction: rolling back to it must keep the
        // transaction's earlier (uncommitted) writes readable.
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);
        wal.write(1, &page(1)).unwrap();
        let inner = wal.current_len();
        wal.write(2, &page(2)).unwrap();
        wal.truncate_to(inner).unwrap();
        assert_eq!(wal.read(1).unwrap().unwrap()[0], 1);
        assert!(!wal.contains(2));
        // Still uncommitted: a commit now must write a commit entry.
        wal.commit().unwrap();
        assert_eq!(wal.current_len(), inner + WAL_ENTRY_SIZE as u64);
    }

    #[test]
    fn format1_wal_is_replayed_in_full() {
        // A WAL left by an older ChiffonDB: plain entries, format-1 checksum, no commits.
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");
        {
            let mut f = File::create(&wal_path).unwrap();
            for (pid, byte) in [(4u32, 4u8), (5, 5)] {
                let data = page(byte);
                let mut entry = [0u8; WAL_ENTRY_SIZE];
                entry[0..4].copy_from_slice(&pid.to_le_bytes());
                entry[4..8].copy_from_slice(&checksum(pid, &data).to_le_bytes());
                entry[8..].copy_from_slice(&data);
                f.write_all(&entry).unwrap();
            }
        }
        let mut wal = WalFile::open(&wal_path).unwrap();
        assert_eq!(wal.read(4).unwrap().unwrap()[0], 4);
        assert_eq!(wal.read(5).unwrap().unwrap()[0], 5);
    }

    #[test]
    fn format2_entries_fail_the_format1_checksum() {
        // An older ChiffonDB must see a format-2 WAL as empty rather than apply its entries.
        for pid in [0u32, 7, FORMAT_PAGE_ID, COMMIT_PAGE_ID] {
            let data = page(0x42);
            assert_ne!(checksum_v2(pid, &data), checksum(pid, &data));
        }
    }

    #[test]
    fn zero_filled_hole_is_not_a_valid_entry() {
        // A torn write can leave zeros; with the format-1 checksum an all-zero entry is
        // "valid" and would overwrite page 0. Format 2 must reject it, so the commit after
        // the hole does not take effect either.
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");
        {
            let mut wal = WalFile::open(&wal_path).unwrap();
            wal.write(1, &page(1)).unwrap();
            wal.commit().unwrap();
        }
        let before = std::fs::metadata(&wal_path).unwrap().len();
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            f.write_all(&[0u8; WAL_ENTRY_SIZE]).unwrap();
            let commit = page(0);
            let mut entry = [0u8; WAL_ENTRY_SIZE];
            entry[0..4].copy_from_slice(&COMMIT_PAGE_ID.to_le_bytes());
            entry[4..8].copy_from_slice(&checksum_v2(COMMIT_PAGE_ID, &commit).to_le_bytes());
            f.write_all(&entry).unwrap();
        }
        let wal = WalFile::open(&wal_path).unwrap();
        assert!(!wal.contains(0));
        assert_eq!(wal.current_len(), before);
    }

    #[test]
    fn reserved_page_ids_are_rejected() {
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);
        assert!(wal.write(FORMAT_PAGE_ID, &page(0)).is_err());
        assert!(wal.write(COMMIT_PAGE_ID, &page(0)).is_err());
    }

    #[test]
    fn corrupted_entry_is_skipped() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");

        // Write an entry with a corrupted checksum directly
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&wal_path)
                .unwrap();
            let mut entry = [0u8; WAL_ENTRY_SIZE];
            entry[0..4].copy_from_slice(&7u32.to_le_bytes()); // page_id = 7
            entry[4..8].copy_from_slice(&0xDEADBEEFu32.to_le_bytes()); // invalid checksum
            f.write_all(&entry).unwrap();
        }

        let wal = WalFile::open(&wal_path).unwrap();
        // Entry is skipped because the checksum is invalid
        assert!(!wal.contains(7));
    }

    #[test]
    fn checkpoint_writes_to_db_and_clears_wal() {
        let dir = TempDir::new().unwrap();
        let wal_path = dir.path().join("test.chiffon-wal");
        let db_path = dir.path().join("test.chiffon");

        // Create the DB file (2 pages)
        {
            let mut f = File::create(&db_path).unwrap();
            f.write_all(&[0u8; PAGE_SIZE * 2]).unwrap();
        }

        let mut data = [0u8; PAGE_SIZE];
        data[0] = 0x42;

        let mut wal = WalFile::open(&wal_path).unwrap();
        wal.write(1, &data).unwrap();

        let mut db_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .unwrap();
        wal.checkpoint(&mut db_file).unwrap();

        // WAL should now be empty
        assert!(wal.is_empty());

        // Data should be written back to the DB file
        let mut buf = [0u8; PAGE_SIZE];
        db_file.seek(SeekFrom::Start(PAGE_SIZE as u64)).unwrap();
        db_file.read_exact(&mut buf).unwrap();
        assert_eq!(buf[0], 0x42);
    }

    #[test]
    fn truncate_to_discards_later_entries() {
        let dir = TempDir::new().unwrap();
        let mut wal = make_wal(&dir);

        let mut a = [0u8; PAGE_SIZE];
        a[0] = 1;
        wal.write(0, &a).unwrap();
        let snapshot_len = wal.current_len();

        let mut b = [0u8; PAGE_SIZE];
        b[0] = 2;
        wal.write(1, &b).unwrap();
        let mut c = [0u8; PAGE_SIZE];
        c[0] = 3;
        wal.write(0, &c).unwrap(); // overwrite page 0

        wal.truncate_to(snapshot_len).unwrap();
        // Page 1 (written after the snapshot) is gone.
        assert!(!wal.contains(1));
        // Page 0 reverts to its pre-snapshot value.
        assert_eq!(wal.read(0).unwrap().unwrap()[0], 1);
    }

    #[test]
    fn wal_path_generation() {
        let p = Path::new("/tmp/mydb.chiffon");
        assert_eq!(wal_path(p), PathBuf::from("/tmp/mydb.chiffon-wal"));
    }

    #[test]
    fn wal_path_is_extension_agnostic() {
        // The suffix is appended to the whole file name, so embedders can pick their own extension.
        assert_eq!(
            wal_path(Path::new("/tmp/mydb.rinne")),
            PathBuf::from("/tmp/mydb.rinne-wal")
        );
        assert_eq!(
            wal_path(Path::new("/tmp/my.db.v2")),
            PathBuf::from("/tmp/my.db.v2-wal")
        );
        assert_eq!(
            wal_path(Path::new("/tmp/mydb")),
            PathBuf::from("/tmp/mydb-wal")
        );
    }
}
