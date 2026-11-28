//! UniFFI surface for ChiffonDB.
//!
//! This crate is a thin adapter over `chiffondb_core::api`. It exists alongside
//! `chiffondb-ffi` (flutter_rust_bridge) so that both clients can be served
//! without touching `chiffondb-core`.
//!
//! Scope is deliberately minimal for now: open a database and read nodes. The
//! remaining API is added as the Kotlin client needs it.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chiffondb_core::api;

uniffi::setup_scaffolding!();

/// Errors crossing the FFI boundary.
///
/// `chiffondb_core::api` reports failures as `String`, so there is nothing
/// finer to map onto yet. A single variant keeps the Kotlin side to one
/// exception type; splitting it later is a source-compatible change on Rust's
/// side but not on Kotlin's, so it is worth doing before the API spreads.
///
/// The field is `reason`, not `message`: the generated Kotlin error extends
/// `Exception`, and a `message` field collides with `Throwable.message`.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ChiffonError {
    #[error("{reason}")]
    Db { reason: String },
}

impl From<String> for ChiffonError {
    fn from(reason: String) -> Self {
        ChiffonError::Db { reason }
    }
}

type Result<T> = std::result::Result<T, ChiffonError>;

/// A node or edge address.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct RecordId {
    pub page: u32,
    pub slot: u16,
}

impl From<api::RecordId> for RecordId {
    fn from(rid: api::RecordId) -> Self {
        RecordId {
            page: rid.page,
            slot: rid.slot,
        }
    }
}

impl From<RecordId> for api::RecordId {
    fn from(rid: RecordId) -> Self {
        api::RecordId {
            page: rid.page,
            slot: rid.slot,
        }
    }
}

/// A stable record id resolved to the live record it names.
#[derive(Debug, Clone, Copy, uniffi::Record)]
pub struct ResolvedRecord {
    /// `true` for an edge, `false` for a node.
    pub is_edge: bool,
    pub rid: RecordId,
}

/// An open database.
///
/// UniFFI hands objects to the foreign side as `Arc<Self>` and therefore only
/// exposes `&self` methods, while every `api::Connection` method needs
/// `&mut self`. The `Mutex` bridges that gap and makes the handle `Sync`, which
/// UniFFI also requires.
#[derive(uniffi::Object)]
pub struct Connection {
    inner: Mutex<api::Connection>,
    /// Database file path; `None` for in-memory connections.
    path: Option<PathBuf>,
}

impl Connection {
    /// Runs `f` against the locked connection.
    ///
    /// A poisoned lock means another thread panicked mid-operation, so the
    /// database state is not trustworthy; it is surfaced as an error rather
    /// than recovered.
    fn with<T>(
        &self,
        f: impl FnOnce(&mut api::Connection) -> std::result::Result<T, String>,
    ) -> Result<T> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "connection lock is poisoned".to_string())?;
        Ok(f(&mut guard)?)
    }
}

#[uniffi::export]
impl Connection {
    /// Opens an existing database file.
    #[uniffi::constructor]
    pub fn open(path: String) -> Result<Connection> {
        let inner = api::Connection::open(path.clone())?;
        Ok(Connection {
            inner: Mutex::new(inner),
            path: Some(PathBuf::from(path)),
        })
    }

    /// Creates a new database file and opens it.
    #[uniffi::constructor]
    pub fn create(path: String) -> Result<Connection> {
        let inner = api::Connection::create(path.clone())?;
        Ok(Connection {
            inner: Mutex::new(inner),
            path: Some(PathBuf::from(path)),
        })
    }

    /// Opens a database that lives only in memory.
    #[uniffi::constructor]
    pub fn open_in_memory() -> Result<Connection> {
        let inner = api::Connection::open_in_memory()?;
        Ok(Connection {
            inner: Mutex::new(inner),
            path: None,
        })
    }

    /// Flushes pending writes and releases the file lock.
    ///
    /// Named `shutdown` rather than `close`: the generated Kotlin object already
    /// has a `close()` from `AutoCloseable`, which disposes the handle. This is
    /// the database-level flush and is a separate concern.
    pub fn shutdown(&self) -> Result<()> {
        self.with(|c| c.close())
    }

