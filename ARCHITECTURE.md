# OsirisDB Architecture

OsirisDB is a modular SQL database engine written in Rust. Its architecture separates SQL processing, catalog management, statement execution, and the storage subsystem. The project is under active development; this document describes the implementation represented by the current source tree and distinguishes it from planned query-processing work.

> **Status:** Development project. The architecture and feature set are evolving. This document is not a claim of production readiness or full PostgreSQL compatibility.

## Contents

- [1. Design Goals](#1-design-goals)
- [2. System Overview](#2-system-overview)
- [3. SQL Processing Pipeline](#3-sql-processing-pipeline)
- [4. Catalog and Metadata](#4-catalog-and-metadata)
- [5. Executor](#5-executor)
- [6. Storage Engine](#6-storage-engine)
- [7. Transactions and Concurrency](#7-transactions-and-concurrency)
- [8. Write-Ahead Logging and Recovery](#8-write-ahead-logging-and-recovery)
- [9. Important Runtime Lifecycles](#9-important-runtime-lifecycles)
- [10. Source Code Organization](#10-source-code-organization)
- [11. Current Boundaries and Planned Work](#11-current-boundaries-and-planned-work)

---

## 1. Design Goals

The codebase is organized around the following goals:

- **Separation of concerns:** SQL tokenization, parsing, binding, catalog operations, execution, and physical storage are kept in distinct modules.
- **Explicit data structures:** SQL syntax and storage structures are represented with Rust types rather than being handled as unstructured strings or byte sequences throughout the system.
- **Controlled storage access:** Heap files and index files are accessed through shared storage infrastructure, including the buffer pool and file registry.
- **Durability foundations:** The storage subsystem includes write-ahead logging, log sequence numbers, checkpoints, and recovery code.
- **Incremental query engine development:** The current executor consumes bound statements directly. A complete logical-plan, optimizer, and physical-plan pipeline is future work, not an assumed part of the current execution path.

## 2. System Overview

The following diagram shows the major implemented components and their relationships. It is intentionally a high-level view; individual storage and transaction flows are described later.

```mermaid
flowchart TD
    SQL[SQL input] --> Lexer[Lexer]
    Lexer --> Parser[Parser]
    Parser --> AST[AST]
    AST --> Binder[Binder]
    Catalog[Catalog manager] --> Binder
    Binder --> Bound[Bound statements]
    Bound --> Executor[Executor]
    Executor --> Catalog
    Executor --> Storage[Storage engine]

    subgraph StorageSubsystem[Storage subsystem]
        Storage --> BufferPool[Buffer pool]
        Storage --> Registry[File registry]
        Storage --> Txn[Transaction manager]
        Storage --> WAL[WAL manager]
        Storage --> Recovery[Checkpoint and recovery]
        BufferPool --> Pages[Pages and heap files]
        BufferPool --> Index[B plus tree index pages]
        Txn --> Locks[Lock manager]
        Txn --> MVCC[Snapshots and visibility]
        Txn --> WAL
        Recovery --> WAL
        Recovery --> BufferPool
    end

    Pages --> Disk[(Database files)]
    Index --> Disk
    WAL --> Log[(WAL files)]
```

### Main components

| Component | Responsibility | Implementation status |
|---|---|---|
| Lexer, parser and AST | Convert SQL text into structured statements and expressions | Implemented |
| Binder | Resolve names and validate statement references against catalog state | Implemented for supported statement paths |
| Catalog manager | Maintain database, schema, table and column metadata | Implemented; system-catalog persistence is present |
| Executor | Execute supported bound DDL, DML and query operations | Implemented for supported paths; not a general physical-plan executor |
| Storage engine | Coordinate storage configuration, files, buffer pool, WAL and recovery facilities | Implemented; still evolving |
| Transaction subsystem | Transaction state, snapshots, visibility, status and locking | Implemented components; isolation and edge-case coverage continue to evolve |
| Logical planner and optimizer | Build and transform relational logical plans | Not implemented as a complete pipeline |
| Physical planner | Select concrete physical operators from optimized plans | Not implemented as a complete pipeline |

The executor currently receives bound statements and calls the relevant catalog and storage operations. It does **not** receive a physical plan produced by a complete optimizer/planner pipeline.

## 3. SQL Processing Pipeline

The implemented statement-processing path is:

```mermaid
flowchart TD
    A[SQL text] --> B[Lexer]
    B --> C[Token stream with spans]
    C --> D[Parser]
    D --> E[AST statement]
    E --> F[Binder]
    G[Catalog metadata] --> F
    F --> H[Bound statement]
    H --> I[Executor]
    I --> J[Execution result or error]
```

### 3.1 Lexer — `src/lexer/`

The lexer converts the input SQL string into tokens.

Important pieces include:

- `Lexer`: walks the source using character indices and produces tokens.
- `TokenKind`: represents keywords, identifiers, literals, operators and punctuation.
- `Token`: represents a token and its source location information.
- `Span` / spanned-token support: retain source offsets and line/column information for diagnostics.
- Keyword lookup: recognizes reserved words and maps them to token kinds.

The lexer is designed to avoid allocating a new string for every token where source spans or borrowed input are sufficient. Identifier interning is handled through the common symbol/interner facilities used by later layers.

### 3.2 AST — `src/ast/`

The Abstract Syntax Tree represents parsed SQL as typed Rust structures. Its main areas are:

- `common/`: data types, values, object names and shared syntax structures.
- `ddl/`: database-definition statements and related definitions.
- `dml/`: data-manipulation statements such as inserts.
- `query/`: query statement structures.
- `expression/`: expression nodes and operators.

The AST represents the structure of a statement. It does not itself prove that referenced tables or columns exist; that requires binding against catalog state.

### 3.3 Parser — `src/parser/`

The parser consumes lexer tokens and constructs AST nodes. It uses recursive-descent parsing for statement structure and Pratt-style parsing for expressions where operator precedence matters.

The parser is divided into statement-focused modules, including DDL, DML, query, expression and session parsing. This keeps individual grammar areas separate and makes supported syntax easier to extend.

Parsing success means that the input matches a grammar path implemented by the parser. It does not guarantee that the statement is supported by the binder or executor.

### 3.4 Binder — `src/binder/`

The binder resolves parsed statement references using catalog metadata and produces bound statement structures for execution.

Its responsibilities include:

- Resolving database, schema, table and column names.
- Checking that referenced catalog objects exist in the relevant namespace.
- Resolving names to internal symbols and catalog objects.
- Applying statement-specific defaults and validation.
- Producing bound DDL, DML and query structures consumed by executor methods.

The binder reads catalog state. Catalog mutation belongs to the executor/catalog-management path, not to binding itself.

### 3.5 Query planning boundary

A full query compiler would normally continue from a bound query through logical planning, optimization and physical planning. Those stages are not currently a complete implemented pipeline in this repository.

```mermaid
flowchart LR
    Bound[Bound query] -. future .-> Logical[Logical plan]
    Logical -. future .-> Optimizer[Optimizer]
    Optimizer -. future .-> Physical[Physical plan]
    Physical -. future .-> Operators[Physical operators]
```

Do not interpret the dashed stages as existing runtime modules. Current query execution is handled through the implemented executor query paths.

## 4. Catalog and Metadata

Relevant source: `src/catalog/`, `src/common/` and `src/executor/`.

The catalog represents database objects and their relationships. The source tree includes database, schema, table and column objects, along with catalog-management operations and system-catalog support.

### 4.1 In-memory catalog

`CatalogManager` owns the in-memory catalog state. The catalog contains database entries, which in turn contain schema and table metadata. Table metadata also connects to runtime storage handles such as heap and index handles where initialized.

The binder uses catalog information to resolve names. The executor coordinates catalog changes when supported DDL statements are executed.

### 4.2 System catalog persistence

`src/catalog/system/` contains system-catalog code. The `SystemCatalog` initializes its on-disk system area, writes database/schema/table metadata, and can load persisted entries when the executor is initialized.

On startup, the executor attempts to load catalog entries and restores the next object identifier from the loaded metadata. This is the persistence path visible in the current implementation; it should not be confused with a complete PostgreSQL-style system catalog or transactional DDL implementation.

### 4.3 Identifier interning

`src/common/` contains symbol and interner facilities. Interning allows frequently used identifiers to be represented by compact symbols instead of repeatedly allocating and comparing owned strings. The catalog and binder use these symbols to refer to names consistently.

## 5. Executor

Relevant source: `src/executor/`.

The `Executor` receives bound statements and performs the supported operation. Its responsibilities include coordinating catalog changes, calling storage operations, and returning execution results or errors.

The executor owns the `CatalogManager` and is the intended writer of catalog state. The binder receives catalog access for resolution and validation. The executor also holds session context, optional storage state and system-catalog support.

The current executor is divided into areas such as:

- `ddl/`: database, schema and table DDL execution.
- `dml/`: implemented data modification paths, including insert.
- `query/`: implemented query execution paths, including select.
- `session/`: session-related execution state.
- `result.rs` and `error.rs`: execution results and error representation.

The executor is not yet a general-purpose Volcano or vectorized physical operator engine. Those are possible future execution models, not descriptions of the current architecture.

## 6. Storage Engine

Relevant source: `src/storage/`.

The storage subsystem manages database files and the in-memory structures used to access and modify pages. `StorageEngine` is the coordinating entry point and exposes shared facilities such as the buffer pool and file registry, along with WAL and shutdown/recovery-related operations.

### 6.1 Storage subsystem overview

```mermaid
flowchart TD
    Engine[StorageEngine] --> Config[Storage configuration]
    Engine --> Registry[FileRegistry]
    Engine --> Pool[BufferPool]
    Engine --> WAL[WalManager]
    Engine --> Checkpoint[CheckpointManager]
    Engine --> Recovery[RecoveryManager]
    Pool --> Page[Page structures]
    Pool --> Heap[TableHeap]
    Pool --> BTree[BPlusTreeIndex]
    Heap --> Tuple[Tuple codec and record IDs]
    Heap --> Overflow[Overflow manager]
    BTree --> Page
    Checkpoint --> WAL
    Recovery --> WAL
    Recovery --> Pool
```

This diagram shows subsystem relationships, not necessarily direct ownership of every object. Some components are shared through `Arc` and synchronization primitives.

### 6.2 File registry and relation files — `src/storage/disk/`

The disk layer contains relation-file abstractions and a file registry. The registry maps internal file identifiers to file paths/handles so buffer-pool page identifiers can be associated with the correct underlying file.

The registry and buffer pool must agree on file identity. A page cached under a file ID must continue to refer to the same registered file until its cached state has been safely flushed and invalidated. File registration, rename and unregister operations therefore form part of storage correctness, not merely bookkeeping.

### 6.3 Buffer pool — `src/storage/buffer/`

The buffer pool caches pages in memory to avoid performing disk I/O for every page access. The implementation includes operations to:

- Pin or fetch a page into a frame.
- Allocate a new page for a registered file.
- Access a page in a frame and mark it dirty when modified.
- Unpin pages after an operation.
- Flush dirty pages and flush all pages.
- Register, rename and unregister file identities.
- Track cached and dirty pages.

A page should not be evicted or reused while it is pinned. Dirty pages must be written through the appropriate file mapping. When WAL is enabled, the write-ahead rule requires the log to be durable through a page's LSN before that dirty page is written to its data file.

### 6.4 Pages — `src/storage/page/`

The page module contains the low-level page representations and headers used by storage. The source tree includes raw pages, page headers, heap pages and index-page structures.

Heap pages use a slotted-page-style organization to manage tuple storage and free space. A page header tracks page metadata, while slot/tuple placement allows records to be addressed within a page. Page and tuple serialization must remain consistent because these structures define the on-disk representation.

### 6.5 Heap and tuples — `src/storage/heap/` and `src/storage/tuple/`

`TableHeap` provides table-level row storage operations over pages. Its public operations include inserting, scanning, fetching, deleting and updating tuples, as well as vacuum-related functionality and row-lock stamping.

Tuple support includes:

- `RecordId`: identifies a stored record by its physical location.
- Tuple header information: stores tuple metadata used by storage and visibility logic.
- Tuple codec: encodes and decodes tuple data.

A heap operation obtains the relevant page through the buffer pool, modifies or reads the tuple representation, and releases the page appropriately. The exact durability and transactional guarantees depend on the transaction/WAL path used by the caller.

### 6.6 Overflow storage — `src/storage/overflow/`

The overflow module contains an overflow manager and overflow pointers. It provides a separate storage path for values that cannot conveniently fit in the regular tuple/page representation. Overflow references must remain valid across tuple reads, updates, deletion and recovery.

### 6.7 B+ tree index — `src/storage/index/`

The index module contains `BPlusTreeIndex`. The implementation exposes index operations such as opening an index, looking up a key, inserting a key/record reference and deleting a key.

The index is page-backed and uses the storage page/buffer infrastructure. An index entry connects a key to a `RecordId`, which identifies the corresponding heap record. Index correctness depends on keeping index entries consistent with heap changes and enforcing the relevant uniqueness rules in the execution path.

### 6.8 Integrity — `src/storage/integrity/`

The integrity module contains checksum support. Checksums help detect corrupted or damaged serialized data; they do not by themselves provide recovery or guarantee that a write was atomic.

## 7. Transactions and Concurrency

Relevant source: `src/storage/transaction/`.

The transaction subsystem contains transaction state, a transaction manager, snapshots, transaction status storage, tuple-visibility logic and locking components.

### 7.1 Transaction manager

`TransactionManager` coordinates transaction lifecycle operations. The implementation exposes begin, commit and abort operations, tracks active transactions, provides snapshots, and connects to the WAL and lock manager.

A transaction carries an identifier and state. Transaction lifecycle changes are coordinated with the logging and concurrency facilities available to the manager.

### 7.2 MVCC and snapshots

The transaction module contains:

- `Snapshot`: captures transaction visibility information, including active transaction identifiers.
- `TransactionStatusStore`: records transaction commit status.
- MVCC visibility logic: determines whether a tuple version is visible to a transaction under a supplied snapshot/status context.
- Tuple header metadata: provides the transaction-related information required by visibility checks.

The presence of MVCC visibility code does not automatically mean every SQL isolation level or every PostgreSQL MVCC behavior is implemented. Isolation guarantees should be described according to tested behavior, not inferred from the existence of a visibility function.

### 7.3 Lock manager

`src/storage/transaction/lock/` contains lock modes, lock resources, a lock table and a lock manager. The transaction manager exposes the lock manager, and heap-related code includes row-lock stamping support.

Locking and MVCC serve related but distinct purposes: locks coordinate conflicting operations, while MVCC visibility determines which tuple versions a transaction can observe. Their interaction must be considered when changing update, delete, commit or abort behavior.

## 8. Write-Ahead Logging and Recovery

Relevant source: `src/storage/wal/` and `src/storage/recovery/`.

### 8.1 WAL records and LSNs

The WAL module contains record types, record serialization/deserialization, a WAL buffer and a WAL manager. `Lsn` represents a log sequence number.

The WAL manager appends records, flushes log data, exposes the flushed LSN, waits for a target LSN to become flushed, and supports truncating log data before a selected LSN. Records include integrity information such as checksums as implemented by the record format.

### 8.2 Write-ahead rule

The essential ordering rule is:

> A dirty data page must not be written to its relation file until the WAL is durable at least through the log sequence number associated with that page.

The buffer pool flush path accepts the WAL manager and uses page/log sequence information to enforce this ordering. This protects recovery from a data page reaching disk before the log records needed to recover it.

### 8.3 Checkpoints

The recovery module contains checkpoint data and a checkpoint manager. A checkpoint records recovery-related state and coordinates with the WAL/storage components. Checkpoints provide a recovery starting point and can make older log segments eligible for truncation once they are no longer required.

### 8.4 Recovery manager

The recovery manager reads WAL records and contains analysis, redo and undo phases. At a high level:

- **Analysis:** inspect the available log history and reconstruct the transaction/recovery state needed by later phases.
- **Redo:** replay logged changes that need to be reflected in the data files.
- **Undo:** reverse changes belonging to transactions that did not complete successfully, using the recovery information available in the log.

The implementation has ARIES-inspired concepts and phases. Avoid claiming complete ARIES conformance unless all ARIES requirements, corner cases and recovery tests have been verified. In particular, recovery correctness depends on log record semantics, page LSN handling, transaction chains, checkpoint state, undo behavior and crash testing together.

### 8.5 Shutdown and startup recovery

`StorageEngine` exposes shutdown and recovery-related methods, including clean-shutdown marker and checkpoint metadata paths. Startup can use these signals to determine whether recovery is required. A clean shutdown and an unclean shutdown therefore follow different startup paths.

## 9. Important Runtime Lifecycles

These diagrams describe the conceptual flow across the current modules. Individual method details may evolve as the implementation changes.

### 9.1 Insert path

```mermaid
flowchart TD
    A[INSERT SQL] --> B[Lexer and parser]
    B --> C[Insert AST]
    C --> D[Binder resolves target and values]
    D --> E[Bound insert]
    E --> F[Executor insert path]
    F --> G[Check constraints and indexes]
    G --> H[TableHeap insert]
    H --> I[BufferPool fetch or allocate page]
    I --> J[Write tuple to heap page]
    J --> K[Update applicable index entries]
    K --> L[Return execution result]
```

The exact ordering of constraint checks, heap changes, index changes and transaction logging is implementation-sensitive. Changes to this path should be reviewed together to avoid orphaned index entries, duplicate keys or partially applied writes.

### 9.2 Page access and modification

```mermaid
flowchart TD
    A[Storage operation] --> B[Request file ID and page ID]
    B --> C[BufferPool pin or fetch]
    C --> D{Page cached?}
    D -->|Yes| E[Use cached frame]
    D -->|No| F[Resolve file through registry]
    F --> G[Read page into frame]
    G --> E
    E --> H[Read or modify page]
    H --> I[Mark dirty when modified]
    I --> J[Unpin page]
    J --> K[Flush later or during explicit flush]
```

A flush of a dirty page must respect WAL ordering when logging is enabled. File IDs must also remain correctly associated with their relation files for the lifetime of cached pages.

### 9.3 Transaction lifecycle

```mermaid
flowchart TD
    A[Begin transaction] --> B[Allocate transaction ID and state]
    B --> C[Take snapshot when required]
    C --> D[Perform operations]
    D --> E{Commit or abort?}
    E -->|Commit| F[Commit logging and flush coordination]
    F --> G[Record committed status and release resources]
    E -->|Abort| H[Undo transaction changes]
    H --> I[Record aborted status and release resources]
```

This is a conceptual lifecycle, not a substitute for the exact ordering in `TransactionManager`. Commit/abort correctness relies on coordinating WAL records, status updates, undo work, locks and page state.

### 9.4 Crash recovery lifecycle

```mermaid
flowchart TD
    A[Database startup] --> B[Inspect shutdown and checkpoint state]
    B --> C{Recovery required?}
    C -->|No| D[Continue initialization]
    C -->|Yes| E[Read WAL records]
    E --> F[Analysis]
    F --> G[Redo]
    G --> H[Undo incomplete transactions]
    H --> I[Restore consistent storage state]
    I --> D
```

### 9.5 Checkpoint lifecycle

```mermaid
flowchart TD
    A[Checkpoint request] --> B[Coordinate storage state]
    B --> C[Flush required WAL]
    C --> D[Flush eligible dirty pages]
    D --> E[Persist checkpoint metadata]
    E --> F[Determine safe WAL retention boundary]
    F --> G[Truncate or recycle older WAL data when safe]
```

The safe WAL retention boundary must account for the recovery information still needed by dirty pages and active/incomplete transactions. Never truncate log records merely because a checkpoint has started; use the checkpoint's completed and durable state.

## 10. Source Code Organization

The following is a conceptual map of the principal source directories. It is not intended to list every individual file.

```text
src/
├── ast/                  # SQL AST types
│   ├── common/
│   ├── ddl/
│   ├── dml/
│   ├── expression/
│   └── query/
├── binder/               # Name resolution and bound statements
│   ├── bound/
│   ├── ddl/
│   ├── dml/
│   ├── query/
│   └── session/
├── catalog/              # In-memory and system catalog
│   ├── manager/
│   ├── objects/
│   └── system/
├── common/               # Symbols, interning and shared session types
├── executor/             # Bound statement execution
│   ├── ddl/
│   ├── dml/
│   ├── query/
│   └── session/
├── lexer/                # Tokenization and token metadata
├── parser/               # SQL grammar and expression parsing
│   ├── ddl/
│   ├── dml/
│   ├── expression/
│   ├── query/
│   └── session/
└── storage/               # Physical storage and transaction infrastructure
    ├── buffer/            # Buffer pool and configuration
    ├── config/            # Storage configuration
    ├── ddl/               # Storage-side DDL operations
    ├── disk/              # Relation files and file registry
    ├── heap/              # Table heap operations
    ├── index/             # B+ tree index
    ├── integrity/         # Checksums and integrity helpers
    ├── overflow/          # Overflow-value storage
    ├── page/              # Page and heap-page structures
    ├── recovery/           # Checkpoints and recovery
    ├── transaction/        # Transactions, MVCC, snapshots and locks
    ├── tuple/              # Tuple headers, codec and record IDs
    ├── util/               # Storage utilities
    └── wal/                # WAL records, buffer and manager
```

Other top-level source files include `execution.rs` and `sql.rs`, which provide execution/entry-point support. The current `main.rs` is configured to run the project's benchmark routine; it should not be described as a production server or a complete interactive SQL shell.

## 11. Current Boundaries and Planned Work

The following distinctions are important when documenting or extending OsirisDB.

### Implemented components visible in the source tree

- SQL lexer, token metadata and keyword lookup.
- Typed AST and parser modules for supported DDL, DML, query and expression syntax.
- Binder and bound statement structures.
- Catalog manager, catalog objects and system-catalog persistence code.
- Executor paths for supported DDL, insert and select operations.
- Storage engine, relation-file registry and buffer pool.
- Heap pages, tuple representation, table heap and overflow storage.
- B+ tree index implementation.
- Transaction state/manager, snapshots, transaction status, MVCC visibility and lock-management components.
- WAL records/manager, checkpoint manager and recovery manager with analysis, redo and undo code.
- Criterion benchmark targets for several subsystems.

### Not a complete implemented pipeline yet

- A complete relational logical-plan representation and planner.
- A rule-based and cost-based query optimizer.
- A physical planner selecting sequential scans, index scans, join algorithms and aggregate operators as a unified plan.
- A general physical-operator execution framework such as a complete Volcano iterator or vectorized engine.
- Full PostgreSQL protocol, SQL dialect and behavioral compatibility.
- Production-grade guarantees for every SQL feature, transaction isolation level, crash scenario and concurrent workload.

### Engineering priorities for continued development

As the project evolves, architecture work should prioritize:

1. **Storage identity and lifecycle:** ensure file registration, buffer-pool caching, flush, invalidation, rename and unregister use one consistent file identity.
2. **WAL and page ordering:** verify page LSN updates and WAL flush ordering on every dirty-page write path.
3. **Transaction atomicity:** test commit, abort, partial failures, lock release and recovery together.
4. **MVCC correctness:** test visibility across active, committed and aborted transactions, including updates and deletes.
5. **Heap/index consistency:** verify that insert, update, delete, uniqueness checks and recovery keep heap tuples and index entries synchronized.
6. **Crash testing:** inject failures around log append, log flush, page flush, checkpoint persistence and transaction completion.
7. **Query planning:** introduce logical plans, optimization and physical operators only when their responsibilities and interfaces are clearly defined.
8. **End-to-end validation:** test the full path from SQL parsing through binding and execution to durable storage and restart recovery.

---

## Documentation Maintenance

When a subsystem changes, update the corresponding architecture section and lifecycle diagrams in the same change. Keep implementation status explicit: a parser accepting syntax does not mean the executor supports it, and a storage component existing in source does not by itself establish a particular ACID, isolation or crash-safety guarantee.
