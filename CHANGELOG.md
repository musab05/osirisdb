# Changelog

All notable changes to the `OsirisDB` project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed & Refactored

- **Storage Engine Module Reorganization & Naming**:
  - Renamed `Storage` to `StorageEngine` (`src/storage/file/storage.rs` → `src/storage/engine.rs`).
  - Renamed `HeapFile` to `RelationFile` (`src/storage/file/heap_file.rs` → `src/storage/disk/relation_file.rs`) and moved `FileRegistry` to `src/storage/disk/`.
  - Renamed `TablePage` to `HeapPage` (`src/storage/page/table_page.rs` → `src/storage/page/heap/heap_page.rs`) and `header.rs` to `page_header.rs`.
  - Renamed `LogManager` / `LogManagerInner` to `WalManager` / `WalBuffer` and `log_record.rs` to `wal_record.rs` under `src/storage/wal/`.
  - Renamed `RecoveryEngine` to `RecoveryManager` and moved `CheckpointData`, `CheckpointManager`, and `RecoveryManager` under `src/storage/recovery/`.
  - Renamed `Clog` to `TransactionStatusStore` and reorganized transaction, lock, and MVCC modules under `src/storage/transaction/` (`visibility.rs` → `mvcc.rs`, `resource.rs` → `lock_resource.rs`).
  - Reorganized supporting storage submodules: `pool/` → `buffer/` (`buffer_pool_capacity.rs` → `buffer_pool_config.rs`), `config.rs` → `config/storage_config.rs`, `error.rs` → `error/storage_error.rs`, `btree/` → `index/btree/`, `util/checksum.rs` → `integrity/checksum.rs`, `toast/` → `overflow/` (`overflow_manager.rs`, `overflow_pointer.rs`), and `tuple/tuple.rs` → `tuple/tuple_codec.rs`.
- **File Registry & Error Handling**:
  - Updated `FileRegistry::register` to return `Result<u32, StorageError>` and added `StorageError::FileIdExhausted`, `FileIdConflict`, and `FileStillPinned` variants.
  - Updated `BufferPool::register_file` to validate physical file paths via canonicalization and reject conflicting file ID registrations.

### Fixed

- Fixed `TableHeap::open` to store the registered `file_id` instead of hard-coding `0`.
- Fixed `RecoveryManager` undo for `Update` records to delete the `after_image` slot before restoring `before_image`.

## [0.8.1] - 2026-09-27

### Added

- **Multi-Version Concurrency Control (MVCC) & Visibility Architecture**:
  - Implemented 28-byte on-disk `TupleHeader` layout storing `t_xmin` (creating TxnId), `t_xmax` (deleting/updating TxnId), `t_cid` (command ID), `t_ctid` (pointer to next version / `RecordId`), and `t_infomask` (hint bit flags).
  - Implemented `TupleInfoMask` bit flags for caching transaction states directly in tuple headers: `XMIN_COMMITTED`, `XMIN_ABORTED`, `XMAX_COMMITTED`, `XMAX_ABORTED`, `XMAX_IS_LOCK`, `HAS_NULL`, `HAS_VARWIDTH`, and `IS_TOAST_POINTER`.
  - Implemented dynamic bit-packed in-memory Commit Log (`Clog`) allocating 2 bits per transaction (`InProgress`, `Committed`, `Aborted`) for fast transaction status lookups.
  - Implemented point-in-time `Snapshot` isolation tracking `xmin` (lowest active TxnId), `xmax` (next TxnId), and `xip_list` (active transaction list), exposed via `TransactionManager::take_snapshot()`.
  - Implemented PostgreSQL-compliant MVCC tuple visibility evaluation (`is_tuple_visible`) checking `xmin`/`xmax` against snapshot and CLOG state with automatic hint-bit caching on the tuple header.
  - Added comprehensive MVCC integration tests covering snapshot isolation, concurrent modifications, hint bit updates, and deleted/aborted tuple visibility (`tests/storage/mvcc_test.rs`).
- **Storage Engine Configuration Management (`StorageConfig`)**:
  - Implemented `StorageConfig` struct to externalize engine settings and tune database behavior:
    - `shared_buffers` (buffer pool frame capacity)
    - `wal_buffers` (double-buffer WAL page capacity)
    - `checkpoint_timeout` and `checkpoint_completion_target`
    - `bgwriter_delay` and `bgwriter_lru_maxpages`
    - `autovacuum_vacuum_threshold` and `autovacuum_vacuum_scale_factor`
  - Added `osirisdb.conf` configuration file loader and parser with fallback default parameters.
