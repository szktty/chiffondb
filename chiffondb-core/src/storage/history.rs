//! Change history (format v11): the change log and the transaction table.
//!
//! The **change log** is an append-only byte stream over its own page directory (logical page
//! `n` holds stream bytes `n * PAGE_SIZE ..`); `header.log_len` is its length. An entry may span
//! pages. A *position* is the entry's byte offset in the stream; links to an entry (the record-id
//! table's `last_change`, an entry's `prev`) store `position + 1`, so `0` means "none".
//!
//! ```text
//! [0..4]   len        total entry length in bytes (u32)
//! [4..12]  seq        sequence number of the transaction the entry belongs to (u64)
//! [12..20] record_id  stable id of the record it changes; 0 = not a record change (u64)
//! [20..28] prev       link to the same record's previous entry; 0 = none (u64)
//! [28..]   body       the change, a JSON object encoded with `encode_value`
//! ```
//!
//! Every transaction's entries are contiguous and start with a `tx_begin` entry that carries its
//! annotations. The **transaction table** is indexed by `seq - 1` (16-byte entries: start
//! position of the `tx_begin` entry, commit time in UTC milliseconds) and has `header.tx_count`
//! entries. Entries name records by stable id only, never by `RecordId`, so the log and the table
//! are copied verbatim by `vacuum`.

use serde_json::Value;

use crate::error::GraphError;
use crate::storage::file::{AuxDir, DatabaseFile};
use crate::storage::page::PAGE_SIZE;
use crate::storage::value::{decode_value, encode_value};

const ENTRY_HEADER: usize = 28;
const TX_ENTRY_SIZE: usize = 16;
const TX_PER_PAGE: u64 = (PAGE_SIZE / TX_ENTRY_SIZE) as u64;

/// One change-log entry.
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub seq: u64,
    pub record_id: u64,
    /// Link (`position + 1`) to the same record's previous entry; 0 = none.
    pub prev: u64,
    pub body: Value,
}

/// One transaction-table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxEntry {
    /// Position of the transaction's `tx_begin` entry.
    pub start: u64,
    pub committed_at: i64,
}

/// Stateless accessor for the change log and the transaction table (all state lives in the
/// header and their pages). `append` and `push_tx` update the in-memory header only; the caller
/// writes it before the unit of work commits, so a call that logs several entries writes the
/// header page to the WAL once instead of once per entry.
pub struct History<'a> {
    file: &'a mut DatabaseFile,
}

impl<'a> History<'a> {
    pub fn new(file: &'a mut DatabaseFile) -> Self {
        Self { file }
    }

    pub fn log_len(&self) -> u64 {
        self.file.header.log_len
    }

    pub fn tx_count(&self) -> u64 {
        self.file.header.tx_count
    }

    /// Appends an entry and returns its position.
    pub fn append(&mut self, entry: &LogEntry) -> Result<u64, GraphError> {
        let body = encode_value(&entry.body)?;
        let len = ENTRY_HEADER + body.len();
        let len32 = u32::try_from(len)
            .map_err(|_| GraphError::SchemaError("change entry is too large".to_string()))?;
        let mut bytes = Vec::with_capacity(len);
        bytes.extend_from_slice(&len32.to_le_bytes());
        bytes.extend_from_slice(&entry.seq.to_le_bytes());
        bytes.extend_from_slice(&entry.record_id.to_le_bytes());
        bytes.extend_from_slice(&entry.prev.to_le_bytes());
        bytes.extend_from_slice(&body);
        let pos = self.log_len();
        self.write_bytes(pos, &bytes)?;
        self.file.header.log_len = pos + len as u64;
        Ok(pos)
    }

