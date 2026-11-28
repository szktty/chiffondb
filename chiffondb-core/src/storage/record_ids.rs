//! Stable record ids and per-record system times (format v11).
//!
//! A `RecordId` (page + slot) is reused once its record is deleted, so it cannot name a record
//! over time. Every node and edge therefore also carries a *stable record id*: a `u64` assigned
//! from a header counter, shared by nodes and edges, and never handed to another record. A record
//! that is deleted and then recreated (an undo) may take its old id back, explicitly.
//!
//! The record-id table maps a stable id to its current `RecordId` and holds the record's system
//! times. Ids are dense, so the table is a plain array indexed by id, paged through its own
//! `PageDirectory` (root/len in the header). Entry layout (32 bytes, 128 per page):
//!
//! ```text
//! [0..6]   rid          current RecordId (all 0xFF while deleted)
//! [6]      kind         0 = unused, 1 = node, 2 = edge
//! [7]      flags        bit 0 = deleted
//! [8..16]  created_at   UTC milliseconds (i64); 0 = unknown
//! [16..24] updated_at   UTC milliseconds (i64); 0 = unknown
//! [24..32] last_change  position of the record's latest change-history entry; 0 = none
//! ```
//!
//! Entries of deleted records stay in place (with their kind and times), so an id is never
//! reassigned and its history stays addressable.

use crate::error::GraphError;
use crate::storage::file::DatabaseFile;
use crate::storage::page::{RecordId, PAGE_SIZE};
use crate::storage::record::{decode_record_id_6, encode_record_id_6};

const ENTRY_SIZE: usize = 32;
const ENTRIES_PER_PAGE: u64 = (PAGE_SIZE / ENTRY_SIZE) as u64;
const DELETED: u8 = 0b0000_0001;
const NO_RID: [u8; 6] = [0xFF; 6];

/// Which kind of record an id names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordKind {
    Node,
    Edge,
}

impl RecordKind {
    fn code(self) -> u8 {
        match self {
            RecordKind::Node => 1,
            RecordKind::Edge => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(RecordKind::Node),
            2 => Some(RecordKind::Edge),
            _ => None,
        }
    }
}

/// One record-id table entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordIdEntry {
    pub kind: RecordKind,
    /// The record's current location, or `None` while it is deleted.
    pub rid: Option<RecordId>,
    /// UTC milliseconds; `None` when unknown (records that predate format v11).
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub last_change: u64,
}

impl RecordIdEntry {
    pub fn is_deleted(&self) -> bool {
        self.rid.is_none()
    }

    fn encode(&self) -> [u8; ENTRY_SIZE] {
        let mut buf = [0u8; ENTRY_SIZE];
        match self.rid {
            Some(rid) => buf[0..6].copy_from_slice(&encode_record_id_6(rid)),
            None => buf[0..6].copy_from_slice(&NO_RID),
        }
        buf[6] = self.kind.code();
        buf[7] = if self.rid.is_none() { DELETED } else { 0 };
        buf[8..16].copy_from_slice(&self.created_at.unwrap_or(0).to_le_bytes());
        buf[16..24].copy_from_slice(&self.updated_at.unwrap_or(0).to_le_bytes());
        buf[24..32].copy_from_slice(&self.last_change.to_le_bytes());
        buf
    }

    /// Decodes an entry; `None` for an unused slot.
    fn decode(buf: &[u8]) -> Option<Self> {
        let kind = RecordKind::from_code(buf[6])?;
        let rid = if buf[7] & DELETED != 0 {
            None
        } else {
            let mut raw = [0u8; 6];
            raw.copy_from_slice(&buf[0..6]);
            Some(decode_record_id_6(&raw))
        };
        let time = |at: usize| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&buf[at..at + 8]);
            match i64::from_le_bytes(word) {
                0 => None,
                t => Some(t),
            }
        };
        let mut word = [0u8; 8];
        word.copy_from_slice(&buf[24..32]);
        Some(Self {
            kind,
            rid,
            created_at: time(8),
            updated_at: time(16),
            last_change: u64::from_le_bytes(word),
        })
    }
}

/// Stateless accessor for the record-id table (all state lives in the header and its pages).
pub struct RecordIds<'a> {
    file: &'a mut DatabaseFile,
}