- **Transaction Management & Lifecycle (`Transaction` & `TransactionManager`)**:
  - Implemented `Transaction` tracking transaction state (`Active`, `Committed`, `Aborted`), transaction ID (`TxnId`), and `prev_lsn` chain.
  - Implemented thread-safe `TransactionManager` coordinating `begin()`, `commit()`, and `abort()` workflows, emitting corresponding `Begin`, `Commit`, and `Abort` log records.
  - Added active transaction retrieval (`get_active_transactions()`) to support snapshotting and checkpointing.
  - Updated `TableHeap` DML operations (`insert_tuple`, `update_tuple`, `delete_tuple`) to accept optional transaction handles and link log record LSN chains (`txn.set_prev_lsn(lsn)`).
  - Added comprehensive transaction tests in `tests/storage/transaction_manager_test.rs`.
- **Comprehensive DML Logging & WAL Log Management**:
  - Implemented physiological Write-Ahead Logging (`LogManager`) with double-buffered `LogManagerInner` for non-blocking concurrent log appending.
  - Added atomic LSN generation (`AtomicU64`), group commit batching via condition variables (`Condvar`), and background flusher thread.
  - Supported log record types: `Insert`, `Update`, `Delete`, `Begin`, `Commit`, `Abort`, `CheckpointBegin`, `CheckpointEnd`, and Compensation Log Records (`CLR`).
  - Added CRC32C checksum validation and before/after byte image tracking on all log records.
  - Added `truncate_before(lsn)` to `LogManager` for WAL log space reclamation after checkpoints.
- **Checkpointing Infrastructure (`CheckpointData` & `CheckpointManager`)**:
  - Implemented `CheckpointData` capturing the Active Transaction Table (ATT) with `last_lsn` and Dirty Page Table (DPT) with `rec_lsn`.
  - Implemented `CheckpointManager` coordinating non-fuzzy/fuzzy checkpoints by writing `CheckpointBegin` and `CheckpointEnd` records and capturing dirty page metadata from `BufferPool`.
  - Persisted checkpoint master record metadata in `checkpoint.meta`.
- **ARIES-Based Crash Recovery Engine (`RecoveryEngine`)**:
  - Implemented full three-phase ARIES recovery algorithm:
    - **Analysis Phase**: Scans forward from the last checkpoint record to reconstruct the Active Transaction Table and Dirty Page Table.
    - **Redo Phase**: Repeats history by scanning from the minimum `rec_lsn` in the DPT and reapplying logged modifications (`Insert`, `Update`, `Delete`, `Compensation`).
    - **Undo Phase**: Rolls back all active/uncommitted transactions backwards along `prev_lsn` chains, writing Compensation Log Records (CLRs) with `undo_next_lsn` to guarantee idempotency across multiple crashes.
  - Added ARIES recovery integration tests in `tests/storage/recovery_test.rs` (testing committed, aborted, uncommitted transactions, crash during undo, and recovery idempotency).
- **Multi-File Storage & Dynamic Buffer Pool Management**:
  - Implemented `FileRegistry` mapping `file_id` (`u32`) to file paths and `HeapFile` instances with `load_from_disk` and `persist_to_disk` metadata persistence.
  - Refactored `BufferPool` to support multi-file operations (`register_file`, `unregister_file`, page indexing by `(file_id, page_id)`).
  - Implemented `BufferPoolCapacity` utilizing `sysinfo` for host memory auto-detection and dynamic buffer pool allocation.
- **Storage Lifecycle & Engine Recovery**:
  - Added `Storage::shutdown` for graceful teardown (flushing dirty buffers, flushing log manager, persisting file registry).
  - Added `Storage::recover` integrating automatic ARIES recovery on engine startup.
- **Benchmarks & Performance**:
  - Added `bench_checkpoint_manager` and `bench_aries_recovery` Criterion benchmarks in `benches/storage/database_bench.rs`.
  - Added concurrent appending and group commit benchmarks for `LogManager`.

### Changed & Refactored

- **Storage Layer WAL Integration**:
  - Deprecated and removed legacy `wal.rs` module in favor of the double-buffered `LogManager` and `RecoveryEngine`.
  - Updated `Storage`, `BufferPool`, and `TableHeap` to integrate `LogManager` and enforce Write-Ahead Logging constraints before page flushes.
  - Refactored `BPlusTreeIndex` multi-page borrowing with `get_two_pages_mut` for borrow-checker safety during page splits/merges and underflow handling (eliminating raw pointer casting).
  - Enhanced `BPlusTreeIndex` insert logic for unique constraint verification.

### Fixed

