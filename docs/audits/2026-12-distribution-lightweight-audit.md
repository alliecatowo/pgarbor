# Distribution & Lightweight Footprint Audit (Wave 29)

- **Baseline revision:** `dd27bf71c` (Wave 29, PR `#434`)
- **Measured binary:** `pgarbor-wave29` (macOS arm64, Mach-O 64-bit)
- **Workspace crates:** 18 crates; `Cargo.lock` entries: **240 packages**

## 1. Executive Summary

PGArbor already achieves very strong runtime efficiency — **`40.966 ms` cold `init_and_ready`**, **`11.7 MiB` idle RSS**, **`0.1699 ms` copy-on-write branch creation**, and only **two system dynamic library dependencies** (`libiconv.2.dylib`, `libSystem.B.dylib`). The primary distribution bottleneck is **static binary size** (`84.4 MiB` unstripped native / `~34 MiB` uncompressed WASM) driven by embedded locale/ICU data, duplicated snowball stemmers, and statically linked TLS crypto — plus missing package-registry publishing metadata and workflows.

## 2. Measured Baseline (Wave 29)

| Metric | Measured Value | How Measured |
| --- | ---: | --- |
| Native binary (unstripped) | **88,491,680 B (84.4 MiB)** | `ls -la` on `pgarbor-wave29` |
| Native binary (`strip`ped copy) | **69,535,488 B (66.3 MiB)** | `strip` on temp copy (**-18.96 MB / -21.4%**) |
| Mach-O `__TEXT` segment | 64,978,944 B (62.0 MiB) | `size` on `pgarbor-wave29` |
| Mach-O `__DATA` segment | 131,072 B (128 KiB) | `size` on `pgarbor-wave29` |
| Dynamic libraries | 2 (`libiconv.2.dylib`, `libSystem.B.dylib`) | `otool -L` (macOS arm64) |
| Idle RSS (post-init `serve`) | **11,952 KB (11.7 MiB)** | `ps -o rss=` in `crash_torture.py` |
| Cold `init_and_ready` | **40.966 ms** | `scripts/bench_vs_pg.py` (Wave 29) |
| Cold `init` + `serve` TCP ready | **45.36 ms** | `crash_torture.py` (first start) |
| Warm restart (`serve` TCP ready) | **16.55–29.84 ms** | `crash_torture.py` (Rounds 1–5) |
| WASM release (uncompressed) | **~34 MiB** | `docs/WASM.md` (no `wasm-opt` yet) |
| Release profile | `lto = "thin"`, `codegen-units = 1` | `Cargo.toml:99-101` (no `strip = true` set!) |

> Note: Stripping alone removes **18.1 MiB** immediately with zero code changes (`Cargo.toml` `[profile.release]` does not currently set `strip = true`).

## 3. Dependency Weight Analysis

Top static binary and compile-time contributors identified from `Cargo.toml` and `crates/*/Cargo.toml`:

| Dependency | Version & Features | Where Used | Impact & Audit Finding |
| --- | --- | --- | --- |
| `icu_collator` + `icu_properties` | `=2.4.1` / `=2.4.0` (`compiled_data`) | `crates/pgarbor-types` | Embeds full compiled ICU collation & Unicode property tables directly into `__TEXT`/`__DATA` (native and WASM). Largest single data contributor. |
| `frostem` **and** `rust-stemmers` | `frostem =1.20260821.8` (22 langs) + `rust-stemmers =1.2.0` | `crates/pgarbor-types/src/tslex/dict.rs` | **Duplicate snowball stemmers.** `rust-stemmers` reproduces legacy PG stems while `frostem` covers 22 updated languages (`armenian`, `basque`, `catalan`, `dutch_porter`, `estonian`, `french`, `german`, `hindi`, `hungarian`, `indonesian`, `irish`, `italian`, `lithuanian`, `nepali`, `porter`, `portuguese`, `romanian`, `russian`, `serbian`, `spanish`, `turkish`, `yiddish`). Both ship generated state tables in every build, including minimal/WASM builds. |
| `rustls` + `aws-lc-rs` | `=0.23.49` (`std`, `aws_lc_rs`, `tls12`) | `crates/pgarbor-wire` | Links static C/asm crypto (`aws-lc-rs`) into native binaries; adds build-time C toolchain requirement (CMake/NASM on some targets) and binary size. |
| `rcgen` | `0.13` | `crates/pgarbor-wire/Cargo.toml:29` | Listed as a regular dependency; confirm whether it can be strictly `[dev-dependencies]` so certificate-generation code is never linked into production binaries. |
| `sqlparser` | `=0.63.0` (`default-features = false`, `std`) | `crates/pgarbor-sql` | Significant Rust codegen footprint in `__TEXT`. |
| `clap` + `clap_complete` | `=4.6.7` / `=4.5.65` | `crates/pgarbor-cli` | Expected CLI overhead (~1–2 MiB). |
| `bigdecimal` + `num-bigint` | `=0.4.11` / `0.4` | `pgarbor-types` | Needed for exact PG `numeric` and `pgcrypto`. |
| `serde` + `serde_json` | `=1.0.154` (`preserve_order`, `arbitrary_precision`) | Workspace-wide | Core for MCP, `--json`, JSON/JSONB. |
| `rustyline` | `=19.0.0` (`with-file-history`) | `pgarbor-cli` | Interactive shell only; modest weight. |
| 52 built-in extensions + SQL scripts | Static Rust + SQL text | `pgarbor-catalog`, `pgarbor-exec`, `pgarbor-types` | Compiled unconditionally into the default binary and WASM bundle (`pageinspect`, `pgvector`, `pg_jsonschema`, `pgcrypto`, `xml2`, etc.). |