    /// Applies a schema definition.
    pub fn apply_schema(&self, schema_text: String) -> Result<()> {
        self.with(|c| c.apply_schema(schema_text))
    }

    /// Inserts a node of `type_name` with `props_json` as its properties.
    pub fn insert_node(&self, type_name: String, props_json: String) -> Result<RecordId> {
        self.with(|c| c.insert_node(type_name, props_json))
            .map(RecordId::from)
    }

    /// Returns one node's properties as a JSON object string.
    pub fn get_node_properties(&self, rid: RecordId) -> Result<String> {
        self.with(|c| c.get_node_properties(rid.into()))
    }

    /// Returns all nodes as a JSON array string, optionally filtered by type.
    pub fn list_nodes(&self, type_name: Option<String>) -> Result<String> {
        self.with(|c| c.list_nodes(type_name))
    }

    /// Counts nodes, optionally filtered by type.
    pub fn count_nodes(&self, type_name: Option<String>) -> Result<u64> {
        self.with(|c| c.count_nodes(type_name))
    }

    /// Replaces a node's properties with `props_json`.
    pub fn update_node_properties(&self, rid: RecordId, props_json: String) -> Result<()> {
        self.with(|c| c.update_node_properties(rid.into(), props_json))
    }

    /// Merges `props_json` into a node's properties, leaving the rest alone.
    pub fn patch_node_properties(&self, rid: RecordId, props_json: String) -> Result<()> {
        self.with(|c| c.patch_node_properties(rid.into(), props_json))
    }

    /// Deletes a node. Its edges go with it.
    pub fn delete_node(&self, rid: RecordId) -> Result<()> {
        self.with(|c| c.delete_node(rid.into()))
    }

    pub fn node_exists(&self, rid: RecordId) -> Result<bool> {
        self.with(|c| Ok(c.node_exists(rid.into())))
    }

    /// Returns a node's label names as a JSON array string.
    pub fn get_node_labels(&self, rid: RecordId) -> Result<String> {
        self.with(|c| c.get_node_labels(rid.into()))
    }

    /// Adds a label to a node, registering the name if it is unknown.
    /// Returns `{id, created}` as a JSON object string.
    pub fn add_node_label_dynamic(&self, rid: RecordId, label_name: String) -> Result<String> {
        self.with(|c| c.add_node_label_dynamic(rid.into(), label_name))
    }

    /// Removes a label from a node (by label name).
    pub fn remove_node_label(&self, rid: RecordId, label_name: String) -> Result<()> {
        self.with(|c| c.remove_node_label(rid.into(), label_name))
    }

    /// Inserts a node of `type_name` carrying `labels`, registering unknown
    /// label names on the fly.
    pub fn insert_node_with_dynamic_labels(
        &self,
        type_name: String,
        labels: Vec<String>,
        props_json: String,
    ) -> Result<RecordId> {
        self.with(|c| c.insert_node_with_dynamic_labels(type_name, labels, props_json))
            .map(|r| RecordId::from(r.rid))
    }

    /// Recreates a deleted node under its old stable record id `id` (an undo). The
    /// id must name a deleted node. The node keeps its created time; its updated
    /// time becomes now.
    pub fn insert_node_with_id(
        &self,
        type_name: String,
        props_json: String,
        id: u64,
    ) -> Result<RecordId> {
        self.with(|c| c.insert_node_with_id(type_name, props_json, id))
            .map(RecordId::from)
    }

    /// Recreates a deleted edge under its old stable record id `id`, like
    /// `insert_node_with_id`.
    pub fn insert_edge_with_id(
        &self,
        type_name: String,
        from: RecordId,
        to: RecordId,
        props_json: String,
        id: u64,
    ) -> Result<RecordId> {
        self.with(|c| c.insert_edge_with_id(type_name, from.into(), to.into(), props_json, id))
            .map(RecordId::from)
    }

    /// Stable record id of a live node. Unlike a `RecordId`, it is never given
    /// to another record, even after this one is deleted.
    pub fn node_id(&self, rid: RecordId) -> Result<u64> {
        self.with(|c| c.node_id(rid.into()))
    }

    /// Stable record id of a live edge. Nodes and edges share one id space.
    pub fn edge_id(&self, rid: RecordId) -> Result<u64> {
        self.with(|c| c.edge_id(rid.into()))
    }

