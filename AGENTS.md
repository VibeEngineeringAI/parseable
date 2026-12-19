# Parseable Engineering Rules (CI-enforced via `scripts/ci/{dep,perf,doc}_lint.py`)

## 1. Guardrails & Boundaries
- **No markdown sprawl (`doc_lint.py`)**: only root `AGENTS.md` (`<= 80` lines) and root `README.md` may be added or edited; express contracts in Rust types, `const` asserts, tests, and `///` doc-comments.
- **Hot crates (`opt-level = 3`)**: `parseable`, `parseable-event-format`, `parseable-json`, `parseable-otel`, `parseable-promql`, `parseable-query-core`, `parseable-staging`. All other workspace crates and cold deps default to `opt-level = "z"` in `[profile.release]` (`dep_lint.py` enforces 3-way parity with `Cargo.toml`). Keep `panic = "unwind"` (`catch_unwind` is used in worker/metastore paths).
- **Tier DAG (`dep_lint.py`)**: Tier-0 (`parseable-common`) has zero async/Arrow/JSON deps; Tier-1A (`parseable-{json,otel,event-format,staging,promql}`) stays zero-Tokio/zero-DataFusion/zero-tonic (`opentelemetry-proto` uses `gen-tonic-messages`, `parquet` stays optional in `parseable-staging`); `parseable-connectors` stays opt-in (`kafka` feature); `parseable-test-util` stays dev-only; every workspace crate inherits `[lints] workspace = true`.
- **Lint suppressions**: `// PERF-ALLOW(<rule>): <non-empty reason>` (or `// BCE: <reason>` for `clippy::indexing_slicing`) on the finding or immediately preceding line (`perf_lint.py` ratchets regressions via `scripts/ci/perf_lint_baseline.json`).
- **Build toolchain**: use `./dev` (`VibeSWE/forge v0.2.3-rk2`, Rust `1.100.1`, `--no-llvm-fallback`) for local builds/tests and `./dev release [mixed|z]` for Forge native PGO; `PARSEABLE_DEV_TOOL=cargo` selects LLVM control builds.
- **Perf PR reporting**: always report `p50`, `p99`, peak RSS (`VmHWM`), alloc bytes, and stripped binary size together. Re-check full diff after fixups touching storage, staging, metastore, auth, or parser logic.

## 2. Performance Templates *(real helpers noted in backticks)*

### (1) Hoisted-Bounds `as_chunks` / `chunks_exact` (0 inner BCE, single LE load)
```rust
pub fn scan_u64_le(buf: &[u8]) -> Option<usize> {
    let (chunks, rem) = buf.as_chunks::<8>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let w = u64::from_le_bytes(*chunk); // single movq in Forge & LLVM, 0 BCE
        let m = ((w.wrapping_sub(0x2020_2020_2020_2020)) & !w) & 0x8080_8080_8080_8080;
        if m != 0 { return Some(idx * 8 + (m.trailing_zeros() >> 3) as usize); }
    }
    rem.iter().position(|&b| b < 0x20).map(|k| chunks.len() * 8 + k)
}
```

### (2) `#[cold] #[inline(never)]` + Boxed Error + Compile-Time `size_of` Guards
```rust
#[derive(Debug)] pub struct RichError { pub code: u16, pub msg: String, pub ctx: String }
#[derive(Debug)] pub enum ParseErr { Rich(Box<RichError>) }
#[cold] #[inline(never)]
pub fn err_invalid(code: u16, msg: impl Into<String>, ctx: impl Into<String>) -> ParseErr {
    ParseErr::Rich(Box::new(RichError { code, msg: msg.into(), ctx: ctx.into() }))
}
const _: () = assert!(std::mem::size_of::<ParseErr>() <= 16);
const _: () = assert!(std::mem::size_of::<CacheEntry>() <= 64);
```

### (3) Capacity-Capped `ScratchBuf` & Detached `Bytes`
```rust
const MAX_SCRATCH: usize = 64 * 1024;
pub struct ScratchBuf(Vec<u8>);
impl ScratchBuf {
    pub fn reset(&mut self) {
        if self.0.capacity() > MAX_SCRATCH { self.0 = Vec::new(); } else { self.0.clear(); }
    }
}
pub fn detach_slice(buf: &bytes::Bytes, r: std::ops::Range<usize>) -> bytes::Bytes {
    bytes::Bytes::copy_from_slice(&buf[r]) // never retain large parent Bytes in caches/indices
}
```

### (4) Offload Blocking/CPU Work Off Tokio (`crate::utils::cpu_pool`)
```rust
pub async fn parse_off_worker(raw: bytes::Bytes) -> Result<Parsed, IngestErr> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::utils::cpu_pool::try_spawn_ingest(move || { let _ = tx.send(parse_sync(&raw)); })
        .map_err(|_| IngestErr::Overloaded)?;
    rx.await.map_err(|_| IngestErr::Canceled)? // never call std::fs/sync_all/heavy parse in async fn
}
```

### (5) Deterministic Alloc, Scaling, and Untrusted-Parser Tests (`parseable-test-util`)
```rust
#[test]
fn hot_path_alloc_and_scaling() {
    let (_, a) = crate::test_alloc::measure(|| run_hot_op(&input));
    assert!(a.peak <= 4096 && a.retained == 0, "alloc regression: {a:?}");
    let (c_small, c_large) = (count_ops(100), count_ops(2000));
    assert!(c_large <= c_small * 60, "quadratic scaling: {c_small} -> {c_large}");
}
```
