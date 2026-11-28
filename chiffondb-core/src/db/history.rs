//! The change history as seen from `Database`: what is recorded, when, and how it is read back.
//!
//! Every public write call (`Database::op`) is part of a *history transaction*: the explicit
//! transaction when one is open, otherwise the call itself. The first change of a history
//! transaction writes its `tx_begin` entry (with the annotations); committing appends it to the
//! transaction table and gives it its sequence number. A rolled-back transaction leaves no trace,
//! since the log, the table and the header revert with the WAL.
//!
//! Record changes are found by diffing: a write path *notes* a record before it changes it (or
//! right after creating it), and the outermost `op` compares each noted record's state then and
//! now, writing `*_created` / `*_deleted` / `property_changed` / `label_*` entries. Only
//! declared fields are compared, so leftover values of removed fields never show up. Schema
//! operations write their entries directly (`log_change`), including per-record values that a
//! schema change alone could not restore (C5).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map, Value};

use super::Database;
use crate::error::GraphError;
use crate::schema::registry::SchemaRegistry;
use crate::storage::file::AuxDir;
use crate::storage::history::{History, LogEntry, TxEntry};
use crate::storage::page::{EdgeRid, NodeRid, RecordId};
use crate::storage::record_ids::{RecordIds, RecordKind};

/// Annotations of a transaction (`begin_transaction_with`): free-form string pairs the caller
/// attaches, e.g. the name of the user operation.
pub type Annotations = BTreeMap<String, String>;

/// A committed transaction of the change history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionInfo {
    /// Sequence number, from 1, in commit order.
    pub seq: u64,
    /// Commit time, UTC milliseconds.
    pub committed_at: i64,
    pub annotations: Annotations,
}

/// One change of a record, with the transaction it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordChange {
    pub transaction: TransactionInfo,
    /// The change as a JSON object (`kind`, `id`, ...; see ARCHITECTURE.md).
    pub change: Value,
}

/// Which transactions `list_transactions` returns. `limit` 0 means no limit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransactionFilter {
    pub limit: usize,
    /// Only transactions with a smaller sequence number (for paging, newest first).
    pub before_seq: Option<u64>,
    /// Only transactions committed at or after this time (UTC ms).
    pub since_ms: Option<i64>,
    /// Only transactions committed before this time (UTC ms).
    pub until_ms: Option<i64>,
    /// Only transactions carrying every one of these annotations.
    pub annotations: Annotations,
}

/// A record as the change history sees it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RecordState {
    kind: RecordKind,
    type_name: String,
    /// Additional labels (the primary type is `type_name`).
    labels: Vec<String>,
    /// Declared properties only.
    props: HashMap<String, Value>,
    /// `(src, dst)` stable ids, for edges.
    ends: Option<(u64, u64)>,
}

/// In-memory history bookkeeping of a `Database`.
pub(super) struct HistoryState {
    /// False while `vacuum` fills a copy, whose history is copied verbatim afterwards.
    pub(super) enabled: bool,
    /// Position of the open history transaction's `tx_begin` entry.
    pub(super) open_start: Option<u64>,
    /// Annotations of the open explicit transaction.
    pub(super) annotations: Annotations,
    /// Records noted by the current outermost `op`, with their state before it changed them
    /// (`None`: created by it). Kept in noting order, which is the order entries are written.
    pending: Vec<(u64, Option<RecordState>)>,
    pending_index: HashMap<u64, usize>,
    /// The in-memory header holds history counters not yet written to the header page.
    header_dirty: bool,
}

impl HistoryState {
    pub(super) fn new() -> Self {
        Self {
            enabled: true,
            open_start: None,
            annotations: Annotations::new(),
            pending: Vec::new(),
            pending_index: HashMap::new(),
            header_dirty: false,
        }
    }

    pub(super) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Forgets the records noted after the first `len` (a rollback to a snapshot).
    pub(super) fn truncate_pending(&mut self, len: usize) {
        for (id, _) in self.pending.drain(len.min(self.pending.len())..) {
            self.pending_index.remove(&id);
        }
    }
}

fn kind_label(kind: RecordKind) -> &'static str {
    match kind {
        RecordKind::Node => "node",
        RecordKind::Edge => "edge",
    }
}