impl<'a> RecordIds<'a> {
    pub fn new(file: &'a mut DatabaseFile) -> Self {
        Self { file }
    }

    /// The id the next `assign` will return.
    pub fn next_id(&self) -> u64 {
        self.file.header.next_record_id
    }

    /// Assigns a fresh id to a new record and writes its entry.
    pub fn assign(
        &mut self,
        kind: RecordKind,
        rid: RecordId,
        now: Option<i64>,
    ) -> Result<u64, GraphError> {
        let id = self.next_id();
        let next = id
            .checked_add(1)
            .ok_or_else(|| GraphError::RecordId("record id space exhausted".to_string()))?;
        self.put(
            id,
            &RecordIdEntry {
                kind,
                rid: Some(rid),
                created_at: now,
                updated_at: now,
                last_change: 0,
            },
        )?;
        self.file.header.next_record_id = next;
        self.file.write_header()?;
        Ok(id)
    }

    /// Gives a deleted record's id to a recreated record at `rid`. The id must have been
    /// assigned before, name the same kind of record, and be deleted now. With `touch`, the
    /// updated time becomes `now`; the created time is always kept.
    pub fn rebind(
        &mut self,
        id: u64,
        kind: RecordKind,
        rid: RecordId,
        now: Option<i64>,
        touch: bool,
    ) -> Result<(), GraphError> {
        let mut entry = self
            .get(id)?
            .ok_or_else(|| GraphError::RecordId(format!("record id {id} was never assigned")))?;
        if entry.kind != kind {
            return Err(GraphError::RecordId(format!(
                "record id {id} names a {:?}, not a {kind:?}",
                entry.kind
            )));
        }
        if !entry.is_deleted() {
            return Err(GraphError::RecordId(format!(
                "record id {id} is in use by a live record"
            )));
        }
        entry.rid = Some(rid);
        if touch {
            entry.updated_at = now;
        }
        self.put(id, &entry)
    }

    /// Marks the record deleted. Its entry (kind, times, history link) stays.
    pub fn mark_deleted(&mut self, id: u64) -> Result<(), GraphError> {
        let mut entry = self.require(id)?;
        entry.rid = None;
        self.put(id, &entry)
    }

    /// Sets the updated time of a live record.
    pub fn touch(&mut self, id: u64, now: Option<i64>) -> Result<(), GraphError> {
        let mut entry = self.require(id)?;
        entry.updated_at = now;
        self.put(id, &entry)
    }

    /// Points the record's history chain at a new latest entry (a `position + 1` link).
    pub fn set_last_change(&mut self, id: u64, link: u64) -> Result<(), GraphError> {
        let mut entry = self.require(id)?;
        entry.last_change = link;
        self.put(id, &entry)
    }

    /// Returns the entry for `id`, or `None` if it was never assigned.
    pub fn get(&mut self, id: u64) -> Result<Option<RecordIdEntry>, GraphError> {
        if id == 0 || id >= self.next_id() {
            return Ok(None);
        }
        let logical = (id / ENTRIES_PER_PAGE) as usize;
        if logical >= self.file.record_id_page_count() {
            return Ok(None);
        }
        let page = self.read_page(logical)?;
        let at = (id % ENTRIES_PER_PAGE) as usize * ENTRY_SIZE;
        Ok(RecordIdEntry::decode(&page[at..at + ENTRY_SIZE]))
    }

    fn require(&mut self, id: u64) -> Result<RecordIdEntry, GraphError> {
        self.get(id)?
            .ok_or_else(|| GraphError::RecordId(format!("record id {id} was never assigned")))
    }

    /// Writes the entry for `id`, mapping table pages up to it as needed. Used directly when an
    /// entry is copied verbatim (vacuum); `next_record_id` is the caller's business there.
    pub fn put(&mut self, id: u64, entry: &RecordIdEntry) -> Result<(), GraphError> {
        let logical = (id / ENTRIES_PER_PAGE) as usize;
        while self.file.record_id_page_count() <= logical {
            self.file.append_record_id_page(&[0u8; PAGE_SIZE])?;
        }
        let physical = self.file.resolve_record_id_page(logical)?;
        let mut page = self.file.read_page(physical)?;
        let at = (id % ENTRIES_PER_PAGE) as usize * ENTRY_SIZE;
        page[at..at + ENTRY_SIZE].copy_from_slice(&entry.encode());
        self.file.write_page(physical, &page)
    }