    /// The live record a stable record id names; `None` when it is deleted or
    /// was never assigned.
    pub fn resolve_id(&self, id: u64) -> Result<Option<ResolvedRecord>> {
        self.with(|c| c.resolve_id(id)).map(|r| {
            r.map(|r| ResolvedRecord {
                is_edge: r.is_edge,
                rid: r.rid.into(),
            })
        })
    }

    /// System times of a record as a JSON string:
    /// `{"created_at": ms|null, "updated_at": ms|null, "deleted": bool}` in UTC
    /// milliseconds (`null` = unknown: the record predates the format that added
    /// times), or `null` when the id was never assigned. Deleted records keep
    /// their times.
    pub fn record_times(&self, id: u64) -> Result<String> {
        self.with(|c| c.record_times(id))
    }

    /// Inserts an edge of `type_name` between two nodes.
    pub fn insert_edge(
        &self,
        type_name: String,
        from: RecordId,
        to: RecordId,
        props_json: String,
    ) -> Result<RecordId> {
        self.with(|c| c.insert_edge(type_name, from.into(), to.into(), props_json))
            .map(RecordId::from)
    }

    /// Returns all edges as a JSON array string, optionally filtered by type.
    ///
    /// Each entry carries its endpoints, so the client can rebuild the graph
    /// without asking for them one at a time.
    pub fn list_edges(&self, type_name: Option<String>) -> Result<String> {
        self.with(|c| c.list_edges(type_name))
    }

    /// Returns one edge's properties as a JSON object string.
    pub fn get_edge_properties(&self, rid: RecordId) -> Result<String> {
        self.with(|c| c.get_edge_properties(rid.into()))
    }

    /// Replaces an edge's properties with `props_json`.
    pub fn update_edge_properties(&self, rid: RecordId, props_json: String) -> Result<()> {
        self.with(|c| c.update_edge_properties(rid.into(), props_json))
    }

    pub fn delete_edge(&self, rid: RecordId) -> Result<()> {
        self.with(|c| c.delete_edge(rid.into()))
    }

    pub fn edge_exists(&self, rid: RecordId) -> Result<bool> {
        self.with(|c| Ok(c.edge_exists(rid.into())))
    }

    /// Returns an edge's endpoints as a JSON object string.
    pub fn get_edge_endpoints(&self, rid: RecordId) -> Result<String> {
        self.with(|c| c.get_edge_endpoints(rid.into()))
    }

    /// Returns the schema definition text stored in the database.
    pub fn get_schema_text(&self) -> Result<String> {
        self.with(|c| c.get_schema_text())
    }

    /// Renames a field of a node type, moving the stored values to the new name.
    pub fn rename_node_field(
        &self,
        type_name: String,
        old_name: String,
        new_name: String,
    ) -> Result<()> {
        self.with(|c| c.rename_node_field(type_name, old_name, new_name))
    }

    /// Renames a prop of an edge type, moving the stored values to the new name.
    pub fn rename_edge_field(
        &self,
        type_name: String,
        old_name: String,
        new_name: String,
    ) -> Result<()> {
        self.with(|c| c.rename_edge_field(type_name, old_name, new_name))
    }

    /// Changes the type of a node type's field, converting the stored values. Returns a JSON
    /// object `{"applied", "converted", "failed", "failed_records"}`; see
    /// `chiffondb_core::api::Connection::change_node_field_type`.
    pub fn change_node_field_type(
        &self,
        type_name: String,
        field_name: String,
        new_type: String,
        null_on_failure: bool,
    ) -> Result<String> {
        self.with(|c| c.change_node_field_type(type_name, field_name, new_type, null_on_failure))
    }

    /// Edge counterpart of `change_node_field_type`.
    pub fn change_edge_field_type(
        &self,
        type_name: String,
        field_name: String,
        new_type: String,
        null_on_failure: bool,
    ) -> Result<String> {
        self.with(|c| c.change_edge_field_type(type_name, field_name, new_type, null_on_failure))
    }

    /// Returns the declared node type names.
    pub fn node_type_names(&self) -> Result<Vec<String>> {
        self.with(|c| c.node_type_names())
    }