fn state_body(event: &str, id: u64, state: &RecordState) -> Value {
    let mut body = json!({
        "kind": format!("{}_{event}", kind_label(state.kind)),
        "id": id,
        "type": state.type_name,
    });
    if let (Some((src, dst)), Some(map)) = (state.ends, body.as_object_mut()) {
        map.insert("src".to_string(), json!(src));
        map.insert("dst".to_string(), json!(dst));
    }
    if let Some(map) = body.as_object_mut() {
        map.insert("labels".to_string(), json!(state.labels));
        let props: Map<String, Value> = state
            .props
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        map.insert("props".to_string(), Value::Object(props));
    }
    body
}

/// A `property_changed` entry; an absent side means the property did not exist.
pub(super) fn property_changed(
    id: u64,
    name: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_string(), json!("property_changed"));
    map.insert("id".to_string(), json!(id));
    map.insert("name".to_string(), json!(name));
    if let Some(v) = before {
        map.insert("before".to_string(), v.clone());
    }
    if let Some(v) = after {
        map.insert("after".to_string(), v.clone());
    }
    Value::Object(map)
}

/// The entries that turn `before` into `after` for record `id`.
pub(super) fn diff_states(
    id: u64,
    before: Option<&RecordState>,
    after: Option<&RecordState>,
) -> Vec<Value> {
    match (before, after) {
        (None, None) => Vec::new(),
        (None, Some(a)) => vec![state_body("created", id, a)],
        (Some(b), None) => vec![state_body("deleted", id, b)],
        (Some(b), Some(a))
            if b.kind != a.kind || b.type_name != a.type_name || b.ends != a.ends =>
        {
            // Recreated as a different record under the same id within one call.
            vec![state_body("deleted", id, b), state_body("created", id, a)]
        }
        (Some(b), Some(a)) => {
            let mut out = Vec::new();
            for label in b.labels.iter().filter(|l| !a.labels.contains(l)) {
                out.push(json!({"kind": "label_removed", "id": id, "label": label}));
            }
            for label in a.labels.iter().filter(|l| !b.labels.contains(l)) {
                out.push(json!({"kind": "label_added", "id": id, "label": label}));
            }
            let keys: BTreeSet<&String> = b.props.keys().chain(a.props.keys()).collect();
            for key in keys {
                let (old, new) = (b.props.get(key), a.props.get(key));
                if old != new {
                    out.push(property_changed(id, key, old, new));
                }
            }
            out
        }
    }
}

