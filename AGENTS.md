# Parseable Engineering Rules

## Guardrails
- **Hot modules** (dirs and root `.rs` files): `crates/parseable-otel/src/`, `crates/parseable-json/src/`, `crates/parseable-staging/src/`, `crates/parseable-event-format/src/`, `crates/parseable-connectors/src/kafka/`, `crates/parseable-query-core/src/`, `src/event/`, `src/parseable/streams/`, `src/query/`, `src/storage/`, `src/metastore/`, `src/connectors/kafka/` (plus `src/parseable/streams.rs`, etc.).
- **Lint suppressions**: `// PERF-ALLOW(<rule>): <non-empty reason>` on the finding line or immediately preceding line (`scripts/ci/perf_lint.py`).
- **Perf PR reporting**: always report all 4 together: `p50`, `p99`, peak RSS (`VmHWM`), and alloc bytes.
- **No markdown sprawl**: do not add or edit `.md` files other than root `AGENTS.md` and `README.md` (enforced by `scripts/ci/doc_lint.py`).
- **Review discipline**: after any fixup commit touching P0/P1 storage, staging, metastore, auth, or parser logic, perform a final full-diff re-check.

## Templates *(illustrative placeholder types; real repo helpers noted in backticks)*

### 1. Hoisted Bounds / `chunks_exact` (SIMD-friendly, zero inner bounds checks)
```rust
pub fn sum_masked(dst: &mut [u64], src: &[u64]) {
    let n = dst.len().min(src.len());
    let (mut dc, sc) = (dst[..n].chunks_exact_mut(4), src[..n].chunks_exact(4));
    for (d, s) in (&mut dc).zip(sc.clone()) { for i in 0..4 { d[i] = d[i].wrapping_add(s[i]); } }
    for (d, s) in dc.into_remainder().iter_mut().zip(sc.remainder()) { *d = d.wrapping_add(*s); }
}
```

### 2. Cold Error Constructor + Boxed Error (small `Result` across `.await`)
```rust
#[derive(Debug)] pub struct RichError { pub code: u16, pub msg: String, pub ctx: String }
#[derive(Debug)] pub enum ParseErr { Rich(Box<RichError>) }
#[cold] #[inline(never)]
pub fn err_invalid(code: u16, msg: impl Into<String>, ctx: impl Into<String>) -> ParseErr {
    ParseErr::Rich(Box::new(RichError { code, msg: msg.into(), ctx: ctx.into() }))
}
```

### 3. Compile-Time Size Ceiling (hot structs, cache entries, errors)
```rust
const _: () = assert!(std::mem::size_of::<ParseErr>() <= 16);
const _: () = assert!(std::mem::size_of::<CacheEntry>() <= 64);
```

### 4. Capacity-Capped `ScratchBuf` + Detached `Bytes`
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

### 5. Offload Blocking/CPU Work Off Tokio (`crate::utils::cpu_pool`)
```rust
pub async fn parse_off_worker(raw: bytes::Bytes) -> Result<Parsed, IngestErr> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::utils::cpu_pool::try_spawn_ingest(move || { let _ = tx.send(parse_sync(&raw)); })
        .map_err(|_| IngestErr::Overloaded)?;
    rx.await.map_err(|_| IngestErr::Canceled)? // never call std::fs/sync_all/heavy parse in async fn
}
```

### 6. Deterministic Perf & Safety Tests
```rust
#[test]
fn hot_path_alloc_and_scaling() {
    let (_, a) = crate::test_alloc::measure(|| run_hot_op(&input));
    assert!(a.peak <= 4096 && a.retained == 0, "alloc regression: {a:?}");
    let (c_small, c_large) = (count_ops(100), count_ops(2000)); // catch O(N^2) (20x => <60x, not 400x)
    assert!(c_large <= c_small * 60, "quadratic scaling: {c_small} -> {c_large}");
    assert!(cache.resident_bytes() <= cache.budget_bytes(), "cache byte budget exceeded");
}
proptest::proptest! {
    #[test] fn untrusted_parser_never_panics(raw in proptest::collection::vec(0u8..=255, 0..4096)) {
        let _ = parse_untrusted(&raw);
    }
}
```
