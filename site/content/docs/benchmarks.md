+++
title = "Benchmarks"
weight = 55
+++

All benchmark numbers on this page come from real runs checked into [`docs/PARITY.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/PARITY.md) and [`docs/DROPIN_MATRIX.md`](https://github.com/alliecatowo/pgarbor/blob/main/docs/DROPIN_MATRIX.md).

> [!WARNING]
> **Mandatory durability disclosure — read before comparing numbers.**
>
> - Default head-to-head runs (`scripts/bench_vs_pg.py`) ran PGArbor with **`fsync=off, synchronous_commit=off, full_page_writes=on`** against a PostgreSQL 18.7 container configured with **`fsync=off, synchronous_commit=off, full_page_writes=off`**.
> - Durable group-commit runs (`scripts/bench_vs_pg.py --durable`) ran PGArbor with **`fsync=on, synchronous_commit=on, full_page_writes=on`** (two real `sync_data` barriers per commit batch on macOS arm64).
> - **Comparing durable (`fsync=on, synchronous_commit=on`) TPS against non-fsync (`fsync=off, synchronous_commit=off`) PG 18.7 TPS is NOT apples-to-apples.** Never compare numbers across different durability settings.

## Head-to-head vs PostgreSQL 18.7 (Wave 32)

Measured on **Apple M5 Pro** at Wave 32 (`825304f5a`, PR `#451`), **3-run median** via `scripts/bench_vs_pg.py`:

- **PGArbor durability:** `fsync=off, synchronous_commit=off, full_page_writes=on`
- **PG 18.7 container durability:** `fsync=off, synchronous_commit=off, full_page_writes=off`
- **Result:** **11 / 11 head-to-head wins** (non-fsync configuration disclosed above)

| Benchmark | Unit | PGArbor | PG 18.7 | Comparison |
| --- | --- | ---: | ---: | --- |
| `delete_200k` | ms | **1.246** | 26.600 | **21.34× faster** |
| `agg_100k` | ms | **1.380** | 3.058 | **2.22× faster** |
| `add_pk_100k` | ms | **5.094** | 10.194 | **2.00× faster** |
| `point_lookup_1c_prepared` | qps | **16,205.7** | 10,743.2 | **1.51× faster** |
| `point_lookup_8c_prepared` | qps | **43,220.9** | 28,657.7 | **1.51× faster** |
| `serial_insert_5k_multi_val` | ms | **1.595** | 2.398 | **1.50× faster** |
| `max_id` | ms | **0.0565** | 0.0724 | **1.28× faster** |
| `order_desc_limit1` | ms | **0.0832** | 0.0979 | **1.18× faster** |
| `bulk_insert_50k_multi_val` | ms | **22.110** | 25.966 | **1.17× faster** |
| `point_lookup_1c_simple` | qps | **9,887.8** | 9,189.8 | **1.08× faster** |
| `hash_join_agg_20kx40k` | ms | **10.003** | 10.511 | **1.05× faster** |

### PGArbor-only operational metrics (Wave 32)

| Metric | Value | Notes |
| --- | ---: | --- |
| `init_and_ready` (cold startup) | **39.432 ms** | Crash-torture run measured **40.65 ms** |
| `branch_create` | **0.3600 ms** | First Wave 32 run: `0.1850 ms`; Waves 27–29: `0.1656–0.1703 ms` |
| `pgvector_hnsw_build_and_search` | **138.44 ms** | First Wave 32 run: `88.848 ms`; Wave 30 pure HNSW build: `66.06 ms` |
| Idle RSS (crash-torture server) | **11,952 KB** | Measured during Wave 32 `crash_torture.py` |
| Stripped release binary | **70.64 MB** | Wave 30 measured `69.60 MB` (`-21.4%` vs `88.49 MB`) |
| WebAssembly bundle (`wasm-opt -Oz`) | **8.44 MiB** | `brotli`; `11.18 MiB` `gzip -9`; `33.05 MiB` raw |

## Durable group commit (`fsync=on, synchronous_commit=on`)

These runs perform real `fsync` / `sync_data` barriers on every commit batch (`fsync=on, synchronous_commit=on, full_page_writes=on`). Do **not** compare these directly against the `fsync=off` PG 18.7 container numbers above.

| Revision | 1 client (durable) | 8 clients (durable) | Scaling |
| --- | ---: | ---: | ---: |
| Wave 32 (`825304f5a`, PR `#451`) | **244.5 tps** | **1,766.9 tps** | **7.23×** |
| Wave 31 (`5ed759cc2`, PR `#446`) | **247.7 tps** | **1,965.2 tps** | **7.93×** |
| Wave 29 (`dd27bf71c`, PR `#434`) | **245.7 tps** | **1,950.4 tps** | **7.94×** |
| Wave 28 (`5c05530ec`, PR `#427`, 2-run median) | **246.9 tps** | **1,968.8 tps** | **7.97×** |
| Wave 27 (`d68868ece`, PR `#423`) | **246.7 tps** | **1,776.7 tps** | **7.20×** |

## Historical head-to-head trend (`fsync=off` vs `fsync=off`)

| Wave | Revision | Durability (PGArbor vs PG 18.7) | Head-to-head wins | Notable shifts |
| --- | --- | --- | ---: | --- |
| Wave 32 | `825304f5a` | `fsync=off, sync=off, fpw=on` vs `fsync=off, sync=off, fpw=off` | **11 / 11** | `bulk_insert_50k_multi_val` **22.110 ms** (1.17× faster) |
| Wave 29 | `dd27bf71c` | `fsync=off, sync=off` vs `fsync=off, sync=off` | **9 / 11** | 2 close gaps (1.16× slower: `point_lookup_1c_simple`, `bulk_insert_50k_multi_val`) |
| Wave 28 | `5c05530ec` | `fsync=off, sync=off, fpw=on` vs `fsync=off, sync=off, fpw=off` | **9 / 11** | 1 noise tie (`hash_join_agg_20kx40k`), 1 close gap (`bulk_insert_50k_multi_val` 27.853 ms, -28.0% vs Wave 27) |
| Wave 27 | `d68868ece` | `fsync=off, sync=off, fpw=on` vs `fsync=off, sync=off, fpw=off` | **10 / 11** | `bulk_insert_50k_multi_val` 38.676 vs 27.813 ms |
| Wave 26 | `4fe63b46d` | `fsync=off, sync=off, fpw=on` vs `fsync=off, sync=off, fpw=off` | **7 / 11** | `point_lookup_8c_prepared` 69,175.7 vs 31,481.0 qps (2.20×) |
| Wave 25 | `4d03cae96` | `fsync=on, sync=off, fpw=on` vs `fsync=off, sync=off, fpw=off` | **6 / 11** | Mixed durability (PGArbor had `fsync=on`, PG 18.7 had `fsync=off`) |

## Earlier TCP OLTP comparison (Wave 17 / 19)

Measured on macOS arm64 (3-run median, real disk, `TCP_NODELAY`) against the live PG 18.7 container (`fsync=off, synchronous_commit=off, full_page_writes=off`). Again, **PGArbor `sync=on` rows are NOT apples-to-apples** against the `fsync=off` PG 18.7 container:

| Workload | PGArbor (Wave 17 / 19) | PG 18.7 (`fsync=off`) | Durability note |
| --- | ---: | ---: | --- |
| `oltp_write_8c_sync_off` (extended/prepared, Wave 19) | **31,001.7 tps** | 30,885.9 tps | both `fsync=off, sync=off` (`35,730.8 tps` peak) |
| `point_read_1c` | **19,704.5 qps** | 10,362.2 qps | read-only |
| `point_read_8c` | **36,347.4 qps** | 29,361.6 qps | read-only |
| `oltp_write_1c_sync_off` | **10,512.2 tps** | 8,265.4 tps | both `fsync=off, sync=off` |
| `oltp_write_8c_sync_off` (simple TCP, Wave 17) | **26,152.3 tps** | 27,972.9 tps | both `fsync=off, sync=off` |
| `oltp_write_1c_sync_on` | **244.9 tps** | 7,756.4 tps | **NOT apples-to-apples:** PGArbor real fsync vs PG `fsync=off` |
| `oltp_write_8c_sync_on` | **1,507.1 tps** | 25,992.5 tps | **NOT apples-to-apples:** PGArbor real fsync (avg batch 7.84/8) vs PG `fsync=off` |

## `pgbench` smoke runs (Wave 36, bridged Docker TCP)

Single-run smoke measurements executed by PostgreSQL 18.7 `pgbench` inside `pgarbor-oracle-187` over Docker-to-host bridged TCP (`host.docker.internal`, `scale = 1` / 100,000 accounts) against `pgarbor-wave36`. These verify correctness and balance invariants rather than peak local throughput:

| Check | Durability flags | Workload | Clients / threads | Txns | Failed | TPS | Avg latency |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| `tpcb_fsync_off_smoke` | `fsync=off, synchronous_commit=off` | TPC-B (`-T 3`) | 4 / 2 | 1,746 | 0 | 582.06 | 6.872 ms |
| `select_only_fsync_off_smoke` | `fsync=off, synchronous_commit=off` | Select-only (`-S -T 2`) | 4 / 2 | 9,571 | 0 | 4,813.26 | 0.831 ms |
| `tpcb_protocol_simple_fsync_off` | `fsync=off, synchronous_commit=off` | `-M simple -t 50` | 2 / 2 | 100 | 0 | 540.63 | 3.699 ms |
| `tpcb_protocol_extended_fsync_off` | `fsync=off, synchronous_commit=off` | `-M extended -t 50` | 2 / 2 | 100 | 0 | 658.46 | 3.037 ms |
| `tpcb_protocol_prepared_fsync_off` | `fsync=off, synchronous_commit=off` | `-M prepared -t 50` | 2 / 2 | 100 | 0 | 422.28 | 4.736 ms |
| `tpcb_fsync_on_smoke` | `fsync=on, synchronous_commit=on` | TPC-B (`-t 20`, durable) | 2 / 2 | 40 | 0 | 110.65 | 18.074 ms |

## Reproducing locally

```bash
# Default head-to-head comparison (discloses live SHOW fsync / synchronous_commit / full_page_writes)
python3 scripts/bench_vs_pg.py --workers-mode processes

# Include durable group-commit rows (fsync=on, synchronous_commit=on, full_page_writes=on)
python3 scripts/bench_vs_pg.py --workers-mode processes --durable
```
