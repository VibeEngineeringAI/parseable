/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

//! The adaptive launch width ([`super::super::launch::LaunchWidth`]) through
//! the real executor: how many files a query opens, how wide it launches,
//! cancellation, and differential checks against stock DataFusion.

use super::*;

/// Writes `rows` with `row_group_rows` rows per row group (`None`: one row
/// group).
fn write_rows(
    dir: &TempDir,
    name: &str,
    rows: &[Row],
    exact_null_count: bool,
    row_group_rows: Option<usize>,
) -> TestFile {
    use parquet::file::properties::WriterProperties;
    let path = dir.path().join(name);
    let props = row_group_rows.map(|n| {
        WriterProperties::builder()
            .set_max_row_group_row_count(Some(n))
            .build()
    });
    let mut writer =
        ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), schema(), props).unwrap();
    for chunk in rows.chunks(37) {
        writer.write(&batch(chunk)).unwrap();
    }
    writer.close().unwrap();
    TestFile {
        path: path.to_string_lossy().into_owned(),
        size: std::fs::metadata(&path).unwrap().len(),
        stats: file_stats(rows, exact_null_count),
    }
}

/// File `i` holds `sizes[i]` rows in its own one-`SPAN` time range, newest
/// first (one-minute files). `hits[i]` rows have level `hit` and the rest
/// `miss`, except a first row `aaa` and a last row `zzz`, so level statistics
/// never let a scan skip a file and every file is really read.
fn density_files(dir: &TempDir, seed: u64, sizes: &[usize], hits: &[usize]) -> Vec<TestFile> {
    let mut rng = Rng(seed);
    let mut next_id = 0;
    sizes
        .iter()
        .zip(hits)
        .enumerate()
        .map(|(i, (&size, &hit))| {
            let i = i as i64;
            let mut rows = rows(
                &mut rng,
                &mut next_id,
                size,
                BASE - (i + 1) * SPAN,
                BASE - i * SPAN,
                None,
            );
            assert!(size >= hit + 2, "file {i}: room for the markers");
            for (j, row) in rows.iter_mut().enumerate() {
                row.level = Some(match j {
                    0 => "aaa",
                    j if j == size - 1 => "zzz",
                    j if j <= hit => "hit",
                    _ => "miss",
                });
            }
            write_rows(dir, &format!("f{i}.parquet"), &rows, true, None)
        })
        .collect()
}

fn context_with(table: Arc<TestTable>, progressive: bool, partitions: usize) -> SessionContext {
    let mut builder = SessionStateBuilder::new()
        .with_default_features()
        .with_config(session_config(partitions));
    if progressive {
        builder = builder.with_physical_optimizer_rule(Arc::new(ProgressiveTopKRule));
    }
    let ctx = SessionContext::new_with_state(builder.build());
    ctx.register_table("t", table).unwrap();
    ctx
}

/// Stock and progressive results for `sql` with `partitions` target
/// partitions; returns the progressive plan and table.
async fn differential_with(
    data: &Dataset,
    layout: Layout,
    sql: &str,
    partitions: usize,
) -> (String, Arc<TestTable>) {
    let stock_table = TestTable::new(data, layout);
    let progressive_table = TestTable::new(data, layout);
    let stock = run(
        &context_with(Arc::clone(&stock_table), false, partitions),
        sql,
    )
    .await;
    let ctx = context_with(Arc::clone(&progressive_table), true, partitions);
    let plan = physical_plan(&ctx, sql).await;
    let progressive = run(&ctx, sql).await;
    assert_eq!(
        stock, progressive,
        "progressive TopK differs from DataFusion for {sql} with {layout:?}, \
         {partitions} partitions\nplan:\n{plan}"
    );
    (plan, progressive_table)
}

fn files_opened(table: &TestTable, files: usize) -> usize {
    (0..files)
        .filter(|i| table.opened(&format!("f{i}.parquet")) > 0)
        .count()
}

