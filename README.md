<p align="center">
  <img src="assets/logo.png" alt="lokey" width="140" />
</p>

<h1 align="center">lokey</h1>

<p align="center">
  Distributed, PostgreSQL-inspired relational database engine written in Rust.
</p>

<p align="center">
  <a href="https://github.com/tyddvv/lokey/actions/workflows/ci.yml"><img src="https://github.com/tyddvv/lokey/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache-2.0" /></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-1.88%2B-orange.svg" alt="Rust 1.88+" /></a>
</p>

---

## Architecture Overview

**lokey** implements a distributed relational storage and query execution kernel from first principles in Rust, retaining physical compatibility with PostgreSQL's on-disk data layout while scaling across partitioned shards:

* **Physical Storage Kernel**: PostgreSQL `$PGDATA` directory layout, `1 GiB` relation segments, `8 KB` slotted pages, 23-byte MVCC heap tuple headers, 32-lane FNV-1a page checksums, binary max-heap Free Space Maps (`_fsm`), 2-bit Visibility Maps (`_vm`), and `varlena` / base-10000 `NUMERIC` datum encoding.
* **Transactions & Crash Recovery**: Multi-Version Concurrency Control (MVCC) backed by `pg_xact` commit logs and tuple hint bits, Two-Phase Locking (2PL), and ARIES Write-Ahead Logging (`pg_wal`) for physiological redo/undo recovery.
* **Distributed Consensus & Query Engine**: Multi-Raft shard replication, cross-shard Two-Phase Commit (2PC), and distributed two-phase analytical query execution.

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for toolchain requirements, subsystem boundaries, kernel coding standards, and verification workflows.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE) for third-party format and design attributions.