- Corrected method name spelling to `total_free_space` in `TablePage`.
- Corrected index page header size and byte offset alignments in `index_page.rs`.
- Fixed log record deserialization payload parsing in `recovery.rs`.

## [0.8.0] - 2026-08-07

### Added

- **Storage Engine Enhancements**:
  - Implemented slotted page format (`TablePage`, `PageHeader`) replacing raw page management for better space utilization.
  - Added TOAST (The Oversized-Attribute Storage Technique) support for serializing and deserializing large, out-of-line tuples.
  - Introduced page compaction and `vacuum` methods in `TableHeap` to reclaim fragmented free space.
  - Replaced FNV-1a hashing with CRC32C checksums for robust data integrity verification across all storage pages.
  - Enhanced page persistence with Write-Ahead Logging (WAL) and added `write_page_durable` for immediate `fsync` support.

## [0.7.0] - 2026-07-20

### Added

- **B+Tree Indexing & On-Disk Index Page Storage**:
  - Implemented `BPlusTreeIndex` supporting lookup, insert, delete, and recursive page split/merge deletion algorithms.
  - Introduced `IndexPage` for index page management with structural header layout (including `free_space_pointer` / FSP, header size of 9 bytes, page free list, and deallocation).
  - Added page underflow handling, index page missing errors, and storage directory validation checks.
  - Coupled catalog `TableEntry` with `TableHeap` and `BPlusTreeIndex` storage backends.
- **Write-Ahead Logging (WAL) & Crash Consistency**:
  - Implemented Write-Ahead Logging (`WAL` module) for crash consistency and page modification recovery.
  - Added WAL logging support to `HeapFile` page allocation and storage operations for durable data updates.
- **SQL Session Management & `USE` Statement**:
  - Added full pipeline support for `USE <database>;` SQL statements (`UseDatabaseStmt`).
  - Integrated `USE` statement support into lexer, parser, AST, binder, and session module (`database_session`).
- **SQL Execution & Query Pipeline**:
  - Implemented equality predicate filtering in `SELECT` statement `WHERE` clauses (`WHERE col = val`).
  - Added `sql` and `execution` top-level modules for executing raw SQL command strings and managing end-to-end statement execution workflows.
- **CASE Expression Binder & Evaluator**:
  - Added compile-time scalar evaluation and binding for simple and searched `CASE` expressions in `eval_expr`.
  - Added comprehensive binder integration tests for `CASE` expressions (`tests/binder/expr_test.rs`).
- **Runtime Constraint Enforcement**:
  - Added runtime primary key and uniqueness constraint enforcement in `execute_insert_table` via sequential table heap scans (supporting single-column and composite key constraints).
  - Added integration tests for INSERT constraint violations (`tests/executor/constraint_test.rs`).
- **Buffer Pool & Storage Primitives**:
  - Added `frame_to_page` reverse mapping in `BufferPool` for efficient frame lookups and page lifecycle management.
  - Introduced `RawPage` struct for handling raw byte array page storage.
  - Exposed `as_bytes_mut` on `Page` for direct buffer modifications.

### Changed & Refactored

- **Storage Layer Modularization**:
  - Reorganized `src/storage` into modular subdirectories (`btree`, `file`, `heap`, `page`, `pool`, `ddl`).
  - Fixed page eviction bug in `BufferPool` and `HeapFile::write_page` to resolve page IDs using the buffer pool `page_table` rather than reading corrupted bytes from index page headers.
- **Thread-Safety & Memory Safety**:
  - Updated `BufferPool` handles in `TableHeap` and `SystemCatalog` to `Arc<Mutex<BufferPool>>` for thread-safe concurrent access.
  - Refactored `Interner` with `get_or_intern` for thread-safe string interning.
- **Error Handling & Insert Optimizations**:
  - Updated `RecordId::from_bytes` to return `Result<RecordId, StorageError>` for safer byte decoding error handling.
  - Optimized `INSERT` execution key validation and reused pre-serialized keys.
  - Enhanced table constraint handling and validation in Binder.
- **Documentation & Benchmarks**:
  - Added 1000-row INSERT execution performance test suite (`tests/executor/insert_test.rs`) and Criterion benchmarks (`benches/executor/insert_bench.rs`).
  - Moved architecture diagrams and execution lifecycle documentation from `README.md` to `ARCHITECTURE.md`.

### Added

- **Expression Binder & Evaluator**:
  - Implemented a bind-time scalar expression evaluator (`eval_expr`) supporting literals, unary operators (`+`, `-`, `NOT`), binary operators (arithmetic, comparison, logical, string concatenation), `IS NULL`, `BETWEEN`, and `IN` list validation.
  - Integrated support for standard functions: `now()`, `current_timestamp()`, `current_date()`, `upper()`, `lower()`, and `coalesce()`.
  - Introduced `BindError::DivisionByZero` and improved diagnostic details on `BindError::TypeMismatch`.
