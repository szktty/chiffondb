# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Stable record ids. Every node and edge has a `u64` id that, unlike its `RecordId`, is never
  given to another record after it is deleted, and survives `vacuum`. `node_record_id` /
  `edge_record_id` / `resolve_record_id` map between the two, and `insert_with_record_id`
  recreates a deleted record under its old id (for undo). `list_nodes` / `list_edges` JSON carries
  `id` (and `src_id` / `dst_id` for edges). UniFFI: `node_id`, `edge_id`, `resolve_id`,
  `insert_node_with_id`, `insert_edge_with_id`.
- System times: each record keeps its created and last-updated time (UTC milliseconds), set by the
  database on every write (`record_times`; UniFFI returns JSON).
- `Database::upgrade_file` (UniFFI: `upgrade_file`) converts a file of the previous format (v10)
  in place. Records that predate it get ids, and their times read as unknown.
- Change history. Every committed write call (outside a transaction) or transaction that changes
  something is recorded: created and deleted records with all their properties, changed
  properties (before and after), added and removed labels, dynamic label registrations, and
  schema changes, including the values a field removal drops and the values a type change
  converts. `begin_transaction_with` attaches annotations to a transaction. Read it back with
  `record_history` (one record, newest first), `list_transactions` (paging, time window,
  annotation filter) and `transaction_changes`; UniFFI returns JSON. Rolled-back transactions
  leave no history, and `vacuum` keeps it. An import roughly doubles the file size.

- Schema type and property names accept Unicode identifiers (`node 人物 { 名前: String }`), and
  any other name can be written between backticks (`` `first name` ``), as in Cypher.
  `get_schema_text` quotes a name only when it needs it. Names are not Unicode-normalized.
- `rename_node_field` / `rename_edge_field` rename a field and move the stored values (and index
  entries) to the new name.
- `change_node_field_type` / `change_edge_field_type` change a field's type among `String`,
  `Int`, `Float`, `Boolean` and `DateTime`, converting the stored values. A value with no exact
  counterpart rejects the change, or becomes `null` on request; either way the affected records
  are reported.

### Changed

- On-disk format `VERSION` 11. Opening a v10 file fails with `NeedsUpgrade` until it is
  upgraded with `upgrade_file`; older versions are still rejected.
- The WAL has commit boundaries (WAL format 2). Crash recovery replays only committed work: each
  public write call outside a transaction, one `execute_cypher` query, or a whole explicit
  transaction is applied completely or not at all. Previously a crash could leave a partially
  applied call or transaction behind. Writes made through `DatabaseFile` directly must now be
  committed (`commit_wal`) or flushed, or they are discarded on the next open. A WAL left by an
  older version is still replayed in full.
- A failing `execute_cypher` query is rolled back as a whole; previously the writes made before
  the failure stayed.
- `Database` has `begin_transaction` / `commit_transaction` / `rollback_transaction`;
  `Connection`'s transactions use them. `flush` and `vacuum` fail while a transaction is open.
- Removing a field from the schema now drops its stored values from that type's records.
  Previously they stayed in the records and were still returned by reads.

- Inserting a node no longer slows down as the number of nodes of the same type grows: the label
  index registers a new node on its chain's head page instead of walking the whole chain.
- The page cache tracks recency in O(1) per access; previously each access scanned the cache, so
  a larger `max_memory_bytes` made every page read slower.

### Fixed

- After a field was removed from the schema, `patch_node_properties` / `patch_edge_properties`
  rejected every record that still held a value for it (`unknown field`). Such leftover values
  are now ignored on read and dropped on the next write.
- On a file-backed database, a schema change or a dynamic label registration made inside a
  transaction was not undone by a rollback.
- A user type whose name starts with a primitive type name (`Integer`, `StringValue`) could not
  be used as a field or edge endpoint type; the schema was rejected.
- `README.md` and `llms-full.txt` still described the ~2000-node cap removed in 0.2.0.

## [0.2.0] - 2026-07-13

### Added

- Variable-length topology: node/edge/property pages now grow on the file's append tail, resolved
  through per-kind page directories, removing the previous ~2000-node cap (the ceiling is now the
  u32 logical page space). See `ARCHITECTURE.md` for the on-disk format.
- Tier-1 label index: `list_nodes` / `count_nodes` by type are now O(matches) instead of a full
  scan; a node is indexed under every label it carries (primary + additional/dynamic).
- Tier-2 property index: fields declared `@index` in the schema get an on-disk equality index that
  accelerates `find` / `find_all` (flat and nested-scalar `PropertyPath` keys; partial index —
  scalars only). Details in `ARCHITECTURE.md` (Indexes).
- Tier-3 unique constraint: fields declared `@unique` reject duplicate values on insert/update
  (`UniqueViolation`), enforced pre-write; also queryable via the tier-2 index.
- On-disk format bumped to version 8; older files are rejected (no backward compatibility).
- Traversal: `any_key_contains` now recurses into `Json` objects and arrays, so keyword search
  reaches string values nested inside an aggregated `Json` property. Only string values are
  matched (object keys are not); top-level string matching is unchanged.
- Traversal: filter `property`, `OrderBy` `key`, property-reference `key`, group-by keys, and
  aggregate function properties accept a nested-path form `{ "path": ["props", "name"] }` in
  addition to a flat string key. Resolves to a nested scalar value (array indexing / JSON
  containment are out of scope). Existing flat-string keys are unchanged (backward compatible).
- Dynamic labels: `insert_node_with_dynamic_labels`, `add_node_label_dynamic`, and
  `add_edge_label_dynamic` register unknown label names on the fly (assigning a `u16` type id
  without `apply_schema`) and return a name → `{ id, created }` mapping. Dynamic labels share the
  schema id space and are preserved across later schema migrations.
- FFI: the dynamic-label API is exposed on `Connection` for the language bindings. Assignments
  are returned as JSON object strings (`{"id":<u16>,"created":<bool>}`), consistent with the
  existing label getters; the node insert returns a `DynamicInsertResult { rid, assignments_json }`.
- Insertion is now amortized O(1): per-kind free-slot hints in the header let node/edge/property
  inserts reuse freed slots without a linear scan.
- Property-store space reclaim: deleting or updating a node/edge now returns its property space
  to an intrusive free-page list for reuse; freed slots are tombstoned and a page rejoins the free
  list once it is fully empty (page-granular reclaim, not intra-page compaction).
- On-disk format bumped to version 10 (from 8); older files are rejected (no backward
  compatibility).

### Fixed

- Crash recovery: `open` now checkpoints the WAL before reading the header, so changes made since
  the last flush (held only in the WAL) are recovered instead of being silently orphaned.
- Corruption resistance: a corrupt/hostile `.chiffon` file now surfaces a `StorageCorrupted` error
  instead of panicking or looping — bounds-checked slotted-page/value reads and page-count-bounded
  chain walks throughout storage and the indexes.
- The tier-2 index hash is now a fixed FNV-1a instead of `std`'s `DefaultHasher`, whose output is
  not stable across Rust releases (a change would have silently broken lookups and `@unique`).
- `insert_edge` validates that its endpoints exist before writing, closing a silent-corruption
  path from freed/invalid `NodeRid`s.
- A node's/edge's additional labels are now normalized to a set before persisting: the primary
  type id is excluded and duplicate ids are dropped (first occurrence wins, input order
  preserved). Centralized in the single write-through point so all insert/add/remove paths share
  the invariant.

## [0.1.0] - 2026-06-22

Initial release.
