# OsirisDB

[![crates.io](https://img.shields.io/crates/v/osirisdb.svg)](https://crates.io/crates/osirisdb)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![CI](https://github.com/musab05/osirisdb/actions/workflows/CI.yml/badge.svg)](https://github.com/musab05/osirisdb/actions)

**OsirisDB is an experimental SQL database engine written from scratch in Rust.** It brings together a hand-written SQL frontend, catalog and binding layers, a statement executor, and a page-oriented storage subsystem.

> [!WARNING]
> **Early development / experimental:** OsirisDB is not production-ready. SQL support is incomplete, storage and transaction features are still evolving, and compatibility with PostgreSQL is limited to selected syntax and concepts. Do not use it for important or production data.

---

## What is implemented

The repository contains working implementations of the following building blocks:

### SQL frontend

- Hand-written lexer with source-span tracking for useful parse diagnostics.
- Recursive-descent statement parsing and Pratt parsing for SQL expressions and operator precedence.
- Strongly typed AST for statements, expressions, data types, constraints, and query structures.
- Binder for resolving database, schema, table, and column references against the catalog, with expression/type validation for implemented paths.
- Symbol interning to avoid repeatedly storing identifier strings.

### Catalog and execution

- Hierarchical database, schema, table, and column metadata.
- System-catalog persistence and catalog reconstruction code.
- Executor paths for database/schema/table DDL, `INSERT`, and `SELECT`.
- Table constraints including primary-key and unique checks on the implemented insert path.
- Database-session handling, including `USE`.

### Storage engine

- Fixed-size page abstraction and slotted heap pages.
- Relation files and a file registry for managing multiple physical files.
- Buffer pool with page pinning, dirty-page tracking, flushing, and eviction.
- Heap storage and tuple encoding/decoding, including tuple headers and record identifiers.
- B+ tree index implementation and index-page structures.
- CRC32C checksums for page/log integrity.
- Overflow storage support for large values (TOAST-style design).
- Storage configuration for buffer-pool and background/checkpoint-related settings.

### Transactions, WAL, and recovery components

- Transaction and transaction-manager abstractions with transaction identifiers and log-sequence tracking.
- Transaction status storage and snapshots.
- MVCC tuple visibility checks and hint-bit flags.
- Lock manager, lock table, lock modes, and lock-resource definitions.
- Write-ahead logging components, including WAL records, buffering, and a WAL manager.
- Checkpoint metadata/management and an ARIES-inspired recovery manager with analysis, redo, and undo components.

These are implemented engine components, not a claim that every subsystem is fully integrated, stress-tested, or equivalent to PostgreSQL. See [CHANGELOG.md](CHANGELOG.md) for the recorded development history and [ARCHITECTURE.md](ARCHITECTURE.md) for design notes.

---

## Current SQL support

There are two distinct levels of support:

1. **Parsing:** the lexer/parser understand a broader set of SQL statement forms and query syntax.
2. **Binding/execution:** only a smaller subset is currently wired through the binder and executor.

The parser dispatch currently includes `SELECT`/`WITH`, `INSERT`, `CREATE`, `DROP`, `ALTER`, `TRUNCATE`, and `USE`. The executor currently exposes implemented paths for database, schema, and table creation, inserts, and selects. A statement being recognized by the parser does **not** mean it can already be executed end-to-end.

Examples of the SQL workflow exercised by the project include:

```sql
CREATE DATABASE app;
CREATE SCHEMA public;

CREATE TABLE public.users (
    id INT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    email VARCHAR(255) UNIQUE
);

INSERT INTO public.users (id, name, email)
VALUES (1, 'Ada', 'ada@example.com');

SELECT * FROM public.users;
SELECT id, name FROM public.users WHERE id = 1;
```

The exact supported expression and statement behavior is evolving. For the current CLI-oriented syntax notes, see [CLI_GUIDE.md](CLI_GUIDE.md).

---

## Architecture

At a high level, SQL moves through the frontend and execution layers before reaching catalog and storage services:

```mermaid
flowchart TD
    A["SQL text"] --> B["Lexer"]
    B --> C["Parser"]
    C --> D["AST"]
    D --> E["Binder"]
    E --> F["Bound statements"]
    F --> G["Executor"]
    G <--> H["Catalog"]
    G <--> I["StorageEngine"]
    I --> J["Buffer pool"]
    J <--> K["Relation files / pages"]
    I <--> L["WAL and recovery components"]
```

The repository does not currently contain a complete logical-planner, cost-based optimizer, or physical-plan pipeline. Those should be treated as future work rather than existing functionality.

### Storage layout

The storage engine organizes database objects under a configured data directory. The intended layout is:

```text
data/
├── osirisdb.conf
├── file_registry...
├── <database>/
│   └── <schema>/
│       ├── <table>.dat
│       └── ...
└── ...
```

Exact metadata and auxiliary filenames are implementation details and may change as the storage format evolves.

### Important storage concepts

| Component            | Purpose                                                                |
| -------------------- | ---------------------------------------------------------------------- |
| Heap / slotted pages | Store variable-length tuples inside fixed-size pages                   |
| Buffer pool          | Cache pages in memory and manage page pinning, dirtiness, and eviction |
| Relation files       | Persist database pages to disk                                         |
| B+ tree              | Provide an ordered index structure                                     |
| Tuple header         | Store transaction/version metadata alongside tuples                    |
| MVCC                 | Determine tuple visibility against a transaction snapshot              |
| Lock manager         | Coordinate conflicting transactional access                            |
| WAL                  | Record changes before corresponding data pages are made durable        |
| Checkpointing        | Persist recovery metadata and reduce the work needed after a crash     |
| Recovery manager     | Reconstruct and roll back database state using log records             |

For detailed implementation notes, see [ARCHITECTURE.md](ARCHITECTURE.md). The architecture document is being updated separately and may contain historical or planned sections.

---

## Getting started

### Requirements

- Rust toolchain compatible with the crate's declared minimum version (`1.91.1`).
- Cargo.

### Build and test

Clone the repository:

```bash
git clone https://github.com/musab05/osirisdb.git
cd osirisdb
```

Build:

```bash
cargo build
```

Run the test suite:

```bash
cargo test
```

Run the configured Criterion benchmarks:

```bash
cargo bench
```

> **Note:** In the current repository snapshot, `src/main.rs` invokes the benchmark runner. Therefore, `cargo run` runs the project's benchmark workload; it does not launch an interactive SQL shell.

---

## Use as a Rust library

Add OsirisDB to your `Cargo.toml`:

```toml
[dependencies]
osirisdb = "0.8.1"
```

Or use the repository directly while developing:

```toml
[dependencies]
osirisdb = { git = "https://github.com/musab05/osirisdb.git" }
```

### Parse SQL

The following example uses the public parser API to turn SQL text into AST statements:

```rust
use osirisdb::parser::Parser;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "SELECT id, name FROM users WHERE age >= 18 ORDER BY name;";
    let mut parser = Parser::new(sql);

    let statements = parser.parse()?;

    for statement in statements {
        println!("{statement:#?}");
    }

    Ok(())
}
```

Parsing produces syntax-tree nodes. It does not, by itself, bind names, execute the statement, or guarantee that the statement is supported by the executor.

---

## Repository structure

```text
src/
├── ast/          # SQL AST types: statements, expressions, DDL, DML, queries
├── binder/       # Name resolution and bound statement construction
├── catalog/      # Database, schema, table, and system-catalog metadata
├── common/       # Shared types, symbols, interning, and session state
├── executor/    # Implemented DDL, DML, and query execution paths
├── lexer/        # SQL tokenization and source spans
├── parser/       # Statement and expression parsing
├── storage/      # Page-oriented storage and transaction infrastructure
├── execution.rs  # Benchmark workload
├── sql.rs        # Interactive SQL-loop implementation
└── lib.rs        # Public library modules

benches/          # Criterion benchmarks for frontend and engine components
tests/            # Lexer, parser, binder, catalog, executor, and storage tests
data_dir/         # Example storage configuration
ARCHITECTURE.md   # Architecture and design notes
CHANGELOG.md      # Version history
CLI_GUIDE.md      # SQL statement reference notes
CONTRIBUTING.md   # Contribution guidelines
```

### Storage module map

```text
src/storage/
├── buffer/       # Buffer pool and capacity/configuration
├── config/       # Storage configuration
├── disk/         # Relation files and file registry
├── ddl/          # Physical database/schema/table operations
├── heap/         # Table heap
├── index/btree/  # B+ tree index
├── integrity/    # Checksums
├── overflow/     # Out-of-line value storage
├── page/         # Heap pages, index pages, page headers, raw pages
├── recovery/     # Checkpoint and recovery managers
├── transaction/  # Transactions, MVCC, snapshots, locks, status
├── tuple/        # Tuple codec, headers, and record identifiers
└── wal/          # WAL manager, buffer, and record format
```

---

## Benchmarks

Criterion benchmark targets are provided for the lexer, parser, binder, catalog, executor, and storage layers. Run them with:

```bash
cargo bench
```

Benchmark results depend on the machine, build profile, dataset, and current implementation. If you publish performance numbers, include your hardware, Rust version, benchmark command, and workload so that results can be reproduced. No fixed throughput or latency claim is made here.

---

## Development status and roadmap

OsirisDB is an evolving database-engine project. The current focus is strengthening correctness and integration across the storage and transaction subsystems.

Areas that require continued development include:

- End-to-end integration and testing of transaction, locking, MVCC, WAL, checkpoint, and recovery paths.
- Crash/restart testing and durability guarantees across failure scenarios.
- Broader SQL binding and execution coverage.
- A complete query-planning and optimization pipeline.
- More complete index integration and access-path selection.
- Concurrency, stress, fuzz, and performance testing.
- Stable public APIs, documented configuration behavior, and on-disk format/versioning guarantees.

The presence of a component in the source tree should not be interpreted as a guarantee that it is production-complete.

---

## Contributing

Contributions, bug reports, and design discussions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

For bugs, include a minimal reproduction, expected behavior, actual behavior, and relevant Rust/toolchain details.

---

## License

OsirisDB is licensed under the [Apache License, Version 2.0](LICENSE).