- **SQL INSERT Support (DML)**:
  - Added query parsing for SQL `INSERT` statements with support for `VALUES`, `SELECT`, and `ON CONFLICT` clauses.
  - Implemented insert binder logic, target column resolution, and constraint checking.
  - Added strict bind-time type validation, range-checking (e.g., for `SMALLINT`), and implicit integer-to-float widening.
  - Implemented insert execution with persistent table heap writing to store tuple pages on disk.
- **Query Execution (SELECT)**:
  - Implemented basic `SELECT * FROM table_name` binding and execution logic to retrieve records from table heap files.
- **System Catalog Persistence & Recovery**:
  - Added disk persistence and recovery for `SystemCatalog` metadata (database, schema, and table definitions).
  - Integrated system catalog writing into DDL executors for database, schema, and table creation.
  - Enabled automatic restoration of the in-memory catalog state from system tables on database startup.
  - Enabled dynamic OID initialization on startup as `max(existing OIDs) + 1` to prevent ID collisions.
- **On-Disk Storage Engine**:
  - Structured storage directories under a root `data_dir` to organize databases, schemas, and tables.
  - Configured the buffer pool manager to automatically flush all dirty frames to disk on database shutdown (`Drop` implementation).
  - Added extensive integration tests for storage, tuple serialization, and dirty eviction behavior.
- **New Types and Aliases**:
  - Added keyword support for SQL/PostgreSQL type aliases including `INT2`, `INT4`, `INT8`, `BOOL`, `CHARACTER`, `FLOAT4`, `FLOAT8`, `VARBINARY`, `TIMESTAMPTZ`.
  - Added AST representations for `Interval` and `Bytea` types.

### Changed & Optimized

- **Binder Performance**:
  - Pre-built index lookup maps (`col_map`) to optimize column name checks from O(N) to O(1).
  - Moved NOT NULL and primary key validation out of row iteration.
  - Pre-evaluated literal `DEFAULT` expressions once per statement rather than per row.
- **Parser Optimizations**:
  - Streamlined parser expression evaluation by passing LHS by move and reading binding power by reference.
  - Optimized parser `parse_data_type` to match on token variants directly, eliminating string allocations and case conversions.
- **Refactoring**:
  - Renamed query table AST module from `query/table.rs` to `query/table_ref.rs`.

## [0.5.0] - 2026-06-17

### Added

- **Buffer Pool Manager**: Implemented `BufferPool` to manage a fixed-capacity, in-memory cache of pages backed by `HeapFile` using an LRU eviction policy.
- **Storage Error Handling**: Added `StorageError::BufferPoolFull` to handle cases where all frames are pinned.
- **Integration Tests**: Added an integration test suite for verifying buffer pool pinning/unpinning, LRU eviction, dirty page flushing, and error handling.

## [0.4.0] - 2026-06-10

### Added

- **Storage Engine**: Introduced a synchronous disk-storage engine (`src/storage/`) to manage on-disk layout under a root data directory (`data_dir`).
- **Database Directory DDL**: Implemented creation and removal of database directories on disk, including automatic setup of default `public` schema directories.
- **Executor Integration**: Configured `Executor` to accept an optional `Storage` engine and added `Executor::new_in_memory` fallback for tests and benchmarks.
- **Storage Benchmarks & Tests**: Added Criterion benchmark suite (`benches/storage/`) and integration tests (`tests/executor/database_test.rs`) to verify storage behaviour.

## [0.3.0] - 2026-06-09

### Added

- **Execution Engine**: Implemented the baseline execution framework (`Executor`) to apply bound statements to the catalog.
- **Database DDL Executor**: Added support for executing `CREATE DATABASE` statements (with optional owner, encoding, locale, tablespace, connection limits, and `IF NOT EXISTS` handling).
- **Integration Tests**: Added an integration test suite under `tests/executor/` to verify executor correctness, catalog state persistence, and OID increments.
- **Performance Benchmarks**: Added Criterion benchmark suite under `benches/executor/` to measure catalog-size impact on binding and execution speeds.

## [0.2.0] - 2026-06-07

### Added

- **Testing Framework**: Initialized project-wide testing. Relocated integration tests from `src/tests` to the root-level `tests/` directory so they are automatically run by Cargo.
- **Benchmarking & Profiling**: Integrated the `criterion` benchmarking crate as a dev-dependency and configured catalog, lexer, and parser benchmarks with custom profiling harnesses.

### Fixed