## 4. Size-Reduction Ladder (Targets, Not Yet Shipped)

Ordered from lowest risk / highest ROI to structural changes:

1. **Zero-code release profile tuning (est. 66 MiB → ~45–55 MiB native):**
   - Set `strip = "symbols"` (verified `-18.1 MiB` on Wave 29 binary alone).
   - Benchmark `lto = "fat"` vs `lto = "thin"` and `opt-level = "s"` / `"z"` for CLI cold startup and throughput (ensure no regression on `hash_join_agg_20kx40k` / `point_lookup_8c_prepared`).
   - Evaluate `panic = "abort"` carefully against workspace rules and embedded FFI/WASM unwinding requirements.
2. **Audit `rcgen` placement:**
   - Move `rcgen` to `[dev-dependencies]` in `crates/pgarbor-wire` if unused in non-test code.
3. **Deduplicate & feature-gate FTS stemmers:**
   - Gate the 21 non-English `frostem` language features behind a `full-stemmers` Cargo feature (keeping `porter` / English default for minimal builds and WASM), and evaluate consolidating `rust-stemmers` vs `frostem` while preserving PG 18.7 corpus parity on default builds.
4. **Feature-gate ICU `compiled_data`:**
   - Default full release keeps `compiled_data` for PG 18.7 collation parity; offer a `minimal-locale` or runtime-data feature for embedded/WASM targets where ICU tables dominate download size.
5. **WASM optimization pipeline:**
   - Run `wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int` after `wasm-bindgen` in `mise run wasm`.
   - Track raw **and** brotli/gzip sizes (browser transfer matters more than uncompressed `.wasm`).
   - Keep `tls` / `aws-lc-rs` strictly out of the `pgarbor-wasm` dep graph (verify via `cargo tree --target wasm32-unknown-unknown`).
6. **Optional Cargo feature profiles for heavy extensions:**
   - Evaluate splitting optional bundles (`contrib-extra`, `pgvector`, `full-fts`) strictly for downstream embedded/WASM consumers while shipping the full 52-extension binary as the standard `pgarbor` release.

## 5. Multi-Registry Publishing Readiness

Current state verified in the repository at `dd27bf71c`:

| Target / Registry | Current State | Gaps Before Automated Publishing |
| --- | --- | --- |
| **GitHub Container Registry (`ghcr.io`)** | `.github/workflows/prerelease.yml` builds `ghcr.io/alliecatowo/pgarbor:<tag>` and saves `pgarbor-image-linux-x64.tar.gz`; `worker-image.yml` pushes worker images | Add multi-arch (`linux/amd64` + `linux/arm64`) buildx manifest and signed SBOM/provenance |
| **GitHub Releases (native binaries)** | Not automated as multi-OS release matrix | Add release workflow for `darwin-arm64`, `darwin-x64`, `linux-x64` (glibc + musl), `linux-arm64`, `win-x64`, with `SHA256SUMS`, `strip = true`, and smoke test |
| **crates.io** | `pgarbor-ffi`, `pgarbor-regress`, `pgarbor-wasm` explicitly set `publish = false`. Other 15 crates omit `publish` field; `pgarbor` & `pgarbor-cli` have `description` and `license.workspace = true` | Missing `readme`, `keywords`, `categories`, topological publish order script, `cargo publish --dry-run` check, and explicit licensing review (`PolyForm-Small-Business-1.0.0`) |
| **npm (`@pgarbor/cli` / WASM)** | No `npm` publish workflow (`site-preview.yml` uses npm only for Vercel) | Add thin platform-binary wrapper package + WASM browser/Node package with `wasm-opt` |
| **PyPI (`pgarbor` / Python wrapper)** | No PyPI workflow | Add thin wheel bundling native binary (`maturin` or binary wheel builder) |
| **Homebrew** | No tap formula or workflow | `PolyForm-Small-Business-1.0.0` is non-OSI, so Homebrew **core** will not accept it — publish via a dedicated `homebrew-tap` repository updated on release |

## 6. Recommended Distribution Architecture

1. **Immediate (lowest effort):** Enable `strip = "symbols"` in release builds, add multi-OS/arch GitHub Release binaries + `SHA256SUMS`, and add a Homebrew tap formula + curl installer.
2. **Short-term:** Run `wasm-opt -Oz` + brotli reporting in CI, move `rcgen` out of runtime deps if unused, and add `cargo tree` bloat tracking per PR.
3. **Medium-term:** Feature-gate `frostem` non-English languages and optional WASM ICU data for sub-10 MiB compressed browser builds; keep the standard native release battery-included with all 52 PG 18.7 extensions.
4. **Licensing clarity:** Document `PolyForm-Small-Business-1.0.0` compatibility explicitly on download/registry pages (eligible free for small businesses/individuals; commercial license required above PolyForm thresholds; custom tap for Homebrew).
