# Contributing to Lokey

This document outlines the toolchain requirements, subsystem boundaries, kernel coding standards, and verification workflow for contributing to Lokey.

## Toolchain & Environment

Lokey pins the stable Rust toolchain via [`rust-toolchain.toml`](rust-toolchain.toml) (`rustfmt`, `clippy`, and `rust-src` components) with an MSRV of `1.88.0` (Rust 2024 edition).

Low-level storage I/O relies on positional Unix file operations (`pread` / `pwrite`), so a POSIX target (Linux or macOS) is required to build and test the workspace.

## Subsystem Crate Boundaries

Every top-level crate owns an isolated database kernel layer and must respect the strict directed acyclic dependency graph (no cyclic crate dependencies or upward layer leaks):

| Directory | Crate | Responsibility |
| :--- | :--- | :--- |
| `common/` | `lokey-common` | Physical identifiers (`Lsn`, `BlockNumber`, `TxnId`, `Oid`), `ItemPointerData`, `$PGDATA` path layout |
| `storage/` | `lokey-storage` | 8 KB slotted pages, heap tuples, `Datum`/`PgNumeric` row codec, checksums, 1 GiB `smgr`, `_fsm`, `_vm` |
| `buffer/` | `lokey-buffer` | Buffer pool frame arena, page table, eviction policy, asynchronous disk scheduler |
| `wal/` | `lokey-wal` | Write-ahead log encoding, group commit writer, checkpoints, ARIES redo/undo recovery |
| `access/` | `lokey-access` | Heap relation access methods (`TableHeap`) and concurrent B+Tree indexes |
| `txn/` | `lokey-txn` | MVCC snapshot visibility, `pg_xact` commit log (CLOG), 2PL lock manager, distributed 2PC |
| `catalog/` | `lokey-catalog` | System catalog relations, table/index descriptors, shard partition topology |
| `execution/` | `lokey-execution` | Physical query operators and local/distributed execution engine |
| `sql/` | `lokey-sql` | SQL parser frontend, name binder, logical plan, and query optimizer |
| `raft/` | `lokey-raft` | Multi-Raft consensus groups, log replication, leader leases, state machine hooks |
| `rpc/` | `lokey-rpc` | Inter-node framing, RPC transport, shard routing, streaming batch exchange |
| `bin/lokeyd` | `lokeyd` | Database server daemon (storage/compute shard & coordinator) |
| `bin/lokey-cli` | `lokey-cli` | Administrative client (`initdb`, shell, benchmark harness) |

## Kernel Coding Standards

1. **`unsafe` Discipline**:
   * `unsafe_op_in_unsafe_fn = "deny"` and `undocumented_unsafe_blocks = "deny"` are enforced across the workspace.
   * Every `unsafe` block must carry an explicit `// SAFETY:` comment proving alignment, lifetime, initialization, and bounds invariants—even against corrupted or adversarial on-disk bytes.
2. **Physical Layout Verification**:
   * All on-disk `#[repr(C)]` structures must include unit tests asserting `size_of`, `align_of`, and `std::mem::offset_of!` for every field to prevent silent ABI or padding regressions.
3. **Error Handling & Panic Hygiene**:
   * Non-test kernel paths must propagate typed `Result` errors and avoid `.unwrap()`, `todo!()`, `dbg!()`, `println!()`, and `eprintln!()` (enforced via `[workspace.lints.clippy]` and [`clippy.toml`](clippy.toml)).
4. **External Dependencies**:
   * Keep dependencies minimal and declare all shared versions centrally under `[workspace.dependencies]` in [`Cargo.toml`](Cargo.toml).

## Pre-Commit Verification

Every change must pass formatting, strict Clippy lints (`-D warnings`), and the full test suite before committing:

```sh
make verify
# or individually:
cargo fmt --all -- --check
./run_clippy.sh
cargo test-all
```

## Profiling Builds

When profiling CPU hotspots, cache misses, or branch mispredictions (`samply`, `perf`, `cargo-flamegraph`), compile with the `profiling` profile, which inherits full `release` optimizations (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`) while retaining full DWARF debug symbols:

```sh
cargo build --profile profiling
```

## Commit Hygiene

* Keep commits **small, atomic, and `git bisect`-clean**: every individual commit in a series must compile and pass `cargo clippy-all` and `cargo test-all` independently.
* Use descriptive Conventional Commit prefixes scoped to the subsystem (`feat(storage): ...`, `fix(buffer): ...`, `perf(execution): ...`, `test(wal): ...`, `chore(workspace): ...`).