    /// Returns the declared edge type names.
    pub fn edge_type_names(&self) -> Result<Vec<String>> {
        self.with(|c| c.edge_type_names())
    }

    /// Starts a transaction. Changes are held until `commit_transaction`.
    pub fn begin_transaction(&self) -> Result<()> {
        self.with(|c| c.begin_transaction())
    }

    pub fn commit_transaction(&self) -> Result<()> {
        self.with(|c| c.commit_transaction())
    }

    pub fn rollback_transaction(&self) -> Result<()> {
        self.with(|c| c.rollback_transaction())
    }

    /// Starts a transaction carrying annotations: a JSON object of string values (e.g.
    /// `{"op": "delete node", "source": "ui"}`) kept by its change-history entry.
    pub fn begin_transaction_with(&self, annotations_json: String) -> Result<()> {
        self.with(|c| c.begin_transaction_with(annotations_json))
    }

    /// Committed changes of the record with stable id `id`, newest first, as a JSON array of
    /// `{"seq", "committed_at", "annotations", "change"}`. At most `limit` (0 = all), and only
    /// from transactions before `before_seq` when given.
    pub fn record_history(&self, id: u64, limit: u32, before_seq: Option<u64>) -> Result<String> {
        self.with(|c| c.record_history(id, limit, before_seq))
    }

    /// Committed transactions, newest first, as a JSON array of
    /// `{"seq", "committed_at", "annotations"}`. `limit` 0 = all; `since_ms` is inclusive and
    /// `until_ms` exclusive (UTC ms); `annotation_filter_json` is a JSON object that every
    /// returned transaction's annotations must contain.
    pub fn list_transactions(
        &self,
        limit: u32,
        before_seq: Option<u64>,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        annotation_filter_json: Option<String>,
    ) -> Result<String> {
        self.with(|c| {
            c.list_transactions(
                limit,
                before_seq,
                since_ms,
                until_ms,
                annotation_filter_json,
            )
        })
    }

    /// Every change of transaction `seq` in order, as `{"seq", "committed_at",
    /// "annotations", "changes": [...]}`, or `null` if there is no such transaction.
    pub fn transaction_changes(&self, seq: u64) -> Result<String> {
        self.with(|c| c.transaction_changes(seq))
    }

    /// Writes a consistent, self-contained copy of the database to `path` while
    /// the connection stays open.
    ///
    /// The copy opens on its own, without a `-wal` or `-lock` file. `path` must
    /// not exist yet (the caller supplies a fresh temporary path and renames it
    /// itself). Fails during an active transaction and for in-memory databases.
    /// Other calls on this connection wait until the copy is done.
    pub fn snapshot_to(&self, path: String) -> Result<()> {
        let src = self
            .path
            .as_deref()
            .ok_or_else(|| "cannot snapshot an in-memory database".to_string())?;
        self.with(|c| {
            // The api layer does not expose `flush`, but `commit_transaction`
            // flushes. `begin_transaction` doubles as the "no transaction is
            // active" check: flushing mid-transaction would checkpoint
            // uncommitted pages into the main file and break rollback.
            c.begin_transaction()
                .map_err(|e| format!("cannot snapshot during a transaction: {e}"))?;
            c.commit_transaction()?;
            copy_synced(src, Path::new(&path)).map_err(|e| format!("snapshot failed: {e}"))
        })
    }
}

/// Copies `src` to a new file at `dst` and fsyncs it. Removes `dst` again on failure.
fn copy_synced(src: &Path, dst: &Path) -> io::Result<()> {
    let mut input = OpenOptions::new().read(true).open(src)?;
    // `create_new` refuses to overwrite an existing file.
    let mut output = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let copied = io::copy(&mut input, &mut output).and_then(|_| output.sync_all());
    if copied.is_err() {
        drop(output);
        let _ = std::fs::remove_file(dst);
    }
    copied
}

/// Upgrades a database file of the previous format version in place, so that
/// `Connection::open` accepts it. Returns `false` when the file is already
/// current. The file must not be open. `open` on an old file fails with a
/// reason that names this function; take a copy first if older software must
/// still read the original.
#[uniffi::export]
pub fn upgrade_file(path: String) -> Result<bool> {
    Ok(api::Connection::upgrade_file(path)?)
}