const NO_STAGING: Layout = Layout {
    staging: false,
    per_file_stats: true,
    exact_ts_filters: false,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_common_term_opens_only_the_files_it_needs() {
    // 8 matches per file, LIMIT 60: 8 files hold the limit. The old ramp
    // (1, 2, then the 32-partition budget) opened all 30 files before the
    // first threshold existed.
    let dir = TempDir::new().unwrap();
    let files = density_files(&dir, 5, &[40; 30], &[8; 30]);
    let data = Dataset {
        _dir: dir,
        staging: Vec::new(),
        segments: vec![files],
    };
    for order in ["ts DESC", "ts DESC NULLS LAST"] {
        let sql = format!("SELECT * FROM t WHERE level = 'hit' ORDER BY {order}, id LIMIT 60");
        let (plan, table) = differential_with(&data, NO_STAGING, &sql, 32).await;
        assert!(plan.contains("ProgressiveTopKExec"), "{plan}");
        let opened = files_opened(&table, 30);
        // One unit, then ceil(52 / 8 * 5 / 4) = 9 more at most.
        assert!((8..=10).contains(&opened), "{order}: opened {opened} of 30");
    }
    // Ascending reads from the oldest file.
    let sql = "SELECT * FROM t WHERE level = 'hit' ORDER BY ts ASC, id LIMIT 60";
    let (_, table) = differential_with(&data, NO_STAGING, sql, 32).await;
    let opened = files_opened(&table, 30);
    assert!((8..=10).contains(&opened), "ASC: opened {opened} of 30");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rare_absent_and_exact_limit_terms_match_datafusion_and_read_what_they_must() {
    let dir = TempDir::new().unwrap();
    // 24 files of 30 rows: a rare term (files 5 and 17), and 4 matches in each
    // of files 0..5 (exactly LIMIT 20).
    let mut hits = vec![0; 24];
    hits[5] = 1;
    hits[17] = 2;
    let rare = density_files(&dir, 9, &[30; 24], &hits);
    let dir2 = TempDir::new().unwrap();
    let mut exact = vec![0; 24];
    exact[..5].fill(4);
    let exact = density_files(&dir2, 9, &[30; 24], &exact);
    for (files, dir, limit, must_read_all) in [(rare, dir, 20, true), (exact, dir2, 20, false)] {
        let data = Dataset {
            _dir: dir,
            staging: Vec::new(),
            segments: vec![files],
        };
        for partitions in [1, 4, 32] {
            for order in ORDERS {
                let sql = format!(
                    "SELECT * FROM t WHERE level = 'hit' ORDER BY {order}, id LIMIT {limit}"
                );
                let (_, table) = differential_with(&data, NO_STAGING, &sql, partitions).await;
                if must_read_all {
                    assert_eq!(files_opened(&table, 24), 24, "{sql}");
                }
                let sql = format!("SELECT * FROM t WHERE level = 'jump' ORDER BY {order} LIMIT 7");
                let (_, table) = differential_with(&data, NO_STAGING, &sql, partitions).await;
                assert_eq!(files_opened(&table, 24), 24, "{sql}");
            }
        }
        // Exactly LIMIT newest-first: the five matching files must all be
        // read. How many empty older files also start depends on completion
        // order (an empty file finishing early lowers the observed rate), so
        // only the lower bound is deterministic; results match either way.
        if !must_read_all {
            let sql =
                format!("SELECT * FROM t WHERE level = 'hit' ORDER BY ts DESC, id LIMIT {limit}");
            let (_, table) = differential_with(&data, NO_STAGING, &sql, 32).await;
            let opened = files_opened(&table, 24);
            assert!(opened >= 5, "opened {opened} of 24");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tiny_files_and_row_grouped_files_match_datafusion() {
    // 200 files of 3 rows each, plus row-grouped files (several row groups
    // per unit, read in waves inside the unit).
    let dir = TempDir::new().unwrap();
    let mut rng = Rng(77);
    let mut next_id = 0;
    let mut files = Vec::new();
    for i in 0..200_i64 {
        let rows = rows(
            &mut rng,
            &mut next_id,
            3,
            BASE - (i + 1) * SPAN,
            BASE - i * SPAN,
            None,
        );
        files.push(write_rows(
            &dir,
            &format!("f{i}.parquet"),
            &rows,
            true,
            None,
        ));
    }
    let tiny = Dataset {
        _dir: dir,
        staging: Vec::new(),
        segments: vec![files],
    };
    let dir = TempDir::new().unwrap();
    let mut files = Vec::new();
    for i in 0..3_i64 {
        let rows = rows(
            &mut rng,
            &mut next_id,
            400,
            BASE - (i + 1) * SPAN,
            BASE - i * SPAN,
            (i == 1).then_some(11),
        );
        files.push(write_rows(
            &dir,
            &format!("f{i}.parquet"),
            &rows,
            true,
            Some(32),
        ));
    }
    let grouped = Dataset {
        _dir: dir,
        staging: Vec::new(),
        segments: vec![files],
    };
    for data in [&tiny, &grouped] {
        for partitions in [2, 16] {
            for order in ORDERS {
                for sql in [
                    format!("SELECT * FROM t ORDER BY {order}, id LIMIT 100"),
                    format!("SELECT * FROM t WHERE level = 'error' ORDER BY {order}, id LIMIT 250"),
                    format!("SELECT ts FROM t WHERE level = 'rare' ORDER BY {order} LIMIT 30"),
                ] {
                    differential_with(data, NO_STAGING, &sql, partitions).await;
                }
            }
        }
    }
}

/// Randomized layouts, densities, NULLs, limits, orders and budgets against
/// the stock plan. Sort keys tie often (timestamps are multiples of 7 ms);
/// queries either break ties with `id` or project only the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn randomized_densities_match_datafusion() {
    let mut rng = Rng(0x5eed_1234);
    let mut rewritten = 0;
    let mut checked = 0;
    for _ in 0..24 {
        let dir = TempDir::new().unwrap();
        let file_count = 1 + (rng.next() % 24) as usize;
        let mut next_id = 0;
        let mut files = Vec::new();
        let exact_nulls = !rng.next().is_multiple_of(4);
        for i in 0..file_count {
            let size = 1 + (rng.next() % 60) as usize;
            let density = rng.next() % 101;
            // Mostly disjoint one-SPAN files; some overlap their neighbours.
            let i = i as i64;
            let (lo, hi) = if rng.next().is_multiple_of(5) {
                (BASE - (i + 2) * SPAN, BASE - i * SPAN + SPAN / 2)
            } else {
                (BASE - (i + 1) * SPAN, BASE - i * SPAN)
            };
            let null_every = rng.next().is_multiple_of(6).then_some(5);
            let mut rows = rows(&mut rng, &mut next_id, size, lo, hi, null_every);
            for row in &mut rows {
                if rng.next() % 100 < density {
                    row.level = Some("hit");
                }
            }
            let row_groups = rng.next().is_multiple_of(3).then_some(8);
            files.push(write_rows(
                &dir,
                &format!("f{i}.parquet"),
                &rows,
                exact_nulls,
                row_groups,
            ));
        }
        let staging_rows = if rng.next().is_multiple_of(3) {
            rows(&mut rng, &mut next_id, 20, BASE, BASE + SPAN, None)
        } else {
            Vec::new()
        };
        let data = Dataset {
            _dir: dir,
            staging: staging_rows.chunks(7).map(batch).collect(),
            segments: vec![files],
        };
        let layout = Layout {
            staging: !data.staging.is_empty(),
            ..Layout::default()
        };
        let limit = [1, 3, 17, 60, 250, 1000][(rng.next() % 6) as usize];
        let partitions = [1, 2, 4, 32][(rng.next() % 4) as usize];
        let order = ORDERS[(rng.next() % ORDERS.len() as u64) as usize];
        for sql in [
            format!("SELECT * FROM t WHERE level = 'hit' ORDER BY {order}, id LIMIT {limit}"),
            format!("SELECT ts FROM t WHERE level = 'hit' ORDER BY {order} LIMIT {limit}"),
            format!("SELECT ts, id FROM t ORDER BY {order}, id DESC LIMIT {limit}"),
        ] {
            let (plan, _) = differential_with(&data, layout, &sql, partitions).await;
            checked += 1;
            rewritten += usize::from(plan.contains("ProgressiveTopKExec"));
        }
    }
    assert!(
        rewritten * 2 > checked,
        "only {rewritten} of {checked} plans rewritten"
    );
}

// ---- Launch width observed through readers that never finish ----

/// Readers for files other than `release` never return, and count while
/// alive.
#[derive(Debug)]
struct HangingFactory {
    release: &'static str,
    created: Arc<AtomicUsize>,
    alive: Arc<AtomicUsize>,
}

struct HangingReader {
    alive: Arc<AtomicUsize>,
}

impl Drop for HangingReader {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

impl AsyncFileReader for HangingReader {
    fn get_bytes(&mut self, _: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        Box::pin(futures::future::pending())
    }
    fn get_byte_ranges(
        &mut self,
        _: Vec<Range<u64>>,
    ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
        Box::pin(futures::future::pending())
    }
    fn get_metadata<'a>(
        &'a mut self,
        _: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        Box::pin(futures::future::pending())
    }
}

impl ParquetFileReaderFactory for HangingFactory {
    fn create_reader(
        &self,
        partition: usize,
        file: PartitionedFile,
        hint: Option<usize>,
        metrics: &ExecutionPlanMetricsSet,
    ) -> Result<Box<dyn AsyncFileReader + Send>> {
        if file.object_meta.location.filename() == Some(self.release) {
            return DefaultParquetFileReaderFactory::new(Arc::new(LocalFileSystem::new()))
                .create_reader(partition, file, hint, metrics);
        }
        self.created.fetch_add(1, AtomicOrdering::SeqCst);
        self.alive.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(Box::new(HangingReader {
            alive: Arc::clone(&self.alive),
        }))
    }
}

/// A one-partition scan of `level = 'hit'` over `files` with exact per-file
/// statistics.
fn hanging_scan(files: &[TestFile], factory: Arc<HangingFactory>) -> Arc<dyn ExecutionPlan> {
    let source = ParquetSource::new(schema())
        .with_pushdown_filters(true)
        .with_predicate(Arc::new(BinaryExpr::new(
            Arc::new(Column::new("level", 2)),
            Operator::Eq,
            lit("hit"),
        )))
        .with_parquet_file_reader_factory(factory);
    let group = files
        .iter()
        .map(|file| {
            PartitionedFile::new(file.path.clone(), file.size)
                .with_statistics(Arc::new(file.stats.clone()))
        })
        .collect::<Vec<_>>();
    let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::new(source))
        .with_file_groups(vec![FileGroup::new(group)])
        .with_statistics(merged_stats(files))
        .build();
    DataSourceExec::from_data_source(config)
}

/// Runs `WHERE level = 'hit' ORDER BY ts DESC LIMIT fetch` over ten
/// newest-first files where only the newest one (`newest_hits` matches) can
/// be read; returns how many of the other nine were launched once the newest
/// completed, then drops the stream and checks that every launched unit was
/// cancelled (a query whose newest unit fills the limit finishes instead).
async fn launched_after_first_unit(newest_hits: usize, fetch: usize) -> usize {
    let dir = TempDir::new().unwrap();
    let mut hits = vec![1; 10];
    hits[0] = newest_hits;
    let files = density_files(&dir, 3, &[200; 10], &hits);
    let created = Arc::new(AtomicUsize::new(0));
    let alive = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(HangingFactory {
        release: "f0.parquet",
        created: Arc::clone(&created),
        alive: Arc::clone(&alive),
    });
    let exec = ProgressiveTopKExec::try_new(
        ts_order(true, false),
        fetch,
        schema(),
        vec![hanging_scan(&files, factory)],
        None,
        16,
    )
    .unwrap();
    assert_eq!(exec.bounded_units(), 10);
    let ctx = SessionContext::new_with_config(session_config(16));
    let mut stream = exec.execute(0, ctx.task_ctx()).unwrap();
    let next = tokio::time::timeout(Duration::from_millis(300), stream.next()).await;
    let launched = created.load(AtomicOrdering::SeqCst);
    // Only a newest unit that fills the limit lets the query finish.
    assert_eq!(next.is_ok(), launched == 0, "launched {launched}");
    assert_eq!(alive.load(AtomicOrdering::SeqCst), launched);
    drop(stream);
    wait_for(&alive, 0).await;
    launched
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_unit_without_enough_rows_widens_to_the_budget_and_drop_cancels_every_unit() {
    // 3 of 100 rows: at that rate the whole budget (16 partitions) is needed,
    // so all nine older files launch at once. The old ramp launched two after
    // the first completion.
    assert_eq!(launched_after_first_unit(3, 100).await, 9);
    // An empty newest unit (rare or absent term) also widens to the budget.
    assert_eq!(launched_after_first_unit(0, 100).await, 9);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dense_unit_launches_only_what_the_missing_rows_need() {
    // 40 of 100 rows: ceil(60 / 40 * 5 / 4) = 2 partitions.
    assert_eq!(launched_after_first_unit(40, 100).await, 2);
    // 20 of 100 rows: ceil(80 / 20 * 5 / 4) = 5.
    assert_eq!(launched_after_first_unit(20, 100).await, 5);
    // A full newest unit sets the threshold and prunes every older file.
    assert_eq!(launched_after_first_unit(150, 100).await, 0);
}

// ---- Independent tester additions (fts2 round 2, topk-adaptive-launch) ----

mod tester {
    use super::*;
    use crate::ordered_topk::launch::LaunchWidth;

    /// Event-driven schedule of equal-duration, single-partition, disjoint
    /// newest-first units under the shared `budget`. `per_unit[i]` is unit
    /// `i`'s matching rows. Returns (makespan in unit durations, units run,
    /// widest launch). `adaptive` picks the branch policy, otherwise the
    /// `b8f7374b` ramp (1, 2, then the budget).
    fn schedule(
        adaptive: bool,
        fetch: usize,
        budget: usize,
        per_unit: &[usize],
    ) -> (usize, usize, usize) {
        let mut policy = LaunchWidth::new(fetch, budget);
        let mut ramp = 1;
        let (mut next, mut held, mut widest) = (0, 0, 0);
        // (finish time, unit)
        let mut running: VecDeque<(usize, usize)> = VecDeque::new();
        let mut now = 0;
        loop {
            let width = if adaptive { policy.width() } else { ramp };
            while next < per_unit.len()
                && (running.is_empty() || (running.len() < budget && running.len() < width))
            {
                running.push_back((now + 1, next));
                next += 1;
            }
            widest = widest.max(running.len());
            let Some((finish, unit)) = running.pop_front() else {
                return (now, next, widest);
            };
            now = finish;
            held = (held + per_unit[unit]).min(fetch);
            if adaptive {
                policy.completed(1, per_unit[unit], held);
            } else {
                ramp = if ramp < 2 { 2 } else { budget.max(2) };
            }
            if held >= fetch {
                return (now, next, widest);
            }
        }
    }

    /// A burst in the newest file nearly fills the limit; older files are
    /// sparse or empty, so every file must still be read. The cumulative rate
    /// stays dominated by the burst, so the width never leaves the floor of
    /// two and the query reads the tail two files at a time instead of at the
    /// full budget: an `O(budget / 2)` latency regression versus `b8f7374b`.
    #[test]
    fn burst_then_sparse_tail_must_not_serialize_the_scan() {
        let cases: [(usize, usize, Vec<usize>); 4] = [
            // 99 of LIMIT 100 in the newest file, term absent from 159 older files.
            (100, 16, [vec![99], vec![0; 159]].concat()),
            // 990 of LIMIT 1000, then one match every 10th file over 1439 files.
            (
                1000,
                64,
                [
                    vec![990],
                    (1..1440).map(|i| usize::from(i % 10 == 0)).collect(),
                ]
                .concat(),
            ),
            // Error spike over the newest 3 one-minute files, quiet afterwards.
            (1000, 64, [vec![400, 300, 250], vec![0; 500]].concat()),
            // A half-full newest file and an empty tail.
            (1000, 64, [vec![500], vec![0; 500]].concat()),
        ];
        let mut failures = Vec::new();
        for (fetch, budget, per_unit) in cases {
            let (old, old_units, old_widest) = schedule(false, fetch, budget, &per_unit);
            let (new, new_units, new_widest) = schedule(true, fetch, budget, &per_unit);
            if new > 2 * old + 2 {
                failures.push(format!(
                    "fetch {fetch} budget {budget} units {}: makespan {old} -> {new} rounds, \
                     units run {old_units} -> {new_units}, widest {old_widest} -> {new_widest}",
                    per_unit.len()
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "serialized tails:\n{}",
            failures.join("\n")
        );
    }

    /// Controls the policy must win or tie (uniform densities).
    #[test]
    fn uniform_densities_are_never_slower_than_the_old_ramp() {
        for (fetch, budget, per) in [
            (1000, 80, 120),
            (1000, 16, 3),
            (100, 16, 0),
            (100, 4, 7),
            (60, 1, 8),
        ] {
            let per_unit = vec![per; 400];
            let (old, _, _) = schedule(false, fetch, budget, &per_unit);
            let (new, _, _) = schedule(true, fetch, budget, &per_unit);
            assert!(
                new <= old + 1,
                "fetch {fetch} budget {budget} per {per}: {old} -> {new}"
            );
        }
    }

    /// LIMIT 0, LIMIT 1, a budget of one and extreme counts: the width is
    /// always within `[1, max(budget, 2)]` and the schedule never stalls.
    #[test]
    fn width_stays_in_range_for_degenerate_inputs() {
        for fetch in [0, 1, 2, 1000, usize::MAX] {
            for budget in [0, 1, 2, 64, usize::MAX] {
                let mut policy = LaunchWidth::new(fetch, budget);
                assert_eq!(policy.width(), 1);
                for (partitions, rows, held) in [
                    (0, 0, 0),
                    (1, 0, 0),
                    (usize::MAX, usize::MAX, fetch.saturating_sub(1)),
                    (1, 1, fetch.saturating_sub(1)),
                    (3, usize::MAX, fetch),
                    (1, 0, fetch),
                ] {
                    policy.completed(partitions, rows, held.min(fetch));
                    let width = policy.width();
                    assert!(
                        width >= 1 && width <= budget.max(2),
                        "{fetch} {budget}: {width}"
                    );
                }
            }
        }
        // Every schedule terminates and runs at least one unit.
        for fetch in [0, 1, 5] {
            let (_, units, _) = schedule(true, fetch, 1, &[0, 1, 0, 7, 0]);
            assert!(units >= 1);
        }
    }

    /// Wraps the default reader: every IO waits `delay`, readers count while
    /// alive, the peak is recorded, and reads of `fail` return an error.
    #[derive(Debug)]
    struct SlowFactory {
        delay: Duration,
        fail: Option<&'static str>,
        alive: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    struct SlowReader {
        inner: Box<dyn AsyncFileReader + Send>,
        delay: Duration,
        fail: bool,
        alive: Arc<AtomicUsize>,
    }

    impl Drop for SlowReader {
        fn drop(&mut self) {
            self.alive.fetch_sub(1, AtomicOrdering::SeqCst);
        }
    }

    impl SlowReader {
        fn gate(&self) -> impl Future<Output = parquet::errors::Result<()>> + Send + 'static {
            let (delay, fail) = (self.delay, self.fail);
            async move {
                tokio::time::sleep(delay).await;
                if fail {
                    Err(parquet::errors::ParquetError::General(
                        "injected unit failure".into(),
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    impl AsyncFileReader for SlowReader {
        fn get_bytes(
            &mut self,
            range: Range<u64>,
        ) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
            let gate = self.gate();
            Box::pin(async move {
                gate.await?;
                self.inner.get_bytes(range).await
            })
        }
        fn get_byte_ranges(
            &mut self,
            ranges: Vec<Range<u64>>,
        ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
            let gate = self.gate();
            Box::pin(async move {
                gate.await?;
                self.inner.get_byte_ranges(ranges).await
            })
        }
        fn get_metadata<'a>(
            &'a mut self,
            options: Option<&'a ArrowReaderOptions>,
        ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
            let gate = self.gate();
            Box::pin(async move {
                gate.await?;
                self.inner.get_metadata(options).await
            })
        }
    }

    impl ParquetFileReaderFactory for SlowFactory {
        fn create_reader(
            &self,
            partition: usize,
            file: PartitionedFile,
            hint: Option<usize>,
            metrics: &ExecutionPlanMetricsSet,
        ) -> Result<Box<dyn AsyncFileReader + Send>> {
            let fail = self.fail.is_some() && file.object_meta.location.filename() == self.fail;
            let inner = DefaultParquetFileReaderFactory::new(Arc::new(LocalFileSystem::new()))
                .create_reader(partition, file, hint, metrics)?;
            let now = self.alive.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.peak.fetch_max(now, AtomicOrdering::SeqCst);
            Ok(Box::new(SlowReader {
                inner,
                delay: self.delay,
                fail,
                alive: Arc::clone(&self.alive),
            }))
        }
    }

    fn slow_scan(files: &[TestFile], factory: Arc<SlowFactory>) -> Arc<dyn ExecutionPlan> {
        let source = ParquetSource::new(schema())
            .with_pushdown_filters(true)
            .with_predicate(Arc::new(BinaryExpr::new(
                Arc::new(Column::new("level", 2)),
                Operator::Eq,
                lit("hit"),
            )))
            .with_parquet_file_reader_factory(factory);
        let group = files
            .iter()
            .map(|file| {
                PartitionedFile::new(file.path.clone(), file.size)
                    .with_statistics(Arc::new(file.stats.clone()))
            })
            .collect::<Vec<_>>();
        let config =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::new(source))
                .with_file_groups(vec![FileGroup::new(group)])
                .with_statistics(merged_stats(files))
                .build();
        DataSourceExec::from_data_source(config)
    }

    /// Executor-level reproduction of the serialized tail: 99 of LIMIT 100 in
    /// the newest of 40 files, nothing older. `b8f7374b` reaches the
    /// 16-partition budget after two completions; the branch stays at two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn burst_then_empty_tail_keeps_the_budget_busy() {
        let dir = TempDir::new().unwrap();
        let mut hits = vec![0; 40];
        hits[0] = 99;
        let files = density_files(&dir, 11, &[200; 40], &hits);
        let alive = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let factory = Arc::new(SlowFactory {
            delay: Duration::from_millis(15),
            fail: None,
            alive: Arc::clone(&alive),
            peak: Arc::clone(&peak),
        });
        let exec: Arc<dyn ExecutionPlan> = Arc::new(
            ProgressiveTopKExec::try_new(
                ts_order(true, false),
                100,
                schema(),
                vec![slow_scan(&files, factory)],
                None,
                16,
            )
            .unwrap(),
        );
        let ctx = SessionContext::new_with_config(session_config(16));
        let started = std::time::Instant::now();
        let out = collect(exec, ctx.task_ctx()).await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(out.iter().map(RecordBatch::num_rows).sum::<usize>(), 99);
        wait_for(&alive, 0).await;
        let peak = peak.load(AtomicOrdering::SeqCst);
        eprintln!("burst_then_empty_tail: peak readers {peak}, elapsed {elapsed:?}");
        assert!(
            peak >= 8,
            "40 files that must all be read ran at most {peak} at once with a 16 budget ({elapsed:?})"
        );
    }

    /// One unit failing while others run: the query fails with that error
    /// and every other launched reader is dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failing_unit_mid_wave_fails_the_query_and_cancels_the_rest() {
        for (hits0, fail) in [(0, "f3.parquet"), (3, "f5.parquet"), (40, "f1.parquet")] {
            let dir = TempDir::new().unwrap();
            let mut hits = vec![1; 24];
            hits[0] = hits0;
            let files = density_files(&dir, 13, &[120; 24], &hits);
            let alive = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let factory = Arc::new(SlowFactory {
                delay: Duration::from_millis(20),
                fail: Some(fail),
                alive: Arc::clone(&alive),
                peak: Arc::clone(&peak),
            });
            let exec: Arc<dyn ExecutionPlan> = Arc::new(
                ProgressiveTopKExec::try_new(
                    ts_order(true, false),
                    100,
                    schema(),
                    vec![slow_scan(&files, factory)],
                    None,
                    8,
                )
                .unwrap(),
            );
            let ctx = SessionContext::new_with_config(session_config(8));
            let err = collect(exec, ctx.task_ctx()).await.unwrap_err();
            assert!(
                err.to_string().contains("injected unit failure"),
                "{hits0}/{fail}: {err}"
            );
            wait_for(&alive, 0).await;
        }
    }

    // ---- Production-like differential: ListingTable, wide rows, late
    // materialization, overlap, empty files, NULL keys, OFFSET, multi-key ----

    fn wide_schema() -> SchemaRef {
        let mut fields = vec![
            Field::new("ts", DataType::Timestamp(TimeUnit::Millisecond, None), true),
            Field::new("id", DataType::Int64, false),
            Field::new("message", DataType::Utf8, true),
            Field::new("level", DataType::Utf8, true),
            Field::new("host", DataType::Utf8, true),
        ];
        fields.extend((0..5).map(|i| Field::new(format!("v{i}"), DataType::Int64, true)));
        Arc::new(Schema::new(fields))
    }

    /// `per_file[i]` = (rows, matches, overlap, null_every); file `i` spans one
    /// SPAN newest-first, or the whole table range when `overlap`.
    fn wide_files(dir: &TempDir, seed: u64, per_file: &[(usize, usize, bool, Option<usize>)]) {
        let mut rng = Rng(seed);
        let mut id = 0_i64;
        let total = per_file.len() as i64;
        for (i, &(n, matches, overlap, null_every)) in per_file.iter().enumerate() {
            let i = i as i64;
            let (lo, hi) = if overlap {
                (BASE - total * SPAN, BASE)
            } else {
                (BASE - (i + 1) * SPAN, BASE - i * SPAN)
            };
            let mut ts = Vec::with_capacity(n);
            let mut ids = Vec::with_capacity(n);
            let mut msg = Vec::with_capacity(n);
            let mut level = Vec::with_capacity(n);
            let mut host = Vec::with_capacity(n);
            for j in 0..n {
                let r = rng.next();
                let t = lo + ((r % ((hi - lo) as u64)) as i64 / 7) * 7;
                ts.push(null_every.is_none_or(|k| j % k != 0).then_some(t));
                ids.push(id);
                id += 1;
                let hit = j < matches;
                msg.push(match (hit, r % 13) {
                    (_, 0) => None,
                    (true, _) => Some(format!("req {r} needle-Ünïcödé ok")),
                    (false, _) => Some(format!("req {r} haystack ok")),
                });
                level.push(["info", "warn", "error"][(r % 3) as usize]);
                host.push(format!("h{}", r % 5));
            }
            let mut columns: Vec<ArrayRef> = vec![
                Arc::new(TimestampMillisecondArray::from(ts)),
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(msg)),
                Arc::new(StringArray::from(level)),
                Arc::new(StringArray::from(host)),
            ];
            columns.extend((0..5).map(|k| {
                Arc::new(Int64Array::from_iter((0..n).map(|j| {
                    ((j as i64) * (k + 3) % 97 != 0).then_some(j as i64 * k)
                }))) as ArrayRef
            }));
            let path = dir.path().join(format!("f{i:04}.parquet"));
            let mut writer =
                ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), wide_schema(), None)
                    .unwrap();
            if n > 0 {
                writer
                    .write(&RecordBatch::try_new(wide_schema(), columns).unwrap())
                    .unwrap();
            }
            writer.close().unwrap();
        }
    }

    async fn listing_ctx(dir: &TempDir, progressive: bool, partitions: usize) -> SessionContext {
        let mut builder = SessionStateBuilder::new()
            .with_default_features()
            .with_config(session_config(partitions));
        if progressive {
            builder = builder.with_physical_optimizer_rule(Arc::new(ProgressiveTopKRule));
        }
        let ctx = SessionContext::new_with_state(builder.build());
        ctx.register_parquet(
            "w",
            dir.path().to_str().unwrap(),
            datafusion::prelude::ParquetReadOptions::default().schema(&wide_schema()),
        )
        .await
        .unwrap();
        ctx
    }

    fn wide_queries() -> Vec<String> {
        let mut out = Vec::new();
        for order in ORDERS {
            let rev = &order[3..];
            for (limit, offset) in [
                (1, 0),
                (7, 0),
                (50, 3),
                (100, 0),
                (101, 0),
                (400, 17),
                (1000, 0),
            ] {
                out.push(format!(
                    "SELECT * FROM w WHERE message LIKE '%needle%' ORDER BY {order}, id LIMIT {limit} OFFSET {offset}"
                ));
            }
            out.push(format!(
                "SELECT * FROM w WHERE CAST(message AS VARCHAR) ILIKE '%NEEDLE-ünï%' ESCAPE '\\' \
                 ORDER BY {order}, level DESC NULLS FIRST, host {rev}, id LIMIT 60"
            ));
            out.push(format!(
                "SELECT ts FROM w WHERE message LIKE '%needle%' ORDER BY {order} LIMIT 90"
            ));
            out.push(format!(
                "SELECT * FROM w WHERE message LIKE '%absent%' ORDER BY {order}, id LIMIT 20"
            ));
            out.push(format!("SELECT * FROM w ORDER BY {order}, id LIMIT 0"));
            out.push(format!(
                "SELECT * FROM w WHERE message IS NULL ORDER BY {order}, id LIMIT 30 OFFSET 1"
            ));
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn listing_tables_with_skew_overlap_and_empty_files_match_datafusion() {
        type Layout4 = (usize, usize, bool, Option<usize>);
        let burst: Vec<Layout4> = (0..30)
            .map(|i| match i {
                0 => (300, 95, false, None),
                1 => (0, 0, false, None),
                i if i % 7 == 0 => (80, 1, false, Some(9)),
                _ => (80, 0, false, None),
            })
            .collect();
        let uniform: Vec<Layout4> = (0..24).map(|_| (60, 9, false, None)).collect();
        let overlapping: Vec<Layout4> = (0..16)
            .map(|i| (70, (i % 4) * 5, i % 3 == 0, (i % 5 == 0).then_some(4)))
            .collect();
        let mut rewritten = 0;
        let mut checked = 0;
        for (name, layout) in [
            ("burst", burst),
            ("uniform", uniform),
            ("overlap", overlapping),
        ] {
            let dir = TempDir::new().unwrap();
            wide_files(&dir, 0xfeed + layout.len() as u64, &layout);
            for partitions in [1, 3, 16] {
                let stock = listing_ctx(&dir, false, partitions).await;
                let progressive = listing_ctx(&dir, true, partitions).await;
                for sql in wide_queries() {
                    let expected = run(&stock, &sql).await;
                    let plan = physical_plan(&progressive, &sql).await;
                    let actual = run(&progressive, &sql).await;
                    assert_eq!(expected, actual, "{name} p={partitions}: {sql}\n{plan}");
                    checked += 1;
                    rewritten += usize::from(plan.contains("ProgressiveTopKExec"));
                }
            }
        }
        assert!(
            rewritten * 2 > checked,
            "only {rewritten} of {checked} rewritten"
        );
    }

    /// Several queries at once on one context, each with its own launch
    /// policy state, return what stock returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_queries_match_datafusion() {
        let dir = TempDir::new().unwrap();
        let layout: Vec<(usize, usize, bool, Option<usize>)> = (0..40)
            .map(|i| {
                (
                    60,
                    if i == 0 {
                        50
                    } else {
                        usize::from(i % 3 == 0) * 4
                    },
                    false,
                    None,
                )
            })
            .collect();
        wide_files(&dir, 99, &layout);
        let stock = listing_ctx(&dir, false, 8).await;
        let progressive = listing_ctx(&dir, true, 8).await;
        let queries = [
            "SELECT * FROM w WHERE message LIKE '%needle%' ORDER BY ts DESC, id LIMIT 100",
            "SELECT * FROM w WHERE message LIKE '%needle%' ORDER BY ts ASC, id LIMIT 30",
            "SELECT * FROM w WHERE message LIKE '%absent%' ORDER BY ts DESC, id LIMIT 10",
            "SELECT * FROM w ORDER BY ts DESC NULLS FIRST, id LIMIT 500",
        ];
        let mut expected = Vec::new();
        for sql in queries {
            expected.push(run(&stock, sql).await);
        }
        let runs = (0..16).map(|i| {
            let ctx = progressive.clone();
            let sql = queries[i % queries.len()];
            async move { (i % queries.len(), run(&ctx, sql).await) }
        });
        for (i, actual) in futures::future::join_all(runs).await {
            assert_eq!(expected[i], actual, "{}", queries[i]);
        }
    }
}

/// The late-materialisation path (wide schema, LIMIT <= 100, local files)
/// under the adaptive width: a burst in the newest file, then a sparse and
/// empty tail, so the width moves from the rate estimate to the full budget
/// mid-scan. Results equal stock, and the payload pass reads only winners
/// (the tester's ListingTable files are below the late path's 64 KiB floor).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_materialization_under_a_burst_then_sparse_tail_matches_stock() {
    let mut fields = vec![
        Field::new("ts", DataType::Timestamp(TimeUnit::Millisecond, None), true),
        Field::new("id", DataType::Int64, false),
        Field::new("level", DataType::Utf8, false),
    ];
    fields.extend((0..7).map(|i| Field::new(format!("p{i}"), DataType::Utf8, false)));
    let wide = Arc::new(Schema::new(fields));
    let dir = TempDir::new().unwrap();
    let recorder = Arc::new(SelectionRecorder::default());
    let mut next_id = 0_i64;
    let mut inputs: Vec<Arc<dyn ExecutionPlan>> = Vec::new();
    for (i, hits) in (0..30_usize)
        .map(|i| match i {
            0 => 95,
            i if i % 5 == 0 => 1,
            _ => 0,
        })
        .enumerate()
    {
        // Over 64 KiB per file, so the payload pass applies.
        let n = 1000;
        let (lo, hi) = (BASE - (i as i64 + 1) * SPAN, BASE - i as i64 * SPAN);
        let times = (0..n)
            .map(|j| lo + (hi - lo - 1) * j as i64 / (n as i64 - 1))
            .collect::<Vec<_>>();
        let ids = (0..n)
            .map(|_| {
                next_id += 1;
                next_id
            })
            .collect::<Vec<_>>();
        // Hits are spread through the file; markers keep the level statistics
        // from skipping any file.
        let level = (0..n)
            .map(|j| match j {
                0 => "aaa",
                j if j == n - 1 => "zzz",
                j if hits > 0 && j % (n / (hits + 1)) == 1 && j / (n / (hits + 1)) < hits => "hit",
                _ => "miss",
            })
            .collect::<Vec<_>>();
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(TimestampMillisecondArray::from(times.clone())),
            Arc::new(Int64Array::from(ids.clone())),
            Arc::new(StringArray::from(level)),
        ];
        columns.extend((0..7).map(|k| {
            Arc::new(StringArray::from_iter_values(
                ids.iter().map(|id| format!("payload {k} of row {id}")),
            )) as ArrayRef
        }));
        let path = dir.path().join(format!("w{i:03}.parquet"));
        let mut writer = ArrowWriter::try_new(
            std::fs::File::create(&path).unwrap(),
            Arc::clone(&wide),
            None,
        )
        .unwrap();
        writer
            .write(&RecordBatch::try_new(Arc::clone(&wide), columns).unwrap())
            .unwrap();
        writer.close().unwrap();
        let mut stats = Statistics::new_unknown(&wide);
        let key = &mut stats.column_statistics[0];
        key.min_value = Precision::Exact(ts(times[0]));
        key.max_value = Precision::Exact(ts(times[n - 1]));
        key.null_count = Precision::Exact(0);
        let file = PartitionedFile::new(path.to_str().unwrap(), path.metadata().unwrap().len())
            .with_statistics(Arc::new(stats));
        let source = ParquetSource::new(Arc::clone(&wide))
            .with_pushdown_filters(true)
            .with_predicate(Arc::new(BinaryExpr::new(
                Arc::new(Column::new("level", 2)),
                Operator::Eq,
                lit("hit"),
            )))
            .with_parquet_file_reader_factory(Arc::clone(&recorder) as _);
        let config =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::new(source))
                .with_file(file)
                .with_projection_indices(Some((0..10).collect()))
                .unwrap()
                .build();
        inputs.push(DataSourceExec::from_data_source(config));
    }
    let order = |descending: bool| {
        let opts = SortOptions {
            descending,
            nulls_first: false,
        };
        LexOrdering::new(vec![
            PhysicalSortExpr::new(Arc::new(Column::new("ts", 0)), opts),
            PhysicalSortExpr::new(Arc::new(Column::new("id", 1)), opts),
        ])
        .unwrap()
    };
    let ctx = SessionContext::new_with_config(session_config(16)).task_ctx();
    for (descending, fetch) in [(true, 100), (true, 96), (true, 20), (false, 100)] {
        let fresh = || {
            inputs
                .iter()
                .map(|p| Arc::clone(p).reset_state().unwrap())
                .collect::<Vec<_>>()
        };
        let stock = stock_topk(fresh(), order(descending), fetch);
        let progressive = rewrite_topk(&stock_topk(fresh(), order(descending), fetch), 16)
            .unwrap()
            .expect("rewritten");
        let expected = collect(stock, Arc::clone(&ctx)).await.unwrap();
        recorder.rows.lock().unwrap().clear();
        let actual = collect(progressive, Arc::clone(&ctx)).await.unwrap();
        let expected = concat_batches(&wide, &expected).unwrap();
        let actual = concat_batches(&wide, &actual).unwrap();
        assert_eq!(actual, expected, "desc={descending} fetch={fetch}");
        // 100 matching rows in all: the payload pass ran and read exactly
        // the global winners.
        let selected: usize = recorder.rows.lock().unwrap().drain(..).sum();
        assert_eq!(selected, fetch.min(100), "desc={descending} fetch={fetch}");
        assert_eq!(ctx.memory_pool().reserved(), 0);
    }
}
