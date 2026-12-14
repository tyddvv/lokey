# Lokey

Lokey is a distributed, PostgreSQL-inspired relational database engine written in Rust, supporting MVCC, two-phase locking (2PL), ARIES write-ahead logging, Multi-Raft shard replication, and two-phase commit (2PC).

## Workspace Layout

```text
lokey/
├── bin/
│   ├── lokeyd/          # Database server daemon (storage/compute node & coordinator)
│   └── lokey-cli/       # Administrative client and benchmark harness
└── crates/
    ├── common/          # Kernel primitives, identifiers, error hierarchy, metrics
    ├── storage/         # Slotted pages, relation segment files, free space map, disk I/O
    ├── buffer/          # Buffer pool manager, frame table, eviction, disk scheduler
    ├── wal/             # Write-ahead log encoding, group commit, checkpoints, ARIES recovery
    ├── access/          # Heap access methods, visibility map, concurrent B+Tree indexes
    ├── txn/             # MVCC snapshot visibility, CLOG, 2PL lock manager, 2PC state machines
    ├── catalog/         # System catalog, relation/index descriptors, shard topology
    ├── execution/       # Physical operators and local/distributed query execution engine
    ├── sql/             # SQL frontend, binder, logical plan, query optimizer
    ├── raft/            # Multi-Raft consensus groups, log replication, leader leases
    └── rpc/             # Inter-node wire framing, RPC transport, streaming batch exchange
```

## Development

```sh
cargo check-all
cargo clippy-all
cargo test-all
```