/// Returns the ChiffonDB version this binding was built against.
///
/// Used by the client as a cheap end-to-end check that the native library
/// loaded and the ABI matches.
#[uniffi::export]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SCHEMA: &str = "node Person {\n  name: String\n}\n\nedge Knows {\n  from: Person\n  to: Person\n  props: {}\n}\n";

    fn rid_of(c: &Connection, name: &str) -> RecordId {
        c.insert_node("Person".into(), format!(r#"{{"name":"{name}"}}"#))
            .unwrap()
    }

    fn new_db(dir: &Path) -> Connection {
        let c = Connection::create(dir.join("src.chiffon").to_string_lossy().into()).unwrap();
        c.apply_schema(SCHEMA.into()).unwrap();
        c
    }

    fn names(c: &Connection) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(&c.list_nodes(None).unwrap()).unwrap();
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.to_string())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn snapshot_opens_standalone_with_all_data() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        let a = rid_of(&c, "a");
        let b = rid_of(&c, "b");
        c.insert_edge("Knows".into(), a, b, "{}".into()).unwrap();

        let dst = dir.path().join("snap.chiffon");
        c.snapshot_to(dst.to_string_lossy().into()).unwrap();
        assert!(!dir.path().join("snap.chiffon-wal").exists());
        assert!(!dir.path().join("snap.chiffon-lock").exists());

        let s = Connection::open(dst.to_string_lossy().into()).unwrap();
        assert_eq!(s.count_nodes(None).unwrap(), 2);
        assert_eq!(names(&s), names(&c));
        let edges: serde_json::Value = serde_json::from_str(&s.list_edges(None).unwrap()).unwrap();
        assert_eq!(edges.as_array().unwrap().len(), 1);
    }

    #[test]
    fn source_keeps_working_and_snapshot_is_unaffected() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        rid_of(&c, "a");
        let dst = dir.path().join("snap.chiffon");
        c.snapshot_to(dst.to_string_lossy().into()).unwrap();

        rid_of(&c, "b");
        assert_eq!(c.count_nodes(None).unwrap(), 2);
        let s = Connection::open(dst.to_string_lossy().into()).unwrap();
        assert_eq!(s.count_nodes(None).unwrap(), 1);
        drop(s);

        // A second snapshot sees the newer state.
        let dst2 = dir.path().join("snap2.chiffon");
        c.snapshot_to(dst2.to_string_lossy().into()).unwrap();
        let s2 = Connection::open(dst2.to_string_lossy().into()).unwrap();
        assert_eq!(s2.count_nodes(None).unwrap(), 2);
    }

    #[test]
    fn snapshot_to_existing_path_fails_and_keeps_file() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        let dst = dir.path().join("exists");
        std::fs::write(&dst, b"keep").unwrap();
        assert!(c.snapshot_to(dst.to_string_lossy().into()).is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"keep");
        rid_of(&c, "still works");
    }

    #[test]
    fn snapshot_during_transaction_fails_and_transaction_survives() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        rid_of(&c, "a");
        c.begin_transaction().unwrap();
        rid_of(&c, "uncommitted");
        let dst = dir.path().join("snap.chiffon");
        assert!(c.snapshot_to(dst.to_string_lossy().into()).is_err());
        assert!(!dst.exists());
        c.rollback_transaction().unwrap();
        assert_eq!(c.count_nodes(None).unwrap(), 1);
        c.snapshot_to(dst.to_string_lossy().into()).unwrap();
    }

    #[test]
    fn snapshot_of_in_memory_database_fails() {
        let dir = tempfile::tempdir().unwrap();
        let c = Connection::open_in_memory().unwrap();
        let dst = dir.path().join("snap.chiffon");
        assert!(c.snapshot_to(dst.to_string_lossy().into()).is_err());
        assert!(!dst.exists());
    }

    #[test]
    fn concurrent_writes_are_serialized_with_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let c = Arc::new(new_db(dir.path()));
        let writer = {
            let c = Arc::clone(&c);
            std::thread::spawn(move || {
                for i in 0..200 {
                    c.insert_node("Person".into(), format!(r#"{{"name":"n{i}"}}"#))
                        .unwrap();
                }
            })
        };
        for i in 0..5 {
            let dst = dir.path().join(format!("snap{i}.chiffon"));
            c.snapshot_to(dst.to_string_lossy().into()).unwrap();
            let s = Connection::open(dst.to_string_lossy().into()).unwrap();
            // Each snapshot is a prefix of the writes: readable and consistent.
            assert!(s.count_nodes(None).unwrap() <= 200);
            assert_eq!(s.count_nodes(None).unwrap() as usize, names(&s).len());
        }
        writer.join().unwrap();
        assert_eq!(c.count_nodes(None).unwrap(), 200);
    }

    #[test]
    fn stable_ids_survive_delete_and_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        let a = rid_of(&c, "a");
        let b = rid_of(&c, "b");
        let e = c.insert_edge("Knows".into(), a, b, "{}".into()).unwrap();
        let (ia, ib, ie) = (
            c.node_id(a).unwrap(),
            c.node_id(b).unwrap(),
            c.edge_id(e).unwrap(),
        );
        assert_eq!((ia, ib, ie), (1, 2, 3));

        let nodes: serde_json::Value = serde_json::from_str(&c.list_nodes(None).unwrap()).unwrap();
        let mut ids: Vec<u64> = nodes
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_u64().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [ia, ib]);
        let edges: serde_json::Value = serde_json::from_str(&c.list_edges(None).unwrap()).unwrap();
        assert_eq!(edges[0]["id"], ie);
        assert_eq!(edges[0]["src_id"], ia);
        assert_eq!(edges[0]["dst_id"], ib);

        c.delete_node(b).unwrap();
        assert!(c.resolve_id(ib).unwrap().is_none());
        let times: serde_json::Value = serde_json::from_str(&c.record_times(ib).unwrap()).unwrap();
        assert_eq!(times["deleted"], true);
        assert!(times["created_at"].as_i64().unwrap() > 0);

        let b2 = c
            .insert_node_with_id("Person".into(), r#"{"name":"b"}"#.into(), ib)
            .unwrap();
        let resolved = c.resolve_id(ib).unwrap().unwrap();
        assert!(!resolved.is_edge);
        assert_eq!((resolved.rid.page, resolved.rid.slot), (b2.page, b2.slot));
        let e2 = c
            .insert_edge_with_id("Knows".into(), a, b2, "{}".into(), ie)
            .unwrap();
        assert_eq!(c.edge_id(e2).unwrap(), ie);
        assert!(c.resolve_id(ie).unwrap().unwrap().is_edge);

        // A live id cannot be taken twice; a never-assigned id reads as null.
        assert!(c
            .insert_node_with_id("Person".into(), "{}".into(), ia)
            .is_err());
        assert_eq!(c.record_times(999).unwrap(), "null");
    }

    #[test]
    fn upgrade_file_reports_a_current_file_as_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src.chiffon");
        let c = new_db(dir.path());
        c.shutdown().unwrap();
        drop(c);
        assert!(!upgrade_file(path.to_string_lossy().into()).unwrap());
        Connection::open(path.to_string_lossy().into()).unwrap();
    }

    #[test]
    fn change_history_is_queryable() {
        let dir = tempfile::tempdir().unwrap();
        let c = new_db(dir.path());
        c.begin_transaction_with(r#"{"op": "add"}"#.into()).unwrap();
        let a = c
            .insert_node("Person".into(), r#"{"name":"a"}"#.into())
            .unwrap();
        c.commit_transaction().unwrap();
        let id = c.node_id(a).unwrap();

        let history: serde_json::Value =
            serde_json::from_str(&c.record_history(id, 10, None).unwrap()).unwrap();
        assert_eq!(history[0]["change"]["kind"], "node_created");
        assert_eq!(history[0]["annotations"]["op"], "add");
        let seq = history[0]["seq"].as_u64().unwrap();

        let txs: serde_json::Value =
            serde_json::from_str(&c.list_transactions(1, None, None, None, None).unwrap()).unwrap();
        assert_eq!(txs[0]["seq"].as_u64(), Some(seq));
        let tx: serde_json::Value =
            serde_json::from_str(&c.transaction_changes(seq).unwrap()).unwrap();
        assert_eq!(tx["changes"][0]["id"].as_u64(), Some(id));
    }
}
