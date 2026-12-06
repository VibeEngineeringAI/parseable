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
