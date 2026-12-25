+++
title = "Overview"
sort_by = "weight"
template = "docs.html"
page_template = "docs.html"
+++

PGArbor is a work-in-progress relational database that lives in a single `.pga` file. You can embed
it in a program, run SQL from its CLI, or serve a branch over the PostgreSQL wire protocol. It is
written in Rust and aims for behavioral compatibility with PostgreSQL 18.

**It is pre-alpha.** Compatibility is incomplete, nothing is published to crates.io, npm or PyPI, and
previews can change between builds. Use disposable data, keep the server off untrusted networks and avoid
production workloads.

[Try SQL in the browser](https://pgarbor-console.vercel.app/?playground=festival) · [Install the CLI](@/docs/quickstart.md) · [Start the local dashboard](@/docs/dashboard.md) · [Connect an agent](@/docs/agents.md)

## What it has today

- **One file.** Copy-on-write B+tree storage with dual superblocks and crash recovery, tested with
  injected faults (torn writes, lost `fsync`, `ENOSPC`).
- **Branches.** Create, compare, snapshot, reset, delete/restore and export
  [branches](@/docs/branching.md) within the file.
- **Transactions.** MVCC snapshots, savepoints, row locks, deadlock detection and experimental
  `SERIALIZABLE` conflict detection.
- **PostgreSQL surface.** `pg_catalog`, `information_schema`, a SQL planner and executor, a
  [CLI](@/docs/cli.md) and a wire server.
- **Bindings.** [Rust, C, Python, Node and WebAssembly](@/docs/embedding.md).

## How compatibility is checked

The repository's harness runs the same test cases against PGArbor and compares them with outputs
recorded from a pinned PostgreSQL 18.7 container. Expected outputs are never written by hand. See
[compatibility status](@/docs/compatibility.md).

## Design documents

The [RFCs](https://github.com/alliecatowo/pgarbor/tree/main/docs/rfcs) and the
[architecture contract](https://github.com/alliecatowo/pgarbor/blob/main/contracts/ARCHITECTURE.md)
are in the repository.