- **Doctest Maintenance**: Removed illustrative test code blocks from doc comments in favor of the dedicated integration test suites.
- **AST Consistency**: Renamed the `Statement::CreateDataBase` variant to `CreateDatabase` in `src/ast/statement.rs` and `src/parser/ddl/create.rs` to fix spelling consistency.
- **Lexer Test Harness**: Fixed the `lex` helper in the lexer integration tests to correctly scan up to `TokenKind::Eof`.

## [0.1.0] - 2026-05-31

### Added

- **Hand-written Lexer**: Implemented byte-based tokenizer with standard SQL keywords and nested block comment support.
- **Recursive-Descent Parser**: Modular parser utilizing Rust extension traits.
- **Pratt Operator Precedence Parser**: Successfully parses complex SQL expressions with correct operator precedence.
- **Structured AST**: Built comprehensive representation of queries, DDL, and DML.
- **PostgreSQL DDL Support**:
  - `CREATE TABLE` (parameterized data types, constraints, default values, tablespace, ON COMMIT actions).
  - `CREATE INDEX` (CONCURRENTLY, UNIQUE, index columns, sorting order, null ordering, include list, filter expressions).
  - `CREATE VIEW` (OR REPLACE, TEMPORARY, recursive, materialized, custom columns, options, WITH CHECK OPTION).
  - `CREATE SCHEMA` (authorization, IF NOT EXISTS).
  - `CREATE SEQUENCE` (AS type, START WITH, INCREMENT BY, bounds, cache, cycle, ownership).
  - `DROP TABLE` (IF EXISTS, multiple targets, cascade/restrict behavior).
  - `TRUNCATE TABLE` (multiple tables, cascade/restrict, restart/continue identity).
  - `CREATE TYPE` (ENUM, composite/row types, RANGE, custom BASE types, and DOMAIN definitions with validation constraints and defaults).
  - `CREATE DATABASE` (IF NOT EXISTS, owner, encoding, locale, tablespace, connection limit).
  - `CREATE ROLE/USER` (IF NOT EXISTS, LOGIN, PASSWORD, SUPERUSER, CREATEDB, CREATEROLE, INHERIT, REPLICATION, CONNECTION LIMIT, VALID UNTIL, IN ROLE, ROLE).
  - `CREATE TABLESPACE` (OWNER, LOCATION, IF NOT EXISTS).
  - `CREATE EXTENSION` (IF NOT EXISTS, SCHEMA, VERSION, CASCADE).
  - `CREATE TRIGGER` (CONSTRAINT, BEFORE/AFTER/INSTEAD OF timing, INSERT/UPDATE/DELETE/TRUNCATE events, REFERENCING transition tables, FOR EACH ROW/STATEMENT level, conditional WHEN clause, execute function/procedure, and custom extensions: PRIORITY, TAGS, ENABLED/DISABLED).
  - `CREATE FUNCTION` (OR REPLACE, IF NOT EXISTS, parameters with modes [IN/OUT/INOUT/VARIADIC] and default values, returns clause [SETOF, TABLE, VOID, TRIGGER], languages [SQL, PL/pgSQL, PL/Python, PL/Perl, PL/Tcl, custom], volatility [VOLATILE/STABLE/IMMUTABLE], null behavior [STRICT/CALLED ON NULL INPUT], security definer/invoker, parallel safety, planner parameters [COST, ROWS], GUC variables [SET], and custom extensions: upfront ACCESS visibility, RAISES exceptions declaration, and clean BEGIN...END procedural block bodies or dollar-quoted bodies).
  - `CREATE PROCEDURE` (OR REPLACE, IF NOT EXISTS, parameters with modes [IN/OUT/INOUT/VARIADIC] and default values, languages [SQL, PL/pgSQL, PL/Python, PL/Perl, PL/Tcl, custom], security definer/invoker, GUC variables [SET], and custom extensions: TRANSACTION CONTROL declaration, TIMEOUT execution limit, IDEMPOTENT marker, RETRIES auto-retry count, ACCESS visibility, RAISES exceptions declaration, and dollar-quoted or BEGIN...END bodies).
- **PostgreSQL DML / Query Support**:
  - `SELECT` queries with CTE (WITH), joins, wildcards, distinct, aggregates (group by/having), sorting (order by), paging (limit/offset/fetch), and set operations (UNION/INTERSECT/EXCEPT).
  - SQL literal value tracking.
- **Library API**: Added crate-level access by refactoring module hierarchy to support integration in external projects.
- **Open-source Scaffolding**: Added Apache-2.0 License, CONTRIBUTING guidelines, detailed Architecture blueprints, and README examples.