    fn read_page(&mut self, logical: usize) -> Result<[u8; PAGE_SIZE], GraphError> {
        let physical = self.file.resolve_record_id_page(logical)?;
        self.file.read_page(physical)
    }

    /// Every assigned entry in id order (deleted ones included).
    pub fn entries(&mut self) -> Result<Vec<(u64, RecordIdEntry)>, GraphError> {
        let mut out = Vec::new();
        for logical in 0..self.file.record_id_page_count() {
            let page = self.read_page(logical)?;
            for slot in 0..ENTRIES_PER_PAGE {
                let id = logical as u64 * ENTRIES_PER_PAGE + slot;
                if id == 0 || id >= self.next_id() {
                    continue;
                }
                let at = slot as usize * ENTRY_SIZE;
                if let Some(entry) = RecordIdEntry::decode(&page[at..at + ENTRY_SIZE]) {
                    out.push((id, entry));
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid(p: u32, s: u16) -> RecordId {
        RecordId::new(p, s)
    }

    #[test]
    fn entry_roundtrip() {
        let entry = RecordIdEntry {
            kind: RecordKind::Edge,
            rid: Some(rid(3, 9)),
            created_at: Some(1_764_300_000_000),
            updated_at: Some(1_764_300_000_001),
            last_change: 77,
        };
        assert_eq!(RecordIdEntry::decode(&entry.encode()), Some(entry));
    }

    #[test]
    fn deleted_entry_roundtrip_and_unknown_times() {
        let entry = RecordIdEntry {
            kind: RecordKind::Node,
            rid: None,
            created_at: None,
            updated_at: None,
            last_change: 0,
        };
        assert_eq!(RecordIdEntry::decode(&entry.encode()), Some(entry));
        assert_eq!(RecordIdEntry::decode(&[0u8; ENTRY_SIZE]), None);
    }

    #[test]
    fn assign_is_sequential_and_spans_pages() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut ids = RecordIds::new(&mut file);
        let n = ENTRIES_PER_PAGE * 2 + 5;
        for i in 0..n {
            let id = ids
                .assign(RecordKind::Node, rid(0, i as u16), Some(10))
                .unwrap();
            assert_eq!(id, i + 1);
        }
        assert_eq!(ids.next_id(), n + 1);
        let last = ids.get(n).unwrap().unwrap();
        assert_eq!(last.rid, Some(rid(0, (n - 1) as u16)));
        assert_eq!(ids.get(0).unwrap(), None);
        assert_eq!(ids.get(n + 1).unwrap(), None);
        assert_eq!(ids.entries().unwrap().len() as u64, n);
    }

    #[test]
    fn rebind_requires_a_deleted_id_of_the_same_kind() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut ids = RecordIds::new(&mut file);
        let id = ids.assign(RecordKind::Node, rid(1, 1), Some(5)).unwrap();
        // Live: cannot be rebound.
        assert!(ids
            .rebind(id, RecordKind::Node, rid(2, 2), Some(9), true)
            .is_err());
        ids.mark_deleted(id).unwrap();
        assert!(ids.get(id).unwrap().unwrap().is_deleted());
        // Wrong kind, never-assigned id.
        assert!(ids
            .rebind(id, RecordKind::Edge, rid(2, 2), Some(9), true)
            .is_err());
        assert!(ids
            .rebind(id + 1, RecordKind::Node, rid(2, 2), Some(9), true)
            .is_err());

        ids.rebind(id, RecordKind::Node, rid(2, 2), Some(9), true)
            .unwrap();
        let entry = ids.get(id).unwrap().unwrap();
        assert_eq!(entry.rid, Some(rid(2, 2)));
        assert_eq!(entry.created_at, Some(5));
        assert_eq!(entry.updated_at, Some(9));
        // The next fresh id is unaffected.
        assert_eq!(ids.next_id(), id + 1);
    }

    #[test]
    fn touch_updates_only_the_updated_time() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut ids = RecordIds::new(&mut file);
        let id = ids.assign(RecordKind::Edge, rid(1, 1), Some(5)).unwrap();
        ids.touch(id, Some(8)).unwrap();
        let entry = ids.get(id).unwrap().unwrap();
        assert_eq!((entry.created_at, entry.updated_at), (Some(5), Some(8)));
    }
}