    /// Reads the entry at `pos`, returning it and the position of the next entry.
    pub fn read(&mut self, pos: u64) -> Result<(LogEntry, u64), GraphError> {
        let end = self.log_len();
        let corrupt = || GraphError::StorageCorrupted((pos / PAGE_SIZE as u64) as u32);
        match pos.checked_add(ENTRY_HEADER as u64) {
            Some(head_end) if head_end <= end => {}
            _ => return Err(corrupt()),
        }
        let head = self.read_bytes(pos, ENTRY_HEADER)?;
        let word = |at: usize| {
            let mut w = [0u8; 8];
            w.copy_from_slice(&head[at..at + 8]);
            u64::from_le_bytes(w)
        };
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&head[0..4]);
        let len = u32::from_le_bytes(len_bytes) as u64;
        if len < ENTRY_HEADER as u64 || pos + len > end {
            return Err(corrupt());
        }
        let body = self.read_bytes(pos + ENTRY_HEADER as u64, (len as usize) - ENTRY_HEADER)?;
        Ok((
            LogEntry {
                seq: word(4),
                record_id: word(12),
                prev: word(20),
                body: decode_value(&body)?,
            },
            pos + len,
        ))
    }

    /// Appends a committed transaction and returns its sequence number.
    pub fn push_tx(&mut self, tx: TxEntry) -> Result<u64, GraphError> {
        let seq = self.tx_count() + 1;
        let index = seq - 1;
        let logical = (index / TX_PER_PAGE) as usize;
        while self.file.aux_page_count(AuxDir::TxTable) <= logical {
            self.file
                .append_aux_page(AuxDir::TxTable, &[0u8; PAGE_SIZE])?;
        }
        let physical = self.file.resolve_aux_page(AuxDir::TxTable, logical)?;
        let mut page = self.file.read_page(physical)?;
        let at = (index % TX_PER_PAGE) as usize * TX_ENTRY_SIZE;
        page[at..at + 8].copy_from_slice(&tx.start.to_le_bytes());
        page[at + 8..at + 16].copy_from_slice(&tx.committed_at.to_le_bytes());
        self.file.write_page(physical, &page)?;
        self.file.header.tx_count = seq;
        Ok(seq)
    }

    /// The committed transaction `seq`, or `None` if there is none.
    pub fn tx(&mut self, seq: u64) -> Result<Option<TxEntry>, GraphError> {
        if seq == 0 || seq > self.tx_count() {
            return Ok(None);
        }
        let index = seq - 1;
        let logical = (index / TX_PER_PAGE) as usize;
        let physical = self.file.resolve_aux_page(AuxDir::TxTable, logical)?;
        let page = self.file.read_page(physical)?;
        let at = (index % TX_PER_PAGE) as usize * TX_ENTRY_SIZE;
        let mut start = [0u8; 8];
        start.copy_from_slice(&page[at..at + 8]);
        let mut committed_at = [0u8; 8];
        committed_at.copy_from_slice(&page[at + 8..at + 16]);
        Ok(Some(TxEntry {
            start: u64::from_le_bytes(start),
            committed_at: i64::from_le_bytes(committed_at),
        }))
    }

    fn write_bytes(&mut self, pos: u64, bytes: &[u8]) -> Result<(), GraphError> {
        let mut done = 0;
        while done < bytes.len() {
            let at = pos + done as u64;
            let logical = (at / PAGE_SIZE as u64) as usize;
            let offset = (at % PAGE_SIZE as u64) as usize;
            let n = (PAGE_SIZE - offset).min(bytes.len() - done);
            while self.file.aux_page_count(AuxDir::ChangeLog) <= logical {
                self.file
                    .append_aux_page(AuxDir::ChangeLog, &[0u8; PAGE_SIZE])?;
            }
            let physical = self.file.resolve_aux_page(AuxDir::ChangeLog, logical)?;
            let mut page = self.file.read_page(physical)?;
            page[offset..offset + n].copy_from_slice(&bytes[done..done + n]);
            self.file.write_page(physical, &page)?;
            done += n;
        }
        Ok(())
    }

    fn read_bytes(&mut self, pos: u64, len: usize) -> Result<Vec<u8>, GraphError> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let at = pos + out.len() as u64;
            let logical = (at / PAGE_SIZE as u64) as usize;
            let offset = (at % PAGE_SIZE as u64) as usize;
            let n = (PAGE_SIZE - offset).min(len - out.len());
            if logical >= self.file.aux_page_count(AuxDir::ChangeLog) {
                return Err(GraphError::StorageCorrupted(logical as u32));
            }
            let physical = self.file.resolve_aux_page(AuxDir::ChangeLog, logical)?;
            let page = self.file.read_page(physical)?;
            out.extend_from_slice(&page[offset..offset + n]);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(seq: u64, record_id: u64, body: Value) -> LogEntry {
        LogEntry {
            seq,
            record_id,
            prev: 0,
            body,
        }
    }

    #[test]
    fn entries_roundtrip_and_span_pages() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut log = History::new(&mut file);
        let big = "x".repeat(PAGE_SIZE + 100);
        let a = log.append(&entry(1, 7, json!({"kind": "a"}))).unwrap();
        let b = log
            .append(&entry(1, 8, json!({"kind": "b", "v": big})))
            .unwrap();
        let c = log.append(&entry(2, 0, json!({"kind": "c"}))).unwrap();
        assert_eq!(a, 0);
        let (ea, next) = log.read(a).unwrap();
        assert_eq!(ea, entry(1, 7, json!({"kind": "a"})));
        assert_eq!(next, b);
        let (eb, next) = log.read(b).unwrap();
        assert_eq!(eb.body["v"].as_str().map(str::len), Some(PAGE_SIZE + 100));
        assert_eq!(next, c);
        let (_, next) = log.read(c).unwrap();
        assert_eq!(next, log.log_len());
        assert!(log.read(log.log_len()).is_err());
    }

    #[test]
    fn tx_table_is_indexed_by_seq_and_spans_pages() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut log = History::new(&mut file);
        let n = TX_PER_PAGE + 3;
        for i in 0..n {
            let seq = log
                .push_tx(TxEntry {
                    start: i * 10,
                    committed_at: 1000 + i as i64,
                })
                .unwrap();
            assert_eq!(seq, i + 1);
        }
        assert_eq!(log.tx_count(), n);
        assert_eq!(
            log.tx(n).unwrap(),
            Some(TxEntry {
                start: (n - 1) * 10,
                committed_at: 1000 + (n - 1) as i64
            })
        );
        assert_eq!(log.tx(0).unwrap(), None);
        assert_eq!(log.tx(n + 1).unwrap(), None);
    }

    #[test]
    fn a_truncated_length_is_reported_as_corruption() {
        let mut file = DatabaseFile::create_in_memory().unwrap();
        let mut log = History::new(&mut file);
        log.append(&entry(1, 1, json!({"kind": "a"}))).unwrap();
        file.header.log_len -= 1;
        let mut log = History::new(&mut file);
        assert!(matches!(log.read(0), Err(GraphError::StorageCorrupted(_))));
    }
}