fn annotations_of(body: &Value) -> Annotations {
    body.get("annotations")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

impl Database {
    /// Starts an explicit transaction carrying `annotations`, which its history entry keeps
    /// (see `list_transactions`).
    pub fn begin_transaction_with(&mut self, annotations: Annotations) -> Result<(), GraphError> {
        self.begin_transaction()?;
        self.history.annotations = annotations;
        Ok(())
    }

    /// Notes a record the current write call has just created.
    pub(super) fn note_created(&mut self, id: u64) {
        if !self.history.enabled || id == 0 || self.history.pending_index.contains_key(&id) {
            return;
        }
        self.history
            .pending_index
            .insert(id, self.history.pending.len());
        self.history.pending.push((id, None));
    }

    /// Notes a record the current write call is about to change, capturing its state now.
    pub(super) fn note_existing(&mut self, id: u64) -> Result<(), GraphError> {
        if !self.history.enabled || id == 0 || self.history.pending_index.contains_key(&id) {
            return Ok(());
        }
        let registry = self.load_schema_registry().ok();
        let state = self.record_state(id, registry.as_ref())?;
        self.history
            .pending_index
            .insert(id, self.history.pending.len());
        self.history.pending.push((id, state));
        Ok(())
    }

    pub(super) fn note_existing_node(&mut self, rid: RecordId) -> Result<(), GraphError> {
        if !self.history.enabled {
            return Ok(());
        }
        let id = self.topo.read_node(&mut self.file, rid)?.record_id;
        self.note_existing(id)
    }

    pub(super) fn note_existing_edge(&mut self, rid: RecordId) -> Result<(), GraphError> {
        if !self.history.enabled {
            return Ok(());
        }
        let id = self.topo.read_edge(&mut self.file, rid)?.record_id;
        self.note_existing(id)
    }

    fn record_state(
        &mut self,
        id: u64,
        registry: Option<&SchemaRegistry>,
    ) -> Result<Option<RecordState>, GraphError> {
        let Some(entry) = RecordIds::new(&mut self.file).get(id)? else {
            return Ok(None);
        };
        let Some(rid) = entry.rid else {
            return Ok(None);
        };
        let state = match entry.kind {
            RecordKind::Node => {
                let node = self.topo.read_node(&mut self.file, rid)?;
                let name = |type_id: u16| {
                    registry
                        .and_then(|r| r.node_type_name(type_id))
                        .map(str::to_string)
                        .unwrap_or_else(|| type_id.to_string())
                };
                let labels = self.get_additional_labels(NodeRid(rid))?;
                RecordState {
                    kind: RecordKind::Node,
                    type_name: name(node.node_type_id),
                    labels: labels.into_iter().map(name).collect(),
                    props: self.get_node_properties(NodeRid(rid))?,
                    ends: None,
                }
            }
            RecordKind::Edge => {
                let edge = self.topo.read_edge(&mut self.file, rid)?;
                let name = |type_id: u16| {
                    registry
                        .and_then(|r| r.edge_type_name(type_id))
                        .map(str::to_string)
                        .unwrap_or_else(|| type_id.to_string())
                };
                let labels = self.get_edge_additional_labels(EdgeRid(rid))?;
                let src = self
                    .topo
                    .read_node(&mut self.file, edge.from_node)?
                    .record_id;
                let dst = self.topo.read_node(&mut self.file, edge.to_node)?.record_id;
                RecordState {
                    kind: RecordKind::Edge,
                    type_name: name(edge.edge_type_id),
                    labels: labels.into_iter().map(name).collect(),
                    props: self.get_edge_properties(EdgeRid(rid))?,
                    ends: Some((src, dst)),
                }
            }
        };
        Ok(Some(state))
    }

    /// Writes one entry to the open history transaction, opening it if needed. `record_id` 0
    /// marks an entry that is not about one record (it joins no record's chain).
    pub(super) fn log_change(&mut self, record_id: u64, body: Value) -> Result<(), GraphError> {
        if !self.history.enabled {
            return Ok(());
        }
        let seq = History::new(&mut self.file).tx_count() + 1;
        if self.history.open_start.is_none() {
            let annotations: Map<String, Value> = self
                .history
                .annotations
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect();
            let start = History::new(&mut self.file).append(&LogEntry {
                seq,
                record_id: 0,
                prev: 0,
                body: json!({"kind": "tx_begin", "annotations": annotations}),
            })?;
            self.history.open_start = Some(start);
        }
        let chained = match record_id {
            0 => None,
            id => RecordIds::new(&mut self.file).get(id)?,
        };
        let prev = chained.as_ref().map_or(0, |entry| entry.last_change);
        let pos = History::new(&mut self.file).append(&LogEntry {
            seq,
            record_id,
            prev,
            body,
        })?;
        self.history.header_dirty = true;
        if chained.is_some() {
            RecordIds::new(&mut self.file).set_last_change(record_id, pos + 1)?;
        }
        Ok(())
    }

    /// Writes the entries of every record noted by the current outermost `op`.
    pub(super) fn flush_pending_history(&mut self) -> Result<(), GraphError> {
        if self.history.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.history.pending);
        self.history.pending_index.clear();
        let registry = self.load_schema_registry().ok();
        for (id, before) in pending {
            let after = self.record_state(id, registry.as_ref())?;
            for body in diff_states(id, before.as_ref(), after.as_ref()) {
                self.log_change(id, body)?;
            }
        }
        Ok(())
    }

    /// Commits the open history transaction (if it recorded anything) to the table.
    pub(super) fn finish_history_tx(&mut self) -> Result<(), GraphError> {
        if let Some(start) = self.history.open_start.take() {
            let committed_at = (self.clock)();
            History::new(&mut self.file).push_tx(TxEntry {
                start,
                committed_at,
            })?;
            self.history.header_dirty = true;
        }
        Ok(())
    }

    /// Writes the header page if the history changed it; due before the unit of work commits.
    /// The flag survives a rollback on purpose: the restored header may hold counters that
    /// were never written either, and an extra header write is harmless.
    pub(super) fn persist_history_header(&mut self) -> Result<(), GraphError> {
        if self.history.header_dirty {
            self.file.write_header()?;
            self.history.header_dirty = false;
        }
        Ok(())
    }

    /// Records a dynamically registered label name.
    pub(super) fn log_label_registered(
        &mut self,
        kind: RecordKind,
        name: &str,
    ) -> Result<(), GraphError> {
        self.log_change(
            0,
            json!({"kind": "label_registered", "record_kind": kind_label(kind), "label": name}),
        )
    }

    pub(super) fn log_schema_changed(
        &mut self,
        before: Option<&str>,
        after: &str,
    ) -> Result<(), GraphError> {
        if before == Some(after) {
            return Ok(());
        }
        let mut map = Map::new();
        map.insert("kind".to_string(), json!("schema_changed"));
        if let Some(text) = before {
            map.insert("before".to_string(), json!(text));
        }
        map.insert("after".to_string(), json!(after));
        self.log_change(0, Value::Object(map))
    }

    pub(super) fn log_field_renamed(
        &mut self,
        kind: RecordKind,
        type_name: &str,
        from: &str,
        to: &str,
    ) -> Result<(), GraphError> {
        self.log_change(
            0,
            json!({"kind": "field_renamed", "record_kind": kind_label(kind), "type": type_name,
                   "from": from, "to": to}),
        )
    }

    pub(super) fn log_field_type_changed(
        &mut self,
        kind: RecordKind,
        type_name: &str,
        name: &str,
        from: &str,
        to: &str,
    ) -> Result<(), GraphError> {
        self.log_change(
            0,
            json!({"kind": "field_type_changed", "record_kind": kind_label(kind),
                   "type": type_name, "name": name, "from": from, "to": to}),
        )
    }

    fn transaction_info(&mut self, seq: u64) -> Result<Option<TransactionInfo>, GraphError> {
        let Some(tx) = History::new(&mut self.file).tx(seq)? else {
            return Ok(None);
        };
        let (begin, _) = History::new(&mut self.file).read(tx.start)?;
        Ok(Some(TransactionInfo {
            seq,
            committed_at: tx.committed_at,
            annotations: annotations_of(&begin.body),
        }))
    }

    /// The committed changes of record `id`, newest first: at most `limit` (0 = all), and only
    /// from transactions before `before_seq` when given. Empty for an unknown id. Changes of an
    /// open transaction are not included.
    pub fn record_history(
        &mut self,
        id: u64,
        limit: usize,
        before_seq: Option<u64>,
    ) -> Result<Vec<RecordChange>, GraphError> {
        let committed = History::new(&mut self.file).tx_count();
        let bound = before_seq
            .unwrap_or(u64::MAX)
            .min(committed.saturating_add(1));
        let mut link = RecordIds::new(&mut self.file)
            .get(id)?
            .map_or(0, |entry| entry.last_change);
        let mut infos: HashMap<u64, TransactionInfo> = HashMap::new();
        let mut out = Vec::new();
        while link != 0 && (limit == 0 || out.len() < limit) {
            let pos = link - 1;
            let (entry, _) = History::new(&mut self.file).read(pos)?;
            // A chain only ever points backwards; anything else is corruption (and would loop).
            if entry.record_id != id || entry.prev >= link {
                return Err(GraphError::StorageCorrupted(0));
            }
            if entry.seq < bound {
                let info = match infos.get(&entry.seq) {
                    Some(info) => info.clone(),
                    None => {
                        let info = self
                            .transaction_info(entry.seq)?
                            .ok_or(GraphError::StorageCorrupted(0))?;
                        infos.insert(entry.seq, info.clone());
                        info
                    }
                };
                out.push(RecordChange {
                    transaction: info,
                    change: entry.body,
                });
            }
            link = entry.prev;
        }
        Ok(out)
    }

    /// Committed transactions matching `filter`, newest first.
    pub fn list_transactions(
        &mut self,
        filter: &TransactionFilter,
    ) -> Result<Vec<TransactionInfo>, GraphError> {
        let committed = History::new(&mut self.file).tx_count();
        let mut seq = match filter.before_seq {
            Some(before) => before.saturating_sub(1).min(committed),
            None => committed,
        };
        let mut out = Vec::new();
        while seq > 0 && (filter.limit == 0 || out.len() < filter.limit) {
            let info = self
                .transaction_info(seq)?
                .ok_or(GraphError::StorageCorrupted(0))?;
            seq -= 1;
            if filter
                .since_ms
                .is_some_and(|since| info.committed_at < since)
                || filter
                    .until_ms
                    .is_some_and(|until| info.committed_at >= until)
            {
                continue;
            }
            if filter
                .annotations
                .iter()
                .any(|(k, v)| info.annotations.get(k) != Some(v))
            {
                continue;
            }
            out.push(info);
        }
        Ok(out)
    }

    /// Every change of committed transaction `seq`, in the order they were made, or `None` if
    /// there is no such transaction.
    pub fn transaction_changes(
        &mut self,
        seq: u64,
    ) -> Result<Option<(TransactionInfo, Vec<Value>)>, GraphError> {
        let Some(info) = self.transaction_info(seq)? else {
            return Ok(None);
        };
        let Some(tx) = History::new(&mut self.file).tx(seq)? else {
            return Ok(None);
        };
        let end = History::new(&mut self.file).log_len();
        let (_, mut pos) = History::new(&mut self.file).read(tx.start)?;
        let mut changes = Vec::new();
        while pos < end {
            let (entry, next) = History::new(&mut self.file).read(pos)?;
            if entry.seq != seq {
                break;
            }
            changes.push(entry.body);
            pos = next;
        }
        Ok(Some((info, changes)))
    }

    /// Copies the change log and the transaction table into `dst`, whose history must be empty.
    /// Entries name records by stable id, so they stay valid as long as `dst` keeps the ids.
    pub(super) fn copy_history_into(&mut self, dst: &mut Database) -> Result<(), GraphError> {
        if dst.file.aux_page_count(AuxDir::ChangeLog) != 0
            || dst.file.aux_page_count(AuxDir::TxTable) != 0
        {
            return Err(GraphError::SchemaError(
                "the target of a history copy already has a history".to_string(),
            ));
        }
        for which in [AuxDir::ChangeLog, AuxDir::TxTable] {
            for logical in 0..self.file.aux_page_count(which) {
                let physical = self.file.resolve_aux_page(which, logical)?;
                let page = self.file.read_page(physical)?;
                dst.file.append_aux_page(which, &page)?;
            }
        }
        dst.file.header.log_len = self.file.header.log_len;
        dst.file.header.tx_count = self.file.header.tx_count;
        dst.file.write_header()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(type_name: &str, labels: &[&str], props: Value) -> RecordState {
        RecordState {
            kind: RecordKind::Node,
            type_name: type_name.to_string(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            props: serde_json::from_value(props).unwrap(),
            ends: None,
        }
    }

    #[test]
    fn diff_of_a_created_and_a_deleted_record() {
        let a = node("Memo", &["Tag"], json!({"title": "a"}));
        assert_eq!(
            diff_states(7, None, Some(&a)),
            vec![
                json!({"kind": "node_created", "id": 7, "type": "Memo", "labels": ["Tag"],
                        "props": {"title": "a"}})
            ]
        );
        assert_eq!(
            diff_states(7, Some(&a), None)[0]["kind"],
            json!("node_deleted")
        );
        assert!(diff_states(7, None, None).is_empty());
    }

    #[test]
    fn diff_of_an_edge_carries_its_ends() {
        let mut e = node("Ref", &[], json!({}));
        e.kind = RecordKind::Edge;
        e.ends = Some((7, 8));
        assert_eq!(
            diff_states(9, None, Some(&e)),
            vec![
                json!({"kind": "edge_created", "id": 9, "type": "Ref", "src": 7, "dst": 8,
                        "labels": [], "props": {}})
            ]
        );
    }

    #[test]
    fn diff_lists_label_and_property_changes() {
        let b = node(
            "Memo",
            &["Old"],
            json!({"title": "a", "gone": 1, "same": true}),
        );
        let a = node(
            "Memo",
            &["New"],
            json!({"title": "b", "same": true, "fresh": null}),
        );
        assert_eq!(
            diff_states(7, Some(&b), Some(&a)),
            vec![
                json!({"kind": "label_removed", "id": 7, "label": "Old"}),
                json!({"kind": "label_added", "id": 7, "label": "New"}),
                json!({"kind": "property_changed", "id": 7, "name": "fresh", "after": null}),
                json!({"kind": "property_changed", "id": 7, "name": "gone", "before": 1}),
                json!({"kind": "property_changed", "id": 7, "name": "title", "before": "a",
                       "after": "b"}),
            ]
        );
        assert!(diff_states(7, Some(&a), Some(&a)).is_empty());
    }

    #[test]
    fn diff_of_a_record_recreated_as_another_type() {
        let b = node("Memo", &[], json!({}));
        let a = node("Task", &[], json!({}));
        let kinds: Vec<Value> = diff_states(7, Some(&b), Some(&a))
            .into_iter()
            .map(|v| v["kind"].clone())
            .collect();
        assert_eq!(kinds, vec![json!("node_deleted"), json!("node_created")]);
    }
}
