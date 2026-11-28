use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::error::GraphError;
use crate::pathfinding::{ConnectingSubgraph, PathOptions, PathResult, PathfindingEngine};
use crate::schema::registry::SchemaRegistry;
use crate::schema::store::{load_schema, register_dynamic_type, DynamicTypeKind};
use crate::storage::file::{DatabaseFile, FileSnapshot, OpenOptions};
use crate::storage::index;
use crate::storage::label_index::LabelIndex;
use crate::storage::page::{EdgeRid, NodeRid, RecordId};
use crate::storage::property_index::{IndexKey, PropertyIndex};
use crate::storage::record_ids::{RecordIdEntry, RecordIds, RecordKind};
use crate::storage::topology::TopologyStore;
use crate::storage::value::{decode_label_list, encode_label_list, encode_value, PropertyStore};
use crate::traversal::command::PropertyPath;
use crate::traversal::executor::{EdgeId, GraphAccess, NodeId};

mod history;
use history::HistoryState;
pub use history::{Annotations, RecordChange, TransactionFilter, TransactionInfo};

pub type NodeList = Vec<(NodeRid, HashMap<String, Value>)>;
/// Carries the edge type id so callers can resolve the type name: nodes have
/// `get_node_labels`, but edges have no equivalent lookup.
pub type EdgeList = Vec<(EdgeRid, u16, HashMap<String, Value>)>;

/// The result of resolving a label name: its type id and whether the registration was
/// newly created (`true`) or already existed (`false`).
/// `Serialize` so the FFI layer can return it as a JSON object string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct LabelAssignment {
    pub id: u16,
    pub created: bool,
}

/// Field names declared by each schema-defined type, keyed by type id. A type without a
/// definition (dynamic label, removed type) has no entry, and its records are left unfiltered.
#[derive(Debug, Default)]
struct DeclaredFields {
    node: HashMap<u16, HashSet<String>>,
    edge: HashMap<u16, HashSet<String>>,
}

impl DeclaredFields {
    /// Drops the keys a record still carries for fields its type no longer declares.
    fn retain(declared: Option<&HashSet<String>>, props: &mut HashMap<String, Value>) {
        if let Some(names) = declared {
            props.retain(|key, _| names.contains(key));
        }
    }
}

/// `DeclaredFields` of the schema identified by `(schema_version, schema_root)`. Bounded by the
/// schema size, not by the data.
struct DeclaredFieldsCache {
    schema_version: u32,
    schema_root: u32,
    fields: Arc<DeclaredFields>,
}

/// One existing type whose field set changes in a schema migration.
struct FieldPurge {
    type_id: u16,
    /// Fields declared both before and after the change; everything else is dropped.
    keep: HashSet<String>,
    /// Fields declared before but not after: the dropped values the history records.
    dropped: HashSet<String>,
    /// Indexed fields that are going away, whose index entries must be removed (nodes only).
    dropped_indexed: Vec<PropertyPath>,
}

// `RecordKind` (imported from `storage::record_ids`) also names the record family a schema field
// belongs to.
impl RecordKind {
    fn label(self) -> &'static str {
        match self {
            RecordKind::Node => "node",
            RecordKind::Edge => "edge",
        }
    }
}

/// What a field type change does with a value that has no counterpart in the new type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConversionFailure {
    /// Change nothing and report the records that hold such values.
    Reject,
    /// Replace such values with `null` and report how many were replaced.
    SetNull,
}

/// Outcome of `change_node_field_type` / `change_edge_field_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldTypeChange {
    /// `false` when the change was rejected because of unconvertible values; the database is
    /// then unchanged.
    pub applied: bool,
    /// Number of non-null values that now hold the new type.
    pub converted: u64,
    /// Number of values that could not be converted (set to `null` when `applied`).
    pub failed: u64,
    /// The records counted in `failed`, capped at `MAX_REPORTED_FAILURES`.
    pub failed_records: Vec<RecordId>,
}

/// Upper bound on `FieldTypeChange::failed_records`, so the report stays bounded on a type
/// with many unconvertible values. `failed` is always the exact count.
pub const MAX_REPORTED_FAILURES: usize = 100;

pub(crate) struct DbSnapshot {
    pub(crate) topo: TopologyStore,
    pub(crate) file: FileSnapshot,
    history_open_start: Option<u64>,
    history_pending_len: usize,
}

/// Main entry point for ChiffonDB.
/// Integrates DatabaseFile, TopologyStore, and PropertyStore. Property lookups
/// (`find`/`list`/`count` by type) scan the topology via the bounded page cache
/// rather than a resident index, so memory stays bounded by the cache budget.
pub struct Database {
    pub(crate) file: DatabaseFile,
    pub(crate) topo: TopologyStore,
    declared_fields: Option<DeclaredFieldsCache>,
    /// Pre-begin state of the explicit transaction, if one is open.
    tx: Option<DbSnapshot>,
    /// Nesting depth of public write calls (see `op`).
    op_depth: u32,
    /// Source of the system times (UTC milliseconds).
    clock: Clock,
    /// Id the next created record takes instead of a fresh one (see `insert_with_record_id`).
    reuse_id: Option<u64>,
    /// Change-history bookkeeping (see `db/history.rs`).
    history: HistoryState,
}

/// Source of the system times, in UTC milliseconds. Replaceable for tests (`set_clock`).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

/// A stable record id resolved to the record it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordRef {
    Node(NodeRid),
    Edge(EdgeRid),
}

/// The system times of a record. `None` = unknown (the record predates format v11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordTimes {
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    /// True once the record is deleted (its id and times stay known).
    pub deleted: bool,
}

impl Database {
    /// Creates a new database file with default options.
    pub fn create(path: &Path) -> Result<Self, GraphError> {
        Self::create_with_options(path, &OpenOptions::default())
    }

    /// Creates a new database file with the given options (e.g. memory budget).
    pub fn create_with_options(path: &Path, opts: &OpenOptions) -> Result<Self, GraphError> {
        let mut file = DatabaseFile::create_with_options(path, opts)?;
        // Topology, property, and directory pages now grow on the append tail and resolve
        // through page directories (no fixed segment), so there is nothing to pre-allocate.
        file.flush()?;
        Ok(Self::with_file(file))
    }

    fn with_file(file: DatabaseFile) -> Self {
        Self {
            file,
            topo: TopologyStore::new(),
            declared_fields: None,
            tx: None,
            op_depth: 0,
            clock: system_clock(),
            reuse_id: None,
            history: HistoryState::new(),
        }
    }

    /// Creates an in-memory database. Operates entirely in memory without any files.
    pub fn open_in_memory() -> Result<Self, GraphError> {
        let file = DatabaseFile::create_in_memory()?;
        Ok(Self::with_file(file))
    }

    /// Opens an existing database with default options.
    pub fn open(path: &Path) -> Result<Self, GraphError> {
        Self::open_with_options(path, &OpenOptions::default())
    }

    /// Opens an existing database with the given options (e.g. memory budget).
    /// Topology state (directory roots + logical page counts) lives entirely in the header,
    /// so the stateless `TopologyStore` needs nothing to restore.
    pub fn open_with_options(path: &Path, opts: &OpenOptions) -> Result<Self, GraphError> {
        let file = DatabaseFile::open_with_options(path, opts)?;
        Ok(Self::with_file(file))
    }

    /// Returns `(resident_pages, capacity)` of the page cache for the file backend,
    /// or `None` for the in-memory backend. Intended for memory-footprint diagnostics.
    pub fn cache_stats(&self) -> Option<(usize, usize)> {
        self.file.cache_stats()
    }

    /// Flushes pending writes to disk.
    ///
    /// Topology pages now live in the database file and are written through on every
    /// mutation (via the bounded page cache / WAL), so `flush` only needs to checkpoint;
    /// there is no separate in-memory topology to lay back into the segment. Segment
    /// capacity is enforced at allocation time (see `TopologyStore::alloc_*`).
    ///
    /// Fails while a transaction is open: a checkpoint would make its writes permanent
    /// before the commit.
    pub fn flush(&mut self) -> Result<(), GraphError> {
        if self.tx.is_some() {
            return Err(GraphError::Transaction(
                "cannot flush while a transaction is open".to_string(),
            ));
        }
        // Logical page counts are persisted to the header (through the WAL) at the moment
        // a new logical page is allocated, so they are already durable here; flush only
        // needs to checkpoint.
        self.file.flush()
    }

    // ---- Transactions ----

    /// Starts an explicit transaction. Until `commit_transaction`, writes are neither
    /// durable nor visible to crash recovery; `rollback_transaction` discards them.
    pub fn begin_transaction(&mut self) -> Result<(), GraphError> {
        if self.tx.is_some() {
            return Err(GraphError::Transaction(
                "a transaction is already open".to_string(),
            ));
        }
        self.tx = Some(self.take_snapshot());
        Ok(())
    }

    /// Commits the open transaction and flushes all writes to disk. A transaction that changed
    /// anything becomes one entry of the change history.
    pub fn commit_transaction(&mut self) -> Result<(), GraphError> {
        if self.tx.is_none() {
            return Err(GraphError::Transaction(
                "no transaction is open".to_string(),
            ));
        }
        let finished = self
            .finish_history_tx()
            .and_then(|()| self.persist_history_header());
        self.tx = None;
        self.history.annotations.clear();
        finished?;
        self.file.flush()
    }

    /// Discards every write of the open transaction.
    pub fn rollback_transaction(&mut self) -> Result<(), GraphError> {
        match self.tx.take() {
            Some(snap) => {
                self.restore_snapshot(snap);
                self.history.annotations.clear();
                Ok(())
            }
            None => Err(GraphError::Transaction(
                "no transaction is open".to_string(),
            )),
        }
    }

    /// Returns true while an explicit transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }

    /// Runs `f` as one unit of work. Outside an explicit transaction, the outermost call
    /// commits its writes to the WAL when it returns, so crash recovery either replays all
    /// of them or none. Public write methods go through this; nesting (a write method that
    /// calls another) commits once, at the outermost level.
    ///
    /// Errors do not undo the writes `f` made before failing; they are committed with the
    /// rest, as before commit boundaries existed (see `op_atomic`). The outermost call also
    /// writes the change history of what `f` did, so the history matches the data either way.
    pub fn op<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        self.op_depth += 1;
        let result = f(self);
        self.op_depth -= 1;
        if self.op_depth == 0 {
            let mut recorded = self.flush_pending_history();
            if self.tx.is_none() {
                recorded = recorded.and_then(|()| self.finish_history_tx());
            }
            recorded = recorded.and_then(|()| self.persist_history_header());
            if self.tx.is_none() {
                self.file.commit_wal()?;
            }
            recorded?;
        }
        result
    }

    /// Like `op`, but a failing `f` leaves no trace: its writes are rolled back. Costs a
    /// snapshot per call, which copies the whole database for the in-memory backend.
    pub fn op_atomic<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        self.op(|db| {
            let snapshot = db.take_snapshot();
            let result = f(db);
            if result.is_err() {
                db.restore_snapshot(snapshot);
            }
            result
        })
    }

    // ---- Stable record ids and system times ----

    /// Replaces the source of the system times (UTC milliseconds).
    pub fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    fn now(&self) -> Option<i64> {
        Some((self.clock)())
    }

    /// Gives a newly allocated record its stable id: the pending reused id, or a fresh one.
    fn bind_record_id(&mut self, kind: RecordKind, rid: RecordId) -> Result<u64, GraphError> {
        let now = self.now();
        let id = match self.reuse_id.take() {
            Some(id) => {
                RecordIds::new(&mut self.file).rebind(id, kind, rid, now, true)?;
                id
            }
            None => RecordIds::new(&mut self.file).assign(kind, rid, now)?,
        };
        self.note_created(id);
        Ok(id)
    }

    /// Advances the updated time of a record (no-op for an unassigned id).
    fn touch_record(&mut self, id: u64) -> Result<(), GraphError> {
        if id == 0 {
            return Ok(());
        }
        let now = self.now();
        RecordIds::new(&mut self.file).touch(id, now)
    }

    fn mark_record_deleted(&mut self, id: u64) -> Result<(), GraphError> {
        if id == 0 {
            return Ok(());
        }
        RecordIds::new(&mut self.file).mark_deleted(id)
    }

    /// Stable record id of a live node.
    pub fn node_record_id(&mut self, rid: NodeRid) -> Result<u64, GraphError> {
        if !self.node_exists_raw(rid.0) {
            return Err(GraphError::NodeNotFound(format!("{:?}", rid.0)));
        }
        Ok(self.topo.read_node(&mut self.file, rid.0)?.record_id)
    }

    /// Stable record id of a live edge.
    pub fn edge_record_id(&mut self, rid: EdgeRid) -> Result<u64, GraphError> {
        if !self.edge_exists_raw(rid.0) {
            return Err(GraphError::EdgeNotFound(format!("{:?}", rid.0)));
        }
        Ok(self.topo.read_edge(&mut self.file, rid.0)?.record_id)
    }

    /// The live record a stable id names, or `None` if it is deleted or was never assigned.
    pub fn resolve_record_id(&mut self, id: u64) -> Result<Option<RecordRef>, GraphError> {
        let Some(RecordIdEntry {
            kind,
            rid: Some(rid),
            ..
        }) = RecordIds::new(&mut self.file).get(id)?
        else {
            return Ok(None);
        };
        Ok(Some(match kind {
            RecordKind::Node => RecordRef::Node(NodeRid(rid)),
            RecordKind::Edge => RecordRef::Edge(EdgeRid(rid)),
        }))
    }

    /// System times of a record (deleted ones included), or `None` if the id was never assigned.
    pub fn record_times(&mut self, id: u64) -> Result<Option<RecordTimes>, GraphError> {
        Ok(RecordIds::new(&mut self.file)
            .get(id)?
            .map(|entry| RecordTimes {
                created_at: entry.created_at,
                updated_at: entry.updated_at,
                deleted: entry.is_deleted(),
            }))
    }

    /// Runs `f`, giving the record it creates the stable id `id` back. The id must have been
    /// assigned before, name the same kind of record, and be deleted now; `f` must create
    /// exactly one node or edge (e.g. `insert_node_by_name`). The record keeps its created
    /// time, and its updated time becomes now. This is how an undo recreates a deleted record
    /// under the identity it had.
    pub fn insert_with_record_id<T>(
        &mut self,
        id: u64,
        f: impl FnOnce(&mut Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        self.op(|db| {
            // Fail before anything is written when the id cannot be taken back.
            match RecordIds::new(&mut db.file).get(id)? {
                Some(entry) if entry.is_deleted() => {}
                Some(_) => {
                    return Err(GraphError::RecordId(format!(
                        "record id {id} is in use by a live record"
                    )))
                }
                None => {
                    return Err(GraphError::RecordId(format!(
                        "record id {id} was never assigned"
                    )))
                }
            }
            db.reuse_id = Some(id);
            let result = f(db);
            let unused = db.reuse_id.take();
            let value = result?;
            if unused.is_some() {
                return Err(GraphError::RecordId(format!(
                    "no record was created to take record id {id}"
                )));
            }
            Ok(value)
        })
    }

    /// Upgrades a file of the previous format version (`UPGRADABLE_VERSION`) to the current one
    /// in place: every live node and edge gets a stable record id, with unknown system times.
    /// Returns `false` (and changes nothing) when the file is already current. The upgrade is one
    /// unit of work: a crash part-way leaves the file at its old version. Take a copy first if
    /// the old version must stay readable by older software.
    pub fn upgrade_file(path: &Path) -> Result<bool, GraphError> {
        let file = DatabaseFile::open_for_upgrade(path)?;
        if file.header.version == crate::storage::file::VERSION {
            return Ok(false);
        }
        let mut db = Self::with_file(file);
        for rid in db.all_live_node_rids()? {
            let mut node = db.topo.read_node(&mut db.file, rid)?;
            if node.record_id == 0 {
                node.record_id =
                    RecordIds::new(&mut db.file).assign(RecordKind::Node, rid, None)?;
                db.topo.write_node(&mut db.file, &node)?;
            }
        }
        for rid in db.all_live_edge_rids()? {
            let mut edge = db.topo.read_edge(&mut db.file, rid)?;
            if edge.record_id == 0 {
                edge.record_id =
                    RecordIds::new(&mut db.file).assign(RecordKind::Edge, rid, None)?;
                db.topo.write_edge(&mut db.file, &edge)?;
            }
        }
        db.file.header.version = crate::storage::file::VERSION;
        db.file.write_header()?;
        db.file.flush()?;
        Ok(true)
    }

    // ---- Internal raw helpers (use RecordId directly for intra-module code) ----

    fn get_node_properties_raw(
        &mut self,
        rid: RecordId,
    ) -> Result<HashMap<String, Value>, GraphError> {
        let node = self.topo.read_node(&mut self.file, rid)?;
        match node.property_ref {
            None => Ok(HashMap::new()),
            Some(pref) => PropertyStore::read(&mut self.file, pref),
        }
    }

    #[cfg(test)]
    fn get_edge_properties_raw(
        &mut self,
        rid: RecordId,
    ) -> Result<HashMap<String, Value>, GraphError> {
        let edge = self.topo.read_edge(&mut self.file, rid)?;
        match edge.property_ref {
            None => Ok(HashMap::new()),
            Some(pref) => PropertyStore::read(&mut self.file, pref),
        }
    }

    // ---- Node operations ----

    /// Inserts a node and returns its NodeRid.
    pub fn insert_node(
        &mut self,
        type_id: u16,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        self.op(|db| db.insert_node_inner(type_id, properties))
    }

    fn insert_node_inner(
        &mut self,
        type_id: u16,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        // Enforce @unique before writing anything, so a rejected insert leaves the DB unchanged.
        self.check_unique(type_id, &properties, None)?;

        let prop_ref = if properties.is_empty() {
            None
        } else {
            Some(PropertyStore::write(&mut self.file, &properties)?)
        };

        let rid = self.topo.alloc_node(&mut self.file, type_id)?;
        let record_id = self.bind_record_id(RecordKind::Node, rid)?;
        let mut node = self.topo.read_node(&mut self.file, rid)?;
        node.property_ref = prop_ref;
        node.record_id = record_id;
        self.topo.write_node(&mut self.file, &node)?;
        // Register the node under its primary type in the tier-1 label index. `rid` was just
        // allocated and delete_node unregisters a slot before freeing it, so it cannot be present.
        LabelIndex::new(&mut self.file).add_new(type_id, rid)?;
        // Maintain tier-2 property indexes declared on this (primary) type.
        self.maintain_property_index(type_id, rid, &properties, IndexOp::Add)?;
        Ok(NodeRid(rid))
    }

    /// Reads node properties. Values stored for fields the node's type no longer declares are
    /// not returned.
    pub fn get_node_properties(
        &mut self,
        rid: NodeRid,
    ) -> Result<HashMap<String, Value>, GraphError> {
        let rid = rid.0;
        let node = self.topo.read_node(&mut self.file, rid)?;
        let pref = match node.property_ref {
            None => return Ok(HashMap::new()),
            Some(pref) => pref,
        };
        let mut props = PropertyStore::read(&mut self.file, pref)?;
        if let Some(declared) = self.declared_fields()? {
            DeclaredFields::retain(declared.node.get(&node.node_type_id), &mut props);
        }
        Ok(props)
    }

    /// Updates node properties (overwrites existing values).
    pub fn update_node_properties(
        &mut self,
        rid: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        self.op(|db| db.update_node_properties_inner(rid, properties))
    }

    fn update_node_properties_inner(
        &mut self,
        rid: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        let rid = rid.0;
        if !self.node_exists_raw(rid) {
            return Err(GraphError::NodeNotFound(format!("{:?}", rid)));
        }
        let mut node = self.topo.read_node(&mut self.file, rid)?;
        self.note_existing(node.record_id)?;
        match load_schema(&mut self.file) {
            Ok(ast) => {
                let (node_assignments, edge_assignments) =
                    crate::schema::store::load_type_assignments(&mut self.file)?;
                let registry = crate::schema::registry::SchemaRegistry::from_assignments(
                    &node_assignments,
                    &edge_assignments,
                );
                if let Some(type_name) = registry.node_type_name(node.node_type_id) {
                    if let Some(node_def) = ast.definitions.iter().find_map(|d| {
                        if let crate::schema::ast::Definition::Node(n) = d {
                            if n.name == type_name {
                                return Some(n);
                            }
                        }
                        None
                    }) {
                        crate::schema::validate_value::validate_properties(
                            type_name,
                            &node_def.fields,
                            &properties,
                        )?;
                    }
                }
            }
            Err(GraphError::SchemaError(_)) => {}
            Err(e) => return Err(e),
        }
        // Read the node's *old* properties before overwriting, so the tier-2 index can drop the
        // stale value entries and add the new ones.
        let type_id = node.node_type_id;
        let old_props = self.get_node_properties_raw(rid)?;

        // Enforce @unique before writing, excluding this node (updating to its own value is fine).
        self.check_unique(type_id, &properties, Some(rid))?;

        // Capture the old property RID *before* the overwrite below drops it. `node` is mutated in
        // place, so after line `node.property_ref = new_pref` the old RID is unrecoverable — and
        // leaving it unfreed leaks the old value's pages on every update (O-4, A-2).
        let old_pref = node.property_ref;

        let new_pref = if properties.is_empty() {
            None
        } else {
            Some(PropertyStore::write(&mut self.file, &properties)?)
        };
        node.property_ref = new_pref;
        self.topo.write_node(&mut self.file, &node)?;

        // Keep the property index consistent: remove old value entries, add new ones.
        self.maintain_property_index(type_id, rid, &old_props, IndexOp::Remove)?;
        self.maintain_property_index(type_id, rid, &properties, IndexOp::Add)?;

        // Reclaim the old property's space now that the new value is written and the index no
        // longer needs the old bytes (it used the decoded `old_props`, not the RID).
        if let Some(old) = old_pref {
            PropertyStore::free(&mut self.file, old)?;
        }
        self.touch_record(node.record_id)
    }

    /// Deletes a node and cascade-deletes all associated edges.
    pub fn delete_node(&mut self, rid: NodeRid) -> Result<(), GraphError> {
        self.op(|db| db.delete_node_inner(rid))
    }

    fn delete_node_inner(&mut self, rid: NodeRid) -> Result<(), GraphError> {
        let rid = rid.0;
        if !self.node_exists_raw(rid) {
            return Err(GraphError::NodeNotFound(format!("{:?}", rid)));
        }

        let out_edges: Vec<RecordId> = self
            .topo
            .collect_out_edges(&mut self.file, rid)?
            .iter()
            .map(|e| e.id)
            .collect();
        let in_edges: Vec<RecordId> = self
            .topo
            .collect_in_edges(&mut self.file, rid)?
            .iter()
            .map(|e| e.id)
            .collect();
        // Deduplicate the cascade: a self-loop edge (from == to) appears in *both* out_edges and
        // in_edges, so without this it would be visited twice — and since A-2, the second visit
        // reads the now-freed edge's stale property_ref (topology read_slot doesn't consult the
        // used-bitmap) and double-frees its property (chain → StorageCorrupted, slotted → a
        // free-list cycle). Visit each edge exactly once (M-1, review-2026-07-12d).
        let mut seen = std::collections::HashSet::new();
        for eid in out_edges.into_iter().chain(in_edges) {
            if !seen.insert(eid) {
                continue;
            }
            // Reclaim each cascaded edge's property before freeing the edge itself (A-2); the
            // topology delete_edge only frees the edge's slot, not its property pages.
            if let Ok(edge) = self.topo.read_edge(&mut self.file, eid) {
                self.note_existing(edge.record_id)?;
                if let Some(pref) = edge.property_ref {
                    PropertyStore::free(&mut self.file, pref)?;
                }
                if let Some(lref) = edge.label_ref {
                    PropertyStore::free(&mut self.file, lref)?;
                }
                self.mark_record_deleted(edge.record_id)?;
            }
            self.topo.delete_edge(&mut self.file, eid)?;
        }
        // Read the node record once: it yields both the primary type (for the index removal) and
        // the property RID (for the space reclaim below) — no extra read path (O-1).
        let node = self.topo.read_node(&mut self.file, rid)?;
        self.note_existing(node.record_id)?;
        let primary_type = node.node_type_id;
        let node_pref = node.property_ref;
        let node_lref = node.label_ref;
        // Remove the node's tier-2 property index entries (primary type's indexed fields).
        let props = self.get_node_properties_raw(rid)?;
        self.maintain_property_index(primary_type, rid, &props, IndexOp::Remove)?;
        // Remove the node from every label set it was registered under (primary + additional).
        let type_ids = self.get_node_type_ids(NodeRid(rid))?;
        {
            let mut index = LabelIndex::new(&mut self.file);
            for id in type_ids {
                index.remove(id, rid)?;
            }
        }
        // Reclaim the node's own property space after the index no longer needs the bytes (A-2).
        if let Some(pref) = node_pref {
            PropertyStore::free(&mut self.file, pref)?;
        }
        // Same for the additional-label list, which the index removal above has already read.
        if let Some(lref) = node_lref {
            PropertyStore::free(&mut self.file, lref)?;
        }
        self.mark_record_deleted(node.record_id)?;
        self.topo.free_node(&mut self.file, rid)
    }

    // ---- Edge operations ----

    /// Inserts an edge and returns its EdgeRid.
    pub fn insert_edge(
        &mut self,
        type_id: u16,
        from: NodeRid,
        to: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        self.op(|db| db.insert_edge_inner(type_id, from, to, properties))
    }

    fn insert_edge_inner(
        &mut self,
        type_id: u16,
        from: NodeRid,
        to: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        let from = from.0;
        let to = to.0;
        // Validate endpoints before writing: an unchecked freed/invalid NodeRid would later have
        // its adjacency list rewritten, silently corrupting an unrelated live node.
        if !self.node_exists_raw(from) {
            return Err(GraphError::NodeNotFound(format!("edge from {from:?}")));
        }
        if !self.node_exists_raw(to) {
            return Err(GraphError::NodeNotFound(format!("edge to {to:?}")));
        }
        let prop_ref = if properties.is_empty() {
            None
        } else {
            Some(PropertyStore::write(&mut self.file, &properties)?)
        };

        let eid = self.topo.alloc_edge(&mut self.file, type_id, from, to)?;
        let record_id = self.bind_record_id(RecordKind::Edge, eid)?;
        let mut edge = self.topo.read_edge(&mut self.file, eid)?;
        edge.property_ref = prop_ref;
        edge.record_id = record_id;
        self.topo.write_edge(&mut self.file, &edge)?;
        self.topo.append_out_edge(&mut self.file, from, eid)?;
        self.topo.append_in_edge(&mut self.file, to, eid)?;
        Ok(EdgeRid(eid))
    }

    /// Reads edge properties. Values stored for props the edge's type no longer declares are
    /// not returned.
    pub fn get_edge_properties(
        &mut self,
        rid: EdgeRid,
    ) -> Result<HashMap<String, Value>, GraphError> {
        let rid = rid.0;
        let edge = self.topo.read_edge(&mut self.file, rid)?;
        let pref = match edge.property_ref {
            None => return Ok(HashMap::new()),
            Some(pref) => pref,
        };
        let mut props = PropertyStore::read(&mut self.file, pref)?;
        if let Some(declared) = self.declared_fields()? {
            DeclaredFields::retain(declared.edge.get(&edge.edge_type_id), &mut props);
        }
        Ok(props)
    }

    /// Updates edge properties (overwrites existing values).
    pub fn update_edge_properties(
        &mut self,
        rid: EdgeRid,
        properties: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        self.op(|db| db.update_edge_properties_inner(rid, properties))
    }

    fn update_edge_properties_inner(
        &mut self,
        rid: EdgeRid,
        properties: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        let rid = rid.0;
        if !self.edge_exists_raw(rid) {
            return Err(GraphError::EdgeNotFound(format!("{:?}", rid)));
        }
        let edge = self.topo.read_edge(&mut self.file, rid)?;
        self.note_existing(edge.record_id)?;
        match load_schema(&mut self.file) {
            Ok(ast) => {
                let (node_assignments, edge_assignments) =
                    crate::schema::store::load_type_assignments(&mut self.file)?;
                let registry = crate::schema::registry::SchemaRegistry::from_assignments(
                    &node_assignments,
                    &edge_assignments,
                );
                if let Some(type_name) = registry.edge_type_name(edge.edge_type_id) {
                    if let Some(edge_def) = ast.definitions.iter().find_map(|d| {
                        if let crate::schema::ast::Definition::Edge(e) = d {
                            if e.name == type_name {
                                return Some(e);
                            }
                        }
                        None
                    }) {
                        crate::schema::validate_value::validate_properties(
                            type_name,
                            &edge_def.props,
                            &properties,
                        )?;
                    }
                }
            }
            Err(GraphError::SchemaError(_)) => {}
            Err(e) => return Err(e),
        }
        let new_pref = if properties.is_empty() {
            None
        } else {
            Some(PropertyStore::write(&mut self.file, &properties)?)
        };
        let mut edge = self.topo.read_edge(&mut self.file, rid)?;
        // Capture the old RID before overwriting so its space can be reclaimed, not leaked (O-4).
        let old_pref = edge.property_ref;
        edge.property_ref = new_pref;
        self.topo.write_edge(&mut self.file, &edge)?;
        if let Some(old) = old_pref {
            PropertyStore::free(&mut self.file, old)?;
        }
        self.touch_record(edge.record_id)
    }

    /// Deletes an edge.
    pub fn delete_edge(&mut self, rid: EdgeRid) -> Result<(), GraphError> {
        self.op(|db| db.delete_edge_inner(rid))
    }

    fn delete_edge_inner(&mut self, rid: EdgeRid) -> Result<(), GraphError> {
        let rid = rid.0;
        if !self.edge_exists_raw(rid) {
            return Err(GraphError::EdgeNotFound(format!("{:?}", rid)));
        }
        // Reclaim the edge's property and label-list space before freeing the topology slot
        // (A-2, O-1).
        let edge = self.topo.read_edge(&mut self.file, rid)?;
        self.note_existing(edge.record_id)?;
        if let Some(pref) = edge.property_ref {
            PropertyStore::free(&mut self.file, pref)?;
        }
        if let Some(lref) = edge.label_ref {
            PropertyStore::free(&mut self.file, lref)?;
        }
        self.mark_record_deleted(edge.record_id)?;
        self.topo.delete_edge(&mut self.file, rid)
    }

    // ---- List operations ----

    /// Returns all node NodeRids and their properties. Filters by type_name when provided.
    /// When type_name is given, filters live nodes by type via a topology scan.
    pub fn list_nodes(&mut self, type_name: Option<&str>) -> Result<NodeList, GraphError> {
        if let Some(name) = type_name {
            let registry = self.load_schema_registry().ok();
            let type_id = registry.as_ref().and_then(|r| r.node_type_id(name));
            if let Some(tid) = type_id {
                let rids = index::rids_of_type(&self.topo, &mut self.file, tid)?;
                let mut result = Vec::new();
                for rid in rids {
                    let props = self.get_node_properties(NodeRid(rid))?;
                    result.push((NodeRid(rid), props));
                }
                return Ok(result);
            }
        }

        // No type_name, or schema not applied — full scan
        let mut result = Vec::new();
        for rid in self.topo.live_node_rids(&mut self.file)? {
            let props = self.get_node_properties(NodeRid(rid))?;
            result.push((NodeRid(rid), props));
        }
        Ok(result)
    }

    /// Returns all edge EdgeRids and their properties. Filters by type_name when provided.
    pub fn list_edges(&mut self, type_name: Option<&str>) -> Result<EdgeList, GraphError> {
        let registry = self.load_schema_registry().ok();
        let type_id_filter: Option<u16> =
            type_name.and_then(|name| registry.as_ref().and_then(|r| r.edge_type_id(name)));

        // If type_name is given but the type_id cannot be resolved, return an empty list
        if type_name.is_some() && type_id_filter.is_none() {
            return Ok(Vec::new());
        }

        let mut result = Vec::new();
        for rid in self.topo.live_edge_rids(&mut self.file)? {
            let edge = self.topo.read_edge(&mut self.file, rid)?;
            if let Some(filter_id) = type_id_filter {
                if edge.edge_type_id != filter_id {
                    continue;
                }
            }
            let props = self.get_edge_properties(EdgeRid(rid))?;
            result.push((EdgeRid(rid), edge.edge_type_id, props));
        }
        Ok(result)
    }

    // ---- Schema integration ----

    /// Parses and validates the schema text, then saves it to the database.
    ///
    /// When the field set of an existing type changes, values stored for fields that are not
    /// declared both before and after the change are dropped from that type's records. This
    /// removes the data of a deleted field, and keeps a stale value from resurfacing under a
    /// field that is later re-added with the same name. On error the database is left unchanged.
    pub fn apply_schema(&mut self, schema_text: &str) -> Result<(), GraphError> {
        self.op(|db| db.apply_schema_inner(schema_text))
    }

    fn apply_schema_inner(&mut self, schema_text: &str) -> Result<(), GraphError> {
        let ast = crate::schema::parser::parse(schema_text)?;
        crate::schema::validator::validate(&ast)?;

        let (old_text, (node_purges, edge_purges)) = match load_schema(&mut self.file) {
            Ok(old) => (
                Some(crate::schema::unparse::unparse(&old)),
                self.plan_field_purges(&old, &ast)?,
            ),
            Err(GraphError::SchemaError(_)) => (None, (Vec::new(), Vec::new())),
            Err(e) => return Err(e),
        };
        let new_text = crate::schema::unparse::unparse(&ast);
        if node_purges.is_empty() && edge_purges.is_empty() {
            crate::schema::store::save_schema(&mut self.file, &ast)?;
            return self.log_schema_changed(old_text.as_deref(), &new_text);
        }

        let snapshot = self.take_snapshot();
        let result = self.save_schema_and_purge(
            &ast,
            &node_purges,
            &edge_purges,
            old_text.as_deref(),
            &new_text,
        );
        if result.is_err() {
            self.restore_snapshot(snapshot);
        }
        result
    }

    fn save_schema_and_purge(
        &mut self,
        ast: &crate::schema::ast::SchemaAst,
        node_purges: &[FieldPurge],
        edge_purges: &[FieldPurge],
        old_text: Option<&str>,
        new_text: &str,
    ) -> Result<(), GraphError> {
        crate::schema::store::save_schema(&mut self.file, ast)?;
        self.log_schema_changed(old_text, new_text)?;
        for purge in node_purges {
            self.purge_node_fields(purge)?;
        }
        if !edge_purges.is_empty() {
            self.purge_edge_fields(edge_purges)?;
        }
        Ok(())
    }

    /// Lists the types present in both `old` and `new` whose field names differ, as
    /// `(node purges, edge purges)`.
    fn plan_field_purges(
        &mut self,
        old: &crate::schema::ast::SchemaAst,
        new: &crate::schema::ast::SchemaAst,
    ) -> Result<(Vec<FieldPurge>, Vec<FieldPurge>), GraphError> {
        use crate::schema::ast::{Definition, FieldDef};

        fn fields_of<'a>(
            ast: &'a crate::schema::ast::SchemaAst,
            name: &str,
            node: bool,
        ) -> Option<&'a [FieldDef]> {
            ast.definitions.iter().find_map(|d| match d {
                Definition::Node(n) if node && n.name == name => Some(n.fields.as_slice()),
                Definition::Edge(e) if !node && e.name == name => Some(e.props.as_slice()),
                _ => None,
            })
        }

        let registry = self.load_schema_registry()?;
        let mut node_purges = Vec::new();
        let mut edge_purges = Vec::new();
        for def in &old.definitions {
            let (name, old_fields, is_node) = match def {
                Definition::Node(n) => (n.name.as_str(), n.fields.as_slice(), true),
                Definition::Edge(e) => (e.name.as_str(), e.props.as_slice(), false),
            };
            let Some(new_fields) = fields_of(new, name, is_node) else {
                continue;
            };
            let old_names: HashSet<&str> = old_fields.iter().map(|f| f.name.as_str()).collect();
            let new_names: HashSet<&str> = new_fields.iter().map(|f| f.name.as_str()).collect();
            if old_names == new_names {
                continue;
            }
            let type_id = if is_node {
                registry.node_type_id(name)
            } else {
                registry.edge_type_id(name)
            };
            let Some(type_id) = type_id else {
                continue;
            };
            let purge = FieldPurge {
                type_id,
                keep: old_names
                    .intersection(&new_names)
                    .map(|n| n.to_string())
                    .collect(),
                dropped: old_names
                    .difference(&new_names)
                    .map(|n| n.to_string())
                    .collect(),
                dropped_indexed: old_fields
                    .iter()
                    .filter(|f| (f.indexed || f.unique) && !new_names.contains(f.name.as_str()))
                    .map(|f| PropertyPath::Flat(f.name.clone()))
                    .collect(),
            };
            if is_node {
                node_purges.push(purge);
            } else {
                edge_purges.push(purge);
            }
        }
        Ok((node_purges, edge_purges))
    }

    /// Rewrites every node whose primary type is `purge.type_id` and that carries a key outside
    /// `purge.keep`.
    fn purge_node_fields(&mut self, purge: &FieldPurge) -> Result<(), GraphError> {
        for rid in index::rids_of_type(&self.topo, &mut self.file, purge.type_id)? {
            let mut node = self.topo.read_node(&mut self.file, rid)?;
            // The label set also lists nodes carrying this type as an additional label; their
            // properties belong to another type's definition.
            if node.node_type_id != purge.type_id {
                continue;
            }
            let Some(old_pref) = node.property_ref else {
                continue;
            };
            let mut props = PropertyStore::read(&mut self.file, old_pref)?;
            if props.keys().all(|key| purge.keep.contains(key)) {
                continue;
            }
            self.log_dropped_values(node.record_id, &props, purge)?;
            self.remove_index_entries(purge.type_id, rid, &props, &purge.dropped_indexed)?;
            props.retain(|key, _| purge.keep.contains(key));
            node.property_ref = if props.is_empty() {
                None
            } else {
                Some(PropertyStore::write(&mut self.file, &props)?)
            };
            self.topo.write_node(&mut self.file, &node)?;
            PropertyStore::free(&mut self.file, old_pref)?;
        }
        Ok(())
    }

    /// Edge counterpart of `purge_node_fields`. Edges have no per-type set, so all purges share
    /// one scan.
    fn purge_edge_fields(&mut self, purges: &[FieldPurge]) -> Result<(), GraphError> {
        for rid in self.topo.live_edge_rids(&mut self.file)? {
            let mut edge = self.topo.read_edge(&mut self.file, rid)?;
            let Some(purge) = purges.iter().find(|p| p.type_id == edge.edge_type_id) else {
                continue;
            };
            let Some(old_pref) = edge.property_ref else {
                continue;
            };
            let mut props = PropertyStore::read(&mut self.file, old_pref)?;
            if props.keys().all(|key| purge.keep.contains(key)) {
                continue;
            }
            self.log_dropped_values(edge.record_id, &props, purge)?;
            props.retain(|key, _| purge.keep.contains(key));
            edge.property_ref = if props.is_empty() {
                None
            } else {
                Some(PropertyStore::write(&mut self.file, &props)?)
            };
            self.topo.write_edge(&mut self.file, &edge)?;
            PropertyStore::free(&mut self.file, old_pref)?;
        }
        Ok(())
    }

    /// Records the values a schema change drops from one record. Leftovers of fields removed
    /// earlier are not declared before the change either, so they are not recorded.
    fn log_dropped_values(
        &mut self,
        record_id: u64,
        props: &HashMap<String, Value>,
        purge: &FieldPurge,
    ) -> Result<(), GraphError> {
        let mut dropped: Vec<(&String, &Value)> = props
            .iter()
            .filter(|(key, _)| purge.dropped.contains(*key))
            .collect();
        dropped.sort_by(|a, b| a.0.cmp(b.0));
        for (key, value) in dropped {
            self.log_change(
                record_id,
                history::property_changed(record_id, key, Some(value), None),
            )?;
        }
        Ok(())
    }

    /// Removes the tier-2 index entries of `rid` for `paths`, resolved against `props`.
    fn remove_index_entries(
        &mut self,
        type_id: u16,
        rid: RecordId,
        props: &HashMap<String, Value>,
        paths: &[PropertyPath],
    ) -> Result<(), GraphError> {
        let mut index = PropertyIndex::new(&mut self.file);
        for path in paths {
            let value = match path.resolve(props) {
                Some(v) if is_indexable_value(v) => v,
                _ => continue,
            };
            let value_bytes = encode_value(value)?;
            index.remove(
                IndexKey::new(type_id, &path.display_name(), &value_bytes),
                rid,
            )?;
        }
        Ok(())
    }

    /// Returns the declared field names per type, or `None` when no schema is stored.
    fn declared_fields(&mut self) -> Result<Option<Arc<DeclaredFields>>, GraphError> {
        let schema_version = self.file.header.schema_version;
        let schema_root = self.file.header.schema_root;
        if schema_root == 0 {
            return Ok(None);
        }
        if let Some(cache) = &self.declared_fields {
            if cache.schema_version == schema_version && cache.schema_root == schema_root {
                return Ok(Some(Arc::clone(&cache.fields)));
            }
        }
        let ast = match load_schema(&mut self.file) {
            Ok(ast) => ast,
            Err(GraphError::SchemaError(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let registry = self.load_schema_registry()?;
        let mut fields = DeclaredFields::default();
        for def in &ast.definitions {
            match def {
                crate::schema::ast::Definition::Node(n) => {
                    if let Some(id) = registry.node_type_id(&n.name) {
                        let names = n.fields.iter().map(|f| f.name.clone()).collect();
                        fields.node.insert(id, names);
                    }
                }
                crate::schema::ast::Definition::Edge(e) => {
                    if let Some(id) = registry.edge_type_id(&e.name) {
                        let names = e.props.iter().map(|f| f.name.clone()).collect();
                        fields.edge.insert(id, names);
                    }
                }
            }
        }
        let fields = Arc::new(fields);
        self.declared_fields = Some(DeclaredFieldsCache {
            schema_version,
            schema_root,
            fields: Arc::clone(&fields),
        });
        Ok(Some(fields))
    }

    // ---- Field rename / type change ----

    /// Renames a field of a node type and moves the stored values of that type's nodes to the
    /// new name, together with their index entries. On error the database is left unchanged.
    pub fn rename_node_field(
        &mut self,
        type_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.rename_node_field_inner(type_name, old_name, new_name))
    }

    fn rename_node_field_inner(
        &mut self,
        type_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GraphError> {
        self.rename_field(RecordKind::Node, type_name, old_name, new_name)
    }

    /// Renames a prop of an edge type and moves the stored values of that type's edges to the
    /// new name. On error the database is left unchanged.
    pub fn rename_edge_field(
        &mut self,
        type_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.rename_edge_field_inner(type_name, old_name, new_name))
    }

    fn rename_edge_field_inner(
        &mut self,
        type_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GraphError> {
        self.rename_field(RecordKind::Edge, type_name, old_name, new_name)
    }

    /// Changes the type of a node type's field, converting the stored values of that type's
    /// nodes (see `schema::convert` for the rules). `new_type` is one of `String`, `Int`,
    /// `Float`, `Boolean`, `DateTime`. `null` and absent values are left as they are.
    ///
    /// With `OnConversionFailure::Reject`, a single unconvertible value leaves the database
    /// unchanged and the result lists the offending records. A converted value that breaks a
    /// `@unique` constraint fails the whole operation with `UniqueViolation`.
    pub fn change_node_field_type(
        &mut self,
        type_name: &str,
        field_name: &str,
        new_type: &str,
        on_failure: OnConversionFailure,
    ) -> Result<FieldTypeChange, GraphError> {
        self.op(|db| db.change_node_field_type_inner(type_name, field_name, new_type, on_failure))
    }

    fn change_node_field_type_inner(
        &mut self,
        type_name: &str,
        field_name: &str,
        new_type: &str,
        on_failure: OnConversionFailure,
    ) -> Result<FieldTypeChange, GraphError> {
        self.change_field_type(
            RecordKind::Node,
            type_name,
            field_name,
            new_type,
            on_failure,
        )
    }

    /// Edge counterpart of `change_node_field_type`.
    pub fn change_edge_field_type(
        &mut self,
        type_name: &str,
        field_name: &str,
        new_type: &str,
        on_failure: OnConversionFailure,
    ) -> Result<FieldTypeChange, GraphError> {
        self.op(|db| db.change_edge_field_type_inner(type_name, field_name, new_type, on_failure))
    }

    fn change_edge_field_type_inner(
        &mut self,
        type_name: &str,
        field_name: &str,
        new_type: &str,
        on_failure: OnConversionFailure,
    ) -> Result<FieldTypeChange, GraphError> {
        self.change_field_type(
            RecordKind::Edge,
            type_name,
            field_name,
            new_type,
            on_failure,
        )
    }

    fn rename_field(
        &mut self,
        kind: RecordKind,
        type_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), GraphError> {
        let mut ast = load_schema(&mut self.file)?;
        let type_id = self.schema_type_id(kind, type_name)?;
        let fields = schema_fields_mut(&mut ast, kind, type_name)?;
        let position = field_position(fields, kind, type_name, old_name)?;
        if old_name == new_name {
            return Ok(());
        }
        if fields.iter().any(|f| f.name == new_name) {
            return Err(GraphError::SchemaError(format!(
                "{} '{type_name}' already has a field '{new_name}'",
                kind.label()
            )));
        }
        let indexed = fields[position].indexed || fields[position].unique;
        fields[position].name = new_name.to_string();
        crate::schema::validator::validate(&ast)?;
        // `get_schema_text` must keep producing text that `apply_schema` accepts.
        let reparsed = crate::schema::parser::parse(&crate::schema::unparse::unparse(&ast))?;
        if reparsed != ast {
            return Err(GraphError::SchemaError(format!(
                "invalid field name '{new_name}'"
            )));
        }

        let snapshot = self.take_snapshot();
        let result = self
            .log_field_renamed(kind, type_name, old_name, new_name)
            .and_then(|()| {
                self.rename_field_records(&ast, kind, type_id, old_name, new_name, indexed)
            });
        if result.is_err() {
            self.restore_snapshot(snapshot);
        }
        result
    }

    fn rename_field_records(
        &mut self,
        ast: &crate::schema::ast::SchemaAst,
        kind: RecordKind,
        type_id: u16,
        old_name: &str,
        new_name: &str,
        indexed: bool,
    ) -> Result<(), GraphError> {
        crate::schema::store::save_schema_unchecked(&mut self.file, ast)?;
        for rid in self.rids_of_kind(kind, type_id)? {
            let Some(mut props) = self.raw_props_of_type(kind, type_id, rid)? else {
                continue;
            };
            // A value under the new name can only be a leftover of a field removed earlier.
            let leftover = props.remove(new_name);
            let value = props.remove(old_name);
            if leftover.is_none() && value.is_none() {
                continue;
            }
            if let Some(value) = value {
                if indexed && kind == RecordKind::Node && is_indexable_value(&value) {
                    let bytes = encode_value(&value)?;
                    let mut index = PropertyIndex::new(&mut self.file);
                    index.remove(IndexKey::new(type_id, old_name, &bytes), rid)?;
                    index.add(IndexKey::new(type_id, new_name, &bytes), rid)?;
                }
                props.insert(new_name.to_string(), value);
            }
            self.replace_raw_props(kind, rid, &props)?;
        }
        Ok(())
    }

    fn change_field_type(
        &mut self,
        kind: RecordKind,
        type_name: &str,
        field_name: &str,
        new_type: &str,
        on_failure: OnConversionFailure,
    ) -> Result<FieldTypeChange, GraphError> {
        use crate::schema::convert::{conversion_supported, convert_value, scalar_type_from_name};

        let to = scalar_type_from_name(new_type).ok_or_else(|| {
            GraphError::SchemaError(format!(
                "cannot change a field to type '{new_type}': expected String, Int, Float, Boolean or DateTime"
            ))
        })?;
        let mut ast = load_schema(&mut self.file)?;
        let type_id = self.schema_type_id(kind, type_name)?;
        let fields = schema_fields_mut(&mut ast, kind, type_name)?;
        let position = field_position(fields, kind, type_name, field_name)?;
        let field = &mut fields[position];
        let mut outcome = FieldTypeChange {
            applied: true,
            converted: 0,
            failed: 0,
            failed_records: Vec::new(),
        };
        if field.type_expr == to {
            return Ok(outcome);
        }
        if !conversion_supported(&field.type_expr, &to) {
            return Err(GraphError::SchemaError(format!(
                "{} '{type_name}' field '{field_name}': changing the type to {new_type} is not supported",
                kind.label()
            )));
        }
        // Only nodes have property indexes and unique constraints.
        let indexed = kind == RecordKind::Node && (field.indexed || field.unique);
        let unique = kind == RecordKind::Node && field.unique;
        let from_text = crate::schema::unparse::unparse_type_expr(&field.type_expr);
        field.type_expr = to.clone();

        // Find the unconvertible values before writing anything, so a rejected change costs no
        // rollback and reports every offending record.
        let rids = self.rids_of_kind(kind, type_id)?;
        for &rid in &rids {
            let Some(props) = self.raw_props_of_type(kind, type_id, rid)? else {
                continue;
            };
            match props.get(field_name) {
                None | Some(Value::Null) => {}
                Some(value) => {
                    if convert_value(value, &to).is_none() {
                        outcome.failed += 1;
                        if outcome.failed_records.len() < MAX_REPORTED_FAILURES {
                            outcome.failed_records.push(rid);
                        }
                    }
                }
            }
        }
        if outcome.failed > 0 && on_failure == OnConversionFailure::Reject {
            outcome.applied = false;
            return Ok(outcome);
        }

        let snapshot = self.take_snapshot();
        let to_text = crate::schema::unparse::unparse_type_expr(&to);
        let result = self
            .log_field_type_changed(kind, type_name, field_name, &from_text, &to_text)
            .and_then(|()| {
                self.convert_field_records(
                    &ast, kind, type_id, &rids, field_name, &to, indexed, unique,
                )
            });
        match result {
            Ok(converted) => {
                outcome.converted = converted;
                Ok(outcome)
            }
            Err(e) => {
                self.restore_snapshot(snapshot);
                Err(e)
            }
        }
    }

    /// Saves `ast` and rewrites `field_name` of every record in `rids` to type `to`, setting
    /// unconvertible values to `null`. Returns the number of converted values.
    #[allow(clippy::too_many_arguments)]
    fn convert_field_records(
        &mut self,
        ast: &crate::schema::ast::SchemaAst,
        kind: RecordKind,
        type_id: u16,
        rids: &[RecordId],
        field_name: &str,
        to: &crate::schema::ast::TypeExpr,
        indexed: bool,
        unique: bool,
    ) -> Result<u64, GraphError> {
        crate::schema::store::save_schema_unchecked(&mut self.file, ast)?;
        let mut converted = 0u64;
        for &rid in rids {
            let Some(mut props) = self.raw_props_of_type(kind, type_id, rid)? else {
                continue;
            };
            let old_value = match props.get(field_name) {
                None | Some(Value::Null) => continue,
                Some(value) => value.clone(),
            };
            let new_value = crate::schema::convert::convert_value(&old_value, to);
            if new_value.is_some() {
                converted += 1;
            }
            let new_value = new_value.unwrap_or(Value::Null);
            if new_value == old_value {
                continue;
            }
            if indexed {
                if is_indexable_value(&old_value) {
                    let bytes = encode_value(&old_value)?;
                    PropertyIndex::new(&mut self.file)
                        .remove(IndexKey::new(type_id, field_name, &bytes), rid)?;
                }
                if is_indexable_value(&new_value) {
                    let bytes = encode_value(&new_value)?;
                    let key = IndexKey::new(type_id, field_name, &bytes);
                    if unique {
                        // Records not converted yet hold a value of another JSON kind, so only
                        // already converted (or already conforming) records can match here.
                        let candidates = PropertyIndex::new(&mut self.file).candidates(key)?;
                        for other in candidates {
                            if other == rid {
                                continue;
                            }
                            let other_props = self.get_node_properties_raw(other)?;
                            if other_props.get(field_name) == Some(&new_value) {
                                return Err(GraphError::UniqueViolation {
                                    field: field_name.to_string(),
                                    value: new_value.to_string(),
                                });
                            }
                        }
                    }
                    PropertyIndex::new(&mut self.file).add(key, rid)?;
                }
            }
            let record_id = self.record_id_of(kind, rid)?;
            self.log_change(
                record_id,
                history::property_changed(
                    record_id,
                    field_name,
                    Some(&old_value),
                    Some(&new_value),
                ),
            )?;
            props.insert(field_name.to_string(), new_value);
            self.replace_raw_props(kind, rid, &props)?;
        }
        Ok(converted)
    }

    fn record_id_of(&mut self, kind: RecordKind, rid: RecordId) -> Result<u64, GraphError> {
        Ok(match kind {
            RecordKind::Node => self.topo.read_node(&mut self.file, rid)?.record_id,
            RecordKind::Edge => self.topo.read_edge(&mut self.file, rid)?.record_id,
        })
    }

    fn schema_type_id(&mut self, kind: RecordKind, type_name: &str) -> Result<u16, GraphError> {
        let registry = self.load_schema_registry()?;
        match kind {
            RecordKind::Node => registry.node_type_id(type_name),
            RecordKind::Edge => registry.edge_type_id(type_name),
        }
        .ok_or_else(|| {
            GraphError::SchemaError(format!("unknown {} type: {type_name}", kind.label()))
        })
    }

    /// Candidate records of a type; `raw_props_of_type` filters out the ones that do not
    /// belong to it.
    fn rids_of_kind(
        &mut self,
        kind: RecordKind,
        type_id: u16,
    ) -> Result<Vec<RecordId>, GraphError> {
        match kind {
            RecordKind::Node => index::rids_of_type(&self.topo, &mut self.file, type_id),
            RecordKind::Edge => self.topo.live_edge_rids(&mut self.file),
        }
    }

    /// Stored properties of `rid` when its (primary) type is `type_id` and it has any; `None`
    /// otherwise. Unlike the public getters, leftover values of removed fields are included.
    fn raw_props_of_type(
        &mut self,
        kind: RecordKind,
        type_id: u16,
        rid: RecordId,
    ) -> Result<Option<HashMap<String, Value>>, GraphError> {
        let (record_type, pref) = match kind {
            RecordKind::Node => {
                let node = self.topo.read_node(&mut self.file, rid)?;
                (node.node_type_id, node.property_ref)
            }
            RecordKind::Edge => {
                let edge = self.topo.read_edge(&mut self.file, rid)?;
                (edge.edge_type_id, edge.property_ref)
            }
        };
        match pref {
            Some(pref) if record_type == type_id => {
                Ok(Some(PropertyStore::read(&mut self.file, pref)?))
            }
            _ => Ok(None),
        }
    }

    /// Replaces the stored properties of `rid` and reclaims the old value's space. Index
    /// maintenance is the caller's.
    fn replace_raw_props(
        &mut self,
        kind: RecordKind,
        rid: RecordId,
        props: &HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        let new_pref = if props.is_empty() {
            None
        } else {
            Some(PropertyStore::write(&mut self.file, props)?)
        };
        let old_pref = match kind {
            RecordKind::Node => {
                let mut node = self.topo.read_node(&mut self.file, rid)?;
                let old = node.property_ref;
                node.property_ref = new_pref;
                self.topo.write_node(&mut self.file, &node)?;
                old
            }
            RecordKind::Edge => {
                let mut edge = self.topo.read_edge(&mut self.file, rid)?;
                let old = edge.property_ref;
                edge.property_ref = new_pref;
                self.topo.write_edge(&mut self.file, &edge)?;
                old
            }
        };
        if let Some(old) = old_pref {
            PropertyStore::free(&mut self.file, old)?;
        }
        Ok(())
    }

    /// Returns a SchemaRegistry built from the schema stored in the database.
    /// type_ids come from the persisted assignments, not from definition order,
    /// so they stay stable when types are added or removed.
    pub fn load_schema_registry(&mut self) -> Result<SchemaRegistry, GraphError> {
        let (nodes, edges) = crate::schema::store::load_type_assignments(&mut self.file)?;
        Ok(SchemaRegistry::from_assignments(&nodes, &edges))
    }

    /// Returns the indexed paths of node type `type_id` as `(PropertyPath, unique)` pairs. A field
    /// is index-maintained if it is `@index` **or** `@unique` (a unique field is also indexed, so
    /// its value is queryable); `unique` marks the ones the constraint is enforced on. Empty when
    /// there is no schema or no annotated field.
    fn indexed_paths_for_type(&mut self, type_id: u16) -> Vec<(PropertyPath, bool)> {
        let ast = match load_schema(&mut self.file) {
            Ok(ast) => ast,
            Err(_) => return Vec::new(),
        };
        let type_name = match self.load_schema_registry() {
            Ok(reg) => match reg.node_type_name(type_id) {
                Some(name) => name.to_string(),
                None => return Vec::new(),
            },
            Err(_) => return Vec::new(),
        };
        ast.definitions
            .iter()
            .find_map(|d| match d {
                crate::schema::ast::Definition::Node(n) if n.name == type_name => Some(n),
                _ => None,
            })
            .map(|n| {
                n.fields
                    .iter()
                    .filter(|f| f.indexed || f.unique)
                    .map(|f| (PropertyPath::Flat(f.name.clone()), f.unique))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Applies `op` (add/remove) to the tier-2 property index for every indexed path of `type_id`
    /// that resolves to a scalar in `props`. Non-scalar / missing values are skipped (partial
    /// index). Shared by insert / update / delete so no write path bypasses the index.
    fn maintain_property_index(
        &mut self,
        type_id: u16,
        rid: RecordId,
        props: &HashMap<String, Value>,
        op: IndexOp,
    ) -> Result<(), GraphError> {
        let paths = self.indexed_paths_for_type(type_id);
        if paths.is_empty() {
            return Ok(());
        }
        let mut index = PropertyIndex::new(&mut self.file);
        for (path, _unique) in paths {
            let value = match path.resolve(props) {
                Some(v) if is_indexable_value(v) => v,
                _ => continue, // missing or non-scalar → excluded (partial index)
            };
            let value_bytes = encode_value(value)?;
            let key = IndexKey::new(type_id, &path.display_name(), &value_bytes);
            match op {
                IndexOp::Add => index.add(key, rid)?,
                IndexOp::Remove => index.remove(key, rid)?,
            }
        }
        Ok(())
    }

    /// Enforces `@unique` constraints for `type_id` against `props` **before** the value is
    /// persisted. For each unique `(type, path)` whose value is a scalar, if a *different* live
    /// node already holds that value, returns `UniqueViolation`. `exclude` is the node being
    /// updated (its own current entry must not count as a conflict); `None` for a fresh insert.
    /// Missing / non-scalar values are unconstrained (partial semantics, like the index).
    fn check_unique(
        &mut self,
        type_id: u16,
        props: &HashMap<String, Value>,
        exclude: Option<RecordId>,
    ) -> Result<(), GraphError> {
        let unique_paths: Vec<PropertyPath> = self
            .indexed_paths_for_type(type_id)
            .into_iter()
            .filter_map(|(p, unique)| unique.then_some(p))
            .collect();
        for path in unique_paths {
            let value = match path.resolve(props) {
                Some(v) if is_indexable_value(v) => v.clone(),
                _ => continue,
            };
            // The index-backed find already confirms candidates against real values.
            let existing = self.find_all_nodes(type_id, &path, &value)?;
            if existing.iter().any(|&rid| Some(rid) != exclude) {
                return Err(GraphError::UniqueViolation {
                    field: path.display_name(),
                    value: value.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Whether type `type_id` has a tier-2 index on `path`.
    fn is_path_indexed(&mut self, type_id: u16, path: &PropertyPath) -> bool {
        self.indexed_paths_for_type(type_id)
            .iter()
            .any(|(p, _)| p == path)
    }

    /// Finds all nodes of `type_id` whose `path` equals `value`, using the tier-2 index when the
    /// path is indexed (confirming candidates against real values) and falling back to a scan
    /// otherwise. This is the minimal planner (design §11.2 / implement-request Phase 5).
    pub fn find_all_nodes(
        &mut self,
        type_id: u16,
        path: &PropertyPath,
        value: &Value,
    ) -> Result<Vec<RecordId>, GraphError> {
        if !self.is_path_indexed(type_id, path) {
            return index::find_all(&self.topo, &mut self.file, type_id, path, value);
        }
        let value_bytes = encode_value(value)?;
        let key = IndexKey::new(type_id, &path.display_name(), &value_bytes);
        let candidates = PropertyIndex::new(&mut self.file).candidates(key)?;
        let mut out = Vec::new();
        for rid in candidates {
            // Confirm each candidate: hash collisions can surface a few non-matching rids.
            let props = self.get_node_properties_raw(rid)?;
            if path.resolve(&props).is_some_and(|v| v == value) {
                out.push(rid);
            }
        }
        Ok(out)
    }

    /// Finds the first node of `type_id` whose `path` equals `value` (index-routed like
    /// `find_all_nodes`).
    pub fn find_node(
        &mut self,
        type_id: u16,
        path: &PropertyPath,
        value: &Value,
    ) -> Result<Option<RecordId>, GraphError> {
        if !self.is_path_indexed(type_id, path) {
            return index::find(&self.topo, &mut self.file, type_id, path, value);
        }
        Ok(self
            .find_all_nodes(type_id, path, value)?
            .into_iter()
            .next())
    }

    /// Returns the schema stored in the database as DSL source text.
    /// Returns an error if no schema has been applied.
    pub fn get_schema_text(&mut self) -> Result<String, GraphError> {
        let ast = load_schema(&mut self.file)?;
        Ok(crate::schema::unparse::unparse(&ast))
    }

    /// Inserts a node by type name. Returns an error if no schema has been applied.
    pub fn insert_node_by_name(
        &mut self,
        type_name: &str,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        self.op(|db| db.insert_node_by_name_inner(type_name, properties))
    }

    fn insert_node_by_name_inner(
        &mut self,
        type_name: &str,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        let ast = load_schema(&mut self.file)?;
        let node_def = ast
            .definitions
            .iter()
            .find_map(|d| {
                if let crate::schema::ast::Definition::Node(n) = d {
                    if n.name == type_name {
                        return Some(n);
                    }
                }
                None
            })
            .ok_or_else(|| GraphError::SchemaError(format!("unknown node type: {type_name}")))?;
        crate::schema::validate_value::validate_properties(
            type_name,
            &node_def.fields,
            &properties,
        )?;
        let registry = crate::schema::store::load_type_assignments(&mut self.file)
            .map(|(n, e)| crate::schema::registry::SchemaRegistry::from_assignments(&n, &e))?;
        let type_id = registry
            .node_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown node type: {type_name}")))?;
        self.insert_node(type_id, properties)
    }

    // ---- Edge multi-label operations ----

    /// Inserts an edge with multiple labels.
    pub fn insert_edge_with_labels(
        &mut self,
        primary_type: u16,
        from: NodeRid,
        to: NodeRid,
        additional_labels: Vec<u16>,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        self.op(|db| {
            db.insert_edge_with_labels_inner(primary_type, from, to, additional_labels, properties)
        })
    }

    fn insert_edge_with_labels_inner(
        &mut self,
        primary_type: u16,
        from: NodeRid,
        to: NodeRid,
        additional_labels: Vec<u16>,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        let eid = self.insert_edge(primary_type, from, to, properties)?;
        if !additional_labels.is_empty() {
            self.set_edge_additional_labels(eid.0, &additional_labels)?;
        }
        Ok(eid)
    }

    /// Reads the additional label list (Vec of type_ids) for an edge.
    pub fn get_edge_additional_labels(&mut self, rid: EdgeRid) -> Result<Vec<u16>, GraphError> {
        let rid = rid.0;
        let edge = self.topo.read_edge(&mut self.file, rid)?;
        match edge.label_ref {
            None => Ok(vec![]),
            Some(lref) => {
                let bytes = PropertyStore::read_raw(&mut self.file, lref)?;
                decode_label_list(&bytes)
            }
        }
    }

    /// Returns all type_ids for an edge (primary type_id plus additional type_ids).
    pub fn get_edge_type_ids(&mut self, rid: EdgeRid) -> Result<Vec<u16>, GraphError> {
        let raw = rid.0;
        let edge = self.topo.read_edge(&mut self.file, raw)?;
        let mut ids = vec![edge.edge_type_id];
        ids.extend(self.get_edge_additional_labels(rid)?);
        Ok(ids)
    }

    /// Resolves and returns all label names for an edge using the schema.
    pub fn get_edge_label_names(&mut self, rid: EdgeRid) -> Result<Vec<String>, GraphError> {
        let registry = self.load_schema_registry()?;
        let ids = self.get_edge_type_ids(rid)?;
        Ok(ids
            .iter()
            .filter_map(|&id| registry.edge_type_name(id).map(|s| s.to_string()))
            .collect())
    }

    /// Adds an additional label to an edge (by type_id).
    pub fn add_edge_label(&mut self, rid: EdgeRid, type_id: u16) -> Result<(), GraphError> {
        self.op(|db| db.add_edge_label_inner(rid, type_id))
    }

    fn add_edge_label_inner(&mut self, rid: EdgeRid, type_id: u16) -> Result<(), GraphError> {
        let mut labels = self.get_edge_additional_labels(rid)?;
        if !labels.contains(&type_id) {
            labels.push(type_id);
            self.set_edge_additional_labels(rid.0, &labels)?;
        }
        Ok(())
    }

    /// Removes an additional label from an edge (by type_id).
    pub fn remove_edge_label(&mut self, rid: EdgeRid, type_id: u16) -> Result<(), GraphError> {
        self.op(|db| db.remove_edge_label_inner(rid, type_id))
    }

    fn remove_edge_label_inner(&mut self, rid: EdgeRid, type_id: u16) -> Result<(), GraphError> {
        let labels: Vec<u16> = self
            .get_edge_additional_labels(rid)?
            .into_iter()
            .filter(|&id| id != type_id)
            .collect();
        self.set_edge_additional_labels(rid.0, &labels)
    }

    /// Adds a label to an edge by type name.
    pub fn add_edge_label_by_name(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.add_edge_label_by_name_inner(rid, type_name))
    }

    fn add_edge_label_by_name_inner(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        let registry = self.load_schema_registry()?;
        let type_id = registry
            .edge_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown edge type: {type_name}")))?;
        self.add_edge_label(rid, type_id)
    }

    /// Adds an additional label to an edge by type name, registering the name dynamically
    /// if unknown. Lets an app attach user-defined edge kinds on top of a fixed edge type
    /// (whose from/to constraints stay schema-defined) without growing the schema.
    pub fn add_edge_label_dynamic(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<LabelAssignment, GraphError> {
        self.op(|db| db.add_edge_label_dynamic_inner(rid, type_name))
    }

    fn add_edge_label_dynamic_inner(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<LabelAssignment, GraphError> {
        let a = if let Some(id) = self.load_schema_registry()?.edge_type_id(type_name) {
            LabelAssignment { id, created: false }
        } else {
            let (id, created) =
                register_dynamic_type(&mut self.file, DynamicTypeKind::Edge, type_name)?;
            if created {
                self.log_label_registered(RecordKind::Edge, type_name)?;
            }
            LabelAssignment { id, created }
        };
        self.add_edge_label(rid, a.id)?;
        Ok(a)
    }

    /// Removes a label from an edge by type name.
    pub fn remove_edge_label_by_name(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.remove_edge_label_by_name_inner(rid, type_name))
    }

    fn remove_edge_label_by_name_inner(
        &mut self,
        rid: EdgeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        let registry = self.load_schema_registry()?;
        let type_id = registry
            .edge_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown edge type: {type_name}")))?;
        self.remove_edge_label(rid, type_id)
    }

    /// Writes the additional label list to the property page and updates label_ref.
    ///
    /// Normalizes the list to a set before persisting: the primary edge_type_id is excluded
    /// and duplicates are dropped (first occurrence wins, preserving input order). This is the
    /// single write-through point for an edge's additional labels, so all callers share the
    /// invariant that they never repeat or shadow the primary edge type. Mirrors the node-side
    /// `set_additional_labels`.
    fn set_edge_additional_labels(
        &mut self,
        rid: RecordId,
        labels: &[u16],
    ) -> Result<(), GraphError> {
        self.note_existing_edge(rid)?;
        let mut edge = self.topo.read_edge(&mut self.file, rid)?;
        let mut normalized = Vec::with_capacity(labels.len());
        for &id in labels {
            if id != edge.edge_type_id && !normalized.contains(&id) {
                normalized.push(id);
            }
        }
        // Capture the old list's RID before overwriting so its space can be reclaimed, not leaked.
        let old_lref = edge.label_ref;
        if normalized.is_empty() {
            edge.label_ref = None;
        } else {
            let bytes = encode_label_list(&normalized)?;
            let lref = PropertyStore::write_raw(&mut self.file, &bytes)?;
            edge.label_ref = Some(lref);
        }
        self.topo.write_edge(&mut self.file, &edge)?;
        if let Some(old) = old_lref {
            PropertyStore::free(&mut self.file, old)?;
        }
        self.touch_record(edge.record_id)
    }

    /// Inserts an edge by type name. Returns an error if no schema has been applied.
    pub fn insert_edge_by_name(
        &mut self,
        type_name: &str,
        from: NodeRid,
        to: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        self.op(|db| db.insert_edge_by_name_inner(type_name, from, to, properties))
    }

    fn insert_edge_by_name_inner(
        &mut self,
        type_name: &str,
        from: NodeRid,
        to: NodeRid,
        properties: HashMap<String, Value>,
    ) -> Result<EdgeRid, GraphError> {
        let from_raw = from.0;
        let to_raw = to.0;
        // Verify that both endpoint nodes exist (bitmap check, not just slot read).
        if !self.node_exists_raw(from_raw) {
            return Err(GraphError::NodeNotFound(format!(
                "from node {:?}",
                from_raw
            )));
        }
        if !self.node_exists_raw(to_raw) {
            return Err(GraphError::NodeNotFound(format!("to node {:?}", to_raw)));
        }
        let from_node = self.topo.read_node(&mut self.file, from_raw)?;
        let to_node = self.topo.read_node(&mut self.file, to_raw)?;

        let ast = load_schema(&mut self.file)?;
        let edge_def = ast
            .definitions
            .iter()
            .find_map(|d| {
                if let crate::schema::ast::Definition::Edge(e) = d {
                    if e.name == type_name {
                        return Some(e);
                    }
                }
                None
            })
            .ok_or_else(|| GraphError::SchemaError(format!("unknown edge type: {type_name}")))?;

        // Validate edge properties.
        crate::schema::validate_value::validate_properties(
            type_name,
            &edge_def.props,
            &properties,
        )?;

        // Validate from/to endpoint types.
        let (node_assignments, edge_assignments) =
            crate::schema::store::load_type_assignments(&mut self.file)?;
        let registry = crate::schema::registry::SchemaRegistry::from_assignments(
            &node_assignments,
            &edge_assignments,
        );
        let type_id = registry
            .edge_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown edge type: {type_name}")))?;

        // Resolve the required node type name from the edge's from/to constraint.
        // Generic params (e.g. `T: User`) are resolved to their bound.
        let from_required = resolve_endpoint_type(&edge_def.from, &edge_def.generic_params);
        let to_required = resolve_endpoint_type(&edge_def.to, &edge_def.generic_params);

        if let Some(required_type) = from_required {
            let actual_type = registry
                .node_type_name(from_node.node_type_id)
                .unwrap_or("");
            if actual_type != required_type {
                return Err(GraphError::ValidationError(format!(
                    "edge {type_name}: 'from' node must be type '{required_type}', got '{actual_type}'"
                )));
            }
        }

        if let Some(required_type) = to_required {
            let actual_type = registry.node_type_name(to_node.node_type_id).unwrap_or("");
            if actual_type != required_type {
                return Err(GraphError::ValidationError(format!(
                    "edge {type_name}: 'to' node must be type '{required_type}', got '{actual_type}'"
                )));
            }
        }

        self.insert_edge(type_id, from, to, properties)
    }

    // ---- Node multi-label operations ----

    /// Inserts a node with multiple labels.
    pub fn insert_node_with_labels(
        &mut self,
        primary_type: u16,
        additional_labels: Vec<u16>,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        self.op(|db| db.insert_node_with_labels_inner(primary_type, additional_labels, properties))
    }

    fn insert_node_with_labels_inner(
        &mut self,
        primary_type: u16,
        additional_labels: Vec<u16>,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        let rid = self.insert_node(primary_type, properties)?;
        if !additional_labels.is_empty() {
            self.set_additional_labels(rid.0, &additional_labels)?;
        }
        Ok(rid)
    }

    /// Reads the additional label list (Vec of type_ids) for a node.
    pub fn get_additional_labels(&mut self, rid: NodeRid) -> Result<Vec<u16>, GraphError> {
        let rid = rid.0;
        let node = self.topo.read_node(&mut self.file, rid)?;
        match node.label_ref {
            None => Ok(vec![]),
            Some(lref) => {
                let bytes = PropertyStore::read_raw(&mut self.file, lref)?;
                decode_label_list(&bytes)
            }
        }
    }

    /// Returns all type_ids for a node (primary type_id plus additional type_ids).
    pub fn get_node_type_ids(&mut self, rid: NodeRid) -> Result<Vec<u16>, GraphError> {
        let raw = rid.0;
        let node = self.topo.read_node(&mut self.file, raw)?;
        let mut ids = vec![node.node_type_id];
        let extra = self.get_additional_labels(rid)?;
        ids.extend(extra);
        Ok(ids)
    }

    /// Resolves and returns all label names (primary + additional) for a node using the schema.
    pub fn get_node_label_names(&mut self, rid: NodeRid) -> Result<Vec<String>, GraphError> {
        let registry = self.load_schema_registry()?;
        let ids = self.get_node_type_ids(rid)?;
        let names = ids
            .iter()
            .filter_map(|&id| registry.node_type_name(id).map(|s| s.to_string()))
            .collect();
        Ok(names)
    }

    /// Adds an additional label to a node (by type_id). No-op if the label already exists.
    pub fn add_node_label(&mut self, rid: NodeRid, type_id: u16) -> Result<(), GraphError> {
        self.op(|db| db.add_node_label_inner(rid, type_id))
    }

    fn add_node_label_inner(&mut self, rid: NodeRid, type_id: u16) -> Result<(), GraphError> {
        let mut labels = self.get_additional_labels(rid)?;
        if !labels.contains(&type_id) {
            labels.push(type_id);
            self.set_additional_labels(rid.0, &labels)?;
        }
        Ok(())
    }

    /// Removes an additional label from a node (by type_id).
    pub fn remove_node_label(&mut self, rid: NodeRid, type_id: u16) -> Result<(), GraphError> {
        self.op(|db| db.remove_node_label_inner(rid, type_id))
    }

    fn remove_node_label_inner(&mut self, rid: NodeRid, type_id: u16) -> Result<(), GraphError> {
        let labels: Vec<u16> = self
            .get_additional_labels(rid)?
            .into_iter()
            .filter(|&id| id != type_id)
            .collect();
        self.set_additional_labels(rid.0, &labels)
    }

    /// Adds a label to a node by type name.
    pub fn add_node_label_by_name(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.add_node_label_by_name_inner(rid, type_name))
    }

    fn add_node_label_by_name_inner(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        let registry = self.load_schema_registry()?;
        let type_id = registry
            .node_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown node type: {type_name}")))?;
        self.add_node_label(rid, type_id)
    }

    /// Removes a label from a node by type name.
    pub fn remove_node_label_by_name(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        self.op(|db| db.remove_node_label_by_name_inner(rid, type_name))
    }

    fn remove_node_label_by_name_inner(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<(), GraphError> {
        let registry = self.load_schema_registry()?;
        let type_id = registry
            .node_type_id(type_name)
            .ok_or_else(|| GraphError::SchemaError(format!("unknown node type: {type_name}")))?;
        self.remove_node_label(rid, type_id)
    }

    /// Inserts a node with multiple labels specified by type names.
    /// Every label must already exist in the schema; an unknown name is an error.
    /// For apps that grow labels dynamically, use `insert_node_with_dynamic_labels`.
    pub fn insert_node_with_label_names(
        &mut self,
        primary_type_name: &str,
        additional_label_names: Vec<&str>,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        self.op(|db| {
            db.insert_node_with_label_names_inner(
                primary_type_name,
                additional_label_names,
                properties,
            )
        })
    }

    fn insert_node_with_label_names_inner(
        &mut self,
        primary_type_name: &str,
        additional_label_names: Vec<&str>,
        properties: HashMap<String, Value>,
    ) -> Result<NodeRid, GraphError> {
        let registry = self.load_schema_registry()?;
        let primary_id = registry.node_type_id(primary_type_name).ok_or_else(|| {
            GraphError::SchemaError(format!("unknown node type: {primary_type_name}"))
        })?;
        let additional_ids: Vec<u16> = additional_label_names
            .iter()
            .map(|name| {
                registry
                    .node_type_id(name)
                    .ok_or_else(|| GraphError::SchemaError(format!("unknown node type: {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.insert_node_with_labels(primary_id, additional_ids, properties)
    }

    /// Resolves a node type name to an id, registering it dynamically if unknown.
    /// Returns the id and whether it was newly created.
    fn resolve_or_register_node_type(&mut self, name: &str) -> Result<LabelAssignment, GraphError> {
        if let Some(id) = self.load_schema_registry()?.node_type_id(name) {
            return Ok(LabelAssignment { id, created: false });
        }
        let (id, created) = register_dynamic_type(&mut self.file, DynamicTypeKind::Node, name)?;
        if created {
            self.log_label_registered(RecordKind::Node, name)?;
        }
        Ok(LabelAssignment { id, created })
    }

    /// Inserts a node, registering any unknown label names on the fly. Returns the new node id
    /// and a map from each label name (primary + additional) to its assignment, so the caller
    /// can learn which ids were minted without a separate registration call.
    pub fn insert_node_with_dynamic_labels(
        &mut self,
        primary_type_name: &str,
        additional_label_names: Vec<&str>,
        properties: HashMap<String, Value>,
    ) -> Result<(NodeRid, HashMap<String, LabelAssignment>), GraphError> {
        self.op(|db| {
            db.insert_node_with_dynamic_labels_inner(
                primary_type_name,
                additional_label_names,
                properties,
            )
        })
    }

    fn insert_node_with_dynamic_labels_inner(
        &mut self,
        primary_type_name: &str,
        additional_label_names: Vec<&str>,
        properties: HashMap<String, Value>,
    ) -> Result<(NodeRid, HashMap<String, LabelAssignment>), GraphError> {
        let mut assignments = HashMap::new();

        let primary = self.resolve_or_register_node_type(primary_type_name)?;
        assignments.insert(primary_type_name.to_string(), primary);

        let mut additional_ids = Vec::new();
        for name in additional_label_names {
            let a = self.resolve_or_register_node_type(name)?;
            additional_ids.push(a.id);
            assignments.insert(name.to_string(), a);
        }

        let rid = self.insert_node_with_labels(primary.id, additional_ids, properties)?;
        Ok((rid, assignments))
    }

    /// Adds a label to a node by type name, registering the name dynamically if unknown.
    /// Returns the label's assignment (id and whether it was newly created).
    pub fn add_node_label_dynamic(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<LabelAssignment, GraphError> {
        self.op(|db| db.add_node_label_dynamic_inner(rid, type_name))
    }

    fn add_node_label_dynamic_inner(
        &mut self,
        rid: NodeRid,
        type_name: &str,
    ) -> Result<LabelAssignment, GraphError> {
        let a = self.resolve_or_register_node_type(type_name)?;
        self.add_node_label(rid, a.id)?;
        Ok(a)
    }

    /// Writes the additional label list to the property page and updates label_ref.
    ///
    /// Normalizes the list to a set before persisting: the primary type_id is excluded and
    /// duplicates are dropped (first occurrence wins, preserving input order). This is the
    /// single write-through point for additional labels, so all callers share the invariant
    /// that a node's stored additional labels never repeat or shadow its primary type.
    fn set_additional_labels(&mut self, rid: RecordId, labels: &[u16]) -> Result<(), GraphError> {
        self.note_existing_node(rid)?;
        let mut node = self.topo.read_node(&mut self.file, rid)?;
        let mut normalized = Vec::with_capacity(labels.len());
        for &id in labels {
            if id != node.node_type_id && !normalized.contains(&id) {
                normalized.push(id);
            }
        }

        // Update the tier-1 label index by the delta between the node's old and new additional
        // labels (the primary type is never in this set and stays indexed via insert_node).
        let old = self.get_additional_labels(NodeRid(rid))?;
        {
            let mut index = LabelIndex::new(&mut self.file);
            for &id in &old {
                if !normalized.contains(&id) {
                    index.remove(id, rid)?;
                }
            }
            for &id in &normalized {
                if !old.contains(&id) {
                    index.add_new(id, rid)?;
                }
            }
        }

        // Capture the old list's RID before overwriting so its space can be reclaimed, not leaked.
        let old_lref = node.label_ref;
        if normalized.is_empty() {
            node.label_ref = None;
        } else {
            let bytes = encode_label_list(&normalized)?;
            let lref = PropertyStore::write_raw(&mut self.file, &bytes)?;
            node.label_ref = Some(lref);
        }
        self.topo.write_node(&mut self.file, &node)?;
        if let Some(old) = old_lref {
            PropertyStore::free(&mut self.file, old)?;
        }
        self.touch_record(node.record_id)
    }
}

// ---- GraphAccess lazy-load implementation ----

/// Wrapper passed to `execute()`.
///
/// Holds no node/edge-count-sized state: labels and property addresses are derived on demand
/// by reading the topology through the bounded page cache (the same pattern as the
/// `find`/`list`/`count` topology scans on `Database`). Only the schema registry — bounded by
/// the number of label *kinds*, not by node/edge count — is cached so that label lookups do not
/// reload the schema on every call. Property values are still cached lazily once read.
/// `RefCell` is used so that internal state can be mutated through a `&self` reference.
pub struct DatabaseGraphView<'a> {
    /// The database is wrapped in a `RefCell` so that topology/property reads (which require
    /// `&mut DatabaseFile`) can be performed through the `&self` methods of `GraphAccess`.
    /// Every accessor returns an owned value, so no borrow escapes the `RefCell`.
    db: RefCell<&'a mut Database>,
    /// Schema registry (type_id <-> name). Bounded by the number of label kinds.
    registry: Option<SchemaRegistry>,
    /// Node property cache (lazy-loaded)
    node_props: RefCell<HashMap<NodeId, HashMap<String, Value>>>,
    /// Edge property cache (lazy-loaded)
    edge_props: RefCell<HashMap<EdgeId, HashMap<String, Value>>>,
}

impl<'a> DatabaseGraphView<'a> {
    /// Builds a view from the database.
    ///
    /// Loads only the (bounded) schema registry; no per-node/edge state is materialized.
    pub fn load(db: &'a mut Database) -> Result<Self, GraphError> {
        let registry = db.load_schema_registry().ok();
        Ok(Self {
            db: RefCell::new(db),
            registry,
            node_props: RefCell::new(HashMap::new()),
            edge_props: RefCell::new(HashMap::new()),
        })
    }

    /// Resolves a node type_id to its label name, falling back to the numeric id.
    fn node_type_label(&self, type_id: u16) -> String {
        self.registry
            .as_ref()
            .and_then(|r| r.node_type_name(type_id))
            .map(|s| s.to_string())
            .unwrap_or_else(|| type_id.to_string())
    }

    /// Resolves an edge type_id to its label name, falling back to the numeric id.
    fn edge_type_label(&self, type_id: u16) -> String {
        self.registry
            .as_ref()
            .and_then(|r| r.edge_type_name(type_id))
            .map(|s| s.to_string())
            .unwrap_or_else(|| type_id.to_string())
    }

    /// Reads all labels (primary + additional) of a node by reading its topology record.
    ///
    /// The additional-label list is decoded inline from the record's `label_ref` rather than
    /// via `get_additional_labels`, which would re-read the node. With no `label_ref` (the
    /// common case: no extra labels) no further page read happens at all.
    fn read_node_all_labels(&self, id: NodeId) -> Vec<String> {
        let rid = id_to_rid(id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let Ok(node) = db.topo.read_node(&mut db.file, rid) else {
            return vec![];
        };
        let mut labels = vec![self.node_type_label(node.node_type_id)];
        if let Some(lref) = node.label_ref {
            if let Ok(bytes) = PropertyStore::read_raw(&mut db.file, lref) {
                if let Ok(extra_ids) = decode_label_list(&bytes) {
                    labels.extend(extra_ids.into_iter().map(|id| self.node_type_label(id)));
                }
            }
        }
        labels
    }

    /// Reads all labels (primary + additional) of an edge by reading its topology record.
    ///
    /// Like `read_node_all_labels`, additional labels are decoded inline from `label_ref` to
    /// avoid a second `read_edge`.
    fn read_edge_all_labels(&self, id: EdgeId) -> Vec<String> {
        let rid = id_to_rid(id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let Ok(edge) = db.topo.read_edge(&mut db.file, rid) else {
            return vec![];
        };
        let mut labels = vec![self.edge_type_label(edge.edge_type_id)];
        if let Some(lref) = edge.label_ref {
            if let Ok(bytes) = PropertyStore::read_raw(&mut db.file, lref) {
                if let Ok(extra_ids) = decode_label_list(&bytes) {
                    labels.extend(extra_ids.into_iter().map(|id| self.edge_type_label(id)));
                }
            }
        }
        labels
    }

    /// Searches for a node by key/value via a topology scan.
    pub fn find_node_by(&self, label: &str, key: &str, value: &Value) -> Option<NodeId> {
        // Resolve the label to a type_id via the registry; when no schema is registered the
        // label is the numeric type_id rendered as a string (the same fallback the label
        // accessors use), so parse it directly.
        let type_id = self
            .registry
            .as_ref()
            .and_then(|r| r.node_type_id(label))
            .or_else(|| label.parse::<u16>().ok())?;
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        // Route through the planner: an indexed (type, key) uses the tier-2 index, else a scan.
        // `key` is a flat property name; `PropertyPath::from` keeps the &str call site working.
        let path = PropertyPath::from(key);
        let rid = db.find_node(type_id, &path, value).ok()??;
        Some(rid_to_id(rid))
    }

    /// Reads node properties, caching them on first access (file I/O only when not yet cached).
    /// The property address is read from the topology record on demand.
    fn load_node_props(&self, id: NodeId) {
        if self.node_props.borrow().contains_key(&id) {
            return;
        }
        let props = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.get_node_properties(NodeRid(id_to_rid(id)))
                .unwrap_or_default()
        };
        self.node_props.borrow_mut().insert(id, props);
    }

    /// Reads edge properties, caching them on first access (file I/O only when not yet cached).
    /// The property address is read from the topology record on demand.
    fn load_edge_props(&self, id: EdgeId) {
        if self.edge_props.borrow().contains_key(&id) {
            return;
        }
        let props = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.get_edge_properties(EdgeRid(id_to_rid(id)))
                .unwrap_or_default()
        };
        self.edge_props.borrow_mut().insert(id, props);
    }
}

fn rid_to_id(rid: RecordId) -> u64 {
    ((rid.page_id.0 as u64) << 16) | rid.slot_id.0 as u64
}

/// Whether to add or remove an index entry when maintaining the tier-2 property index.
#[derive(Clone, Copy)]
enum IndexOp {
    Add,
    Remove,
}

/// A value is indexable only if it is a scalar (the partial-index semantics of `PropertyPath`):
/// arrays and objects have no equality key here and are excluded. `Null` is also excluded.
/// The field list of the `kind` type named `type_name` in `ast`.
fn schema_fields_mut<'a>(
    ast: &'a mut crate::schema::ast::SchemaAst,
    kind: RecordKind,
    type_name: &str,
) -> Result<&'a mut Vec<crate::schema::ast::FieldDef>, GraphError> {
    use crate::schema::ast::Definition;
    ast.definitions
        .iter_mut()
        .find_map(|d| match d {
            Definition::Node(n) if kind == RecordKind::Node && n.name == type_name => {
                Some(&mut n.fields)
            }
            Definition::Edge(e) if kind == RecordKind::Edge && e.name == type_name => {
                Some(&mut e.props)
            }
            _ => None,
        })
        .ok_or_else(|| {
            GraphError::SchemaError(format!("unknown {} type: {type_name}", kind.label()))
        })
}

fn field_position(
    fields: &[crate::schema::ast::FieldDef],
    kind: RecordKind,
    type_name: &str,
    field_name: &str,
) -> Result<usize, GraphError> {
    fields
        .iter()
        .position(|f| f.name == field_name)
        .ok_or_else(|| {
            GraphError::SchemaError(format!(
                "{} '{type_name}' has no field '{field_name}'",
                kind.label()
            ))
        })
}

fn is_indexable_value(v: &Value) -> bool {
    matches!(v, Value::Bool(_) | Value::Number(_) | Value::String(_))
}

fn id_to_rid(id: u64) -> RecordId {
    RecordId::new((id >> 16) as u32, (id & 0xFFFF) as u16)
}

impl<'a> GraphAccess for DatabaseGraphView<'a> {
    fn find_node(&self, label: &str, key: &str, value: &Value) -> Option<NodeId> {
        self.find_node_by(label, key, value)
    }

    fn node_properties(&self, id: NodeId) -> Option<Cow<'_, HashMap<String, Value>>> {
        self.load_node_props(id);
        self.node_props.borrow().get(&id).cloned().map(Cow::Owned)
    }

    fn node_label(&self, id: NodeId) -> Option<String> {
        let rid = id_to_rid(id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let node = db.topo.read_node(&mut db.file, rid).ok()?;
        Some(self.node_type_label(node.node_type_id))
    }

    fn all_nodes_of_label(&self, label: &str) -> Vec<NodeId> {
        let rids = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.topo.live_node_rids(&mut db.file).unwrap_or_default()
        };
        rids.into_iter()
            .map(rid_to_id)
            .filter(|&nid| {
                label.is_empty() || self.read_node_all_labels(nid).iter().any(|l| l == label)
            })
            .collect()
    }

    fn all_edges_of_label(&self, label: &str) -> Vec<EdgeId> {
        let rids = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.topo.live_edge_rids(&mut db.file).unwrap_or_default()
        };
        rids.into_iter()
            .map(rid_to_id)
            .filter(|&eid| {
                label.is_empty() || self.read_edge_all_labels(eid).iter().any(|l| l == label)
            })
            .collect()
    }

    fn node_labels(&self, id: NodeId) -> Vec<String> {
        self.read_node_all_labels(id)
    }

    fn out_edges(&self, node_id: NodeId, label: Option<&str>) -> Vec<EdgeId> {
        let rid = id_to_rid(node_id);
        let eids: Vec<EdgeId> = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.topo
                .collect_out_edges(&mut db.file, rid)
                .unwrap_or_default()
                .iter()
                .map(|e| rid_to_id(e.id))
                .collect()
        };
        eids.into_iter()
            .filter(|&eid| match label {
                None => true,
                Some(l) => self.read_edge_all_labels(eid).iter().any(|el| el == l),
            })
            .collect()
    }

    fn in_edges(&self, node_id: NodeId, label: Option<&str>) -> Vec<EdgeId> {
        let rid = id_to_rid(node_id);
        let eids: Vec<EdgeId> = {
            let mut db = self.db.borrow_mut();
            let db = &mut **db;
            db.topo
                .collect_in_edges(&mut db.file, rid)
                .unwrap_or_default()
                .iter()
                .map(|e| rid_to_id(e.id))
                .collect()
        };
        eids.into_iter()
            .filter(|&eid| match label {
                None => true,
                Some(l) => self.read_edge_all_labels(eid).iter().any(|el| el == l),
            })
            .collect()
    }

    fn edge_to_node(&self, edge_id: EdgeId) -> Option<NodeId> {
        let rid = id_to_rid(edge_id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let edge = db.topo.read_edge(&mut db.file, rid).ok()?;
        Some(rid_to_id(edge.to_node))
    }

    fn edge_from_node(&self, edge_id: EdgeId) -> Option<NodeId> {
        let rid = id_to_rid(edge_id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let edge = db.topo.read_edge(&mut db.file, rid).ok()?;
        Some(rid_to_id(edge.from_node))
    }

    fn edge_label(&self, id: EdgeId) -> Option<String> {
        let rid = id_to_rid(id);
        let mut db = self.db.borrow_mut();
        let db = &mut **db;
        let edge = db.topo.read_edge(&mut db.file, rid).ok()?;
        Some(self.edge_type_label(edge.edge_type_id))
    }

    fn edge_properties(&self, id: EdgeId) -> Option<Cow<'_, HashMap<String, Value>>> {
        self.load_edge_props(id);
        self.edge_props.borrow().get(&id).cloned().map(Cow::Owned)
    }
}

// ---- VACUUM ----

impl Database {
    /// Physically removes deleted slots and compacts the database.
    /// For in-memory databases, simply reconstructs the database.
    pub fn vacuum(&mut self) -> Result<(), GraphError> {
        if self.tx.is_some() {
            return Err(GraphError::Transaction(
                "cannot vacuum while a transaction is open".to_string(),
            ));
        }
        let mut new_db = if self.file.is_in_memory() {
            Database::open_in_memory()?
        } else {
            return Err(GraphError::SchemaError(
                "vacuum for file-backed DB must be called via vacuum_file()".to_string(),
            ));
        };

        self.copy_live_contents_into(&mut new_db)?;

        *self = new_db;
        Ok(())
    }

    /// VACUUM for a file-backed database.
    pub fn vacuum_file(path: &Path) -> Result<(), GraphError> {
        let mut db = Database::open(path)?;
        let tmp_path = path.with_extension("tdb.vacuum");
        let mut new_db = Database::create(&tmp_path)?;

        db.copy_live_contents_into(&mut new_db)?;

        new_db.flush()?;
        drop(new_db);
        drop(db);
        std::fs::rename(&tmp_path, path).map_err(GraphError::Io)?;
        Ok(())
    }

    /// Copies the schema and every live node and edge into `dst`, which must be empty. Record
    /// ids are not preserved; edges are re-pointed through the old→new node id map.
    fn copy_live_contents_into(&mut self, dst: &mut Database) -> Result<(), GraphError> {
        // The copy recreates records, which must not become history of their own: the history
        // is copied verbatim at the end instead.
        dst.history.enabled = false;
        let copied = self.copy_records_into(dst);
        dst.history.enabled = true;
        copied?;
        self.copy_history_into(dst)
    }

    fn copy_records_into(&mut self, dst: &mut Database) -> Result<(), GraphError> {
        // Records keep their type ids across the copy, so the schema is copied verbatim rather
        // than re-saved from the AST, which would renumber the types by definition order and
        // drop dynamically registered names.
        if self.file.header.schema_root != 0 {
            crate::schema::store::copy_schema(&mut self.file, &mut dst.file)?;
        }

        // Stable record ids survive the copy: every entry (deleted ones included) is carried
        // over, each record is recreated under its own id, and the entries are rewritten at the
        // end with the new locations and the original times.
        let id_entries = RecordIds::new(&mut self.file).entries()?;
        {
            let mut dst_ids = RecordIds::new(&mut dst.file);
            for (id, entry) in &id_entries {
                let deleted = RecordIdEntry {
                    rid: None,
                    ..entry.clone()
                };
                dst_ids.put(*id, &deleted)?;
            }
        }
        dst.file.header.next_record_id = self.file.header.next_record_id;
        dst.file.write_header()?;
        let mut new_rids: HashMap<u64, RecordId> = HashMap::new();

        let mut rid_map: HashMap<RecordId, NodeRid> = HashMap::new();
        let node_rids = self.all_live_node_rids()?;
        for old_rid in node_rids {
            if let Ok(node) = self.topo.read_node(&mut self.file, old_rid) {
                let props = self
                    .get_node_properties(NodeRid(old_rid))
                    .unwrap_or_default();
                let labels = self.get_additional_labels(NodeRid(old_rid))?;
                let new_rid = dst.insert_copied(node.record_id, |db| {
                    db.insert_node_with_labels(node.node_type_id, labels, props)
                })?;
                if node.record_id != 0 {
                    new_rids.insert(node.record_id, new_rid.0);
                }
                rid_map.insert(old_rid, new_rid);
            }
        }

        let edge_rids = self.all_live_edge_rids()?;
        for old_eid in edge_rids {
            if let Ok(edge) = self.topo.read_edge(&mut self.file, old_eid) {
                if let (Some(&new_from), Some(&new_to)) =
                    (rid_map.get(&edge.from_node), rid_map.get(&edge.to_node))
                {
                    let props = self
                        .get_edge_properties(EdgeRid(old_eid))
                        .unwrap_or_default();
                    let labels = self.get_edge_additional_labels(EdgeRid(old_eid))?;
                    let new_eid = dst.insert_copied(edge.record_id, |db| {
                        db.insert_edge_with_labels(
                            edge.edge_type_id,
                            new_from,
                            new_to,
                            labels,
                            props,
                        )
                    })?;
                    if edge.record_id != 0 {
                        new_rids.insert(edge.record_id, new_eid.0);
                    }
                }
            }
        }

        let mut dst_ids = RecordIds::new(&mut dst.file);
        for (id, entry) in id_entries {
            let copied = RecordIdEntry {
                rid: new_rids.get(&id).copied(),
                ..entry
            };
            dst_ids.put(id, &copied)?;
        }
        Ok(())
    }

    /// Runs `f` (which creates one record) under the copied record's id, or a fresh id when the
    /// source record had none.
    fn insert_copied<T>(
        &mut self,
        record_id: u64,
        f: impl FnOnce(&mut Self) -> Result<T, GraphError>,
    ) -> Result<T, GraphError> {
        if record_id == 0 {
            f(self)
        } else {
            self.insert_with_record_id(record_id, f)
        }
    }

    fn all_live_node_rids(&mut self) -> Result<Vec<RecordId>, GraphError> {
        self.topo.live_node_rids(&mut self.file)
    }

    fn all_live_edge_rids(&mut self) -> Result<Vec<RecordId>, GraphError> {
        self.topo.live_edge_rids(&mut self.file)
    }

    /// Returns the primary type name of a node. Falls back to the string form of type_id when no schema is applied.
    pub fn get_node_type_name(&mut self, rid: NodeRid) -> Result<String, GraphError> {
        let rid = rid.0;
        let node = self.topo.read_node(&mut self.file, rid)?;
        let registry = self.load_schema_registry().ok();
        Ok(registry
            .as_ref()
            .and_then(|r| r.node_type_name(node.node_type_id))
            .map(|s| s.to_string())
            .unwrap_or_else(|| node.node_type_id.to_string()))
    }

    /// Returns the primary type name of an edge. Falls back to the string form of type_id when no schema is applied.
    pub fn get_edge_type_name(&mut self, eid: EdgeRid) -> Result<String, GraphError> {
        let eid = eid.0;
        let edge = self.topo.read_edge(&mut self.file, eid)?;
        let registry = self.load_schema_registry().ok();
        Ok(registry
            .as_ref()
            .and_then(|r| r.edge_type_name(edge.edge_type_id))
            .map(|s| s.to_string())
            .unwrap_or_else(|| edge.edge_type_id.to_string()))
    }

    // ---- Existence check ----

    /// Returns true if a node with the given NodeRid exists.
    pub fn node_exists(&mut self, rid: NodeRid) -> bool {
        self.node_exists_raw(rid.0)
    }

    /// Returns true if an edge with the given EdgeRid exists.
    pub fn edge_exists(&mut self, rid: EdgeRid) -> bool {
        self.edge_exists_raw(rid.0)
    }

    fn node_exists_raw(&mut self, rid: RecordId) -> bool {
        self.topo.node_slot_used(&mut self.file, rid)
    }

    fn edge_exists_raw(&mut self, rid: RecordId) -> bool {
        self.topo.edge_slot_used(&mut self.file, rid)
    }

    // ---- Count ----

    /// Returns the number of nodes, optionally filtered by type_name.
    pub fn count_nodes(&mut self, type_name: Option<&str>) -> Result<u64, GraphError> {
        if let Some(name) = type_name {
            let registry = self.load_schema_registry().ok();
            if let Some(tid) = registry.as_ref().and_then(|r| r.node_type_id(name)) {
                return Ok(index::rids_of_type(&self.topo, &mut self.file, tid)?.len() as u64);
            }
            return Ok(0);
        }
        Ok(self.topo.live_node_rids(&mut self.file)?.len() as u64)
    }

    /// Returns the number of edges, optionally filtered by type_name.
    pub fn count_edges(&mut self, type_name: Option<&str>) -> Result<u64, GraphError> {
        let type_id_filter: Option<u16> = if let Some(name) = type_name {
            let registry = self.load_schema_registry().ok();
            let tid = registry.as_ref().and_then(|r| r.edge_type_id(name));
            if tid.is_none() {
                return Ok(0);
            }
            tid
        } else {
            None
        };

        let mut count: u64 = 0;
        for rid in self.topo.live_edge_rids(&mut self.file)? {
            if let Some(filter_id) = type_id_filter {
                if let Ok(edge) = self.topo.read_edge(&mut self.file, rid) {
                    if edge.edge_type_id != filter_id {
                        continue;
                    }
                }
            }
            count += 1;
        }
        Ok(count)
    }

    // ---- Patch properties ----

    /// Updates only the specified keys in a node's properties. Unspecified keys are preserved.
    pub fn patch_node_properties(
        &mut self,
        rid: NodeRid,
        patch: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        self.op(|db| db.patch_node_properties_inner(rid, patch))
    }

    fn patch_node_properties_inner(
        &mut self,
        rid: NodeRid,
        patch: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        let mut props = self.get_node_properties(rid)?;
        for (k, v) in patch {
            props.insert(k, v);
        }
        self.update_node_properties(rid, props)
    }

    /// Updates only the specified keys in an edge's properties. Unspecified keys are preserved.
    pub fn patch_edge_properties(
        &mut self,
        rid: EdgeRid,
        patch: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        self.op(|db| db.patch_edge_properties_inner(rid, patch))
    }

    fn patch_edge_properties_inner(
        &mut self,
        rid: EdgeRid,
        patch: HashMap<String, Value>,
    ) -> Result<(), GraphError> {
        let mut props = self.get_edge_properties(rid)?;
        for (k, v) in patch {
            props.insert(k, v);
        }
        self.update_edge_properties(rid, props)
    }

    // ---- Schema query ----

    /// Returns the names of all node types defined in the schema.
    pub fn node_type_names(&mut self) -> Result<Vec<String>, GraphError> {
        let ast = load_schema(&mut self.file)?;
        Ok(ast
            .definitions
            .iter()
            .filter_map(|d| {
                if let crate::schema::ast::Definition::Node(n) = d {
                    Some(n.name.clone())
                } else {
                    None
                }
            })
            .collect())
    }

    /// Returns the names of all edge types defined in the schema.
    pub fn edge_type_names(&mut self) -> Result<Vec<String>, GraphError> {
        let ast = load_schema(&mut self.file)?;
        Ok(ast
            .definitions
            .iter()
            .filter_map(|d| {
                if let crate::schema::ast::Definition::Edge(e) = d {
                    Some(e.name.clone())
                } else {
                    None
                }
            })
            .collect())
    }

    /// Returns the property definitions for a node type.
    pub fn node_type_schema(
        &mut self,
        type_name: &str,
    ) -> Result<Option<NodeTypeSchema>, GraphError> {
        let ast = load_schema(&mut self.file)?;
        Ok(ast.definitions.iter().find_map(|d| {
            if let crate::schema::ast::Definition::Node(n) = d {
                if n.name == type_name {
                    return Some(NodeTypeSchema {
                        name: n.name.clone(),
                        properties: n.fields.iter().map(PropertyDef::from_field).collect(),
                    });
                }
            }
            None
        }))
    }

    /// Returns the property definitions for an edge type.
    pub fn edge_type_schema(
        &mut self,
        type_name: &str,
    ) -> Result<Option<EdgeTypeSchema>, GraphError> {
        let ast = load_schema(&mut self.file)?;
        Ok(ast.definitions.iter().find_map(|d| {
            if let crate::schema::ast::Definition::Edge(e) = d {
                if e.name == type_name {
                    return Some(EdgeTypeSchema {
                        name: e.name.clone(),
                        properties: e.props.iter().map(PropertyDef::from_field).collect(),
                    });
                }
            }
            None
        }))
    }

    // ---- Shortest path ----

    /// Returns the shortest path using BFS. Returns `Ok(None)` if no path exists.
    pub fn shortest_path(
        &mut self,
        from: RecordId,
        to: RecordId,
        options: PathOptions,
    ) -> Result<Option<PathResult>, GraphError> {
        let mut engine = PathfindingEngine::new(&self.topo, &mut self.file);
        engine.shortest_path(from, to, &options)
    }

    /// Returns the connecting subgraph between multiple nodes.
    pub fn connecting_subgraph(
        &mut self,
        node_rids: Vec<RecordId>,
        options: PathOptions,
    ) -> Result<ConnectingSubgraph, GraphError> {
        let mut engine = PathfindingEngine::new(&self.topo, &mut self.file);
        engine.connecting_subgraph(&node_rids, &options)
    }

    /// Returns the source and destination node NodeRids for an edge.
    pub fn get_edge_endpoints(&mut self, eid: EdgeRid) -> Result<(NodeRid, NodeRid), GraphError> {
        let eid = eid.0;
        let edge = self.topo.read_edge(&mut self.file, eid)?;
        Ok((NodeRid(edge.from_node), NodeRid(edge.to_node)))
    }

    // ---- Transaction support ----

    /// Takes a snapshot of current mutable state for transaction rollback.
    pub(crate) fn take_snapshot(&self) -> DbSnapshot {
        DbSnapshot {
            topo: self.topo.clone(),
            file: self.file.snapshot(),
            history_open_start: self.history.open_start,
            history_pending_len: self.history.pending_len(),
        }
    }

    /// Restores state from a snapshot (rollback).
    pub(crate) fn restore_snapshot(&mut self, snap: DbSnapshot) {
        self.topo = snap.topo;
        // `file.restore` reverts the WAL, page cache, logical page count, and the
        // in-memory header (including topology page counts) together, so no manual
        // header re-sync is needed here — the file layer is the single source of truth.
        // Property lookups scan the topology, so there is no separate index to restore;
        // once topology/WAL are rolled back, find/list/count results follow automatically.
        self.file.restore(snap.file);
        // A later schema write can reuse the rolled-back version number and root page.
        self.declared_fields = None;
        self.history.open_start = snap.history_open_start;
        self.history.truncate_pending(snap.history_pending_len);
    }

    // ---- Integrity check ----

    /// Checks database integrity and returns a list of issues. Returns an empty list if no issues are found.
    pub fn verify(&mut self) -> Result<Vec<String>, GraphError> {
        let mut warnings = Vec::new();
        let node_rids: std::collections::HashSet<RecordId> =
            self.all_live_node_rids()?.into_iter().collect();

        for eid in self.all_live_edge_rids()? {
            if let Ok(edge) = self.topo.read_edge(&mut self.file, eid) {
                if !node_rids.contains(&edge.from_node) {
                    warnings.push(format!(
                        "edge {:?}: from_node {:?} does not exist",
                        eid, edge.from_node
                    ));
                }
                if !node_rids.contains(&edge.to_node) {
                    warnings.push(format!(
                        "edge {:?}: to_node {:?} does not exist",
                        eid, edge.to_node
                    ));
                }
            }
        }

        for &nid in &node_rids {
            if let Ok(node) = self.topo.read_node(&mut self.file, nid) {
                let mut visited = std::collections::HashSet::new();
                let mut cur = node.first_out_edge;
                while let Some(eid) = cur {
                    if !visited.insert(eid) {
                        warnings.push(format!("node {:?}: cycle in out_edge chain", nid));
                        break;
                    }
                    cur = self
                        .topo
                        .read_edge(&mut self.file, eid)
                        .ok()
                        .and_then(|e| e.next_out_edge);
                }

                let mut visited = std::collections::HashSet::new();
                let mut cur = node.first_in_edge;
                while let Some(eid) = cur {
                    if !visited.insert(eid) {
                        warnings.push(format!("node {:?}: cycle in in_edge chain", nid));
                        break;
                    }
                    cur = self
                        .topo
                        .read_edge(&mut self.file, eid)
                        .ok()
                        .and_then(|e| e.next_in_edge);
                }
            }
        }

        // Every live record must carry a stable id whose table entry points back at it.
        let mut live: Vec<(RecordKind, RecordId, u64)> = Vec::new();
        for &nid in &node_rids {
            if let Ok(node) = self.topo.read_node(&mut self.file, nid) {
                live.push((RecordKind::Node, nid, node.record_id));
            }
        }
        for eid in self.all_live_edge_rids()? {
            if let Ok(edge) = self.topo.read_edge(&mut self.file, eid) {
                live.push((RecordKind::Edge, eid, edge.record_id));
            }
        }
        for (kind, rid, id) in live {
            if id == 0 {
                warnings.push(format!("{kind:?} {rid:?}: no record id"));
                continue;
            }
            match RecordIds::new(&mut self.file).get(id)? {
                Some(entry) if entry.kind == kind && entry.rid == Some(rid) => {}
                other => warnings.push(format!(
                    "{kind:?} {rid:?}: record id {id} has table entry {other:?}"
                )),
            }
        }
        Ok(warnings)
    }
}

/// Returns the concrete node type name required by an edge endpoint constraint.
/// `Named(s)` where `s` matches a generic param is resolved to the param's bound.
/// Returns `None` if the constraint cannot be reduced to a concrete type name
/// (e.g. a structural type or an unbound generic).
fn resolve_endpoint_type<'a>(
    type_expr: &'a crate::schema::ast::TypeExpr,
    generic_params: &'a [crate::schema::ast::BoundParam],
) -> Option<&'a str> {
    match type_expr {
        crate::schema::ast::TypeExpr::Named(name) => {
            if let Some(bp) = generic_params.iter().find(|p| &p.name == name) {
                bp.bound.as_deref()
            } else {
                Some(name.as_str())
            }
        }
        crate::schema::ast::TypeExpr::NodeRef(name) => Some(name.as_str()),
        _ => None,
    }
}

// ---- Schema query types ----

pub struct NodeTypeSchema {
    pub name: String,
    pub properties: Vec<PropertyDef>,
}

pub struct EdgeTypeSchema {
    pub name: String,
    pub properties: Vec<PropertyDef>,
}

pub struct PropertyDef {
    pub name: String,
    pub value_type: String,
    pub nullable: bool,
}

impl PropertyDef {
    fn from_field(field: &crate::schema::ast::FieldDef) -> Self {
        use crate::schema::ast::TypeExpr;
        let (value_type, nullable) = match &field.type_expr {
            TypeExpr::Int => ("Int".to_string(), false),
            TypeExpr::Float => ("Float".to_string(), false),
            TypeExpr::Boolean => ("Boolean".to_string(), false),
            TypeExpr::DateTime => ("DateTime".to_string(), false),
            TypeExpr::String => ("String".to_string(), false),
            TypeExpr::Json => ("Json".to_string(), false),
            TypeExpr::Blob => ("Blob".to_string(), false),
            TypeExpr::Vector(n) => (format!("Vector({n})"), false),
            TypeExpr::List(inner) => (format!("List<{inner:?}>"), false),
            TypeExpr::Map(k, v) => (format!("Map<{k:?},{v:?}>"), false),
            TypeExpr::NodeRef(n) => (format!("NodeRef({n})"), false),
            TypeExpr::EdgeRef(n) => (format!("EdgeRef({n})"), false),
            TypeExpr::Named(n) => (n.clone(), false),
        };
        Self {
            name: field.name.clone(),
            value_type,
            nullable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::page::PAGE_SIZE;
    use serde_json::json;
    use tempfile::NamedTempFile;

    fn make_db() -> (Database, std::path::PathBuf) {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let db = Database::create(&path).unwrap();
        (db, path)
    }

    #[test]
    fn bounded_cache_full_stack_roundtrip() {
        // Drive the whole stack (topology + property store + WAL + bounded cache)
        // with a deliberately tiny cache so most pages are evicted. Everything must
        // still read back correctly, proving reads fall through to WAL/main file.
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let opts = OpenOptions {
            max_memory_bytes: crate::storage::page::PAGE_SIZE, // capacity = 1
        };
        let mut db = Database::create_with_options(&path, &opts).unwrap();

        let mut rids = Vec::new();
        for i in 0..100 {
            let props = HashMap::from([("id".to_string(), json!(format!("u{i}")))]);
            rids.push(db.insert_node(1, props).unwrap());
        }
        // Chain them with edges.
        for w in rids.windows(2) {
            db.insert_edge(1, w[0], w[1], HashMap::new()).unwrap();
        }
        db.flush().unwrap();

        for (i, &rid) in rids.iter().enumerate() {
            let props = db.get_node_properties(rid).unwrap();
            assert_eq!(props["id"], json!(format!("u{i}")));
        }
        assert_eq!(db.count_nodes(None).unwrap(), 100);
        assert_eq!(db.count_edges(None).unwrap(), 99);

        // Reopen with a tiny cache and re-verify durability.
        drop(db);
        let mut db2 = Database::open_with_options(&path, &opts).unwrap();
        assert_eq!(db2.count_nodes(None).unwrap(), 100);
        let last = *rids.last().unwrap();
        assert_eq!(db2.get_node_properties(last).unwrap()["id"], json!("u99"));
    }

    #[test]
    fn bounded_cache_shortest_path() {
        // Pathfinding now reads topology records through the bounded page cache.
        // With capacity 1, every hop faults a fresh page; the BFS must still find
        // the correct path along a 30-node chain.
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let opts = OpenOptions {
            max_memory_bytes: crate::storage::page::PAGE_SIZE, // capacity = 1
        };
        let mut db = Database::create_with_options(&path, &opts).unwrap();

        let mut rids = Vec::new();
        for _ in 0..30 {
            rids.push(db.insert_node(1, HashMap::new()).unwrap());
        }
        for w in rids.windows(2) {
            db.insert_edge(1, w[0], w[1], HashMap::new()).unwrap();
        }
        db.flush().unwrap();

        let opts_path = crate::pathfinding::PathOptions {
            max_depth: 40,
            direction: crate::pathfinding::PathDirection::Outgoing,
            edge_type_ids: None,
        };
        let result = db
            .shortest_path(rids[0].0, rids[29].0, opts_path)
            .unwrap()
            .expect("path exists");
        assert_eq!(result.node_rids.len(), 30);
        assert_eq!(result.edge_rids.len(), 29);
    }

    #[test]
    fn bounded_cache_find_and_list_by_scan() {
        // Property lookups now scan the topology (no resident index). With a 1-page cache
        // every scanned node faults through the bounded cache; find/list/count must still
        // be correct.
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let opts = OpenOptions {
            max_memory_bytes: crate::storage::page::PAGE_SIZE, // capacity = 1
        };
        let mut db = Database::create_with_options(&path, &opts).unwrap();

        let mut rids = Vec::new();
        for i in 0..50 {
            let props = HashMap::from([("id".to_string(), json!(format!("u{i}")))]);
            rids.push(db.insert_node(1, props).unwrap());
        }
        db.flush().unwrap();

        // find via scan returns the right node for each id.
        for (i, &rid) in rids.iter().enumerate() {
            let found = crate::storage::index::find(
                &db.topo,
                &mut db.file,
                1,
                &PropertyPath::from("id"),
                &json!(format!("u{i}")),
            )
            .unwrap();
            assert_eq!(found, Some(rid.0));
        }
        // A missing value yields None.
        assert_eq!(
            crate::storage::index::find(
                &db.topo,
                &mut db.file,
                1,
                &PropertyPath::from("id"),
                &json!("absent")
            )
            .unwrap(),
            None
        );
        // list/count by type are scan-backed and correct under the tiny cache.
        assert_eq!(db.count_nodes(None).unwrap(), 50);
        assert_eq!(
            crate::storage::index::rids_of_type(&db.topo, &mut db.file, 1)
                .unwrap()
                .len(),
            50
        );
    }

    #[test]
    fn bounded_cache_graph_view_all_nodes_has_label_traverse() {
        // DatabaseGraphView no longer keeps node/edge-count-sized label maps; labels and
        // property addresses are derived on demand from the topology. With a 1-page cache
        // every derivation faults a fresh page, so this pins down that an `AllNodes` start
        // followed by a `HasLabel` filter and an out-edge/out-node traversal still produces
        // the same result as before the bounded-ification.
        use crate::traversal::command::{
            CollectResult, CollectSpec, StartSpec, TraversalAction, TraversalCommand, TraversalStep,
        };
        use crate::traversal::executor::execute;

        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let opts = OpenOptions {
            max_memory_bytes: crate::storage::page::PAGE_SIZE, // capacity = 1
        };
        let mut db = Database::create_with_options(&path, &opts).unwrap();
        let ast = crate::schema::parser::parse(SCHEMA).unwrap();
        crate::schema::store::save_schema(&mut db.file, &ast).unwrap();

        // admin: User + Admin label, owns p1. plain: User only, owns p2.
        let admin = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([
                    ("id".to_string(), json!("admin")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let plain = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("plain")),
                    ("name".to_string(), json!("Bob")),
                ]),
            )
            .unwrap();
        let p1 = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        let p2 = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p2")),
                    ("title".to_string(), json!("Beta")),
                ]),
            )
            .unwrap();
        db.insert_edge_by_name(
            "OWNS",
            admin,
            p1,
            HashMap::from([("role".to_string(), json!("owner"))]),
        )
        .unwrap();
        db.insert_edge_by_name(
            "OWNS",
            plain,
            p2,
            HashMap::from([("role".to_string(), json!("owner"))]),
        )
        .unwrap();
        db.flush().unwrap();

        let view = DatabaseGraphView::load(&mut db).unwrap();

        // all_nodes_of_label scans live rids and derives labels on demand.
        let users = view.all_nodes_of_label("User");
        assert_eq!(users.len(), 2);
        let admins = view.all_nodes_of_label("Admin");
        assert_eq!(admins, vec![rid_to_id(admin.0)]);

        // AllNodes(User) -> HasLabel(Admin) -> OutEdges(OWNS) -> OutNodes(Project): only p1.
        let cmd = TraversalCommand {
            version: 1,
            bindings: Default::default(),
            start: StartSpec {
                kind: "AllNodes".into(),
                label: "User".into(),
                key: String::new(),
                value: json!(null),
            },
            steps: vec![
                TraversalStep {
                    action: TraversalAction::HasLabel,
                    labels: Some(vec!["Admin".into()]),
                    ..Default::default()
                },
                TraversalStep {
                    action: TraversalAction::OutEdges,
                    label: Some("OWNS".into()),
                    ..Default::default()
                },
                TraversalStep {
                    action: TraversalAction::OutNodes,
                    label: Some("Project".into()),
                    ..Default::default()
                },
            ],
            collect: CollectSpec::Nodes {
                properties: vec!["id".into()],
                with_edges: None,
            },
        };
        let result = match execute(&view, &cmd).unwrap() {
            CollectResult::Rows(r) => r,
            other => panic!("expected Rows, got {other:?}"),
        };
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["id"], json!("p1"));
    }

    #[test]
    fn graph_view_node_labels_inline_decode() {
        // read_node_all_labels now decodes additional labels inline from the record's
        // label_ref (no second read_node). Verify both branches: a node with extra labels
        // (label_ref = Some) and one without (label_ref = None) report the right label set,
        // and that all_nodes_of_label filters correctly across both.
        let (mut db, _) = make_db_with_schema();
        let admin = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([
                    ("id".to_string(), json!("admin")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let plain = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("plain")),
                    ("name".to_string(), json!("Bob")),
                ]),
            )
            .unwrap();
        db.flush().unwrap();

        let view = DatabaseGraphView::load(&mut db).unwrap();

        // With additional label (label_ref = Some): both labels, primary first.
        let admin_labels = view.node_labels(rid_to_id(admin.0));
        assert_eq!(admin_labels.first().map(String::as_str), Some("User"));
        assert!(admin_labels.iter().any(|l| l == "Admin"));
        assert_eq!(admin_labels.len(), 2);

        // Without additional label (label_ref = None): primary only.
        let plain_labels = view.node_labels(rid_to_id(plain.0));
        assert_eq!(plain_labels, vec!["User".to_string()]);

        // all_nodes_of_label sees the additional label only on the admin node.
        let mut users = view.all_nodes_of_label("User");
        users.sort_unstable();
        let mut expected = vec![rid_to_id(admin.0), rid_to_id(plain.0)];
        expected.sort_unstable();
        assert_eq!(users, expected);
        assert_eq!(view.all_nodes_of_label("Admin"), vec![rid_to_id(admin.0)]);
    }

    #[test]
    fn rollback_across_new_topology_page() {
        // NODE_RECORD_SIZE = 64 → ~63 node slots per page. Inserting past that allocates
        // a 2nd logical node page and bumps node_page_count. Rolling back such a
        // transaction must revert the count (and the persisted header) and stay reopenable.
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let mut db = Database::create(&path).unwrap();

        // Commit a small baseline first.
        for _ in 0..3 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        db.flush().unwrap();
        let baseline = db.count_nodes(None).unwrap();
        assert_eq!(baseline, 3);

        // Transaction: insert enough to spill onto a 2nd node page, then roll back.
        let snap = db.take_snapshot();
        for _ in 0..80 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        assert!(
            db.count_nodes(None).unwrap() > 63,
            "should span 2 node pages"
        );
        db.restore_snapshot(snap);

        // Count reverts, and further allocation still works (counts are consistent).
        assert_eq!(db.count_nodes(None).unwrap(), baseline);
        let r = db.insert_node(1, HashMap::new()).unwrap();
        assert!(db.node_exists(r));
        db.flush().unwrap();

        // Reopen: persisted header count must reflect the post-rollback reality.
        drop(db);
        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.count_nodes(None).unwrap(), baseline + 1);
    }

    #[test]
    fn rollback_across_new_edge_page() {
        // Edge-side counterpart of rollback_across_new_topology_page. alloc/header re-sync
        // are separate functions for nodes vs edges, so cover the edge path too.
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let mut db = Database::create(&path).unwrap();

        // A hub plus a few spokes; baseline edges committed.
        let hub = db.insert_node(1, HashMap::new()).unwrap();
        let mut spokes = Vec::new();
        for _ in 0..3 {
            let n = db.insert_node(1, HashMap::new()).unwrap();
            db.insert_edge(1, hub, n, HashMap::new()).unwrap();
            spokes.push(n);
        }
        db.flush().unwrap();
        let baseline_edges = db.count_edges(None).unwrap();
        assert_eq!(baseline_edges, 3);

        // Transaction: add enough edges to spill onto a 2nd edge page, then roll back.
        let snap = db.take_snapshot();
        for _ in 0..80 {
            db.insert_edge(1, hub, spokes[0], HashMap::new()).unwrap();
        }
        assert!(
            db.count_edges(None).unwrap() > 63,
            "should span 2 edge pages"
        );
        db.restore_snapshot(snap);

        assert_eq!(db.count_edges(None).unwrap(), baseline_edges);
        // Further edge allocation still works after rollback.
        db.insert_edge(1, hub, spokes[1], HashMap::new()).unwrap();
        db.flush().unwrap();

        drop(db);
        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.count_edges(None).unwrap(), baseline_edges + 1);
    }

    #[test]
    fn rollback_unwinds_node_edge_and_property_growth_together() {
        // One transaction that grows node, edge, AND property pages (all three directories),
        // then rolls back. Every directory's root/len lives in the header, which the snapshot
        // reverts wholesale, so the three must unwind together (Phase 2b DoD).
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.into_temp_path().to_path_buf();
        std::fs::remove_file(&path).ok();
        let mut db = Database::create(&path).unwrap();

        let hub = db.insert_node(1, HashMap::new()).unwrap();
        let spoke = db.insert_node(1, HashMap::new()).unwrap();
        db.flush().unwrap();
        let base_nodes = db.count_nodes(None).unwrap();
        let base_edges = db.count_edges(None).unwrap();

        let snap = db.take_snapshot();
        // Grow all three page kinds in one transaction.
        for i in 0..80 {
            let props = HashMap::from([("v".to_string(), json!(format!("node-{i}")))]);
            let n = db.insert_node(1, props).unwrap();
            db.insert_edge(1, hub, n, HashMap::new()).unwrap();
        }
        // Also grow edges off the hub to spill onto a 2nd edge page.
        for _ in 0..80 {
            db.insert_edge(1, hub, spoke, HashMap::new()).unwrap();
        }
        assert!(db.count_nodes(None).unwrap() > base_nodes + 63);
        assert!(db.count_edges(None).unwrap() > base_edges + 63);

        db.restore_snapshot(snap);

        // All three revert to the pre-transaction state.
        assert_eq!(db.count_nodes(None).unwrap(), base_nodes);
        assert_eq!(db.count_edges(None).unwrap(), base_edges);
        // The pre-transaction graph is intact and further growth still works.
        let n = db.insert_node(1, HashMap::new()).unwrap();
        assert!(db.node_exists(n));
        db.flush().unwrap();

        drop(db);
        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.count_nodes(None).unwrap(), base_nodes + 1);
        assert_eq!(db2.count_edges(None).unwrap(), base_edges);
    }

    #[test]
    fn topology_and_properties_interleave_on_the_append_tail() {
        // Directory pages, topology pages, and property pages all share the single append_page
        // counter. Growing topology and writing properties in alternation must not collide:
        // each kind resolves through its own directory regardless of physical interleaving
        // (Phase 2b DoD / review E-3).
        let (mut db, _) = make_db();
        let mut nodes = Vec::new();
        for i in 0..200 {
            let props = HashMap::from([("k".to_string(), json!(format!("val-{i}")))]);
            let n = db.insert_node(1, props).unwrap();
            if i > 0 {
                db.insert_edge(1, nodes[i - 1], n, HashMap::new()).unwrap();
            }
            nodes.push(n);
        }
        // Every node's property reads back correctly despite interleaved topology/property
        // page allocation.
        for (i, &n) in nodes.iter().enumerate() {
            let props = db.get_node_properties(n).unwrap();
            assert_eq!(props.get("k"), Some(&json!(format!("val-{i}"))));
        }
        assert_eq!(db.count_nodes(None).unwrap(), 200);
        assert_eq!(db.count_edges(None).unwrap(), 199);
    }

    /// Reviewer-added (review-2026-06-30f): topology must survive a reopen after growing past
    /// many logical node/edge pages with interleaved property writes. The directory roots and
    /// reused counts persist in the header, so after reopen every node/edge record and property
    /// must still resolve through the rebuilt directories — the persistence counterpart to the
    /// interleave test above (which never closes the file).
    #[test]
    fn topology_and_properties_survive_reopen_after_multipage_growth() {
        let (mut db, path) = make_db();
        let mut nodes = Vec::new();
        // >63 nodes forces several logical node pages; edges force several edge pages.
        for i in 0..300 {
            let props = HashMap::from([("k".to_string(), json!(format!("v-{i}")))]);
            let n = db.insert_node(1, props).unwrap();
            if i > 0 {
                db.insert_edge(1, nodes[i - 1], n, HashMap::new()).unwrap();
            }
            nodes.push(n);
        }
        let node_count = db.count_nodes(None).unwrap();
        let edge_count = db.count_edges(None).unwrap();
        db.flush().unwrap();
        drop(db);

        // Reopen: the stateless TopologyStore rebuilds directories purely from the header.
        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.count_nodes(None).unwrap(), node_count);
        assert_eq!(db2.count_edges(None).unwrap(), edge_count);
        // Every property reads back, including ones on high logical pages.
        for (i, &n) in nodes.iter().enumerate() {
            let props = db2.get_node_properties(n).unwrap();
            assert_eq!(props.get("k"), Some(&json!(format!("v-{i}"))));
        }
        // Growth still works after reopen (counts/roots were restored, not reset).
        let extra = db2.insert_node(1, HashMap::new()).unwrap();
        assert!(db2.node_exists(extra));
        assert_eq!(db2.count_nodes(None).unwrap(), node_count + 1);
    }

    // ---- Phase 4: tier-1 label index ----

    /// A node with an additional label L must be returned by `list_nodes(L)` and counted by
    /// `count_nodes(L)` — the (b) all-labels semantics. Primary-type queries still work too.
    #[test]
    fn label_index_indexes_all_labels_not_just_primary() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        // One plain User, one User that also carries the Admin label.
        let _plain = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let dual = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([("id".to_string(), json!("u2"))]),
            )
            .unwrap();

        // Primary-type query returns both Users.
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 2);
        // Additional-label query returns only the dual-labelled node (the (b) semantics change).
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 1);
        let admins: Vec<_> = db
            .list_nodes(Some("Admin"))
            .unwrap()
            .into_iter()
            .map(|(rid, _)| rid)
            .collect();
        assert_eq!(admins, vec![dual]);
    }

    /// Adding/removing a label moves the node in/out of that label's query result.
    #[test]
    fn label_index_tracks_add_and_remove_label() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        let n = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 0);

        db.add_node_label_by_name(n, "Admin").unwrap();
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 1);
        // Still a User (primary unchanged).
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);

        db.remove_node_label_by_name(n, "Admin").unwrap();
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 0);
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
    }

    /// Deleting a node removes it from every label set it was in.
    #[test]
    fn label_index_delete_removes_from_all_labels() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        let n = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 1);

        db.delete_node(n).unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 0);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 0);
    }

    /// Dynamic-label insert registers the node under every label, including labels minted on the
    /// fly. Verified via the returned assignments' type_ids.
    #[test]
    fn label_index_dynamic_insert_registers_all_labels() {
        let (mut db, _) = make_db_with_schema();
        // "User" is in the schema; "Employee" is minted dynamically.
        let (rid, assignments) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Employee"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();
        let user_id = assignments.get("User").unwrap().id;
        let employee_id = assignments.get("Employee").unwrap().id;
        assert!(assignments["Employee"].created);
        // The node is registered under both its primary (User) and dynamic (Employee) label.
        assert_eq!(
            index::rids_of_type(&db.topo, &mut db.file, user_id).unwrap(),
            vec![rid.0]
        );
        assert_eq!(
            index::rids_of_type(&db.topo, &mut db.file, employee_id).unwrap(),
            vec![rid.0]
        );
    }

    /// The label index must roll back with the data: a transaction that inserts nodes and mutates
    /// labels, then rolls back, leaves every label query as it was before.
    #[test]
    fn label_index_rolls_back_with_the_transaction() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        let base = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        db.flush().unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 0);

        let snap = db.take_snapshot();
        // Insert more Users and give the baseline node an Admin label — all within the tx.
        for i in 0..80 {
            db.insert_node_by_name(
                "User",
                HashMap::from([("id".to_string(), json!(format!("u{i}")))]),
            )
            .unwrap();
        }
        db.add_node_label_by_name(base, "Admin").unwrap();
        assert!(db.count_nodes(Some("User")).unwrap() > 1);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 1);

        db.restore_snapshot(snap);

        // Everything reverts, including the label index.
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 0);
        assert_eq!(
            db.list_nodes(Some("User"))
                .unwrap()
                .into_iter()
                .map(|(r, _)| r)
                .collect::<Vec<_>>(),
            vec![base]
        );
    }

    /// Reopen rebuilds the label index from the header root; queries return the same sets.
    #[test]
    fn label_index_persists_across_reopen() {
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        db.insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        db.insert_node_with_label_names(
            "User",
            vec!["Admin"],
            HashMap::from([("id".to_string(), json!("u2"))]),
        )
        .unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.count_nodes(Some("User")).unwrap(), 2);
        assert_eq!(db2.count_nodes(Some("Admin")).unwrap(), 1);
    }

    /// Reviewer-added (review-2026-07-04a): a stronger, db-level version of the module proptest.
    /// After a deterministic-but-varied sequence of insert / add-label / remove-label / delete,
    /// the label index for every type must equal a brute-force `live_node_rids` filtered by
    /// `get_node_type_ids` — i.e. `rids_of_type` (which now reads the index) can never drift from
    /// the ground truth held in the node records themselves.
    #[test]
    fn label_index_matches_bruteforce_over_all_types_invariant() {
        let (mut db, _) = make_db();
        db.apply_schema(
            "node User { id: String } node Admin { id: String } node Guest { id: String }",
        )
        .unwrap();

        // Mutate labels in a varied pattern: some nodes gain/lose Admin/Guest, some get deleted.
        let mut live: Vec<NodeRid> = Vec::new();
        for i in 0..60 {
            let n = db
                .insert_node_by_name(
                    "User",
                    HashMap::from([("id".to_string(), json!(format!("u{i}")))]),
                )
                .unwrap();
            live.push(n);
            if i % 3 == 0 {
                db.add_node_label_by_name(n, "Admin").unwrap();
            }
            if i % 5 == 0 {
                db.add_node_label_by_name(n, "Guest").unwrap();
            }
            // Periodically remove a label from the most recent node and delete the oldest one,
            // exercising the remove-label and delete paths. Index into `live` after the push, and
            // guard the delete so the two removals never underflow.
            if i % 7 == 0 {
                let last = *live.last().unwrap();
                db.remove_node_label_by_name(last, "Admin").ok();
            }
            if i % 11 == 0 && live.len() > 1 {
                let victim = live.remove(0);
                db.delete_node(victim).unwrap();
            }
        }
        // Flip one surviving node's Admin off then on to stress the delta path.
        let survivor = *live.last().unwrap();
        db.add_node_label_by_name(survivor, "Admin").unwrap();
        db.remove_node_label_by_name(survivor, "Admin").unwrap();

        // Ground truth: for each type_id, brute-force scan every live node's full label set and
        // compare with what the index-backed `rids_of_type` returns.
        let registry = db.load_schema_registry().unwrap();
        let type_ids = [
            registry.node_type_id("User").unwrap(),
            registry.node_type_id("Admin").unwrap(),
            registry.node_type_id("Guest").unwrap(),
        ];
        let all_rids = db.topo.live_node_rids(&mut db.file).unwrap();
        for type_id in type_ids {
            let mut expected: Vec<RecordId> = Vec::new();
            for &rid in &all_rids {
                if db
                    .get_node_type_ids(NodeRid(rid))
                    .unwrap()
                    .contains(&type_id)
                {
                    expected.push(rid);
                }
            }
            let mut got = index::rids_of_type(&db.topo, &mut db.file, type_id).unwrap();
            got.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
            expected.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
            assert_eq!(
                got, expected,
                "label index drifted from brute-force for type {type_id}"
            );
        }
    }

    /// Compares the label index for each type with a brute-force scan of the node records.
    /// Both sides are sorted Vecs, so a duplicate index entry fails just like a missing one.
    fn assert_label_index_matches_bruteforce(db: &mut Database, type_ids: &[u16]) {
        let all_rids = db.topo.live_node_rids(&mut db.file).unwrap();
        for &type_id in type_ids {
            let mut expected: Vec<RecordId> = Vec::new();
            for &rid in &all_rids {
                if db
                    .get_node_type_ids(NodeRid(rid))
                    .unwrap()
                    .contains(&type_id)
                {
                    expected.push(rid);
                }
            }
            let mut got = index::rids_of_type(&db.topo, &mut db.file, type_id).unwrap();
            got.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
            expected.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
            assert_eq!(
                got, expected,
                "label index drifted from brute-force for type {type_id}"
            );
        }
    }

    /// Reviewer-added (review-2026-10-11a): the brute-force invariant on sets large enough to
    /// span several label-index pages (681 entries each). Deleted node slots are reused by later
    /// inserts, so `add_new` is called for RecordIds that were registered before — its "not yet
    /// registered" precondition must hold through delete → slot reuse, or the index would hold
    /// duplicates.
    #[test]
    fn label_index_matches_bruteforce_across_chain_pages_with_slot_reuse() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        let registry = db.load_schema_registry().unwrap();
        let user = registry.node_type_id("User").unwrap();
        let admin = registry.node_type_id("Admin").unwrap();

        let mut live: Vec<NodeRid> = Vec::new();
        for i in 0..1500 {
            let labels = if i % 2 == 0 { vec![admin] } else { vec![] };
            live.push(
                db.insert_node_with_labels(user, labels, HashMap::new())
                    .unwrap(),
            );
        }
        assert_label_index_matches_bruteforce(&mut db, &[user, admin]);

        // Delete 900 nodes spread over every index page, shrinking both sets across page
        // boundaries.
        let mut kept = Vec::new();
        let mut freed = std::collections::HashSet::new();
        for (i, rid) in live.into_iter().enumerate() {
            if i % 5 < 3 {
                db.delete_node(rid).unwrap();
                freed.insert(rid.0);
            } else {
                kept.push(rid);
            }
        }
        assert_label_index_matches_bruteforce(&mut db, &[user, admin]);

        // Grow again; these inserts land on the freed slots.
        let mut reused = 0;
        for i in 0..400 {
            let labels = if i % 3 == 0 { vec![admin] } else { vec![] };
            let rid = db
                .insert_node_with_labels(user, labels, HashMap::new())
                .unwrap();
            if freed.contains(&rid.0) {
                reused += 1;
            }
            kept.push(rid);
        }
        assert!(reused > 0, "the test must exercise slot reuse");
        // Flip the additional label on a spread of nodes (delta path of set_additional_labels).
        for (i, &rid) in kept.iter().enumerate() {
            if i % 4 == 0 {
                db.add_node_label(rid, admin).unwrap();
            } else if i % 4 == 1 {
                db.remove_node_label(rid, admin).unwrap();
            }
        }
        assert_label_index_matches_bruteforce(&mut db, &[user, admin]);
    }

    /// Reviewer-added (review-2026-10-11a): since head insertion, growing a set past a page
    /// boundary rewrites the type's root slot, and a removal can move an entry between two index
    /// pages. A rollback must undo both.
    #[test]
    fn label_index_rolls_back_across_a_head_page_switch() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String }").unwrap();
        let user = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        let mut base: Vec<NodeRid> = Vec::new();
        for _ in 0..600 {
            base.push(db.insert_node(user, HashMap::new()).unwrap());
        }
        db.flush().unwrap();

        let snap = db.take_snapshot();
        // 600 + 200 crosses the 681-entry page boundary, so the chain gets a new head page.
        for _ in 0..200 {
            db.insert_node(user, HashMap::new()).unwrap();
        }
        // Holes on the old page are filled from the new head.
        for &rid in base.iter().take(50) {
            db.delete_node(rid).unwrap();
        }
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 750);
        db.restore_snapshot(snap);

        assert_eq!(db.count_nodes(Some("User")).unwrap(), 600);
        assert_label_index_matches_bruteforce(&mut db, &[user]);
        let mut got: Vec<NodeRid> = db
            .list_nodes(Some("User"))
            .unwrap()
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        got.sort_by_key(|r| (r.0.page_id.0, r.0.slot_id.0));
        base.sort_by_key(|r| (r.0.page_id.0, r.0.slot_id.0));
        assert_eq!(got, base);

        // The index keeps working after the rollback, across the same boundary.
        for _ in 0..200 {
            db.insert_node(user, HashMap::new()).unwrap();
        }
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 800);
        assert_label_index_matches_bruteforce(&mut db, &[user]);
    }

    // ---- Phase 5: tier-2 property index ----

    /// Builds a DB whose `User` type has an `@index` on `email`, plus a plain `name` field.
    fn make_db_with_indexed_schema() -> (Database, u16) {
        let (mut db, _) = make_db();
        db.apply_schema("node User { email: String @index  name: String }")
            .unwrap();
        let type_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        (db, type_id)
    }

    /// `find_all_nodes` / `find_node` on an `@index` field return the same results a full scan
    /// would, over a dataset large enough that a scan would be wasteful.
    #[test]
    fn property_index_find_agrees_with_scan() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let mut target = Vec::new();
        for i in 0..300 {
            let email = if i % 50 == 0 { "dup@x" } else { "u" };
            let props = HashMap::from([
                ("email".to_string(), json!(format!("{email}{i}"))),
                ("name".to_string(), json!("n")),
            ]);
            // Make a few nodes share an exact email to test multi-result find.
            let props = if i % 50 == 0 {
                HashMap::from([
                    ("email".to_string(), json!("dup@x")),
                    ("name".to_string(), json!("n")),
                ])
            } else {
                props
            };
            let rid = db.insert_node_by_name("User", props).unwrap();
            if i % 50 == 0 {
                target.push(rid.0);
            }
        }
        // Indexed lookup of the shared value returns exactly the nodes that have it.
        let path = PropertyPath::from("email");
        let mut got = db.find_all_nodes(type_id, &path, &json!("dup@x")).unwrap();
        let mut scan =
            index::find_all(&db.topo, &mut db.file, type_id, &path, &json!("dup@x")).unwrap();
        got.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
        scan.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
        assert_eq!(got, scan);
        assert_eq!(got.len(), 6); // i = 0,50,100,150,200,250
                                  // A unique value returns a single node; an absent value returns none.
        assert!(db
            .find_node(type_id, &path, &json!("u1"))
            .unwrap()
            .is_some());
        assert!(db
            .find_node(type_id, &path, &json!("nope"))
            .unwrap()
            .is_none());
    }

    /// The planner accepts nested `PropertyPath::Path` keys; non-scalar / None resolve to no
    /// match (partial-index semantics). Here the path is unindexed, exercising the nested scan
    /// fallback (nested `@index` declaration is out of scope; the API handles nested keys).
    #[test]
    fn property_index_nested_path_via_scan() {
        let (mut db, _) = make_db();
        db.apply_schema("node Person { profile: Json }").unwrap();
        let type_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("Person")
            .unwrap();
        db.insert_node_by_name(
            "Person",
            HashMap::from([("profile".to_string(), json!({"city": "Tokyo"}))]),
        )
        .unwrap();
        db.insert_node_by_name(
            "Person",
            HashMap::from([("profile".to_string(), json!({"city": "Osaka"}))]),
        )
        .unwrap();
        // Array-valued / missing terminal → excluded.
        db.insert_node_by_name(
            "Person",
            HashMap::from([("profile".to_string(), json!({"city": ["A", "B"]}))]),
        )
        .unwrap();

        let path = PropertyPath::Path {
            path: vec!["profile".to_string(), "city".to_string()],
        };
        // Nested scalar lookup resolves the path and matches only the exact scalar.
        let tokyo = db.find_all_nodes(type_id, &path, &json!("Tokyo")).unwrap();
        assert_eq!(tokyo.len(), 1);
        let osaka = db.find_all_nodes(type_id, &path, &json!("Osaka")).unwrap();
        assert_eq!(osaka.len(), 1);
        // A scalar query never matches the node whose `city` resolved to an array.
        let miss = db.find_all_nodes(type_id, &path, &json!("A")).unwrap();
        assert!(miss.is_empty());
    }

    /// Updating an indexed property moves the node from the old value to the new one.
    #[test]
    fn property_index_tracks_updates() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let n = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!("old@x")),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        let path = PropertyPath::from("email");
        assert_eq!(
            db.find_node(type_id, &path, &json!("old@x")).unwrap(),
            Some(n.0)
        );

        db.update_node_properties(
            n,
            HashMap::from([
                ("email".to_string(), json!("new@x")),
                ("name".to_string(), json!("n")),
            ]),
        )
        .unwrap();
        assert!(db
            .find_node(type_id, &path, &json!("old@x"))
            .unwrap()
            .is_none());
        assert_eq!(
            db.find_node(type_id, &path, &json!("new@x")).unwrap(),
            Some(n.0)
        );
    }

    /// Deleting a node removes it from the property index.
    #[test]
    fn property_index_delete_removes_entry() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let n = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!("a@x")),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        let path = PropertyPath::from("email");
        assert!(db
            .find_node(type_id, &path, &json!("a@x"))
            .unwrap()
            .is_some());
        db.delete_node(n).unwrap();
        assert!(db
            .find_node(type_id, &path, &json!("a@x"))
            .unwrap()
            .is_none());
    }

    /// The property index rolls back with the transaction: inserts/updates within a tx vanish on
    /// `restore_snapshot`, and the header root reverts.
    #[test]
    fn property_index_rolls_back_with_the_transaction() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let base = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!("base@x")),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        db.flush().unwrap();
        let path = PropertyPath::from("email");

        let snap = db.take_snapshot();
        for i in 0..50 {
            db.insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!(format!("e{i}@x"))),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        }
        db.update_node_properties(
            base,
            HashMap::from([
                ("email".to_string(), json!("changed@x")),
                ("name".to_string(), json!("n")),
            ]),
        )
        .unwrap();
        assert!(db
            .find_node(type_id, &path, &json!("e0@x"))
            .unwrap()
            .is_some());
        assert!(db
            .find_node(type_id, &path, &json!("changed@x"))
            .unwrap()
            .is_some());

        db.restore_snapshot(snap);

        // Everything reverts: the tx inserts are gone and base keeps its original email.
        assert!(db
            .find_node(type_id, &path, &json!("e0@x"))
            .unwrap()
            .is_none());
        assert!(db
            .find_node(type_id, &path, &json!("changed@x"))
            .unwrap()
            .is_none());
        assert_eq!(
            db.find_node(type_id, &path, &json!("base@x")).unwrap(),
            Some(base.0)
        );
    }

    /// Reopen restores the index and the schema's `indexed` flags; queries still hit the index.
    #[test]
    fn property_index_persists_across_reopen() {
        let (mut db, path_db) = make_db();
        db.apply_schema("node User { email: String @index  name: String }")
            .unwrap();
        let n = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!("keep@x")),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path_db).unwrap();
        let type_id = db2
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        let path = PropertyPath::from("email");
        assert_eq!(
            db2.find_node(type_id, &path, &json!("keep@x")).unwrap(),
            Some(n.0)
        );
        // The `indexed` flag survives: the schema text round-trips with @index.
        assert!(db2.get_schema_text().unwrap().contains("@index"));
    }

    /// `find_node_by` on an *unindexed* field still works via the scan fallback.
    #[test]
    fn property_index_unindexed_falls_back_to_scan() {
        let (mut db, _type_id) = make_db_with_indexed_schema();
        db.insert_node_by_name(
            "User",
            HashMap::from([
                ("email".to_string(), json!("e@x")),
                ("name".to_string(), json!("Alice")),
            ]),
        )
        .unwrap();
        // `name` is not indexed; the planner must fall back to a scan and still find it.
        let view = DatabaseGraphView::load(&mut db).unwrap();
        assert!(view.find_node_by("User", "name", &json!("Alice")).is_some());
    }

    /// Reviewer-added (review-2026-07-05a): `is_indexable_value`'s partial-index exclusion must
    /// hold even when a non-scalar reaches the indexed field's *value* through the low-level
    /// `insert_node` API, which bypasses `validate_properties`'s schema type check. An array
    /// value must be silently excluded from the index (not indexed, not a crash), and the node
    /// must still be reachable via the scan path since `find_all_nodes` falls back whenever the
    /// index has no entry.
    #[test]
    fn property_index_excludes_non_scalar_value_reaching_indexed_field_via_low_level_api() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        // Bypass validate_properties (which insert_node_by_name would run) by calling the
        // low-level insert_node directly with an array value in the indexed `email` field.
        let n = db
            .insert_node(
                type_id,
                HashMap::from([
                    ("email".to_string(), json!(["not", "a", "scalar"])),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();

        let path = PropertyPath::from("email");
        // The array value must not appear in the index for any array-shaped query...
        let hits = db
            .find_all_nodes(type_id, &path, &json!(["not", "a", "scalar"]))
            .unwrap();
        assert!(
            hits.is_empty(),
            "a non-scalar value must never be added to the tier-2 index"
        );
        // ...and the node's email must not spuriously match any scalar value either.
        assert!(db
            .find_node(type_id, &path, &json!("not"))
            .unwrap()
            .is_none());
        // The node itself is still reachable via the ordinary property read (index exclusion
        // does not corrupt the node's actual stored properties).
        assert_eq!(
            db.get_node_properties(n).unwrap().get("email"),
            Some(&json!(["not", "a", "scalar"]))
        );
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(50))]
        /// For a random sequence of insert / update-property / delete over an `@index` field, the
        /// index-backed `find_all_nodes` must agree with a brute-force `resolve`-filter over every
        /// live node — for every value queried.
        #[test]
        fn property_index_matches_bruteforce_invariant(
            ops in proptest::collection::vec(
                // (op: 0=insert,1=update,2=delete, node slot 0..8, value 0..4)
                (0u8..3, 0usize..8, 0u8..4),
                1..120,
            )
        ) {
            let (mut db, type_id) = make_db_with_indexed_schema();
            let path = PropertyPath::from("email");
            // Track live nodes by a stable test index → NodeRid.
            let mut nodes: std::collections::HashMap<usize, NodeRid> = std::collections::HashMap::new();
            let val = |v: u8| json!(format!("v{v}"));

            for (op, slot, v) in ops {
                match op {
                    0 => {
                        // Insert (replace any existing node at this slot to keep it simple).
                        if let Some(old) = nodes.remove(&slot) {
                            db.delete_node(old).unwrap();
                        }
                        let n = db.insert_node_by_name(
                            "User",
                            HashMap::from([
                                ("email".to_string(), val(v)),
                                ("name".to_string(), json!("n")),
                            ]),
                        ).unwrap();
                        nodes.insert(slot, n);
                    }
                    1 => {
                        if let Some(&n) = nodes.get(&slot) {
                            db.update_node_properties(
                                n,
                                HashMap::from([
                                    ("email".to_string(), val(v)),
                                    ("name".to_string(), json!("n")),
                                ]),
                            ).unwrap();
                        }
                    }
                    _ => {
                        if let Some(n) = nodes.remove(&slot) {
                            db.delete_node(n).unwrap();
                        }
                    }
                }
            }

            // For each possible value, index result == brute-force scan result.
            let all_rids = db.topo.live_node_rids(&mut db.file).unwrap();
            for v in 0u8..4 {
                let value = val(v);
                let mut expected = Vec::new();
                for &rid in &all_rids {
                    let props = db.get_node_properties_raw(rid).unwrap();
                    if path.resolve(&props).is_some_and(|x| *x == value) {
                        expected.push(rid);
                    }
                }
                let mut got = db.find_all_nodes(type_id, &path, &value).unwrap();
                got.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
                expected.sort_by_key(|r| (r.page_id.0, r.slot_id.0));
                prop_assert_eq!(got, expected, "property index drifted for value {}", v);
            }
        }
    }

    // ---- Phase 6: tier-3 unique constraint ----

    /// Builds a DB whose `User.email` is `@unique` (plus a plain `name`).
    fn make_db_with_unique_schema() -> (Database, u16) {
        let (mut db, _) = make_db();
        db.apply_schema("node User { email: String @unique  name: String }")
            .unwrap();
        let type_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        (db, type_id)
    }

    fn user(email: &str) -> HashMap<String, Value> {
        HashMap::from([
            ("email".to_string(), json!(email)),
            ("name".to_string(), json!("n")),
        ])
    }

    /// A second node with a duplicate `@unique` value is rejected, and the DB is unchanged.
    #[test]
    fn unique_rejects_duplicate_insert() {
        let (mut db, type_id) = make_db_with_unique_schema();
        let first = db.insert_node_by_name("User", user("a@x")).unwrap();
        let err = db.insert_node_by_name("User", user("a@x"));
        assert!(matches!(err, Err(GraphError::UniqueViolation { .. })));
        // The DB is unchanged: still exactly one User with a@x, and it is `first`.
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        let path = PropertyPath::from("email");
        assert_eq!(
            db.find_node(type_id, &path, &json!("a@x")).unwrap(),
            Some(first.0)
        );
    }

    /// A `@unique` field is also queryable via the index (it is indexed too).
    #[test]
    fn unique_field_is_indexed() {
        let (mut db, type_id) = make_db_with_unique_schema();
        let n = db.insert_node_by_name("User", user("q@x")).unwrap();
        let path = PropertyPath::from("email");
        assert!(db.is_path_indexed(type_id, &path));
        assert_eq!(
            db.find_node(type_id, &path, &json!("q@x")).unwrap(),
            Some(n.0)
        );
    }

    /// Updating to a value another node has fails; to a fresh value succeeds; to the node's own
    /// current value is a no-op success (self-exclusion).
    #[test]
    fn unique_update_enforces_and_self_excludes() {
        let (mut db, _type_id) = make_db_with_unique_schema();
        let a = db.insert_node_by_name("User", user("a@x")).unwrap();
        let b = db.insert_node_by_name("User", user("b@x")).unwrap();

        // b → a@x collides with a.
        assert!(matches!(
            db.update_node_properties(b, user("a@x")),
            Err(GraphError::UniqueViolation { .. })
        ));
        // b → its own current value b@x is fine (self-exclusion).
        db.update_node_properties(b, user("b@x")).unwrap();
        // b → a fresh value is fine.
        db.update_node_properties(b, user("c@x")).unwrap();
        // a is untouched by all of the above.
        assert_eq!(
            db.get_node_properties(a).unwrap().get("email"),
            Some(&json!("a@x"))
        );
    }

    /// Deleting a node frees its unique value for reuse.
    #[test]
    fn unique_delete_frees_value() {
        let (mut db, _type_id) = make_db_with_unique_schema();
        let a = db.insert_node_by_name("User", user("a@x")).unwrap();
        // Duplicate insert fails while `a` holds a@x.
        assert!(db.insert_node_by_name("User", user("a@x")).is_err());
        db.delete_node(a).unwrap();
        // After delete the value is free: insert now succeeds.
        assert!(db.insert_node_by_name("User", user("a@x")).is_ok());
    }

    /// Missing / non-scalar `@unique` values are unconstrained (partial semantics): two nodes
    /// that both omit the unique field insert fine.
    #[test]
    fn unique_absent_value_is_unconstrained() {
        let (mut db, _) = make_db();
        // No schema validation here; use the low-level insert with the unique field absent.
        db.apply_schema("node User { email: String @unique  name: String }")
            .unwrap();
        let type_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        // Insert two nodes of `User` with no `email` property at all (low-level, bypassing
        // name-based validation), so the unique field resolves to None for both.
        db.insert_node(type_id, HashMap::from([("name".to_string(), json!("x"))]))
            .unwrap();
        db.insert_node(type_id, HashMap::from([("name".to_string(), json!("y"))]))
            .unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 2);
    }

    /// Reviewer-added (review-2026-07-09a): the same absent-value scenario, but reached through
    /// the realistic high-level `insert_node_by_name` path (schema-validated) rather than the
    /// low-level `insert_node`. Confirms `validate_properties` does not itself require a declared
    /// field to be present, so the low-level exercise in `unique_absent_value_is_unconstrained`
    /// was not testing an unreachable/unfair state — the same partial semantics are reachable via
    /// the API applications actually call.
    #[test]
    fn unique_absent_value_is_unconstrained_via_high_level_api() {
        let (mut db, _type_id) = make_db_with_unique_schema();
        // Two nodes inserted via the schema-validated path, both omitting the `@unique` `email`
        // field entirely.
        db.insert_node_by_name("User", HashMap::from([("name".to_string(), json!("x"))]))
            .unwrap();
        db.insert_node_by_name("User", HashMap::from([("name".to_string(), json!("y"))]))
            .unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 2);
    }

    /// A rejected insert (or a whole transaction) rolls back cleanly: the unique value is released.
    #[test]
    fn unique_releases_value_on_rollback() {
        let (mut db, _type_id) = make_db_with_unique_schema();
        db.insert_node_by_name("User", user("base@x")).unwrap();
        db.flush().unwrap();

        let snap = db.take_snapshot();
        let n = db.insert_node_by_name("User", user("tx@x")).unwrap();
        assert!(db.node_exists(n));
        // While tx@x is held, a duplicate fails.
        assert!(db.insert_node_by_name("User", user("tx@x")).is_err());

        db.restore_snapshot(snap);

        // After rollback the value is free: insert with tx@x now succeeds.
        assert!(db.insert_node_by_name("User", user("tx@x")).is_ok());
    }

    // ---- A-1: free-slot hint (insertion O(1)) ----

    /// After a long run of inserts, the node free-slot hint tracks the last (nearly full) page,
    /// which is the observable proof that alloc starts its scan near the end instead of from page
    /// 0 every time (the O(n²) → O(n) fix). If the hint didn't advance it would sit at 0 and each
    /// insert would re-scan all prior full pages.
    #[test]
    fn insert_advances_free_page_hint_instead_of_rescanning() {
        let (mut db, _) = make_db();
        // ~63 node slots per page; 700 nodes spans ~12 pages.
        for _ in 0..700 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        let count = db.file.header.node_page_count;
        let hint = db.file.header.node_first_free_page;
        assert!(count >= 11, "expected several node pages, got {count}");
        // The hint sits on the last page (the only one with free space), not back at 0.
        assert_eq!(hint, count - 1, "hint should track the last page");
    }

    /// Reviewer-added (review-2026-07-11a): design §6 DoD asks for a deterministic scan-count
    /// proof of O(1) amortized insertion, not just the hint's final resting place. This pins the
    /// stronger invariant directly: under back-to-back inserts (no interleaved deletes), the hint
    /// is monotonically non-decreasing after every single insert, and it strictly advances at
    /// least once per page filled (~63 slots). A hint that ever regressed, or that stayed frozen
    /// while many pages filled, would mean the allocator silently fell back to rescanning from an
    /// earlier point — the exact O(n^2) behavior this feature exists to remove.
    #[test]
    fn insert_hint_is_monotonic_and_advances_at_page_granularity() {
        let (mut db, _) = make_db();
        let mut last_hint = 0u32;
        let mut advances = 0u32;
        for _ in 0..700 {
            db.insert_node(1, HashMap::new()).unwrap();
            let hint = db.file.header.node_first_free_page;
            assert!(
                hint >= last_hint,
                "hint regressed from {last_hint} to {hint} during a pure-insert run"
            );
            if hint > last_hint {
                advances += 1;
            }
            last_hint = hint;
        }
        // 700 nodes at ~63/page fills ~11 pages; the hint must have advanced close to once per
        // page (not once total, which would mean it froze after the very first page).
        let pages = db.file.header.node_page_count;
        assert!(
            advances + 2 >= pages,
            "hint advanced only {advances} times across {pages} pages filled — looks frozen"
        );
    }

    /// Freeing a slot backs the hint down so the freed space is reused before appending new pages.
    #[test]
    fn free_backs_off_hint_and_reuses_slot() {
        let (mut db, _) = make_db();
        let mut rids = Vec::new();
        for _ in 0..200 {
            rids.push(db.insert_node(1, HashMap::new()).unwrap());
        }
        let pages_before = db.file.header.node_page_count;
        // Delete a node on an early (full) page; the hint must back down to it.
        let victim = rids[10];
        let victim_page = victim.0.page_id.0;
        db.delete_node(victim).unwrap();
        assert!(db.file.header.node_first_free_page <= victim_page);
        // The next insert reuses the freed slot on that early page — no new page appended.
        let reused = db.insert_node(1, HashMap::new()).unwrap();
        assert_eq!(
            reused.0.page_id.0, victim_page,
            "freed slot should be reused"
        );
        assert_eq!(db.file.header.node_page_count, pages_before, "no new page");
    }

    /// The hint rides the WAL: a transaction that grows pages (advancing the hint) reverts the
    /// hint on rollback along with the data.
    #[test]
    fn free_page_hint_reverts_on_rollback() {
        let (mut db, _) = make_db();
        for _ in 0..80 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        db.flush().unwrap();
        let hint_before = db.file.header.node_first_free_page;
        let count_before = db.file.header.node_page_count;

        let snap = db.take_snapshot();
        for _ in 0..200 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        assert!(db.file.header.node_first_free_page > hint_before);
        db.restore_snapshot(snap);
        assert_eq!(db.file.header.node_first_free_page, hint_before);
        assert_eq!(db.file.header.node_page_count, count_before);
    }

    /// Reopen restores the hint from the header, so inserts continue from the right page.
    #[test]
    fn free_page_hint_persists_across_reopen() {
        let (mut db, path) = make_db();
        for _ in 0..300 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        let hint = db.file.header.node_first_free_page;
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.file.header.node_first_free_page, hint);
        // Insert still works and lands on the last page (hint honored, not a fresh page each time).
        let count_before = db2.file.header.node_page_count;
        db2.insert_node(1, HashMap::new()).unwrap();
        assert_eq!(db2.file.header.node_page_count, count_before);
    }

    /// A corrupt hint (past the page count) must not crash: the clamp makes alloc fall back to
    /// appending a page rather than reading out of range.
    #[test]
    fn corrupt_free_page_hint_does_not_crash() {
        let (mut db, _) = make_db();
        for _ in 0..80 {
            db.insert_node(1, HashMap::new()).unwrap();
        }
        // Corrupt the hint far past the page count.
        db.file.header.node_first_free_page = 9_999_999;
        db.file.write_header().unwrap();
        // Insert must still succeed (clamp → scan empty range → append), no panic.
        let r = db.insert_node(1, HashMap::new()).unwrap();
        assert!(db.node_exists(r));
    }

    /// Property free-slot hint: mixed small/large values keep waste bounded — a page the hint
    /// stopped at (because it still had >= threshold free) is reused by a later small value.
    #[test]
    fn property_hint_bounds_waste_on_mixed_sizes() {
        let (mut db, _) = make_db();
        // A big value (~half a page) then a small one, repeatedly. The small values should pack
        // into the tails the hint left open rather than each taking a fresh page.
        let big = "x".repeat(PAGE_SIZE / 2);
        for i in 0..40 {
            let mut props = HashMap::new();
            props.insert("v".to_string(), json!(format!("{big}{i}")));
            db.insert_node(1, props).unwrap();
            let mut small = HashMap::new();
            small.insert("v".to_string(), json!(i));
            db.insert_node(1, small).unwrap();
        }
        // If every value took its own page we'd have ~80 property pages; packing keeps it well
        // under that. (Two ~half-page values don't share, but small values fill tails.)
        let prop_pages = db.file.header.property_dir_len;
        assert!(
            prop_pages < 80,
            "waste not bounded: {prop_pages} property pages for 80 values"
        );
        // All values read back correctly (no corruption from the hint logic).
        assert_eq!(db.count_nodes(None).unwrap(), 80);
    }

    // ---- A-2: property-store space reclaim (design docs/review-request-2026-07-12a) ----

    /// Helper: a property map whose serialized form is a few hundred bytes, so ~10 fit per slotted
    /// page — big enough that reclaiming pages is observable, small enough to stay slotted.
    fn midsize_props(tag: usize) -> HashMap<String, Value> {
        let mut m = HashMap::new();
        m.insert("v".to_string(), json!("y".repeat(300)));
        m.insert("tag".to_string(), json!(tag));
        m
    }

    /// Deleting nodes reclaims their property space: after deleting everything and re-inserting the
    /// same volume, the property page count does not grow (freed pages are reused, not leaked).
    #[test]
    fn delete_reclaims_property_space() {
        let (mut db, _) = make_db();
        let mut rids = Vec::new();
        for i in 0..200 {
            rids.push(db.insert_node(1, midsize_props(i)).unwrap());
        }
        let pages_after_insert = db.file.header.property_dir_len;
        for rid in &rids {
            db.delete_node(*rid).unwrap();
        }
        // Re-insert the same volume; the reclaimed pages must be reused, not appended.
        for i in 0..200 {
            db.insert_node(1, midsize_props(i)).unwrap();
        }
        assert_eq!(
            db.file.header.property_dir_len, pages_after_insert,
            "re-insert after delete grew property pages — space was leaked, not reclaimed"
        );
    }

    /// A large-blob property (multi-page chain) is reclaimed on delete: its logical pages return to
    /// the free-list and are reused by the next large blob, keeping the page count stable.
    #[test]
    fn blob_chain_pages_return_to_free_list() {
        let (mut db, _) = make_db();
        let big = "z".repeat(PAGE_SIZE * 3);
        let mut props = HashMap::new();
        props.insert("blob".to_string(), json!(big.clone()));
        let rid = db.insert_node(1, props.clone()).unwrap();
        let pages_after = db.file.header.property_dir_len;
        assert!(pages_after >= 3, "expected a multi-page chain");
        db.delete_node(rid).unwrap();
        // The next equally-large blob must reuse the freed chain pages, not append fresh ones.
        db.insert_node(1, props).unwrap();
        assert_eq!(
            db.file.header.property_dir_len, pages_after,
            "chain pages were not returned to the free-list"
        );
    }

    /// Updating a node's properties frees the old value's space (O-4): repeated updates on the same
    /// node do not grow the property page count without bound.
    #[test]
    fn update_frees_old_property() {
        let (mut db, _) = make_db();
        let rid = db.insert_node(1, midsize_props(0)).unwrap();
        let pages_after_first = db.file.header.property_dir_len;
        // Many updates; each writes a new value and must free the previous one.
        for i in 1..100 {
            db.update_node_properties(rid, midsize_props(i)).unwrap();
        }
        // Without O-4's fix this would grow ~1 page per few updates; with it the freed pages cycle.
        assert!(
            db.file.header.property_dir_len <= pages_after_first + 1,
            "update leaked old property pages: {} started at {}",
            db.file.header.property_dir_len,
            pages_after_first
        );
        // The latest value is intact.
        assert_eq!(db.get_node_properties(rid).unwrap(), midsize_props(99));
    }

    /// A freed logical page sits on the free-list carrying the FREE_PAGE_MARKER; the ordinary
    /// allocator scan must skip it (it's not a live SlottedPage) — a normal insert while the page
    /// is free must not land on it and clobber the free-list link. Then a pop claims it cleanly.
    /// (Regression for the review-2026-07-12b Should-fix.)
    #[test]
    fn free_listed_page_is_skipped_then_reused_cleanly() {
        let (mut db, _) = make_db();
        // Fill one page's worth of midsize values, then delete them all so the page fully empties
        // and is pushed onto the free-list.
        let mut rids = Vec::new();
        for i in 0..12 {
            rids.push(db.insert_node(1, midsize_props(i)).unwrap());
        }
        let target_page = rids[0].0.page_id.0; // first property page
        for rid in &rids {
            db.delete_node(*rid).unwrap();
        }
        // The emptied page should now be the free-list head.
        assert_eq!(
            db.file.header.property_free_list_head, target_page,
            "fully-emptied page should be on the free-list"
        );
        // The next property insert pops that page and reuses it — page count unchanged, and the
        // value reads back correctly (no free-list-link corruption).
        let pages_before = db.file.header.property_dir_len;
        let reused = db.insert_node(1, midsize_props(999)).unwrap();
        assert_eq!(
            db.file.header.property_dir_len, pages_before,
            "reused a free-listed page, so no new page"
        );
        assert_eq!(db.get_node_properties(reused).unwrap(), midsize_props(999));
        // Free-list is now empty again (single freed page consumed).
        assert_eq!(
            db.file.header.property_free_list_head,
            crate::storage::file::NO_FREE_PAGE
        );
    }

    /// M-1 regression (review-2026-07-12d): deleting a node with a self-loop edge carrying a
    /// **chain** (>4 KB) property must succeed. The self-loop appears in both out_edges and
    /// in_edges; before the cascade dedup + free idempotence this double-freed the chain and failed
    /// with StorageCorrupted(65535), leaving the node half-deleted.
    #[test]
    fn delete_node_with_self_loop_chain_property_reclaims() {
        let (mut db, _) = make_db();
        let n = db.insert_node(1, HashMap::new()).unwrap();
        let mut props = HashMap::new();
        props.insert("blob".to_string(), json!("z".repeat(PAGE_SIZE * 3)));
        db.insert_edge(1, n, n, props).unwrap(); // self-loop with a chain property
        let pages_with = db.file.header.property_dir_len;
        assert!(pages_with >= 3, "expected a multi-page chain property");
        // Must not error (was StorageCorrupted(65535) before the fix).
        db.delete_node(n).unwrap();
        assert!(!db.node_exists(n));
        // The chain pages were reclaimed exactly once: a fresh equally-large blob reuses them.
        let m = db.insert_node(1, HashMap::new()).unwrap();
        let mut props2 = HashMap::new();
        props2.insert("blob".to_string(), json!("w".repeat(PAGE_SIZE * 3)));
        db.insert_edge(1, m, m, props2).unwrap();
        assert!(
            db.file.header.property_dir_len <= pages_with,
            "self-loop chain pages were not reclaimed cleanly"
        );
    }

    /// M-1 regression: same for a self-loop edge with a **slotted** (small) property. Before the
    /// fix the second cascade visit pushed the emptied page onto the free-list twice (a cycle);
    /// after the fix the free-list stays acyclic and later inserts read back correctly.
    #[test]
    fn delete_node_with_self_loop_slotted_property_keeps_free_list_acyclic() {
        let (mut db, _) = make_db();
        let n = db.insert_node(1, HashMap::new()).unwrap();
        let mut props = HashMap::new();
        props.insert("role".to_string(), json!("self"));
        db.insert_edge(1, n, n, props).unwrap(); // self-loop with a slotted property
        db.delete_node(n).unwrap();
        assert!(!db.node_exists(n));
        // Insert several fresh nodes with properties; if the free-list had a cycle, allocation would
        // loop or reuse a page twice and corrupt reads. All must read back correctly.
        for i in 0..20 {
            let r = db.insert_node(1, midsize_props(i)).unwrap();
            assert_eq!(db.get_node_properties(r).unwrap(), midsize_props(i));
        }
    }

    /// T-2 (review-2026-07-12d): double-free where the page fully empties (so it's free-listed),
    /// then free the same RID again — must be a no-op for both slotted and chain RIDs, not a second
    /// free-list push.
    #[test]
    fn double_free_page_empty_is_a_noop() {
        use crate::storage::value::PropertyStore;
        let (mut db, _) = make_db();
        // Slotted, sole value on its page → page empties and free-lists on first free.
        let mut small = HashMap::new();
        small.insert("v".to_string(), json!("only"));
        let ps = PropertyStore::write(&mut db.file, &small).unwrap();
        // Chain (>4 KB) → its own pages.
        let mut big = HashMap::new();
        big.insert("v".to_string(), json!("z".repeat(PAGE_SIZE * 2)));
        let pc = PropertyStore::write(&mut db.file, &big).unwrap();

        PropertyStore::free(&mut db.file, ps).unwrap();
        PropertyStore::free(&mut db.file, ps).unwrap(); // no-op, no second push
        PropertyStore::free(&mut db.file, pc).unwrap();
        PropertyStore::free(&mut db.file, pc).unwrap(); // no-op, no StorageCorrupted

        // The free-list is acyclic and usable: fresh writes read back correctly.
        for i in 0..10 {
            let r = PropertyStore::write(&mut db.file, &midsize_props(i)).unwrap();
            let got: HashMap<String, Value> = PropertyStore::read(&mut db.file, r).unwrap();
            assert_eq!(got, midsize_props(i));
        }
    }

    /// Reading a property whose slot was freed (stale RID) yields PropertySlotFreed, distinct from
    /// StorageCorrupted — freeing is an expected state, not corruption.
    #[test]
    fn read_freed_slot_is_property_slot_freed() {
        use crate::storage::value::PropertyStore;
        let (mut db, _) = make_db();
        // A single small value on a slotted page, then free it directly and re-read the RID.
        let mut props = HashMap::new();
        props.insert("v".to_string(), json!("small"));
        let pref = PropertyStore::write(&mut db.file, &props).unwrap();
        PropertyStore::free(&mut db.file, pref).unwrap();
        match PropertyStore::read(&mut db.file, pref) {
            Err(GraphError::PropertySlotFreed) => {}
            other => panic!("expected PropertySlotFreed, got {other:?}"),
        }
    }

    /// Double-free of a property RID is an idempotent no-op (O-5), not an error or corruption.
    #[test]
    fn double_free_property_is_a_noop() {
        use crate::storage::value::PropertyStore;
        let (mut db, _) = make_db();
        let mut a = HashMap::new();
        a.insert("v".to_string(), json!("A"));
        let mut b = HashMap::new();
        b.insert("v".to_string(), json!("B"));
        let pa = PropertyStore::write(&mut db.file, &a).unwrap();
        let pb = PropertyStore::write(&mut db.file, &b).unwrap();
        PropertyStore::free(&mut db.file, pa).unwrap();
        // Second free of the same slot must not error, and must not touch the live neighbor `pb`.
        PropertyStore::free(&mut db.file, pa).unwrap();
        assert_eq!(PropertyStore::read(&mut db.file, pb).unwrap(), b);
    }

    /// Property reclaim rides the WAL: freeing inside a transaction reverts the free-list head (and
    /// the freed bytes) on rollback, so the value is live again.
    #[test]
    fn free_reverts_on_rollback() {
        use crate::storage::value::PropertyStore;
        let (mut db, _) = make_db();
        let mut props = HashMap::new();
        props.insert("v".to_string(), json!("y".repeat(300)));
        let pref = PropertyStore::write(&mut db.file, &props).unwrap();
        db.flush().unwrap();
        let head_before = db.file.header.property_free_list_head;

        let snap = db.take_snapshot();
        PropertyStore::free(&mut db.file, pref).unwrap();
        assert_ne!(db.file.header.property_free_list_head, head_before);
        db.restore_snapshot(snap);
        // After rollback the free-list head is back and the value reads correctly again.
        assert_eq!(db.file.header.property_free_list_head, head_before);
        assert_eq!(PropertyStore::read(&mut db.file, pref).unwrap(), props);
    }

    /// Freed property space stays freed across flush+reopen: the free-list head persists in the
    /// header, so a reopened DB reuses the page rather than appending.
    #[test]
    fn free_persists_across_reopen() {
        let (mut db, path) = make_db();
        let mut rids = Vec::new();
        for i in 0..12 {
            rids.push(db.insert_node(1, midsize_props(i)).unwrap());
        }
        for rid in &rids {
            db.delete_node(*rid).unwrap();
        }
        let head = db.file.header.property_free_list_head;
        let pages = db.file.header.property_dir_len;
        assert_ne!(head, crate::storage::file::NO_FREE_PAGE);
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        assert_eq!(db2.file.header.property_free_list_head, head);
        // A fresh insert reuses a freed page — property page count does not grow.
        db2.insert_node(1, midsize_props(0)).unwrap();
        assert!(db2.file.header.property_dir_len <= pages);
    }

    #[test]
    fn insert_node_and_read_properties() {
        let (mut db, _) = make_db();
        let props = HashMap::from([
            ("id".to_string(), json!("u1")),
            ("name".to_string(), json!("Alice")),
            ("age".to_string(), json!(30)),
        ]);
        let rid = db.insert_node(1, props.clone()).unwrap();
        let loaded = db.get_node_properties(rid).unwrap();
        assert_eq!(props, loaded);
    }

    #[test]
    fn insert_edge_and_traverse() {
        let (mut db, _) = make_db();
        let n1 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let n2 = db
            .insert_node(2, HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();
        let edge_props = HashMap::from([("role".to_string(), json!("owner"))]);
        let eid = db.insert_edge(1, n1, n2, edge_props.clone()).unwrap();

        let out: Vec<_> = db.topo.collect_out_edges(&mut db.file, n1.0).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, eid.0);

        let loaded = db.get_edge_properties(eid).unwrap();
        assert_eq!(edge_props, loaded);
    }

    #[test]
    fn delete_node_cascades_edges() {
        let (mut db, _) = make_db();
        let n1 = db.insert_node(1, HashMap::new()).unwrap();
        let n2 = db.insert_node(2, HashMap::new()).unwrap();
        let _e1 = db.insert_edge(1, n1, n2, HashMap::new()).unwrap();
        let _e2 = db.insert_edge(1, n1, n2, HashMap::new()).unwrap();

        db.delete_node(n1).unwrap();

        let out: Vec<_> = db.topo.collect_out_edges(&mut db.file, n1.0).unwrap();
        assert!(out.is_empty());
        let in_: Vec<_> = db.topo.collect_in_edges(&mut db.file, n2.0).unwrap();
        assert!(in_.is_empty());
    }

    #[test]
    fn persist_across_reopen() {
        let (mut db, path) = make_db();
        let props = HashMap::from([("id".to_string(), json!("u1"))]);
        let rid = db.insert_node(1, props.clone()).unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        let loaded = db2.get_node_properties(rid).unwrap();
        assert_eq!(props, loaded);
    }

    // ---- Multi-label tests ----

    const SCHEMA: &str = r#"
        node User { id: String  name: String }
        node Admin { role: String }
        node Project { id: String  title: String }
        edge OWNS { from: User  to: Project  props: { role: String } }
    "#;

    fn make_db_with_schema() -> (Database, std::path::PathBuf) {
        let (mut db, path) = make_db();
        let ast = crate::schema::parser::parse(SCHEMA).unwrap();
        crate::schema::store::save_schema(&mut db.file, &ast).unwrap();
        (db, path)
    }

    #[test]
    fn multi_label_insert_and_get() {
        let (mut db, _) = make_db_with_schema();
        // Insert a node with both User and Admin labels
        let rid = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();

        let labels = db.get_node_label_names(rid).unwrap();
        assert!(labels.contains(&"User".to_string()));
        assert!(labels.contains(&"Admin".to_string()));
        assert_eq!(labels.len(), 2);
    }

    #[test]
    fn dynamic_label_insert_registers_unknown_and_returns_assignments() {
        let (mut db, _) = make_db_with_schema();
        // "Person" and "VIP" are not in the schema; they must be registered on the fly.
        let (rid, assignments) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person", "VIP"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();

        // "User" already exists in the schema.
        assert!(!assignments["User"].created);
        // "Person"/"VIP" are newly minted.
        assert!(assignments["Person"].created);
        assert!(assignments["VIP"].created);
        assert_ne!(assignments["Person"].id, assignments["VIP"].id);

        // The dynamically registered labels resolve back to their names.
        let labels = db.get_node_label_names(rid).unwrap();
        assert!(labels.contains(&"Person".to_string()));
        assert!(labels.contains(&"VIP".to_string()));

        // Re-inserting with the same label reuses the id and reports created=false.
        let (_, assignments2) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person"],
                HashMap::from([("id".to_string(), json!("u2"))]),
            )
            .unwrap();
        assert!(!assignments2["Person"].created);
        assert_eq!(assignments2["Person"].id, assignments["Person"].id);
    }

    #[test]
    fn dynamic_label_filtering_via_has_label() {
        let (mut db, _) = make_db_with_schema();
        db.insert_node_with_dynamic_labels(
            "User",
            vec!["Person"],
            HashMap::from([("id".to_string(), json!("u1"))]),
        )
        .unwrap();
        db.insert_node_with_dynamic_labels(
            "User",
            vec![],
            HashMap::from([("id".to_string(), json!("u2"))]),
        )
        .unwrap();
        db.flush().unwrap();

        // HasLabel filtering reaches dynamically registered labels with no property scan.
        let view = DatabaseGraphView::load(&mut db).unwrap();
        let person_nodes = view.all_nodes_of_label("Person");
        assert_eq!(person_nodes.len(), 1);
    }

    #[test]
    fn dynamic_label_id_persists_across_reopen() {
        let (mut db, path) = make_db_with_schema();
        let (_, assignments) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();
        let person_id = assignments["Person"].id;
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        // The id is stable: registering the same name again returns the persisted id.
        let (_, assignments2) = db2
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person"],
                HashMap::from([("id".to_string(), json!("u2"))]),
            )
            .unwrap();
        assert!(!assignments2["Person"].created);
        assert_eq!(assignments2["Person"].id, person_id);
    }

    #[test]
    fn dynamic_label_survives_later_apply_schema() {
        // A schema migration must not drop dynamically registered labels.
        let (mut db, _) = make_db_with_schema();
        let (_, assignments) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();
        let person_id = assignments["Person"].id;

        // Apply a compatible schema migration (add a field).
        db.apply_schema(
            "node User { id: String  name: String  email: String } \
             node Admin { role: String } \
             node Project { id: String  title: String } \
             edge OWNS { from: User  to: Project  props: { role: String } }",
        )
        .unwrap();

        // The dynamic label and its id are preserved.
        let (_, assignments2) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["Person"],
                HashMap::from([("id".to_string(), json!("u2"))]),
            )
            .unwrap();
        assert!(!assignments2["Person"].created);
        assert_eq!(assignments2["Person"].id, person_id);
    }

    #[test]
    fn additional_labels_normalized_to_a_set() {
        // Multi-label semantics are set-like: passing the primary again or repeating an
        // additional label must not pollute the persisted additional-label list.
        let (mut db, _) = make_db_with_schema();
        let (rid, assignments) = db
            .insert_node_with_dynamic_labels(
                "User",
                vec!["User", "X", "X"],
                HashMap::from([("id".to_string(), json!("u1"))]),
            )
            .unwrap();
        let x_id = assignments["X"].id;

        // Names: primary "User" appears once, "X" once, no duplicates.
        let mut names = db.get_node_label_names(rid).unwrap();
        names.sort();
        assert_eq!(names, vec!["User".to_string(), "X".to_string()]);

        // Additional ids: deduplicated and the primary id excluded.
        assert_eq!(db.get_additional_labels(rid).unwrap(), vec![x_id]);
    }

    #[test]
    fn add_and_remove_node_label() {
        let (mut db, _) = make_db_with_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();

        // Initially only the primary label
        let labels = db.get_node_label_names(rid).unwrap();
        assert_eq!(labels, vec!["User".to_string()]);

        // Add the Admin label
        db.add_node_label_by_name(rid, "Admin").unwrap();
        let labels = db.get_node_label_names(rid).unwrap();
        assert!(labels.contains(&"User".to_string()));
        assert!(labels.contains(&"Admin".to_string()));

        // Remove the Admin label
        db.remove_node_label_by_name(rid, "Admin").unwrap();
        let labels = db.get_node_label_names(rid).unwrap();
        assert_eq!(labels, vec!["User".to_string()]);
    }

    #[test]
    fn multi_label_persists_across_reopen() {
        let (mut db, path) = make_db_with_schema();
        let rid = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        let labels = db2.get_node_label_names(rid).unwrap();
        assert!(labels.contains(&"User".to_string()));
        assert!(labels.contains(&"Admin".to_string()));
    }

    // ---- In-memory DB tests ----

    // ---- VACUUM tests ----

    #[test]
    fn vacuum_compacts_deleted_nodes() {
        let mut db = Database::open_in_memory().unwrap();
        let n1 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let n2 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u2"))]))
            .unwrap();
        let n3 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u3"))]))
            .unwrap();
        let _ = (n1, n3);

        db.delete_node(n2).unwrap();
        db.vacuum().unwrap();

        // After vacuum, n2 no longer exists (IDs change, so verify by count)
        let nodes = db.list_nodes(None).unwrap();
        assert_eq!(nodes.len(), 2);
    }

    #[test]
    fn vacuum_file_roundtrip() {
        let (mut db, path) = make_db();
        let n1 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let n2 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u2"))]))
            .unwrap();
        let _ = n1;
        db.delete_node(n2).unwrap();
        db.flush().unwrap();
        drop(db);

        Database::vacuum_file(&path).unwrap();

        let mut db2 = Database::open(&path).unwrap();
        let nodes = db2.list_nodes(None).unwrap();
        assert_eq!(nodes.len(), 1);
    }

    /// Without a schema: the rebuilt node keeps its whole type list and stays reachable through
    /// the tier-1 label index under each label (E-1, review-2026-10-11a).
    #[test]
    fn vacuum_preserves_additional_node_labels() {
        let mut db = Database::open_in_memory().unwrap();
        let doomed = db.insert_node(1, HashMap::new()).unwrap();
        let rid = db
            .insert_node_with_labels(1, vec![2, 3], HashMap::new())
            .unwrap();
        assert_eq!(db.get_node_type_ids(rid).unwrap(), vec![1, 2, 3]);
        db.delete_node(doomed).unwrap();

        db.vacuum().unwrap();

        let (new_rid, _) = db.list_nodes(None).unwrap().into_iter().next().unwrap();
        assert_eq!(db.get_node_type_ids(new_rid).unwrap(), vec![1, 2, 3]);
        for type_id in [1, 2, 3] {
            assert_eq!(
                index::rids_of_type(&db.topo, &mut db.file, type_id).unwrap(),
                vec![new_rid.0],
                "label index for type {type_id}"
            );
        }
    }

    /// Ids minted for the dynamic labels by `seed_multi_label_graph`.
    struct SeededLabels {
        vip: u16,
        favorite: u16,
    }

    /// Builds a graph on top of `SCHEMA` that exercises every kind of label a rebuild has to
    /// carry over: a schema-defined additional node label, a dynamically registered node label,
    /// and a dynamically registered edge label. Leaves a deleted node behind so the rebuild
    /// really moves records.
    fn seed_multi_label_graph(db: &mut Database) -> SeededLabels {
        let u1 = db
            .insert_node_with_label_names(
                "User",
                vec!["Admin"],
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let doomed = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u0")),
                    ("name".to_string(), json!("Gone")),
                ]),
            )
            .unwrap();
        db.insert_node_by_name(
            "User",
            HashMap::from([
                ("id".to_string(), json!("u2")),
                ("name".to_string(), json!("Bob")),
            ]),
        )
        .unwrap();
        let p1 = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Chiffon")),
                ]),
            )
            .unwrap();
        let vip = db.add_node_label_dynamic(u1, "Vip").unwrap();
        assert!(vip.created);
        let owns = db
            .insert_edge_by_name(
                "OWNS",
                u1,
                p1,
                HashMap::from([("role".to_string(), json!("lead"))]),
            )
            .unwrap();
        let favorite = db.add_edge_label_dynamic(owns, "Favorite").unwrap();
        assert!(favorite.created);
        db.delete_node(doomed).unwrap();
        SeededLabels {
            vip: vip.id,
            favorite: favorite.id,
        }
    }

    /// Checks that the graph built by `seed_multi_label_graph` is intact: label names resolve,
    /// dynamic ids are unchanged, and label-filtered queries find the node under each label.
    fn assert_multi_label_graph(db: &mut Database, seeded: &SeededLabels) {
        let registry = db.load_schema_registry().unwrap();
        assert_eq!(registry.node_type_id("Vip"), Some(seeded.vip));
        assert_eq!(registry.edge_type_id("Favorite"), Some(seeded.favorite));

        assert_eq!(db.count_nodes(None).unwrap(), 3);
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 2);
        assert_eq!(db.count_nodes(Some("Admin")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Vip")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Project")).unwrap(), 1);

        for label in ["Admin", "Vip"] {
            let nodes = db.list_nodes(Some(label)).unwrap();
            assert_eq!(nodes.len(), 1, "nodes labelled {label}");
            let (rid, props) = &nodes[0];
            assert_eq!(props.get("id"), Some(&json!("u1")));
            assert_eq!(
                db.get_node_label_names(*rid).unwrap(),
                vec!["User", "Admin", "Vip"]
            );
        }

        let edges = db.list_edges(None).unwrap();
        assert_eq!(edges.len(), 1);
        let (eid, _type_id, props) = &edges[0];
        assert_eq!(props.get("role"), Some(&json!("lead")));
        assert_eq!(
            db.get_edge_label_names(*eid).unwrap(),
            vec!["OWNS", "Favorite"]
        );

        assert_eq!(db.verify().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn vacuum_preserves_labels_and_label_queries() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema(SCHEMA).unwrap();
        let seeded = seed_multi_label_graph(&mut db);
        assert_multi_label_graph(&mut db, &seeded);

        db.vacuum().unwrap();

        assert_multi_label_graph(&mut db, &seeded);
    }

    #[test]
    fn vacuum_file_preserves_labels_and_label_queries() {
        let (mut db, path) = make_db_with_schema();
        let seeded = seed_multi_label_graph(&mut db);
        assert_multi_label_graph(&mut db, &seeded);
        db.flush().unwrap();
        drop(db);

        Database::vacuum_file(&path).unwrap();

        let mut db2 = Database::open(&path).unwrap();
        assert_multi_label_graph(&mut db2, &seeded);
    }

    /// Type ids are persisted assignments, not definition order: a type added in front of the
    /// existing ones gets a fresh id. The rebuild copies the nodes' ids verbatim, so it must copy
    /// the assignments verbatim too, or every node silently changes type.
    #[test]
    fn vacuum_keeps_type_ids_that_differ_from_definition_order() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema("node A { id: String } node B { id: String }")
            .unwrap();
        db.apply_schema("node C { id: String } node A { id: String } node B { id: String }")
            .unwrap();
        for name in ["A", "B", "C"] {
            db.insert_node_by_name(name, HashMap::from([("id".to_string(), json!(name))]))
                .unwrap();
        }
        let before = db.load_schema_registry().unwrap();

        db.vacuum().unwrap();

        let after = db.load_schema_registry().unwrap();
        for name in ["A", "B", "C"] {
            assert_eq!(after.node_type_id(name), before.node_type_id(name));
            let nodes = db.list_nodes(Some(name)).unwrap();
            assert_eq!(nodes.len(), 1, "nodes of type {name}");
            assert_eq!(nodes[0].1.get("id"), Some(&json!(name)));
        }
    }

    /// The id counters survive too: an id retired by removing a type must not be handed to the
    /// next new type, or that type would inherit the removed type's leftover nodes.
    #[test]
    fn vacuum_does_not_reissue_retired_type_ids() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema("node A { id: String } node B { id: String }")
            .unwrap();
        db.insert_node_by_name("B", HashMap::from([("id".to_string(), json!("b"))]))
            .unwrap();
        let retired = db.load_schema_registry().unwrap().node_type_id("B");
        db.apply_schema("node A { id: String }").unwrap();

        db.vacuum().unwrap();

        db.apply_schema("node A { id: String } node C { id: String }")
            .unwrap();
        let registry = db.load_schema_registry().unwrap();
        assert_ne!(registry.node_type_id("C"), retired);
        assert_eq!(db.count_nodes(Some("C")).unwrap(), 0);
    }

    // ---- Label-list storage reclaim (E-2, review-2026-10-11a) ----

    /// Rewriting a node's or an edge's additional labels frees the list it replaces, so the file
    /// does not grow with the number of label changes.
    #[test]
    fn relabelling_does_not_grow_the_file() {
        let mut db = Database::open_in_memory().unwrap();
        let a = db.insert_node(1, HashMap::new()).unwrap();
        let b = db.insert_node(1, HashMap::new()).unwrap();
        let e = db.insert_edge(1, a, b, HashMap::new()).unwrap();
        let churn = |db: &mut Database| {
            db.add_node_label(a, 2).unwrap();
            db.add_node_label(a, 3).unwrap();
            db.remove_node_label(a, 2).unwrap();
            db.remove_node_label(a, 3).unwrap();
            db.add_edge_label(e, 2).unwrap();
            db.add_edge_label(e, 3).unwrap();
            db.remove_edge_label(e, 2).unwrap();
            db.remove_edge_label(e, 3).unwrap();
        };
        churn(&mut db);
        // Label lists live in property pages; the change history grows with every change by
        // design, so the file as a whole does.
        let pages = db.file.header.property_dir_len;

        for _ in 0..2000 {
            churn(&mut db);
        }

        assert_eq!(db.file.header.property_dir_len, pages);
        assert!(db.get_additional_labels(a).unwrap().is_empty());
        assert!(db.get_edge_additional_labels(e).unwrap().is_empty());
    }

    /// Deleting a node or an edge frees its label list along with its properties, including the
    /// lists of edges removed by the node-delete cascade.
    #[test]
    fn deleting_labelled_records_does_not_grow_the_file() {
        let mut db = Database::open_in_memory().unwrap();
        // Large enough that a handful of leaked lists fills a property page.
        let labels: Vec<u16> = (2..300).collect();
        let cycle = |db: &mut Database| {
            let a = db
                .insert_node_with_labels(1, labels.clone(), HashMap::new())
                .unwrap();
            let b = db.insert_node(1, HashMap::new()).unwrap();
            let direct = db
                .insert_edge_with_labels(1, a, b, labels.clone(), HashMap::new())
                .unwrap();
            db.insert_edge_with_labels(1, b, a, labels.clone(), HashMap::new())
                .unwrap();
            db.delete_edge(direct).unwrap();
            db.delete_node(a).unwrap();
            db.delete_node(b).unwrap();
        };
        // Label lists live in property pages. The record-id table and the change history grow
        // with every record ever created (by design), so the file as a whole does.
        cycle(&mut db);
        let pages = db.file.header.property_dir_len;

        for _ in 0..200 {
            cycle(&mut db);
        }

        assert_eq!(db.file.header.property_dir_len, pages);
        assert_eq!(db.count_nodes(None).unwrap(), 0);
    }

    // ---- Integrity check tests ----

    #[test]
    fn verify_clean_db_returns_empty() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        db.insert_edge_by_name(
            "OWNS",
            u,
            p,
            HashMap::from([("role".to_string(), json!("owner"))]),
        )
        .unwrap();
        let warnings = db.verify().unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
    }

    // ---- Lazy-load tests ----

    #[test]
    fn lazy_load_properties_on_demand() {
        let (mut db, _) = make_db();
        let n1 = db
            .insert_node(
                1,
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let n2 = db
            .insert_node(
                2,
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        db.insert_edge(1, n1, n2, HashMap::new()).unwrap();

        let view = DatabaseGraphView::load(&mut db).unwrap();

        // Cache is empty right after load
        assert!(view.node_props.borrow().is_empty());
        assert!(view.edge_props.borrow().is_empty());

        // Only the node whose properties were accessed gets cached
        let _ = view.node_properties(rid_to_id(n1.0));
        assert_eq!(view.node_props.borrow().len(), 1);

        // The other node has not been accessed yet, so it is not cached
        assert!(!view.node_props.borrow().contains_key(&rid_to_id(n2.0)));

        // Second call returns from cache (no file I/O)
        let props = view.node_properties(rid_to_id(n1.0)).unwrap();
        assert_eq!(props["id"], json!("u1"));
    }

    #[test]
    fn in_memory_crud() {
        let mut db = Database::open_in_memory().unwrap();
        let props = HashMap::from([
            ("id".to_string(), json!("u1")),
            ("name".to_string(), json!("Alice")),
        ]);
        let rid = db.insert_node(1, props.clone()).unwrap();
        let loaded = db.get_node_properties(rid).unwrap();
        assert_eq!(props, loaded);
    }

    #[test]
    fn in_memory_traversal() {
        let mut db = Database::open_in_memory().unwrap();
        let n1 = db
            .insert_node(1, HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let n2 = db
            .insert_node(2, HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();
        db.insert_edge(1, n1, n2, HashMap::new()).unwrap();

        let out: Vec<_> = db.topo.collect_out_edges(&mut db.file, n1.0).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].to_node, n2.0);
    }

    #[test]
    fn in_memory_does_not_persist() {
        // In-memory DB does not create any file
        let db = Database::open_in_memory().unwrap();
        assert!(db.file.is_in_memory());
        assert!(db.file.wal_path().is_none());
    }

    // ---- Index tests (Step 27) ----

    #[test]
    fn index_find_after_insert() {
        let (mut db, _) = make_db_with_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let registry = db.load_schema_registry().unwrap();
        let type_id = registry.node_type_id("User").unwrap();
        assert_eq!(
            crate::storage::index::find(
                &db.topo,
                &mut db.file,
                type_id,
                &PropertyPath::from("id"),
                &json!("u1")
            )
            .unwrap(),
            Some(rid.0)
        );
    }

    #[test]
    fn index_cleared_after_delete() {
        let (mut db, _) = make_db_with_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let registry = db.load_schema_registry().unwrap();
        let type_id = registry.node_type_id("User").unwrap();
        db.delete_node(rid).unwrap();
        assert_eq!(
            crate::storage::index::find(
                &db.topo,
                &mut db.file,
                type_id,
                &PropertyPath::from("id"),
                &json!("u1")
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn index_updated_after_update_properties() {
        let (mut db, _) = make_db_with_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        db.update_node_properties(
            rid,
            HashMap::from([
                ("id".to_string(), json!("u1")),
                ("name".to_string(), json!("Alicia")),
            ]),
        )
        .unwrap();
        let registry = db.load_schema_registry().unwrap();
        let type_id = registry.node_type_id("User").unwrap();
        assert_eq!(
            crate::storage::index::find(
                &db.topo,
                &mut db.file,
                type_id,
                &PropertyPath::from("name"),
                &json!("Alice")
            )
            .unwrap(),
            None
        );
        assert_eq!(
            crate::storage::index::find(
                &db.topo,
                &mut db.file,
                type_id,
                &PropertyPath::from("name"),
                &json!("Alicia")
            )
            .unwrap(),
            Some(rid.0)
        );
    }

    #[test]
    fn index_rebuilt_after_reopen() {
        let (mut db, path) = make_db_with_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        let registry = db2.load_schema_registry().unwrap();
        let type_id = registry.node_type_id("User").unwrap();
        assert_eq!(
            crate::storage::index::find(
                &db2.topo,
                &mut db2.file,
                type_id,
                &PropertyPath::from("id"),
                &json!("u1")
            )
            .unwrap(),
            Some(rid.0)
        );
    }

    use proptest::prelude::*;

    // ---- Edge multi-label tests ----

    const SCHEMA2: &str = r#"
        node User { id: String }
        node Project { id: String }
        edge OWNS { from: User  to: Project  props: { role: String } }
        edge MANAGES { from: User  to: Project  props: { since: String } }
    "#;

    fn make_db_with_schema2() -> (Database, std::path::PathBuf) {
        let (mut db, path) = make_db();
        let ast = crate::schema::parser::parse(SCHEMA2).unwrap();
        crate::schema::store::save_schema(&mut db.file, &ast).unwrap();
        (db, path)
    }

    #[test]
    fn edge_multi_label_insert_and_get() {
        let (mut db, _) = make_db_with_schema2();
        let u = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let p = db
            .insert_node_by_name("Project", HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();
        let eid = db
            .insert_edge_by_name(
                "OWNS",
                u,
                p,
                HashMap::from([("role".to_string(), json!("owner"))]),
            )
            .unwrap();

        db.add_edge_label_by_name(eid, "MANAGES").unwrap();
        let labels = db.get_edge_label_names(eid).unwrap();
        assert!(labels.contains(&"OWNS".to_string()));
        assert!(labels.contains(&"MANAGES".to_string()));
    }

    #[test]
    fn edge_additional_labels_normalized_to_a_set() {
        // Edge multi-labels are set-like, mirroring the node-side invariant: the primary
        // edge type must not appear in the additional list, and ids must not repeat.
        let (mut db, _) = make_db_with_schema2();
        let u = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let p = db
            .insert_node_by_name("Project", HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();

        let registry = db.load_schema_registry().unwrap();
        let owns_id = registry.edge_type_id("OWNS").unwrap();
        let manages_id = registry.edge_type_id("MANAGES").unwrap();

        // Pass the primary type ("OWNS") and a duplicated additional ("MANAGES") in the set.
        let eid = db
            .insert_edge_with_labels(
                owns_id,
                u,
                p,
                vec![owns_id, manages_id, manages_id],
                HashMap::from([("role".to_string(), json!("owner"))]),
            )
            .unwrap();

        // Additional ids: deduplicated and the primary id excluded.
        assert_eq!(
            db.get_edge_additional_labels(eid).unwrap(),
            vec![manages_id]
        );

        // Names: primary "OWNS" once, "MANAGES" once, no duplicates.
        let mut names = db.get_edge_label_names(eid).unwrap();
        names.sort();
        assert_eq!(names, vec!["MANAGES".to_string(), "OWNS".to_string()]);
    }

    #[test]
    fn edge_label_remove() {
        let (mut db, _) = make_db_with_schema2();
        let u = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let p = db
            .insert_node_by_name("Project", HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();
        let eid = db
            .insert_edge_by_name("OWNS", u, p, HashMap::new())
            .unwrap();

        db.add_edge_label_by_name(eid, "MANAGES").unwrap();
        db.remove_edge_label_by_name(eid, "MANAGES").unwrap();
        let labels = db.get_edge_label_names(eid).unwrap();
        assert_eq!(labels, vec!["OWNS".to_string()]);
    }

    #[test]
    fn edge_multi_label_persists_across_reopen() {
        let (mut db, path) = make_db_with_schema2();
        let u = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!("u1"))]))
            .unwrap();
        let p = db
            .insert_node_by_name("Project", HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();
        let eid = db
            .insert_edge_by_name("OWNS", u, p, HashMap::new())
            .unwrap();
        db.add_edge_label_by_name(eid, "MANAGES").unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db2 = Database::open(&path).unwrap();
        let labels = db2.get_edge_label_names(eid).unwrap();
        assert!(labels.contains(&"OWNS".to_string()));
        assert!(labels.contains(&"MANAGES".to_string()));
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(50))]
        #[test]
        fn index_consistent_with_linear_scan(
            names in proptest::collection::vec("[a-z]{3,8}", 1..10usize),
        ) {
            let (mut db, _) = make_db_with_schema();
            let mut rids = Vec::new();
            for name in &names {
                let rid = db.insert_node_by_name("User", HashMap::from([
                    ("id".to_string(), json!(name.clone())),
                    ("name".to_string(), json!(name.clone())),
                ])).unwrap();
                rids.push(rid);
            }

            let registry = db.load_schema_registry().unwrap();
            let type_id = registry.node_type_id("User").unwrap();

            for name in &names {
                // `find` returns the first live match (same as the former index's `.first()`).
                // The expected RID is therefore the earliest-inserted node with this name.
                let expected = names
                    .iter()
                    .position(|n| n == name)
                    .map(|pos| rids[pos].0);
                let by_scan = crate::storage::index::find(
                    &db.topo,
                    &mut db.file,
                    type_id,
                    &PropertyPath::from("id"),
                    &json!(name.clone()),
                )
                .unwrap();
                prop_assert_eq!(by_scan, expected);
            }
        }

        /// A-2 invariant: under a random interleave of insert / delete / update, every live node's
        /// properties always read back correctly, and the property page count stays bounded by the
        /// *live* set — not the historical total. A space leak (freed property pages never reused)
        /// would make the page count grow with total operations, unbounded by the live count.
        #[test]
        fn property_space_bounded_by_live_set_under_churn(
            ops in proptest::collection::vec(0u8..3, 50..200usize),
        ) {
            let (mut db, _) = make_db();
            // Model: live node rid -> the tag we last wrote (to verify reads).
            let mut live: Vec<(NodeRid, usize)> = Vec::new();
            let mut next_tag = 0usize;
            let payload = |tag: usize| {
                let mut m = HashMap::new();
                m.insert("v".to_string(), json!("y".repeat(300)));
                m.insert("tag".to_string(), json!(tag));
                m
            };
            for op in ops {
                match op {
                    0 => {
                        // insert
                        let tag = next_tag;
                        next_tag += 1;
                        let rid = db.insert_node(1, payload(tag)).unwrap();
                        live.push((rid, tag));
                    }
                    1 if !live.is_empty() => {
                        // delete an arbitrary live node
                        let idx = next_tag % live.len();
                        let (rid, _) = live.remove(idx);
                        db.delete_node(rid).unwrap();
                    }
                    2 if !live.is_empty() => {
                        // update an arbitrary live node to a fresh value
                        let idx = next_tag % live.len();
                        let tag = next_tag;
                        next_tag += 1;
                        let (rid, _) = live[idx];
                        db.update_node_properties(rid, payload(tag)).unwrap();
                        live[idx] = (rid, tag);
                    }
                    _ => {}
                }
            }
            // Every live node reads back the value last written to it.
            for (rid, tag) in &live {
                let got = db.get_node_properties(*rid).unwrap();
                prop_assert_eq!(got.get("tag"), Some(&json!(*tag)));
            }
            // Property pages are bounded by the live set. Each ~330B value packs ~10/page, so the
            // live set needs ~live/10 pages; allow generous slack for partial pages and the
            // coarse (page-granular) reclaim, but far below the historical total (`next_tag`).
            let prop_pages = db.file.header.property_dir_len as usize;
            let bound = live.len() + 8; // pages can't exceed live values + slack; << total ops
            prop_assert!(
                prop_pages <= bound,
                "property pages {} exceed live-set bound {} (live={}, total writes={})",
                prop_pages, bound, live.len(), next_tag
            );
        }
    }

    #[test]
    fn graph_view_find_and_traverse() {
        let (mut db, _) = make_db();
        let n1 = db
            .insert_node(
                1,
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let n2 = db
            .insert_node(
                2,
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                    ("isArchived".to_string(), json!(false)),
                ]),
            )
            .unwrap();
        db.insert_edge(1, n1, n2, HashMap::new()).unwrap();

        let view = DatabaseGraphView::load(&mut db).unwrap();
        let found = view.find_node_by("1", "id", &json!("u1"));
        assert!(found.is_some());

        let out_edges = view.out_edges(found.unwrap(), None);
        assert_eq!(out_edges.len(), 1);
        let to_node = view.edge_to_node(out_edges[0]).unwrap();
        let props = view.node_properties(to_node).unwrap();
        assert_eq!(props["id"], json!("p1"));
    }

    #[test]
    fn node_exists_and_edge_exists() {
        let (mut db, _) = make_db();
        let n1 = db.insert_node(1, HashMap::new()).unwrap();
        let n2 = db.insert_node(2, HashMap::new()).unwrap();
        let eid = db.insert_edge(1, n1, n2, HashMap::new()).unwrap();

        assert!(db.node_exists(n1));
        assert!(db.edge_exists(eid));
        assert!(!db.node_exists(NodeRid::new(99, 99)));
        assert!(!db.edge_exists(EdgeRid::new(99, 99)));

        db.delete_node(n1).unwrap();
        assert!(!db.node_exists(n1));
    }

    #[test]
    fn count_nodes_and_edges() {
        let (mut db, _) = make_db();
        let schema = r#"node A {} node B {} edge E { from: A to: B }"#;
        db.apply_schema(schema).unwrap();

        assert_eq!(db.count_nodes(None).unwrap(), 0);
        assert_eq!(db.count_edges(None).unwrap(), 0);

        let n1 = db.insert_node_by_name("A", HashMap::new()).unwrap();
        let n2 = db.insert_node_by_name("B", HashMap::new()).unwrap();
        db.insert_edge_by_name("E", n1, n2, HashMap::new()).unwrap();

        assert_eq!(db.count_nodes(None).unwrap(), 2);
        assert_eq!(db.count_nodes(Some("A")).unwrap(), 1);
        assert_eq!(db.count_nodes(Some("Missing")).unwrap(), 0);
        assert_eq!(db.count_edges(None).unwrap(), 1);
        assert_eq!(db.count_edges(Some("E")).unwrap(), 1);
        assert_eq!(db.count_edges(Some("Missing")).unwrap(), 0);
    }

    #[test]
    fn patch_node_and_edge_properties() {
        let (mut db, _) = make_db();
        let n1 = db
            .insert_node(1, HashMap::from([("a".to_string(), json!(1))]))
            .unwrap();
        let n2 = db.insert_node(1, HashMap::new()).unwrap();
        let eid = db
            .insert_edge(1, n1, n2, HashMap::from([("x".to_string(), json!(10))]))
            .unwrap();

        db.patch_node_properties(n1, HashMap::from([("b".to_string(), json!(2))]))
            .unwrap();
        let props = db.get_node_properties(n1).unwrap();
        assert_eq!(props["a"], json!(1));
        assert_eq!(props["b"], json!(2));

        db.patch_edge_properties(eid, HashMap::from([("y".to_string(), json!(20))]))
            .unwrap();
        let eprops = db.get_edge_properties(eid).unwrap();
        assert_eq!(eprops["x"], json!(10));
        assert_eq!(eprops["y"], json!(20));
    }

    #[test]
    fn schema_query_methods() {
        let (mut db, _) = make_db();
        let schema = r#"node Person { id: String } edge KNOWS { from: Person to: Person }"#;
        db.apply_schema(schema).unwrap();

        let node_names = db.node_type_names().unwrap();
        assert_eq!(node_names, vec!["Person"]);

        let edge_names = db.edge_type_names().unwrap();
        assert_eq!(edge_names, vec!["KNOWS"]);

        let ns = db.node_type_schema("Person").unwrap().unwrap();
        assert_eq!(ns.name, "Person");
        assert_eq!(ns.properties.len(), 1);
        assert_eq!(ns.properties[0].name, "id");
        assert_eq!(ns.properties[0].value_type, "String");

        assert!(db.node_type_schema("Unknown").unwrap().is_none());

        let es = db.edge_type_schema("KNOWS").unwrap().unwrap();
        assert_eq!(es.name, "KNOWS");
    }

    #[test]
    fn insert_grows_past_the_old_fixed_node_cap() {
        // The old fixed topology segment capped a database at ~2000 nodes. With variable
        // topology (node pages mapped through a directory), inserting well past that count must
        // now succeed, and every node must still read back.
        let (mut db, _) = make_db();
        // The old cap was 32 node pages * ~63 slots ≈ 2016; exceed it comfortably.
        let n = 2500;
        let mut rids = Vec::with_capacity(n);
        for _ in 0..n {
            rids.push(
                db.insert_node(1, HashMap::new())
                    .expect("insert past the old cap must succeed"),
            );
        }
        assert_eq!(db.count_nodes(None).unwrap(), n as u64);
        // Spot-check that records spanning many logical node pages are all readable.
        for rid in [rids[0], rids[n / 2], rids[n - 1]] {
            assert!(db.topo.node_slot_used(&mut db.file, rid.0));
        }
    }

    #[test]
    fn type_ids_are_stable_when_a_type_is_inserted_in_the_middle() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Project { id: String }")
            .unwrap();

        let registry = db.load_schema_registry().unwrap();
        let project_id_before = registry.node_type_id("Project").unwrap();

        // Insert a Project node, then add a new type *before* Project in the schema.
        db.insert_node_by_name("Project", HashMap::from([("id".to_string(), json!("p1"))]))
            .unwrap();

        db.apply_schema(
            "node User { id: String } node Admin { id: String } node Project { id: String }",
        )
        .unwrap();

        let registry = db.load_schema_registry().unwrap();
        // Project's id must not have shifted, and Admin must get a fresh id.
        assert_eq!(registry.node_type_id("Project"), Some(project_id_before));
        assert_ne!(registry.node_type_id("Admin"), Some(project_id_before));

        // The existing Project node must still be readable as a Project, not as Admin.
        let projects = db.list_nodes(Some("Project")).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].1.get("id"), Some(&json!("p1")));

        let admins = db.list_nodes(Some("Admin")).unwrap();
        assert!(admins.is_empty(), "no Admin nodes were ever inserted");
    }

    #[test]
    fn removed_type_id_is_not_reused() {
        let (mut db, _) = make_db();
        db.apply_schema("node A { id: String } node B { id: String }")
            .unwrap();
        let a_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("A")
            .unwrap();
        let b_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("B")
            .unwrap();

        // Remove A, then add a new type C. C must not inherit A's id.
        db.apply_schema("node B { id: String } node C { id: String }")
            .unwrap();
        let registry = db.load_schema_registry().unwrap();
        assert_eq!(registry.node_type_id("B"), Some(b_id));
        let c_id = registry.node_type_id("C").unwrap();
        assert_ne!(c_id, a_id, "a removed type's id must not be reused");
        assert_ne!(c_id, b_id);
    }

    // ---- Schema validation on insert ----

    #[test]
    fn insert_node_rejects_unknown_field() {
        let (mut db, _) = make_db_with_schema();
        let err = db
            .insert_node_by_name("User", HashMap::from([("ghost".to_string(), json!("x"))]))
            .unwrap_err();
        assert!(
            matches!(err, GraphError::ValidationError(_)),
            "expected ValidationError, got {err:?}"
        );
    }

    #[test]
    fn insert_node_rejects_type_mismatch() {
        let (mut db, _) = make_db_with_schema();
        let err = db
            .insert_node_by_name("User", HashMap::from([("id".to_string(), json!(42))]))
            .unwrap_err();
        assert!(matches!(err, GraphError::ValidationError(_)));
    }

    #[test]
    fn insert_node_accepts_valid_props() {
        let (mut db, _) = make_db_with_schema();
        db.insert_node_by_name(
            "User",
            HashMap::from([
                ("id".to_string(), json!("u1")),
                ("name".to_string(), json!("Alice")),
            ]),
        )
        .unwrap();
    }

    #[test]
    fn insert_edge_rejects_wrong_from_type() {
        let (mut db, _) = make_db_with_schema();
        // Project → Project: violates OWNS { from: User, to: Project }
        let p1 = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        let p2 = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p2")),
                    ("title".to_string(), json!("Beta")),
                ]),
            )
            .unwrap();
        let err = db
            .insert_edge_by_name("OWNS", p1, p2, HashMap::new())
            .unwrap_err();
        assert!(
            matches!(err, GraphError::ValidationError(_)),
            "expected ValidationError, got {err:?}"
        );
    }

    #[test]
    fn insert_edge_rejects_wrong_to_type() {
        let (mut db, _) = make_db_with_schema();
        // User → User: violates OWNS { from: User, to: Project }
        let u1 = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let u2 = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u2")),
                    ("name".to_string(), json!("Bob")),
                ]),
            )
            .unwrap();
        let err = db
            .insert_edge_by_name("OWNS", u1, u2, HashMap::new())
            .unwrap_err();
        assert!(matches!(err, GraphError::ValidationError(_)));
    }

    #[test]
    fn insert_edge_rejects_nonexistent_from_node() {
        let (mut db, _) = make_db_with_schema();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        // Use a NodeRid that was never inserted
        let ghost = NodeRid::new(9999, 0);
        let err = db
            .insert_edge_by_name("OWNS", ghost, p, HashMap::new())
            .unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::NodeNotFound(_) | GraphError::ValidationError(_)
            ),
            "expected NodeNotFound or ValidationError, got {err:?}"
        );
    }

    #[test]
    fn insert_edge_rejects_nonexistent_to_node() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let ghost = NodeRid::new(9999, 0);
        let err = db
            .insert_edge_by_name("OWNS", u, ghost, HashMap::new())
            .unwrap_err();
        assert!(
            matches!(
                err,
                GraphError::NodeNotFound(_) | GraphError::ValidationError(_)
            ),
            "expected NodeNotFound or ValidationError, got {err:?}"
        );
    }

    #[test]
    fn insert_edge_rejects_unknown_prop() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        let err = db
            .insert_edge_by_name(
                "OWNS",
                u,
                p,
                HashMap::from([("ghost".to_string(), json!("x"))]),
            )
            .unwrap_err();
        assert!(matches!(err, GraphError::ValidationError(_)));
    }

    #[test]
    fn insert_edge_rejects_deleted_from_node() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        db.delete_node(u).unwrap();
        let err = db
            .insert_edge_by_name("OWNS", u, p, HashMap::new())
            .unwrap_err();
        assert!(
            matches!(err, GraphError::NodeNotFound(_)),
            "expected NodeNotFound for deleted from-node, got {err:?}"
        );
    }

    #[test]
    fn insert_edge_rejects_deleted_to_node() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        db.delete_node(p).unwrap();
        let err = db
            .insert_edge_by_name("OWNS", u, p, HashMap::new())
            .unwrap_err();
        assert!(
            matches!(err, GraphError::NodeNotFound(_)),
            "expected NodeNotFound for deleted to-node, got {err:?}"
        );
    }

    #[test]
    fn update_node_properties_rejects_deleted_node() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        db.delete_node(u).unwrap();
        let err = db
            .update_node_properties(u, HashMap::from([("id".to_string(), json!("x"))]))
            .unwrap_err();
        assert!(
            matches!(err, GraphError::NodeNotFound(_)),
            "expected NodeNotFound for deleted node, got {err:?}"
        );
    }

    #[test]
    fn update_edge_properties_rejects_deleted_edge() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        let p = db
            .insert_node_by_name(
                "Project",
                HashMap::from([
                    ("id".to_string(), json!("p1")),
                    ("title".to_string(), json!("Alpha")),
                ]),
            )
            .unwrap();
        let eid = db
            .insert_edge_by_name("OWNS", u, p, HashMap::new())
            .unwrap();
        db.delete_edge(eid).unwrap();
        let err = db.update_edge_properties(eid, HashMap::new()).unwrap_err();
        assert!(
            matches!(err, GraphError::EdgeNotFound(_)),
            "expected EdgeNotFound for deleted edge, got {err:?}"
        );
    }

    #[test]
    fn delete_node_twice_returns_error() {
        let (mut db, _) = make_db_with_schema();
        let u = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("id".to_string(), json!("u1")),
                    ("name".to_string(), json!("Alice")),
                ]),
            )
            .unwrap();
        db.delete_node(u).unwrap();
        let err = db.delete_node(u).unwrap_err();
        assert!(
            matches!(err, GraphError::NodeNotFound(_)),
            "expected NodeNotFound on double-delete, got {err:?}"
        );
    }

    // ---- Removed fields ----

    const PERSON_FULL: &str = "node Person { id: String  name: String  age: String }";
    const PERSON_NO_AGE: &str = "node Person { id: String  name: String }";

    fn person_props(age: Value) -> HashMap<String, Value> {
        HashMap::from([
            ("id".to_string(), json!("1")),
            ("name".to_string(), json!("Yamada")),
            ("age".to_string(), age),
        ])
    }

    fn node_type_id(db: &mut Database, name: &str) -> u16 {
        db.load_schema_registry()
            .unwrap()
            .node_type_id(name)
            .unwrap()
    }

    #[test]
    fn removed_field_is_dropped_from_records() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let rid = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();

        db.apply_schema(PERSON_NO_AGE).unwrap();

        assert!(!db.get_node_properties(rid).unwrap().contains_key("age"));
        let listed = db.list_nodes(Some("Person")).unwrap();
        assert!(!listed[0].1.contains_key("age"));
        // The value is gone from storage, not just hidden.
        assert!(!db
            .get_node_properties_raw(rid.0)
            .unwrap()
            .contains_key("age"));

        db.patch_node_properties(rid, HashMap::from([("name".to_string(), json!("Tanaka"))]))
            .unwrap();
        let props = db.get_node_properties(rid).unwrap();
        assert_eq!(props.get("name"), Some(&json!("Tanaka")));
        assert_eq!(props.get("id"), Some(&json!("1")));
    }

    /// A file written before removal purged values still has them in its records.
    #[test]
    fn leftover_value_of_removed_field_is_ignored() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_NO_AGE).unwrap();
        let type_id = node_type_id(&mut db, "Person");
        // `insert_node` does not validate, so this plants the leftover value directly.
        let rid = db.insert_node(type_id, person_props(json!("30"))).unwrap();

        assert!(!db.get_node_properties(rid).unwrap().contains_key("age"));
        assert!(!db.list_nodes(None).unwrap()[0].1.contains_key("age"));

        db.patch_node_properties(rid, HashMap::from([("name".to_string(), json!("Tanaka"))]))
            .unwrap();
        let raw = db.get_node_properties_raw(rid.0).unwrap();
        assert!(!raw.contains_key("age"));
        assert_eq!(raw.get("name"), Some(&json!("Tanaka")));
    }

    #[test]
    fn readded_field_does_not_resurface_old_value() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let rid = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();

        db.apply_schema(PERSON_NO_AGE).unwrap();
        db.apply_schema("node Person { id: String  name: String  age: Int }")
            .unwrap();

        assert!(!db.get_node_properties(rid).unwrap().contains_key("age"));
        db.patch_node_properties(rid, HashMap::from([("name".to_string(), json!("Tanaka"))]))
            .unwrap();
        db.patch_node_properties(rid, HashMap::from([("age".to_string(), json!(30))]))
            .unwrap();
        assert_eq!(
            db.get_node_properties(rid).unwrap().get("age"),
            Some(&json!(30))
        );
    }

    #[test]
    fn adding_field_drops_leftover_value_of_same_name() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_NO_AGE).unwrap();
        let type_id = node_type_id(&mut db, "Person");
        let rid = db.insert_node(type_id, person_props(json!("30"))).unwrap();

        db.apply_schema("node Person { id: String  name: String  age: Int }")
            .unwrap();

        let props = db.get_node_properties(rid).unwrap();
        assert!(!props.contains_key("age"));
        assert_eq!(props.get("name"), Some(&json!("Yamada")));
    }

    #[test]
    fn update_still_rejects_undeclared_field() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let rid = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();
        db.apply_schema(PERSON_NO_AGE).unwrap();

        let err = db
            .patch_node_properties(rid, HashMap::from([("age".to_string(), json!("31"))]))
            .unwrap_err();
        assert!(matches!(err, GraphError::ValidationError(_)), "{err:?}");
    }

    #[test]
    fn removed_edge_prop_is_dropped_from_records() {
        let (mut db, _) = make_db();
        let with_note =
            "node Person { id: String } edge KNOWS { from: Person to: Person props: { since: Int  note: String } }";
        let without_note =
            "node Person { id: String } edge KNOWS { from: Person to: Person props: { since: Int } }";
        db.apply_schema(with_note).unwrap();
        let id_props = |id: &str| HashMap::from([("id".to_string(), json!(id))]);
        let a = db.insert_node_by_name("Person", id_props("a")).unwrap();
        let b = db.insert_node_by_name("Person", id_props("b")).unwrap();
        let eid = db
            .insert_edge_by_name(
                "KNOWS",
                a,
                b,
                HashMap::from([
                    ("since".to_string(), json!(2020)),
                    ("note".to_string(), json!("x")),
                ]),
            )
            .unwrap();

        db.apply_schema(without_note).unwrap();

        assert!(!db.get_edge_properties(eid).unwrap().contains_key("note"));
        assert!(!db.list_edges(Some("KNOWS")).unwrap()[0]
            .2
            .contains_key("note"));
        assert!(!db
            .get_edge_properties_raw(eid.0)
            .unwrap()
            .contains_key("note"));
        db.patch_edge_properties(eid, HashMap::from([("since".to_string(), json!(2021))]))
            .unwrap();
        assert_eq!(
            db.get_edge_properties(eid).unwrap(),
            HashMap::from([("since".to_string(), json!(2021))])
        );
    }

    #[test]
    fn removing_indexed_field_removes_its_index_entries() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let rid = db
            .insert_node_by_name(
                "User",
                HashMap::from([
                    ("email".to_string(), json!("a@x")),
                    ("name".to_string(), json!("n")),
                ]),
            )
            .unwrap();
        let path = PropertyPath::from("email");

        db.apply_schema("node User { name: String }").unwrap();
        db.apply_schema("node User { email: String @index  name: String }")
            .unwrap();

        let value_bytes = encode_value(&json!("a@x")).unwrap();
        let key = IndexKey::new(type_id, "email", &value_bytes);
        assert!(PropertyIndex::new(&mut db.file)
            .candidates(key)
            .unwrap()
            .is_empty());
        assert!(db
            .find_all_nodes(type_id, &path, &json!("a@x"))
            .unwrap()
            .is_empty());
        assert!(!db.get_node_properties(rid).unwrap().contains_key("email"));
    }

    /// Properties are validated against the primary type only, so a node that merely carries
    /// the changed type as an additional label keeps its values.
    #[test]
    fn purge_leaves_nodes_of_other_primary_type() {
        let (mut db, _) = make_db();
        db.apply_schema(
            "node Person { id: String  age: String } node Pet { id: String  age: String }",
        )
        .unwrap();
        let props = HashMap::from([
            ("id".to_string(), json!("p")),
            ("age".to_string(), json!("3")),
        ]);
        let pet = db.insert_node_by_name("Pet", props.clone()).unwrap();
        db.add_node_label_by_name(pet, "Person").unwrap();

        db.apply_schema("node Person { id: String } node Pet { id: String  age: String }")
            .unwrap();

        assert_eq!(db.get_node_properties(pet).unwrap(), props);
    }

    #[test]
    fn vacuum_drops_leftover_values() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema(PERSON_NO_AGE).unwrap();
        let type_id = node_type_id(&mut db, "Person");
        db.insert_node(type_id, person_props(json!("30"))).unwrap();

        db.vacuum().unwrap();

        let rid = db.list_nodes(Some("Person")).unwrap()[0].0;
        assert!(!db
            .get_node_properties_raw(rid.0)
            .unwrap()
            .contains_key("age"));
    }

    // ---- Field rename ----

    fn user_props(email: &str) -> HashMap<String, Value> {
        HashMap::from([
            ("email".to_string(), json!(email)),
            ("name".to_string(), json!("n")),
        ])
    }

    #[test]
    fn rename_node_field_moves_values_and_index_entries() {
        let (mut db, type_id) = make_db_with_indexed_schema();
        let rid = db.insert_node_by_name("User", user_props("a@x")).unwrap();

        db.rename_node_field("User", "email", "mail").unwrap();

        let props = db.get_node_properties(rid).unwrap();
        assert_eq!(props.get("mail"), Some(&json!("a@x")));
        assert!(!props.contains_key("email"));
        assert!(!db
            .get_node_properties_raw(rid.0)
            .unwrap()
            .contains_key("email"));
        assert_eq!(
            db.find_all_nodes(type_id, &PropertyPath::from("mail"), &json!("a@x"))
                .unwrap(),
            vec![rid.0]
        );
        let old_bytes = encode_value(&json!("a@x")).unwrap();
        assert!(PropertyIndex::new(&mut db.file)
            .candidates(IndexKey::new(type_id, "email", &old_bytes))
            .unwrap()
            .is_empty());

        // The stored schema reads back as text that applies cleanly.
        let text = db.get_schema_text().unwrap();
        assert!(text.contains("mail: String @index"), "{text}");
        db.apply_schema(&text).unwrap();
        db.patch_node_properties(rid, HashMap::from([("name".to_string(), json!("m"))]))
            .unwrap();
    }

    #[test]
    fn rename_keeps_unique_constraint() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { email: String @unique }")
            .unwrap();
        let props = HashMap::from([("email".to_string(), json!("a@x"))]);
        db.insert_node_by_name("User", props).unwrap();

        db.rename_node_field("User", "email", "mail").unwrap();

        let dup = HashMap::from([("mail".to_string(), json!("a@x"))]);
        let err = db.insert_node_by_name("User", dup).unwrap_err();
        assert!(matches!(err, GraphError::UniqueViolation { .. }), "{err:?}");
    }

    #[test]
    fn rename_accepts_non_ascii_name_and_drops_leftover() {
        let (mut db, _) = make_db();
        db.apply_schema("node Person { id: String  age: String }")
            .unwrap();
        let type_id = node_type_id(&mut db, "Person");
        // `年齢` is a leftover here: the type does not declare it.
        let with_leftover = db
            .insert_node(
                type_id,
                HashMap::from([
                    ("id".to_string(), json!("1")),
                    ("年齢".to_string(), json!(99)),
                ]),
            )
            .unwrap();
        let with_value = db
            .insert_node(
                type_id,
                HashMap::from([
                    ("id".to_string(), json!("2")),
                    ("age".to_string(), json!("30")),
                    ("年齢".to_string(), json!(99)),
                ]),
            )
            .unwrap();

        db.rename_node_field("Person", "age", "年齢").unwrap();

        assert!(!db
            .get_node_properties(with_leftover)
            .unwrap()
            .contains_key("年齢"));
        assert_eq!(
            db.get_node_properties(with_value).unwrap().get("年齢"),
            Some(&json!("30"))
        );
        let text = db.get_schema_text().unwrap();
        db.apply_schema(&text).unwrap();
    }

    #[test]
    fn rename_rejects_bad_requests_and_changes_nothing() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let rid = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();
        let before = db.get_schema_text().unwrap();

        for (type_name, old, new) in [
            ("Person", "age", "name"),
            ("Person", "missing", "x"),
            ("Ghost", "age", "x"),
            ("Person", "age", ""),
        ] {
            let err = db.rename_node_field(type_name, old, new).unwrap_err();
            assert!(matches!(err, GraphError::SchemaError(_)), "{err:?}");
        }
        assert!(db.rename_edge_field("Person", "age", "x").is_err());

        assert_eq!(db.get_schema_text().unwrap(), before);
        assert_eq!(
            db.get_node_properties(rid).unwrap(),
            person_props(json!("30"))
        );
    }

    const KNOWS_SCHEMA: &str =
        "node Person { id: String } edge KNOWS { from: Person to: Person props: { since: String } }";

    fn make_knows_edge(db: &mut Database, since: Value) -> EdgeRid {
        let id_props = |id: &str| HashMap::from([("id".to_string(), json!(id))]);
        let a = db.insert_node_by_name("Person", id_props("a")).unwrap();
        let b = db.insert_node_by_name("Person", id_props("b")).unwrap();
        db.insert_edge_by_name("KNOWS", a, b, HashMap::from([("since".to_string(), since)]))
            .unwrap()
    }

    #[test]
    fn rename_edge_field_moves_values() {
        let (mut db, _) = make_db();
        db.apply_schema(KNOWS_SCHEMA).unwrap();
        let eid = make_knows_edge(&mut db, json!("2020"));

        db.rename_edge_field("KNOWS", "since", "from_year").unwrap();

        assert_eq!(
            db.get_edge_properties(eid).unwrap(),
            HashMap::from([("from_year".to_string(), json!("2020"))])
        );
        let text = db.get_schema_text().unwrap();
        db.apply_schema(&text).unwrap();
    }

    // ---- Field type change ----

    #[test]
    fn change_node_field_type_converts_values() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let converted = db
            .insert_node_by_name("Person", person_props(json!(" 30 ")))
            .unwrap();
        let null = db
            .insert_node_by_name("Person", person_props(Value::Null))
            .unwrap();
        let absent = db
            .insert_node_by_name("Person", HashMap::from([("id".to_string(), json!("3"))]))
            .unwrap();

        let outcome = db
            .change_node_field_type("Person", "age", "Int", OnConversionFailure::Reject)
            .unwrap();

        assert_eq!(
            outcome,
            FieldTypeChange {
                applied: true,
                converted: 1,
                failed: 0,
                failed_records: Vec::new(),
            }
        );
        assert_eq!(
            db.get_node_properties(converted).unwrap().get("age"),
            Some(&json!(30))
        );
        assert_eq!(
            db.get_node_properties(null).unwrap().get("age"),
            Some(&Value::Null)
        );
        assert!(!db.get_node_properties(absent).unwrap().contains_key("age"));

        let text = db.get_schema_text().unwrap();
        assert!(text.contains("age: Int"), "{text}");
        db.apply_schema(&text).unwrap();
        db.patch_node_properties(
            converted,
            HashMap::from([("name".to_string(), json!("Tanaka"))]),
        )
        .unwrap();
    }

    #[test]
    fn change_type_rejects_unconvertible_values_by_default() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let good = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();
        let bad = db
            .insert_node_by_name("Person", person_props(json!("三十")))
            .unwrap();
        let before = db.get_schema_text().unwrap();

        let outcome = db
            .change_node_field_type("Person", "age", "Int", OnConversionFailure::Reject)
            .unwrap();

        assert_eq!(
            outcome,
            FieldTypeChange {
                applied: false,
                converted: 0,
                failed: 1,
                failed_records: vec![bad.0],
            }
        );
        assert_eq!(db.get_schema_text().unwrap(), before);
        assert_eq!(
            db.get_node_properties(good).unwrap().get("age"),
            Some(&json!("30"))
        );
    }

    #[test]
    fn change_type_can_null_unconvertible_values() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        let good = db
            .insert_node_by_name("Person", person_props(json!("30")))
            .unwrap();
        let bad = db
            .insert_node_by_name("Person", person_props(json!("三十")))
            .unwrap();

        let outcome = db
            .change_node_field_type("Person", "age", "Int", OnConversionFailure::SetNull)
            .unwrap();

        assert_eq!(
            outcome,
            FieldTypeChange {
                applied: true,
                converted: 1,
                failed: 1,
                failed_records: vec![bad.0],
            }
        );
        assert_eq!(
            db.get_node_properties(good).unwrap().get("age"),
            Some(&json!(30))
        );
        assert_eq!(
            db.get_node_properties(bad).unwrap().get("age"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn change_type_caps_reported_failures() {
        let (mut db, _) = make_db();
        db.apply_schema(PERSON_FULL).unwrap();
        for _ in 0..MAX_REPORTED_FAILURES + 20 {
            db.insert_node_by_name("Person", person_props(json!("x")))
                .unwrap();
        }

        let outcome = db
            .change_node_field_type("Person", "age", "Int", OnConversionFailure::Reject)
            .unwrap();

        assert_eq!(outcome.failed, (MAX_REPORTED_FAILURES + 20) as u64);
        assert_eq!(outcome.failed_records.len(), MAX_REPORTED_FAILURES);
    }

    #[test]
    fn change_type_rebuilds_index_entries() {
        let (mut db, _) = make_db();
        db.apply_schema("node Item { code: String @index }")
            .unwrap();
        let type_id = node_type_id(&mut db, "Item");
        let rid = db
            .insert_node_by_name("Item", HashMap::from([("code".to_string(), json!("42"))]))
            .unwrap();
        let path = PropertyPath::from("code");

        db.change_node_field_type("Item", "code", "Int", OnConversionFailure::Reject)
            .unwrap();

        assert_eq!(
            db.find_all_nodes(type_id, &path, &json!(42)).unwrap(),
            vec![rid.0]
        );
        let old_bytes = encode_value(&json!("42")).unwrap();
        assert!(PropertyIndex::new(&mut db.file)
            .candidates(IndexKey::new(type_id, "code", &old_bytes))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn change_type_fails_whole_on_unique_violation() {
        let (mut db, _) = make_db();
        db.apply_schema("node Item { code: String @unique }")
            .unwrap();
        let type_id = node_type_id(&mut db, "Item");
        let a = db
            .insert_node_by_name("Item", HashMap::from([("code".to_string(), json!("1"))]))
            .unwrap();
        let b = db
            .insert_node_by_name("Item", HashMap::from([("code".to_string(), json!(" 1"))]))
            .unwrap();
        let before = db.get_schema_text().unwrap();

        let err = db
            .change_node_field_type("Item", "code", "Int", OnConversionFailure::Reject)
            .unwrap_err();

        assert!(matches!(err, GraphError::UniqueViolation { .. }), "{err:?}");
        assert_eq!(db.get_schema_text().unwrap(), before);
        assert_eq!(
            db.get_node_properties(a).unwrap().get("code"),
            Some(&json!("1"))
        );
        assert_eq!(
            db.get_node_properties(b).unwrap().get("code"),
            Some(&json!(" 1"))
        );
        assert_eq!(
            db.find_all_nodes(type_id, &PropertyPath::from("code"), &json!("1"))
                .unwrap(),
            vec![a.0]
        );
    }

    #[test]
    fn change_type_rejects_unsupported_requests() {
        let (mut db, _) = make_db();
        db.apply_schema("node Item { flag: Boolean  data: Json  code: String }")
            .unwrap();

        for (field, new_type) in [
            ("flag", "Int"),
            ("data", "String"),
            ("code", "Json"),
            ("code", "List<Int>"),
            ("missing", "Int"),
        ] {
            let err = db
                .change_node_field_type("Item", field, new_type, OnConversionFailure::Reject)
                .unwrap_err();
            assert!(
                matches!(err, GraphError::SchemaError(_)),
                "{field}: {err:?}"
            );
        }
        let same = db
            .change_node_field_type("Item", "code", "String", OnConversionFailure::Reject)
            .unwrap();
        assert!(same.applied);
    }

    #[test]
    fn change_edge_field_type_converts_values() {
        let (mut db, _) = make_db();
        db.apply_schema(KNOWS_SCHEMA).unwrap();
        let eid = make_knows_edge(&mut db, json!("2020"));

        let outcome = db
            .change_edge_field_type("KNOWS", "since", "Int", OnConversionFailure::Reject)
            .unwrap();

        assert!(outcome.applied);
        assert_eq!(outcome.converted, 1);
        assert_eq!(
            db.get_edge_properties(eid).unwrap().get("since"),
            Some(&json!(2020))
        );
        db.patch_edge_properties(eid, HashMap::from([("since".to_string(), json!(2021))]))
            .unwrap();
    }

    #[test]
    fn int_to_float_and_back_round_trips() {
        let (mut db, _) = make_db();
        db.apply_schema("node Item { n: Int }").unwrap();
        let rid = db
            .insert_node_by_name("Item", HashMap::from([("n".to_string(), json!(3))]))
            .unwrap();

        db.change_node_field_type("Item", "n", "Float", OnConversionFailure::Reject)
            .unwrap();
        let value = db.get_node_properties(rid).unwrap().remove("n").unwrap();
        assert!(value.as_number().unwrap().is_f64(), "{value}");

        db.change_node_field_type("Item", "n", "Int", OnConversionFailure::Reject)
            .unwrap();
        assert_eq!(
            db.get_node_properties(rid).unwrap().get("n"),
            Some(&json!(3))
        );
    }

    // ---- Commit boundaries (WAL commit entries) ----

    fn props(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    /// Dropping a `Database` without `flush` stands in for a crash: the next open recovers
    /// from the WAL alone.
    fn crash(db: Database) {
        drop(db);
    }

    #[test]
    fn write_outside_transaction_survives_crash() {
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String }").unwrap();
        db.insert_node_by_name("User", props(&[("id", json!("u1"))]))
            .unwrap();
        crash(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
    }

    #[test]
    fn uncommitted_transaction_is_discarded_by_crash() {
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String }").unwrap();
        db.insert_node_by_name("User", props(&[("id", json!("before"))]))
            .unwrap();
        db.begin_transaction().unwrap();
        for i in 0..50 {
            db.insert_node_by_name("User", props(&[("id", json!(format!("tx{i}")))]))
                .unwrap();
        }
        crash(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn committed_transaction_survives_reopen() {
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String }").unwrap();
        db.begin_transaction().unwrap();
        db.insert_node_by_name("User", props(&[("id", json!("u1"))]))
            .unwrap();
        db.commit_transaction().unwrap();
        crash(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
    }

    #[test]
    fn partial_operation_is_discarded_by_crash() {
        // An operation interrupted half-way (here: its later writes never happen) must not
        // leave its first writes behind.
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String }").unwrap();
        let type_id = db
            .load_schema_registry()
            .unwrap()
            .node_type_id("User")
            .unwrap();
        db.op_depth += 1; // inside a public write call that has not returned yet
        PropertyStore::write(&mut db.file, &props(&[("id", json!("orphan"))])).unwrap();
        db.topo.alloc_node(&mut db.file, type_id).unwrap();
        crash(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.all_live_node_rids().unwrap().len(), 0);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn nested_write_calls_commit_once() {
        // `insert_node_with_label_names` calls other public write methods; only the outermost
        // call commits, so the WAL holds one commit entry for it.
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String } node Admin { id: String }")
            .unwrap();
        db.flush().unwrap();
        db.insert_node_with_label_names("User", vec!["Admin"], props(&[("id", json!("u"))]))
            .unwrap();
        let commits = db.file.wal_commit_count_for_test();
        assert_eq!(commits, 1);
    }

    #[test]
    fn rollback_after_nested_snapshot_restores_pre_begin_state() {
        // apply_schema takes its own snapshot when it purges fields; it must nest inside an
        // explicit transaction without breaking the outer rollback.
        let (mut db, path) = make_db();
        db.apply_schema("node User { id: String  age: Int }")
            .unwrap();
        db.insert_node_by_name("User", props(&[("id", json!("u")), ("age", json!(3))]))
            .unwrap();
        db.flush().unwrap();

        db.begin_transaction().unwrap();
        db.insert_node_by_name("User", props(&[("id", json!("v"))]))
            .unwrap();
        db.apply_schema("node User { id: String }").unwrap();
        db.rollback_transaction().unwrap();

        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        let rid = db.list_nodes(Some("User")).unwrap()[0].0;
        assert_eq!(
            db.get_node_properties(rid).unwrap().get("age"),
            Some(&json!(3))
        );
        crash(db);
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
    }

    #[test]
    fn transaction_state_errors() {
        let (mut db, _) = make_db();
        assert!(db.commit_transaction().is_err());
        assert!(db.rollback_transaction().is_err());
        db.begin_transaction().unwrap();
        assert!(db.begin_transaction().is_err());
        assert!(db.flush().is_err());
        db.rollback_transaction().unwrap();
        assert!(!db.in_transaction());
        db.flush().unwrap();
    }

    // ---- Stable record ids and system times ----

    /// A clock that returns whatever the test last stored.
    fn manual_clock(db: &mut Database) -> Arc<std::sync::atomic::AtomicI64> {
        let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000));
        let reader = now.clone();
        db.set_clock(Arc::new(move || {
            reader.load(std::sync::atomic::Ordering::SeqCst)
        }));
        now
    }

    fn set_now(clock: &std::sync::atomic::AtomicI64, t: i64) {
        clock.store(t, std::sync::atomic::Ordering::SeqCst);
    }

    fn user_db() -> (Database, std::path::PathBuf) {
        let (mut db, path) = make_db();
        db.apply_schema(
            "node User { id: String } node Admin { id: String } edge KNOWS { from: User to: User }",
        )
        .unwrap();
        (db, path)
    }

    fn add_user(db: &mut Database, id: &str) -> NodeRid {
        db.insert_node_by_name("User", props(&[("id", json!(id))]))
            .unwrap()
    }

    #[test]
    fn record_ids_are_shared_by_nodes_and_edges_and_never_reused() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        let (ia, ib, ie) = (
            db.node_record_id(a).unwrap(),
            db.node_record_id(b).unwrap(),
            db.edge_record_id(e).unwrap(),
        );
        assert_eq!((ia, ib, ie), (1, 2, 3));
        assert_eq!(db.resolve_record_id(ie).unwrap(), Some(RecordRef::Edge(e)));

        db.delete_node(b).unwrap(); // cascades the edge
        assert_eq!(db.resolve_record_id(ib).unwrap(), None);
        assert_eq!(db.resolve_record_id(ie).unwrap(), None);
        assert!(db.record_times(ie).unwrap().unwrap().deleted);

        // The freed slot is reused by the next node; its stable id is not.
        let c = add_user(&mut db, "c");
        assert_eq!(c, b);
        assert_eq!(db.node_record_id(c).unwrap(), 4);
        assert_eq!(db.resolve_record_id(ia).unwrap(), Some(RecordRef::Node(a)));
        assert_eq!(db.resolve_record_id(0).unwrap(), None);
        assert_eq!(db.resolve_record_id(99).unwrap(), None);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn system_times_follow_writes() {
        let (mut db, _) = user_db();
        let clock = manual_clock(&mut db);
        let a = add_user(&mut db, "a");
        let ia = db.node_record_id(a).unwrap();
        let times = db.record_times(ia).unwrap().unwrap();
        assert_eq!(
            (times.created_at, times.updated_at),
            (Some(1_000), Some(1_000))
        );
        assert!(!times.deleted);

        set_now(&clock, 2_000);
        db.patch_node_properties(a, props(&[("id", json!("a2"))]))
            .unwrap();
        let times = db.record_times(ia).unwrap().unwrap();
        assert_eq!(
            (times.created_at, times.updated_at),
            (Some(1_000), Some(2_000))
        );

        set_now(&clock, 3_000);
        db.add_node_label_by_name(a, "Admin").unwrap();
        assert_eq!(
            db.record_times(ia).unwrap().unwrap().updated_at,
            Some(3_000)
        );

        // Adding an edge does not count as changing its end nodes (H3).
        set_now(&clock, 4_000);
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        assert_eq!(
            db.record_times(ia).unwrap().unwrap().updated_at,
            Some(3_000)
        );
        let ie = db.edge_record_id(e).unwrap();

        set_now(&clock, 5_000);
        db.update_edge_properties(e, HashMap::new()).unwrap();
        let times = db.record_times(ie).unwrap().unwrap();
        assert_eq!(
            (times.created_at, times.updated_at),
            (Some(4_000), Some(5_000))
        );
    }

    #[test]
    fn recreating_a_deleted_record_takes_its_id_back() {
        let (mut db, _) = user_db();
        let clock = manual_clock(&mut db);
        let a = add_user(&mut db, "a");
        let ia = db.node_record_id(a).unwrap();
        db.delete_node(a).unwrap();
        let other = add_user(&mut db, "other"); // takes a's slot

        set_now(&clock, 7_000);
        let back = db
            .insert_with_record_id(ia, |db| {
                db.insert_node_by_name("User", props(&[("id", json!("a"))]))
            })
            .unwrap();
        assert_ne!(back, other);
        assert_eq!(db.node_record_id(back).unwrap(), ia);
        assert_eq!(
            db.resolve_record_id(ia).unwrap(),
            Some(RecordRef::Node(back))
        );
        let times = db.record_times(ia).unwrap().unwrap();
        assert_eq!(
            (times.created_at, times.updated_at),
            (Some(1_000), Some(7_000))
        );
        // A fresh id still comes after every id assigned so far.
        let next = add_user(&mut db, "next");
        assert_eq!(db.node_record_id(next).unwrap(), 3);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn taking_an_id_back_is_refused_when_it_does_not_fit() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        let (ia, ie) = (db.node_record_id(a).unwrap(), db.edge_record_id(e).unwrap());
        let count = db.count_nodes(None).unwrap();
        let insert = |db: &mut Database| db.insert_node_by_name("User", HashMap::new());

        // Live id, never-assigned id.
        assert!(db.insert_with_record_id(ia, insert).is_err());
        assert!(db.insert_with_record_id(42, insert).is_err());
        assert_eq!(db.count_nodes(None).unwrap(), count);

        // An edge's id cannot be given to a node.
        db.delete_edge(e).unwrap();
        assert!(db.insert_with_record_id(ie, insert).is_err());
        // `f` that creates nothing.
        assert!(db.insert_with_record_id(ie, |_| Ok(())).is_err());
        // The id is still free for the right kind of record.
        let e2 = db
            .insert_with_record_id(ie, |db| {
                db.insert_edge_by_name("KNOWS", a, b, HashMap::new())
            })
            .unwrap();
        assert_eq!(db.edge_record_id(e2).unwrap(), ie);
    }

    #[test]
    fn record_ids_and_times_persist_across_reopen() {
        let (mut db, path) = user_db();
        manual_clock(&mut db);
        let a = add_user(&mut db, "a");
        let ia = db.node_record_id(a).unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.node_record_id(a).unwrap(), ia);
        assert_eq!(
            db.record_times(ia).unwrap().unwrap().created_at,
            Some(1_000)
        );
        let b = add_user(&mut db, "b");
        assert_eq!(db.node_record_id(b).unwrap(), ia + 1);
    }

    #[test]
    fn rollback_reverts_assigned_ids() {
        // U1: ids assigned inside a rolled-back transaction are assigned again.
        let (mut db, _) = user_db();
        add_user(&mut db, "a");
        db.begin_transaction().unwrap();
        let b = add_user(&mut db, "b");
        assert_eq!(db.node_record_id(b).unwrap(), 2);
        db.rollback_transaction().unwrap();
        assert_eq!(db.resolve_record_id(2).unwrap(), None);
        let c = add_user(&mut db, "c");
        assert_eq!(db.node_record_id(c).unwrap(), 2);
    }

    #[test]
    fn vacuum_keeps_record_ids_times_and_deleted_entries() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema("node User { id: String } edge KNOWS { from: User to: User }")
            .unwrap();
        let clock = manual_clock(&mut db);
        let a = add_user(&mut db, "a");
        let gone = add_user(&mut db, "gone");
        set_now(&clock, 2_000);
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        let (ia, ig, ib, ie) = (
            db.node_record_id(a).unwrap(),
            db.node_record_id(gone).unwrap(),
            db.node_record_id(b).unwrap(),
            db.edge_record_id(e).unwrap(),
        );
        db.delete_node(gone).unwrap();
        set_now(&clock, 3_000);
        db.patch_node_properties(b, props(&[("id", json!("b2"))]))
            .unwrap();
        let before: Vec<_> = [ia, ig, ib, ie]
            .iter()
            .map(|&id| db.record_times(id).unwrap())
            .collect();

        set_now(&clock, 9_000);
        db.vacuum().unwrap();

        let after: Vec<_> = [ia, ig, ib, ie]
            .iter()
            .map(|&id| db.record_times(id).unwrap())
            .collect();
        assert_eq!(before, after);
        let Some(RecordRef::Node(new_b)) = db.resolve_record_id(ib).unwrap() else {
            panic!("b lost its id");
        };
        assert_eq!(
            db.get_node_properties(new_b).unwrap().get("id"),
            Some(&json!("b2"))
        );
        assert!(matches!(
            db.resolve_record_id(ie).unwrap(),
            Some(RecordRef::Edge(_))
        ));
        assert_eq!(db.resolve_record_id(ig).unwrap(), None);
        // The deleted id is still not reused.
        let c = add_user(&mut db, "c");
        assert_eq!(db.node_record_id(c).unwrap(), ie + 1);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn vacuum_file_keeps_record_ids() {
        let (mut db, path) = user_db();
        let a = add_user(&mut db, "a");
        let doomed = add_user(&mut db, "doomed");
        let b = add_user(&mut db, "b");
        let ib = db.node_record_id(b).unwrap();
        db.delete_node(doomed).unwrap();
        db.delete_node(a).unwrap();
        db.flush().unwrap();
        drop(db);

        Database::vacuum_file(&path).unwrap();
        let mut db = Database::open(&path).unwrap();
        let Some(RecordRef::Node(new_b)) = db.resolve_record_id(ib).unwrap() else {
            panic!("b lost its id");
        };
        assert_eq!(db.node_record_id(new_b).unwrap(), ib);
        let c = add_user(&mut db, "c");
        assert_eq!(db.node_record_id(c).unwrap(), ib + 1);
        assert!(db.verify().unwrap().is_empty());
    }

    /// Rewrites a current-version file into the v10 layout: record ids zeroed, v11 header
    /// fields zeroed, version 10. The id-table pages stay behind as unreferenced garbage.
    fn downgrade_to_v10(path: &std::path::Path) {
        let mut db = Database::open(path).unwrap();
        for rid in db.all_live_node_rids().unwrap() {
            let mut node = db.topo.read_node(&mut db.file, rid).unwrap();
            node.record_id = 0;
            db.topo.write_node(&mut db.file, &node).unwrap();
        }
        for rid in db.all_live_edge_rids().unwrap() {
            let mut edge = db.topo.read_edge(&mut db.file, rid).unwrap();
            edge.record_id = 0;
            db.topo.write_edge(&mut db.file, &edge).unwrap();
        }
        let mut page = db.file.header.serialize();
        page[8..12].copy_from_slice(&crate::storage::file::UPGRADABLE_VERSION.to_le_bytes());
        page[24..32].fill(0);
        page[80..120].fill(0);
        db.file.write_page(0, &page).unwrap();
        db.file.flush().unwrap();
    }

    /// A `Database` over a file opened for upgrade, as `upgrade_file` builds it.
    fn upgrade_db(path: &std::path::Path) -> Database {
        Database::with_file(DatabaseFile::open_for_upgrade(path).unwrap())
    }

    #[test]
    fn upgrade_file_assigns_ids_to_a_v10_file() {
        let (mut db, path) = user_db();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        db.flush().unwrap();
        drop(db);
        downgrade_to_v10(&path);

        assert!(matches!(
            Database::open(&path),
            Err(GraphError::NeedsUpgrade { found: 10 })
        ));
        assert!(Database::upgrade_file(&path).unwrap());
        assert!(!Database::upgrade_file(&path).unwrap());

        let mut db = Database::open(&path).unwrap();
        assert!(db.verify().unwrap().is_empty());
        let mut ids = [
            db.node_record_id(a).unwrap(),
            db.node_record_id(b).unwrap(),
            db.edge_record_id(e).unwrap(),
        ];
        // Times of records that predate v11 are unknown, not "the upgrade time".
        let times = db.record_times(ids[0]).unwrap().unwrap();
        assert_eq!((times.created_at, times.updated_at), (None, None));
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3]);
        let c = add_user(&mut db, "c");
        assert_eq!(db.node_record_id(c).unwrap(), 4);
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 3);
    }

    #[test]
    fn interrupted_upgrade_leaves_the_v10_file() {
        let (mut db, path) = user_db();
        add_user(&mut db, "a");
        db.flush().unwrap();
        drop(db);
        downgrade_to_v10(&path);

        // Do the upgrade's writes but "crash" before its final flush.
        {
            let mut db = upgrade_db(&path);
            for rid in db.all_live_node_rids().unwrap() {
                let mut node = db.topo.read_node(&mut db.file, rid).unwrap();
                node.record_id = RecordIds::new(&mut db.file)
                    .assign(RecordKind::Node, rid, None)
                    .unwrap();
                db.topo.write_node(&mut db.file, &node).unwrap();
            }
            db.file.header.version = crate::storage::file::VERSION;
            db.file.write_header().unwrap();
        }
        assert!(matches!(
            Database::open(&path),
            Err(GraphError::NeedsUpgrade { found: 10 })
        ));
        assert!(Database::upgrade_file(&path).unwrap());
        let mut db = Database::open(&path).unwrap();
        assert!(db.verify().unwrap().is_empty());
    }

    // ---- Change history ----

    fn kinds(changes: &[Value]) -> Vec<String> {
        changes
            .iter()
            .map(|c| c["kind"].as_str().unwrap_or("").to_string())
            .collect()
    }

    fn last_tx(db: &mut Database) -> (TransactionInfo, Vec<Value>) {
        let seq = db.list_transactions(&TransactionFilter::default()).unwrap()[0].seq;
        db.transaction_changes(seq).unwrap().unwrap()
    }

    fn history_kinds(db: &mut Database, id: u64) -> Vec<String> {
        let changes: Vec<Value> = db
            .record_history(id, 0, None)
            .unwrap()
            .into_iter()
            .map(|c| c.change)
            .collect();
        kinds(&changes)
    }

    #[test]
    fn each_write_call_outside_a_transaction_is_one_history_transaction() {
        let (mut db, _) = user_db();
        let clock = manual_clock(&mut db);
        set_now(&clock, 5_000);
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();

        let (info, changes) = last_tx(&mut db);
        assert_eq!(info.committed_at, 5_000);
        assert!(info.annotations.is_empty());
        assert_eq!(
            changes,
            vec![
                json!({"kind": "node_created", "id": id, "type": "User", "labels": [],
                        "props": {"id": "a"}})
            ]
        );
        // apply_schema in `user_db` was the first.
        assert_eq!(info.seq, 2);
    }

    #[test]
    fn an_update_records_only_the_changed_declared_fields() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String  name: String  age: Int }")
            .unwrap();
        let a = db
            .insert_node_by_name(
                "User",
                props(&[("id", json!("a")), ("name", json!("A")), ("age", json!(1))]),
            )
            .unwrap();
        let id = db.node_record_id(a).unwrap();
        db.patch_node_properties(a, props(&[("name", json!("B")), ("age", json!(1))]))
            .unwrap();
        let (_, changes) = last_tx(&mut db);
        assert_eq!(
            changes,
            vec![json!({"kind": "property_changed", "id": id, "name": "name",
                        "before": "A", "after": "B"})]
        );

        db.update_node_properties(a, props(&[("id", json!("a"))]))
            .unwrap();
        let (_, changes) = last_tx(&mut db);
        assert_eq!(
            changes,
            vec![
                json!({"kind": "property_changed", "id": id, "name": "age", "before": 1}),
                json!({"kind": "property_changed", "id": id, "name": "name", "before": "B"}),
            ]
        );

        // A call that changes nothing records nothing.
        let before = db.list_transactions(&TransactionFilter::default()).unwrap();
        db.patch_node_properties(a, props(&[("id", json!("a"))]))
            .unwrap();
        assert_eq!(
            db.list_transactions(&TransactionFilter::default()).unwrap(),
            before
        );
    }

    #[test]
    fn an_explicit_transaction_is_one_history_transaction_with_its_annotations() {
        let (mut db, _) = user_db();
        db.begin_transaction_with(Annotations::from([
            ("op".to_string(), "import".to_string()),
            ("source".to_string(), "ui".to_string()),
        ]))
        .unwrap();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        db.insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        // Not visible until committed.
        let id_a = db.node_record_id(a).unwrap();
        assert!(db.record_history(id_a, 0, None).unwrap().is_empty());
        db.commit_transaction().unwrap();

        let (info, changes) = last_tx(&mut db);
        assert_eq!(
            info.annotations.get("op").map(String::as_str),
            Some("import")
        );
        assert_eq!(
            kinds(&changes),
            vec!["node_created", "node_created", "edge_created"]
        );
        let id_b = db.node_record_id(b).unwrap();
        assert_eq!(changes[2]["src"], json!(id_a));
        assert_eq!(changes[2]["dst"], json!(id_b));

        let filter = TransactionFilter {
            annotations: Annotations::from([("op".to_string(), "import".to_string())]),
            ..Default::default()
        };
        let found = db.list_transactions(&filter).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].seq, info.seq);
        let history = db.record_history(id_a, 0, None).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].transaction, info);
    }

    #[test]
    fn a_rolled_back_transaction_leaves_no_history() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();
        let before = db.list_transactions(&TransactionFilter::default()).unwrap();

        db.begin_transaction_with(Annotations::from([("op".to_string(), "x".to_string())]))
            .unwrap();
        db.patch_node_properties(a, props(&[("id", json!("b"))]))
            .unwrap();
        add_user(&mut db, "c");
        db.rollback_transaction().unwrap();

        assert_eq!(
            db.list_transactions(&TransactionFilter::default()).unwrap(),
            before
        );
        assert_eq!(history_kinds(&mut db, id), vec!["node_created"]);
        // The next transaction starts clean: no leftover annotations.
        add_user(&mut db, "d");
        assert!(last_tx(&mut db).0.annotations.is_empty());
    }

    #[test]
    fn deleting_a_node_records_its_edges_first_then_the_node() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let e = db.insert_edge_by_name("KNOWS", a, b, props(&[])).unwrap();
        let id_e = db.edge_record_id(e).unwrap();
        let id_a = db.node_record_id(a).unwrap();
        db.delete_node(a).unwrap();

        let (_, changes) = last_tx(&mut db);
        assert_eq!(kinds(&changes), vec!["edge_deleted", "node_deleted"]);
        assert_eq!(changes[0]["id"], json!(id_e));
        assert_eq!(changes[1]["props"], json!({"id": "a"}));
        assert_eq!(
            history_kinds(&mut db, id_a),
            vec!["node_deleted", "node_created"]
        );
    }

    #[test]
    fn label_changes_are_recorded_for_nodes_and_edges() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let e = db
            .insert_edge_by_name("KNOWS", a, b, HashMap::new())
            .unwrap();
        let (id_a, id_e) = (db.node_record_id(a).unwrap(), db.edge_record_id(e).unwrap());

        db.add_node_label_by_name(a, "Admin").unwrap();
        assert_eq!(
            last_tx(&mut db).1,
            vec![json!({"kind": "label_added", "id": id_a, "label": "Admin"})]
        );
        db.remove_node_label_by_name(a, "Admin").unwrap();
        assert_eq!(kinds(&last_tx(&mut db).1), vec!["label_removed"]);

        db.add_edge_label_dynamic(e, "CLOSE").unwrap();
        assert_eq!(
            last_tx(&mut db).1,
            vec![
                json!({"kind": "label_registered", "record_kind": "edge", "label": "CLOSE"}),
                json!({"kind": "label_added", "id": id_e, "label": "CLOSE"}),
            ]
        );

        // A dynamic insert is one created entry that already carries its labels.
        db.insert_node_with_dynamic_labels("User", vec!["Pinned"], props(&[("id", json!("c"))]))
            .unwrap();
        let (_, changes) = last_tx(&mut db);
        assert_eq!(kinds(&changes), vec!["label_registered", "node_created"]);
        assert_eq!(changes[1]["labels"], json!(["Pinned"]));
    }

    #[test]
    fn schema_changes_record_what_the_schema_text_cannot_restore() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String  note: String  age: String }")
            .unwrap();
        let (_, changes) = last_tx(&mut db);
        assert_eq!(kinds(&changes), vec!["schema_changed"]);
        assert!(changes[0].get("before").is_none());

        let a = db
            .insert_node_by_name(
                "User",
                props(&[
                    ("id", json!("a")),
                    ("note", json!("n")),
                    ("age", json!(" 42 ")),
                ]),
            )
            .unwrap();
        let id = db.node_record_id(a).unwrap();

        // Removing a field records the value it drops.
        db.apply_schema("node User { id: String  age: String }")
            .unwrap();
        let (_, changes) = last_tx(&mut db);
        assert_eq!(kinds(&changes), vec!["schema_changed", "property_changed"]);
        assert_eq!(
            changes[1],
            json!({"kind": "property_changed", "id": id, "name": "note", "before": "n"})
        );

        // A rename is one entry.
        db.rename_node_field("User", "age", "years").unwrap();
        assert_eq!(
            last_tx(&mut db).1,
            vec![
                json!({"kind": "field_renamed", "record_kind": "node", "type": "User",
                        "from": "age", "to": "years"})
            ]
        );

        // A type change records each converted value.
        db.change_node_field_type("User", "years", "Int", OnConversionFailure::Reject)
            .unwrap();
        assert_eq!(
            last_tx(&mut db).1,
            vec![
                json!({"kind": "field_type_changed", "record_kind": "node", "type": "User",
                       "name": "years", "from": "String", "to": "Int"}),
                json!({"kind": "property_changed", "id": id, "name": "years",
                       "before": " 42 ", "after": 42}),
            ]
        );

        // Re-applying the same schema records nothing.
        let before = db.list_transactions(&TransactionFilter::default()).unwrap();
        let text = db.get_schema_text().unwrap();
        db.apply_schema(&text).unwrap();
        assert_eq!(
            db.list_transactions(&TransactionFilter::default()).unwrap(),
            before
        );
    }

    #[test]
    fn leftover_values_of_removed_fields_are_not_history() {
        let (mut db, _) = make_db();
        db.apply_schema("node User { id: String  note: String }")
            .unwrap();
        let a = db
            .insert_node_by_name("User", props(&[("id", json!("a")), ("note", json!("n"))]))
            .unwrap();
        let id = db.node_record_id(a).unwrap();
        // Bypass the purge so a leftover value stays in the record.
        let ast = crate::schema::parser::parse("node User { id: String }").unwrap();
        crate::schema::store::save_schema(&mut db.file, &ast).unwrap();
        db.file.commit_wal().unwrap();

        db.patch_node_properties(a, props(&[("id", json!("b"))]))
            .unwrap();
        assert_eq!(
            last_tx(&mut db).1,
            vec![json!({"kind": "property_changed", "id": id, "name": "id",
                        "before": "a", "after": "b"})]
        );
    }

    #[test]
    fn list_transactions_pages_and_filters_by_time() {
        let (mut db, _) = user_db();
        let clock = manual_clock(&mut db);
        for (i, t) in [100, 200, 300, 400].into_iter().enumerate() {
            set_now(&clock, t);
            add_user(&mut db, &format!("u{i}"));
        }
        let all = db.list_transactions(&TransactionFilter::default()).unwrap();
        // Newest first; the schema transaction comes last.
        let seqs: Vec<u64> = all.iter().map(|t| t.seq).collect();
        assert_eq!(seqs, vec![5, 4, 3, 2, 1]);

        let page = db
            .list_transactions(&TransactionFilter {
                limit: 2,
                before_seq: Some(5),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.iter().map(|t| t.seq).collect::<Vec<_>>(), vec![4, 3]);

        let window = db
            .list_transactions(&TransactionFilter {
                since_ms: Some(200),
                until_ms: Some(400),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            window.iter().map(|t| t.committed_at).collect::<Vec<_>>(),
            vec![300, 200]
        );
        assert!(db.transaction_changes(99).unwrap().is_none());
    }

    #[test]
    fn record_history_pages_by_sequence_number() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();
        for v in ["b", "c", "d"] {
            db.patch_node_properties(a, props(&[("id", json!(v))]))
                .unwrap();
        }
        let all = db.record_history(id, 0, None).unwrap();
        let afters: Vec<Value> = all.iter().map(|c| c.change["after"].clone()).collect();
        assert_eq!(
            afters,
            vec![json!("d"), json!("c"), json!("b"), Value::Null]
        );

        let older = db
            .record_history(id, 2, Some(all[1].transaction.seq))
            .unwrap();
        assert_eq!(older.len(), 2);
        assert_eq!(older[0].change["after"], json!("b"));
        assert_eq!(older[1].change["kind"], json!("node_created"));
        assert!(db.record_history(9_999, 0, None).unwrap().is_empty());
    }

    #[test]
    fn a_recreated_record_continues_its_history() {
        let (mut db, _) = user_db();
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();
        db.delete_node(a).unwrap();
        db.insert_with_record_id(id, |db| {
            db.insert_node_by_name("User", props(&[("id", json!("a"))]))
        })
        .unwrap();
        assert_eq!(
            history_kinds(&mut db, id),
            vec!["node_created", "node_deleted", "node_created"]
        );
    }

    #[test]
    fn history_follows_the_commit_boundaries_across_a_crash() {
        let (mut db, path) = user_db();
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();
        db.begin_transaction().unwrap();
        db.patch_node_properties(a, props(&[("id", json!("b"))]))
            .unwrap();
        crash(db);

        let mut db = Database::open(&path).unwrap();
        assert_eq!(history_kinds(&mut db, id), vec!["node_created"]);
        assert_eq!(
            db.list_transactions(&TransactionFilter::default())
                .unwrap()
                .len(),
            2
        );
        // The log is appendable after recovery.
        let a = match db.resolve_record_id(id).unwrap() {
            Some(RecordRef::Node(rid)) => rid,
            other => panic!("unexpected {other:?}"),
        };
        db.patch_node_properties(a, props(&[("id", json!("c"))]))
            .unwrap();
        assert_eq!(
            history_kinds(&mut db, id),
            vec!["property_changed", "node_created"]
        );
    }

    #[test]
    fn vacuum_keeps_the_history() {
        let mut db = Database::open_in_memory().unwrap();
        db.apply_schema("node User { id: String }").unwrap();
        let a = add_user(&mut db, "a");
        let b = add_user(&mut db, "b");
        let id = db.node_record_id(b).unwrap();
        db.delete_node(a).unwrap();
        db.patch_node_properties(b, props(&[("id", json!("c"))]))
            .unwrap();
        let before = db.list_transactions(&TransactionFilter::default()).unwrap();
        let history = db.record_history(id, 0, None).unwrap();

        db.vacuum().unwrap();
        assert_eq!(
            db.list_transactions(&TransactionFilter::default()).unwrap(),
            before
        );
        assert_eq!(db.record_history(id, 0, None).unwrap(), history);
        // And it keeps growing from where it was.
        let b = match db.resolve_record_id(id).unwrap() {
            Some(RecordRef::Node(rid)) => rid,
            other => panic!("unexpected {other:?}"),
        };
        db.delete_node(b).unwrap();
        assert_eq!(history_kinds(&mut db, id)[0], "node_deleted");
        assert_eq!(
            db.list_transactions(&TransactionFilter::default())
                .unwrap()
                .len(),
            before.len() + 1
        );
    }

    #[test]
    fn vacuum_file_keeps_the_history() {
        let (mut db, path) = user_db();
        let a = add_user(&mut db, "a");
        let id = db.node_record_id(a).unwrap();
        db.patch_node_properties(a, props(&[("id", json!("b"))]))
            .unwrap();
        let history = db.record_history(id, 0, None).unwrap();
        db.flush().unwrap();
        drop(db);

        Database::vacuum_file(&path).unwrap();
        let mut db = Database::open(&path).unwrap();
        assert_eq!(db.record_history(id, 0, None).unwrap(), history);
        assert!(db.verify().unwrap().is_empty());
    }

    #[test]
    fn a_failing_cypher_query_leaves_no_writes_and_no_history() {
        let (mut db, _) = user_db();
        let before = db.list_transactions(&TransactionFilter::default()).unwrap();
        let result = db.op_atomic(|db| {
            crate::cypher::execute_cypher_query(db, "CREATE (:User {id: 'x'})")?;
            Err::<(), _>(GraphError::InvalidCommand("boom".to_string()))
        });
        assert!(result.is_err());
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 0);
        assert_eq!(
            db.list_transactions(&TransactionFilter::default()).unwrap(),
            before
        );

        // Inside a transaction, only the failing call is undone.
        db.begin_transaction().unwrap();
        add_user(&mut db, "a");
        let failed = db.op_atomic(|db| {
            crate::cypher::execute_cypher_query(db, "CREATE (:User {id: 'y'})")?;
            Err::<(), _>(GraphError::InvalidCommand("boom".to_string()))
        });
        assert!(failed.is_err());
        db.commit_transaction().unwrap();
        assert_eq!(db.count_nodes(Some("User")).unwrap(), 1);
        assert_eq!(kinds(&last_tx(&mut db).1), vec!["node_created"]);
    }

    #[test]
    fn an_upgraded_file_starts_with_an_empty_history() {
        let (mut db, path) = user_db();
        add_user(&mut db, "a");
        db.flush().unwrap();
        drop(db);
        downgrade_to_v10(&path);
        assert!(Database::upgrade_file(&path).unwrap());

        let mut db = Database::open(&path).unwrap();
        assert!(db
            .list_transactions(&TransactionFilter::default())
            .unwrap()
            .is_empty());
        let b = add_user(&mut db, "b");
        let id = db.node_record_id(b).unwrap();
        assert_eq!(history_kinds(&mut db, id), vec!["node_created"]);
    }
}
