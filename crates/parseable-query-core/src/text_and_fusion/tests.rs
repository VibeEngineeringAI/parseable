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

use super::*;

use std::sync::LazyLock;

use datafusion::arrow::array::{
    DictionaryArray, Int32Array, LargeStringArray, StringArray, StringViewArray,
    TimestampMillisecondArray,
};
use datafusion::arrow::compute::kernels::boolean::and_kleene;
use datafusion::arrow::datatypes::{Int32Type, Schema, TimeUnit};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::display::array_value_to_string;
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::parquet::file::properties::WriterProperties;
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use proptest::prelude::*;
use tempfile::TempDir;

use crate::filter_optimizer::CompiledILikeRule;
use crate::regex_optimizer::CompiledRegexRule;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// No fork rules at all: the reference.
    Stock,
    /// The LIKE and regex rules, but no fusion.
    Compiled,
    /// All three rules, as the server registers them.
    Fused,
}

fn make_session(mode: Mode, batch_size: usize) -> SessionContext {
    let mut config = SessionConfig::default()
        .with_batch_size(batch_size)
        .with_target_partitions(2);
    config.options_mut().execution.parquet.pushdown_filters = true;
    config.options_mut().execution.parquet.reorder_filters = true;
    config
        .options_mut()
        .execution
        .parquet
        .schema_force_view_types = true;
    let mut builder = SessionStateBuilder::new()
        .with_default_features()
        .with_config(config);
    if mode != Mode::Stock {
        builder = builder
            .with_optimizer_rule(Arc::new(CompiledILikeRule))
            .with_optimizer_rule(Arc::new(CompiledRegexRule));
    }
    if mode == Mode::Fused {
        builder = builder.with_optimizer_rule(Arc::new(FusedTextAndRule));
    }
    SessionContext::new_with_state(builder.build())
}

const KELVIN: &str = "\u{212A}";
const LONG_S: &str = "\u{017F}";

/// Words rows are built from: case variants, the two non-ASCII code points
/// that fold onto ASCII letters, other non-ASCII, LIKE metacharacters.
const ROW_WORDS: &[&str] = &[
    "error",
    "Error",
    "ERROR",
    "err",
    "disk",
    "DISK",
    "di\u{017F}k",
    "\u{212A}elvin",
    "kelvin",
    "KELVIN",
    "id=42",
    "node=prod-a",
    "deadline exceeded",
    "connection reset",
    "timeout after 1234ms",
    "\u{0130}stanbul",
    "istanbul",
    "stra\u{00DF}e",
    "caf\u{00E9}",
    "CAF\u{00C9}",
    "\u{1F680}",
    "a_b",
    "100%",
    "back\\slash",
    "x",
    "S",
    "s",
    "k",
    "K",
    "\u{65E5}\u{672C}",
];

/// Deterministic xorshift, so the corpus is the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn corpus(seed: u64, rows: usize) -> Vec<Option<String>> {
    let mut rng = Rng(seed | 1);
    (0..rows)
        .map(|_| match rng.below(20) {
            0 | 1 => None,
            2 => Some(String::new()),
            _ => {
                let words = rng.below(6) + 1;
                let mut row = String::new();
                for i in 0..words {
                    if i > 0 {
                        row.push(if rng.below(4) == 0 { '\n' } else { ' ' });
                    }
                    row.push_str(ROW_WORDS[rng.below(ROW_WORDS.len())]);
                }
                if rng.below(8) == 0 {
                    // Long rows exercise the out-of-line view and SIMD paths.
                    row = format!("{}{row}{}", "p".repeat(40), "q".repeat(33));
                }
                Some(row)
            }
        })
        .collect()
}

fn plain_array(dt: &DataType, values: &[Option<String>]) -> ArrayRef {
    let refs: Vec<Option<&str>> = values.iter().map(|v| v.as_deref()).collect();
    match dt {
        DataType::Utf8 => Arc::new(StringArray::from(refs)),
        DataType::LargeUtf8 => Arc::new(LargeStringArray::from(refs)),
        DataType::Utf8View => Arc::new(StringViewArray::from(refs)),
        other => panic!("not a plain string type: {other:?}"),
    }
}

/// Dictionaries get both NULL keys and keys pointing at a NULL value.
fn array_of(dt: &DataType, values: &[Option<String>]) -> ArrayRef {
    match dt {
        DataType::Dictionary(_, value_type) => {
            let mut dict_values: Vec<Option<String>> = vec![None];
            let mut keys: Vec<Option<i32>> = Vec::with_capacity(values.len());
            for (i, value) in values.iter().enumerate() {
                match value {
                    None if i % 2 == 0 => keys.push(None),
                    None => keys.push(Some(0)),
                    Some(s) => {
                        let index = dict_values
                            .iter()
                            .position(|v| v.as_deref() == Some(s.as_str()))
                            .unwrap_or_else(|| {
                                dict_values.push(Some(s.clone()));
                                dict_values.len() - 1
                            });
                        keys.push(Some(index as i32));
                    }
                }
            }
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    Int32Array::from(keys),
                    plain_array(value_type, &dict_values),
                )
                .unwrap(),
            )
        }
        plain => plain_array(plain, values),
    }
}

/// (table name, type of `s` and `o`)
fn table_types() -> Vec<(&'static str, DataType)> {
    vec![
        ("t_utf8", DataType::Utf8),
        ("t_large", DataType::LargeUtf8),
        ("t_view", DataType::Utf8View),
        (
            "t_dict",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        ),
        (
            "t_dict_view",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
        ),
    ]
}

const ROWS: usize = 600;
const TS_BASE_MS: i64 = 1_700_000_000_000;

fn batches_for(dt: &DataType, chunk: usize) -> (Arc<Schema>, Vec<RecordBatch>) {
    let s = corpus(0x5eed_1234, ROWS);
    let o = corpus(0xfeed_beef, ROWS);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        ),
        Field::new("s", dt.clone(), true),
        Field::new("o", dt.clone(), true),
    ]));
    let mut batches = Vec::new();
    for start in (0..ROWS).step_by(chunk) {
        let end = (start + chunk).min(ROWS);
        let ids = Int32Array::from_iter_values(start as i32..end as i32);
        let ts = TimestampMillisecondArray::from_iter_values(
            (start..end).map(|i| TS_BASE_MS + 1_000 * i as i64),
        );
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(ids),
                    Arc::new(ts),
                    array_of(dt, &s[start..end]),
                    array_of(dt, &o[start..end]),
                ],
            )
            .unwrap(),
        );
    }
    (schema, batches)
}

/// Registers the in-memory tables plus `t_pq`, a Parquet file of the Utf8
/// table with small row groups and pages (read back as `Utf8View`).
async fn register_all(ctx: &SessionContext, dir: &TempDir) {
    for (name, dt) in table_types() {
        let (schema, batches) = batches_for(&dt, 97);
        ctx.register_table(
            name,
            Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
        )
        .unwrap();
    }
    let path = dir.path().join("t.parquet");
    if !path.exists() {
        let (schema, batches) = batches_for(&DataType::Utf8, 100);
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(150))
            .set_data_page_row_count_limit(50)
            .build();
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, Some(props)).unwrap();
        for batch in &batches {
            writer.write(batch).unwrap();
        }
        writer.close().unwrap();
    }
    ctx.register_parquet(
        "t_pq",
        path.to_str().unwrap(),
        ParquetReadOptions::default(),
    )
    .await
    .unwrap();
}

fn all_tables() -> Vec<&'static str> {
    let mut names: Vec<&str> = table_types().into_iter().map(|(name, _)| name).collect();
    names.push("t_pq");
    names
}

/// Sorted rendered rows (every column), headed by the output schema, or the
/// error text.
async fn run_sql(ctx: &SessionContext, sql: &str) -> std::result::Result<Vec<String>, String> {
    let df = ctx.sql(sql).await.map_err(|e| e.to_string())?;
    let schema = format!("{:?}", df.schema().as_arrow());
    let batches = df.collect().await.map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for batch in &batches {
        for row in 0..batch.num_rows() {
            let mut rendered = String::new();
            for column in batch.columns() {
                if column.is_null(row) {
                    rendered.push_str("NULL");
                } else {
                    rendered.push_str(&array_value_to_string(column, row).unwrap());
                }
                rendered.push('|');
            }
            rows.push(rendered);
        }
    }
    rows.sort();
    rows.insert(0, schema);
    Ok(rows)
}

async fn explain(ctx: &SessionContext, sql: &str) -> String {
    let batches = ctx
        .sql(&format!("EXPLAIN {sql}"))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    pretty_format_batches(&batches).unwrap().to_string()
}

async fn optimized_plan(ctx: &SessionContext, sql: &str) -> LogicalPlan {
    ctx.sql(sql).await.unwrap().into_optimized_plan().unwrap()
}

/// Every fused call in the plan.
fn fused_calls(plan: &LogicalPlan) -> Vec<Arc<ScalarUDF>> {
    let mut found = Vec::new();
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Expr::ScalarFunction(function) = e
                    && function
                        .func
                        .inner()
                        .downcast_ref::<FusedTextAndUdf>()
                        .is_some()
                {
                    found.push(Arc::clone(&function.func));
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })
    .unwrap();
    found
}

struct Fixture {
    runtime: tokio::runtime::Runtime,
    stock: SessionContext,
    fused: SessionContext,
    _dir: TempDir,
}

/// Shared by the property test so each case only plans and runs queries.
static FIXTURE: LazyLock<Fixture> = LazyLock::new(|| {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let fused = make_session(Mode::Fused, 64);
    runtime.block_on(async {
        register_all(&stock, &dir).await;
        register_all(&fused, &dir).await;
    });
    Fixture {
        runtime,
        stock,
        fused,
        _dir: dir,
    }
});

/// Words searched for. LIKE escapes (`\_`, `\%`) are intentional.
const SEARCH_WORDS: &[&str] = &[
    "err", "ERROR", "error", "disk", "k", "s", "kelvin", "id=", "node=", "deadline", "e",
    "\u{00E9}", "\u{00DF}", "\u{0130}", "i", KELVIN, LONG_S, "a\\_b", "100\\%", "x", "q", "",
];

const SEARCH_REGEXES: &[&str] = &[
    "e.r",
    "[0-9]{2}",
    "^E",
    "k$",
    "(?i)disk",
    "d[i\u{017F}]sk",
    "deadline|reset",
    "\\bid=",
    "\u{00DF}",
    KELVIN,
    "",
    "x+",
];

/// One conjunct on column `col`. `kind` picks the operator shape.
fn conjunct(col: &str, kind: usize, word: usize, word2: usize) -> String {
    let w = SEARCH_WORDS[word % SEARCH_WORDS.len()];
    let w2 = SEARCH_WORDS[word2 % SEARCH_WORDS.len()];
    let re = SEARCH_REGEXES[word % SEARCH_REGEXES.len()];
    match kind % 17 {
        0 => format!("{col} ILIKE '%{w}%'"),
        1 => format!("{col} NOT ILIKE '%{w}%'"),
        2 => format!("{col} LIKE '%{w}%'"),
        3 => format!("{col} NOT LIKE '%{w}%'"),
        4 => format!("{col} LIKE '%{w}'"),
        5 => format!("{col} ILIKE '{w}%'"),
        6 => format!("{col} ILIKE '%{w}_%'"),
        7 => format!("{col} ~ '{re}'"),
        8 => format!("{col} ~* '{re}'"),
        9 => format!("{col} !~ '{re}'"),
        10 => format!("{col} !~* '{re}'"),
        11 => format!("{col} ILIKE '%{w}%{w2}%'"),
        12 => format!("{col} LIKE '%{w}%{w2}%'"),
        13 => format!("{col} ILIKE '%{w}' ESCAPE '\\'"),
        14 => format!("{col} NOT LIKE '%{w}' ESCAPE '\\'"),
        15 => format!("{col} ILIKE '{w}'"),
        _ => format!("CAST({col} AS VARCHAR) ILIKE '%{w}%'"),
    }
}

/// The query shapes a conjunction is checked in: filter, aggregate, and
/// projections where NULL and FALSE must stay apart.
fn query(shape: usize, table: &str, predicate: &str) -> String {
    match shape % 6 {
        0 => format!("SELECT id FROM {table} WHERE {predicate}"),
        1 => format!("SELECT count(*) FROM {table} WHERE {predicate}"),
        2 => format!("SELECT id, ({predicate}) AS v FROM {table}"),
        3 => format!("SELECT id FROM {table} WHERE ({predicate}) IS NULL"),
        4 => format!("SELECT id, NOT ({predicate}) FROM {table}"),
        _ => format!(
            "SELECT count(*) FILTER (WHERE {predicate}) AS hits, count(*) AS total FROM {table} \
             WHERE ts >= TIMESTAMP '2023-11-14 22:15:00'"
        ),
    }
}

async fn assert_same(stock: &SessionContext, fused: &SessionContext, sql: &str) {
    let expected = run_sql(stock, sql).await;
    let actual = run_sql(fused, sql).await;
    assert_eq!(
        expected, actual,
        "fused result differs from stock for: {sql}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_matches_stock_on_hand_picked_conjunctions() {
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let compiled = make_session(Mode::Compiled, 64);
    let fused = make_session(Mode::Fused, 64);
    for ctx in [&stock, &compiled, &fused] {
        register_all(ctx, &dir).await;
    }

    let predicates = [
        // 2 legs, mixed case sensitivity, both orders.
        "s ILIKE '%error%' AND s LIKE '%disk%'",
        "s LIKE '%disk%' AND s ILIKE '%error%'",
        // NOT variants and the K / long-s fold partners.
        "s ILIKE '%k%' AND s NOT ILIKE '%s%'",
        "s NOT LIKE '%e%' AND s NOT ILIKE '%x%'",
        "s ILIKE '%kelvin%' AND s ILIKE '%disk%'",
        // 3 to 5 legs mixing LIKE, ILIKE and regex.
        "s ILIKE '%e%' AND s ~ '[0-9]{2}' AND s NOT LIKE '%x%'",
        "s ~* 'ERR' AND s ILIKE '%r%' AND s !~ '^x' AND s LIKE '%r'",
        "s ILIKE 'e%' AND s ILIKE '%r%' AND s ILIKE '%o%' AND s ILIKE '%e_r%' AND s NOT ILIKE '%\u{0130}%'",
        // Escapes.
        "s LIKE '%a\\_b%' AND s ILIKE '%100\\%%'",
        "s ILIKE '%a!_b%' ESCAPE '!' AND s ILIKE '%A%'",
        // Match-all and match-nothing legs.
        "s LIKE '%' AND s ILIKE '%e%'",
        "s NOT LIKE '%' AND s ILIKE '%e%'",
        "s ~ '' AND s !~* ''",
        // Other conjuncts in between: the time range and another column.
        "ts >= TIMESTAMP '2023-11-14 22:15:00' AND s ILIKE '%e%' AND o ILIKE '%e%' AND s NOT ILIKE '%k%'",
        "s ILIKE '%e%' AND o IS NOT NULL AND s ~ 'r'",
        // Same column in both an OR branch and the AND chain.
        "(s ILIKE '%a%' AND s ILIKE '%b%') OR (s ILIKE '%e%' AND s NOT ILIKE '%k%')",
        "s ILIKE '%e%' AND (s ILIKE '%r%' OR s ILIKE '%k%') AND s NOT LIKE '%x%'",
        // Through the UI's cast.
        "CAST(s AS VARCHAR) ILIKE '%e%' AND CAST(s AS VARCHAR) ILIKE '%r%'",
        // A computed input: DataFusion's common-subexpression elimination
        // turns it into a column first, in stock plans too.
        "concat(s, o) ILIKE '%e%' AND concat(s, o) ILIKE '%r%'",
    ];
    for table in all_tables() {
        for predicate in predicates {
            for shape in 0..6 {
                let sql = query(shape, table, predicate);
                // Stock DataFusion rejects `ESCAPE '!'`, the LIKE rule supports it.
                if !predicate.contains("ESCAPE '!'") {
                    assert_same(&stock, &fused, &sql).await;
                }
                assert_same(&compiled, &fused, &sql).await;
            }
        }
    }

    // The suite must actually exercise fused plans.
    for (table, predicate) in [
        ("t_utf8", predicates[0]),
        ("t_dict", predicates[5]),
        ("t_view", predicates[7]),
        ("t_pq", predicates[13]),
        ("t_large", predicates[17]),
    ] {
        let sql = query(0, table, predicate);
        let plan = optimized_plan(&fused, &sql).await;
        assert!(
            !fused_calls(&plan).is_empty(),
            "expected a fused call for {sql}:\n{plan}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fused_matches_stock_on_generated_conjunctions() {
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let fused = make_session(Mode::Fused, 64);
    register_all(&stock, &dir).await;
    register_all(&fused, &dir).await;

    let tables = all_tables();
    let mut rng = Rng(0xA11_C0DE);
    let mut fused_plans = 0;
    for case in 0..160 {
        let legs = 2 + rng.below(4);
        let predicate = (0..legs)
            .map(|_| conjunct("s", rng.below(17), rng.below(64), rng.below(64)))
            .collect::<Vec<_>>()
            .join(" AND ");
        let table = tables[case % tables.len()];
        let sql = query(rng.below(6), table, &predicate);
        assert_same(&stock, &fused, &sql).await;
        if case % 8 == 0 {
            fused_plans +=
                usize::from(!fused_calls(&optimized_plan(&fused, &sql).await).is_empty());
        }
    }
    assert!(
        fused_plans > 5,
        "too few generated cases fused: {fused_plans}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn fused_agrees_with_stock(
        legs in proptest::collection::vec((0usize..17, 0usize..64, 0usize..64), 2..=5),
        table in 0usize..6,
        shape in 0usize..6,
    ) {
        let predicate = legs
            .iter()
            .map(|&(kind, word, word2)| conjunct("s", kind, word, word2))
            .collect::<Vec<_>>()
            .join(" AND ");
        let sql = query(shape, all_tables()[table], &predicate);
        let fixture = &*FIXTURE;
        let (expected, actual) = fixture.runtime.block_on(async {
            (run_sql(&fixture.stock, &sql).await, run_sql(&fixture.fused, &sql).await)
        });
        prop_assert_eq!(expected, actual, "{}", sql);
    }
}

#[tokio::test]
async fn shapes_that_must_not_fuse_are_left_alone() {
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let compiled = make_session(Mode::Compiled, 64);
    let fused = make_session(Mode::Fused, 64);
    for ctx in [&stock, &compiled, &fused] {
        register_all(ctx, &dir).await;
    }

    let untouched = [
        // A single leg.
        "s ILIKE '%e%'",
        // Different columns.
        "s ILIKE '%e%' AND o ILIKE '%r%'",
        // OR, not AND.
        "s ILIKE '%e%' OR s ILIKE '%r%'",
        "s ILIKE '%e%' OR s NOT ILIKE '%r%' OR s ~ 'x'",
        // Constant-prefix LIKE stays stock for row-group pruning.
        "s LIKE 'err%' AND s LIKE 'e%'",
        "s LIKE 'err%' AND s ILIKE '%e%'",
        "s LIKE 'error' AND s ILIKE '%e%'",
        // A conjunct that may fail sits between the legs.
        "s ILIKE '%e%' AND CAST(id AS VARCHAR) || 'x' = o AND s ILIKE '%r%'",
        "s ILIKE '%e%' AND s ~ o AND s ILIKE '%r%'",
        "s ILIKE '%e%' AND s LIKE o AND s ILIKE '%r%'",
        // Volatile input.
        "CAST(random() AS VARCHAR) LIKE '%1%' AND CAST(random() AS VARCHAR) LIKE '%2%'",
        // Non-constant pattern.
        "s LIKE o AND s ILIKE '%e%'",
    ];
    for predicate in untouched {
        let sql = format!("SELECT count(*) FROM t_utf8 WHERE {predicate}");
        let plan = optimized_plan(&fused, &sql).await;
        assert!(
            fused_calls(&plan).is_empty(),
            "{predicate} must not fuse:\n{plan}"
        );
        // Same plan as without the fusion rule (random() aside).
        if !predicate.contains("random") {
            let without = optimized_plan(&compiled, &sql).await;
            assert_eq!(
                format!("{without}"),
                format!("{plan}"),
                "plan changed for {predicate}"
            );
            assert_same(&stock, &fused, &sql).await;
        }
    }
}

#[tokio::test]
async fn invalid_regex_errors_exactly_like_stock() {
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let fused = make_session(Mode::Fused, 64);
    register_all(&stock, &dir).await;
    register_all(&fused, &dir).await;

    for predicate in [
        "s ILIKE '%e%' AND s ~ '(' AND s ILIKE '%r%'",
        "s ~ '(' AND s ILIKE '%e%' AND s ILIKE '%r%'",
        "s ILIKE '%e%' AND s ILIKE '%r%' AND s ~ '('",
        "s ILIKE '%zzz-no-row%' AND s ~* '[' AND s NOT ILIKE '%e%'",
        "(s ILIKE '%e%' AND s ILIKE '%r%') AND s ~ '('",
    ] {
        for table in all_tables() {
            let sql = format!("SELECT count(*) FROM {table} WHERE {predicate}");
            let expected = run_sql(&stock, &sql).await;
            let actual = run_sql(&fused, &sql).await;
            assert_eq!(expected, actual, "{sql}");
        }
    }
    // The stock error really is reached.
    let err = run_sql(
        &fused,
        "SELECT count(*) FROM t_utf8 WHERE s ILIKE '%e%' AND s ~ '('",
    )
    .await
    .unwrap_err();
    assert!(err.contains("regex"), "{err}");
}

#[tokio::test]
async fn parquet_scan_gets_one_fused_row_filter_and_keeps_time_pruning() {
    let dir = TempDir::new().unwrap();
    let fused = make_session(Mode::Fused, 64);
    let compiled = make_session(Mode::Compiled, 64);
    register_all(&fused, &dir).await;
    register_all(&compiled, &dir).await;

    let sql = "SELECT count(*) FROM t_pq WHERE ts >= TIMESTAMP '2023-11-14 22:15:00' \
               AND ts < TIMESTAMP '2023-11-14 22:20:00' \
               AND s ILIKE '%e%' AND s NOT LIKE '%x%' AND s ~ 'r.e'";
    let plan = explain(&fused, sql).await;
    let scan = plan
        .lines()
        .find(|line| line.contains("DataSourceExec"))
        .expect("parquet scan");
    assert!(
        scan.contains("predicate=") && scan.matches("fused_text_and(s@").count() == 1,
        "one fused row filter expected:\n{plan}"
    );
    assert!(
        !scan.contains("compiled_"),
        "no separate text row filters:\n{plan}"
    );
    assert!(
        scan.contains("pruning_predicate=") && scan.contains("ts_max") && scan.contains("ts_min"),
        "time-range pruning must survive:\n{plan}"
    );
    let logical = optimized_plan(&fused, sql).await;
    let calls = fused_calls(&logical);
    assert!(!calls.is_empty(), "{logical}");
    for call in &calls {
        assert_eq!(
            call.inner()
                .downcast_ref::<FusedTextAndUdf>()
                .unwrap()
                .leg_names(),
            [
                "compiled_ilike",
                "compiled_not_like",
                "compiled_regex_match"
            ]
        );
    }

    // Without fusion the same scan has three text row filters.
    let unfused = explain(&compiled, sql).await;
    let unfused_scan = unfused
        .lines()
        .find(|line| line.contains("DataSourceExec"))
        .unwrap();
    assert!(
        !unfused_scan.contains("fused_text_and") && unfused_scan.contains("compiled_ilike(s@"),
        "{unfused}"
    );

    // Pruning still skips row groups outside the window: the window covers
    // 300 of 600 one-second rows.
    let window_count = run_sql(
        &fused,
        "SELECT count(*) FROM t_pq WHERE ts >= TIMESTAMP '2023-11-14 22:15:00' \
         AND ts < TIMESTAMP '2023-11-14 22:20:00'",
    )
    .await
    .unwrap();
    assert_eq!(window_count[1], "300|");
}

#[tokio::test]
async fn fused_plan_is_order_independent_and_idempotent() {
    let fused = make_session(Mode::Fused, 64);
    let dir = TempDir::new().unwrap();
    register_all(&fused, &dir).await;

    let a = "s ~ 'x.y'";
    let b = "s NOT ILIKE '%foo%'";
    let c = "s ILIKE '%deadline%'";
    let d = "s ILIKE 'ab%'";
    let mut names = Vec::new();
    for order in [[a, b, c, d], [d, c, b, a], [b, d, a, c]] {
        let sql = format!("SELECT count(*) FROM t_utf8 WHERE {}", order.join(" AND "));
        let plan = optimized_plan(&fused, &sql).await;
        let calls = fused_calls(&plan);
        assert!(!calls.is_empty(), "{plan}");
        let fused_udf = calls[0].inner().downcast_ref::<FusedTextAndUdf>().unwrap();
        // Cheapest and most selective first: anchored, then literal, the
        // negated literal, then the regex.
        assert_eq!(
            fused_udf.leg_names(),
            [
                "compiled_ilike",
                "compiled_ilike",
                "compiled_not_ilike",
                "compiled_regex_match"
            ]
        );
        names.push(
            calls[0]
                .schema_name(&[datafusion::prelude::col("s")])
                .unwrap(),
        );

        // Optimizing the optimized plan again changes nothing.
        let again = fused.state().optimize(&plan).unwrap();
        assert_eq!(format!("{plan}"), format!("{again}"));
    }
    assert!(names.windows(2).all(|w| w[0] == w[1]), "{names:?}");
}

#[test]
fn fused_udf_evaluation_matches_kleene_and_of_its_legs() {
    let fixture = &*FIXTURE;
    let plan = fixture.runtime.block_on(optimized_plan(
        &fixture.fused,
        "SELECT id FROM t_utf8 WHERE s ILIKE '%e%' AND s NOT LIKE '%k%' AND s ~* 'r.'",
    ));
    let udf = Arc::clone(&fused_calls(&plan)[0]);
    let fused = udf.inner().downcast_ref::<FusedTextAndUdf>().unwrap();
    assert_eq!(fused.legs.len(), 3);
    let config = Arc::new(ConfigOptions::default());

    let invoke = |f: &ScalarUDF, arg: ColumnarValue, rows: usize| {
        let arg_field = Arc::new(Field::new("s", arg.data_type(), true));
        f.invoke_with_args(ScalarFunctionArgs {
            args: vec![arg],
            arg_fields: vec![arg_field],
            number_rows: rows,
            return_field: Arc::new(Field::new("out", DataType::Boolean, true)),
            config_options: Arc::clone(&config),
        })
        .unwrap()
    };

    let values = corpus(42, 300);
    for (_, dt) in table_types() {
        let full = array_of(&dt, &values);
        for (offset, len) in [(0, 300), (3, 250), (64, 1), (17, 0), (299, 1)] {
            let array = full.slice(offset, len);
            let actual = invoke(&udf, ColumnarValue::Array(Arc::clone(&array)), len)
                .into_array(len)
                .unwrap();
            let mut expected = BooleanArray::from(vec![Some(true); len]);
            for leg in &fused.legs {
                let out = invoke(leg, ColumnarValue::Array(Arc::clone(&array)), len)
                    .into_array(len)
                    .unwrap();
                expected = and_kleene(&expected, out.as_boolean()).unwrap();
            }
            let actual = actual.as_boolean();
            assert_eq!(
                actual.iter().collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>(),
                "{dt} offset {offset} len {len}"
            );
            // NULL rows carry a false value bit too, for consumers that ignore
            // the validity mask.
            for row in 0..len {
                assert!(!(actual.is_null(row) && actual.values().value(row)));
            }
        }
    }

    // Scalars: NULL in gives NULL out, otherwise the boolean AND.
    for (value, expected) in [
        (None, None),
        (Some("Error r1"), Some(true)),
        (Some("error kr1"), Some(false)),
        (Some("xyz"), Some(false)),
    ] {
        for scalar in [
            ScalarValue::Utf8(value.map(str::to_owned)),
            ScalarValue::LargeUtf8(value.map(str::to_owned)),
            ScalarValue::Utf8View(value.map(str::to_owned)),
        ] {
            let ColumnarValue::Scalar(out) = invoke(&udf, ColumnarValue::Scalar(scalar), 1) else {
                panic!("scalar in, scalar out");
            };
            assert_eq!(out, ScalarValue::Boolean(expected), "{value:?}");
        }
    }
}

#[tokio::test]
async fn scan_filters_and_filter_hold_the_same_fused_call() {
    let dir = TempDir::new().unwrap();
    let fused = make_session(Mode::Fused, 64);
    register_all(&fused, &dir).await;
    let sql = "SELECT count(*) FROM t_pq WHERE s ILIKE '%e%' AND s ILIKE '%r%'";
    let plan = optimized_plan(&fused, sql).await;
    let calls = fused_calls(&plan);
    // One in the Filter, one in the scan's pushed filters (`Inexact`).
    assert_eq!(calls.len(), 2, "{plan}");
    assert_eq!(calls[0], calls[1]);
    let text = format!("{plan}");
    assert!(!text.contains("compiled_ilike"), "{text}");
}

#[tokio::test]
async fn fuse_conjuncts_only_fuses_infallible_same_column_legs() {
    use datafusion::common::Column;
    use datafusion::logical_expr::{binary_expr, cast};
    use datafusion::prelude::{concat, random};

    let dir = TempDir::new().unwrap();
    let ctx = make_session(Mode::Compiled, 64);
    register_all(&ctx, &dir).await;
    let plan = optimized_plan(
        &ctx,
        "SELECT id FROM t_utf8 WHERE s ILIKE '%e%' AND s NOT ILIKE '%k%' AND s ~ 'r.e'",
    )
    .await;
    let mut legs: Vec<Arc<ScalarUDF>> = Vec::new();
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Expr::ScalarFunction(function) = e
                    && leg_info(&function.func).is_some()
                    && !legs.contains(&function.func)
                {
                    legs.push(Arc::clone(&function.func));
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })
    .unwrap();
    assert_eq!(legs.len(), 3, "{plan}");

    let table = ctx.table("t_utf8").await.unwrap();
    let schema = table.schema().clone();
    let s = Expr::Column(Column::new(Some("t_utf8"), "s"));
    let o = Expr::Column(Column::new(Some("t_utf8"), "o"));
    let leg = |index: usize, input: &Expr| {
        Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::clone(&legs[index]),
            vec![input.clone()],
        ))
    };
    let allow_all: &dyn Fn(&Expr) -> bool = &|_| true;
    let fuse = |conjuncts: &[Expr], allow: &dyn Fn(&Expr) -> bool| {
        let refs: Vec<&Expr> = conjuncts.iter().collect();
        fuse_conjuncts(&refs, &schema, allow)
    };

    // Positive controls.
    let fused = fuse(&[leg(0, &s), leg(1, &s)], allow_all).unwrap();
    assert_eq!(fused.len(), 1);
    let fused = fuse(
        &[leg(0, &s), o.clone().is_not_null(), leg(2, &s), leg(1, &s)],
        allow_all,
    )
    .unwrap();
    assert_eq!(fused.len(), 2, "{fused:?}");
    assert!(matches!(&fused[1], Expr::IsNotNull(_)));

    // Different inputs, a computed input, a volatile input.
    assert!(fuse(&[leg(0, &s), leg(1, &o)], allow_all).is_none());
    let computed = concat(vec![s.clone(), o.clone()]);
    assert!(fuse(&[leg(0, &computed), leg(1, &computed)], allow_all).is_none());
    let volatile = cast(random(), DataType::Utf8);
    assert!(fuse(&[leg(0, &volatile), leg(1, &volatile)], allow_all).is_none());
    // A conjunct that may fail anywhere in the chain blocks regrouping.
    let stock_regex = binary_expr(s.clone(), Operator::RegexMatch, o.clone());
    assert!(fuse(&[leg(0, &s), stock_regex.clone(), leg(1, &s)], allow_all).is_none());
    assert!(fuse(&[stock_regex, leg(0, &s), leg(1, &s)], allow_all).is_none());
    let arithmetic = binary_expr(
        Expr::Column(Column::new(Some("t_utf8"), "id")),
        Operator::Divide,
        datafusion::prelude::lit(0),
    )
    .gt(datafusion::prelude::lit(1));
    assert!(fuse(&[leg(0, &s), arithmetic, leg(1, &s)], allow_all).is_none());
    // Conjuncts the caller excludes (a provider's `Exact` scan filters).
    assert!(fuse(&[leg(0, &s), leg(1, &s)], &|_| false).is_none());
    // A single leg twice is not a fusion.
    assert!(fuse(&[leg(0, &s), leg(0, &s)], allow_all).is_none());
}

/// Every text rule, in the server's order: the text-function rewrite before
/// CSE, then the multi-literal OR, compiled LIKE, compiled regex and fusion.
fn make_full_session(batch_size: usize) -> SessionContext {
    let mut config = SessionConfig::default()
        .with_batch_size(batch_size)
        .with_target_partitions(2);
    config.options_mut().execution.parquet.pushdown_filters = true;
    config.options_mut().execution.parquet.reorder_filters = true;
    config
        .options_mut()
        .execution
        .parquet
        .schema_force_view_types = true;
    let state = SessionStateBuilder::new()
        .with_default_features()
        .with_config(config)
        .with_optimizer_rules(crate::filter_optimizer::with_text_func_rewrite_rule(
            datafusion::optimizer::Optimizer::new().rules,
        ))
        .with_optimizer_rule(Arc::new(
            crate::filter_optimizer::multi_literal::MultiLiteralOrRule,
        ))
        .with_optimizer_rule(Arc::new(CompiledILikeRule))
        .with_optimizer_rule(Arc::new(CompiledRegexRule))
        .with_optimizer_rule(Arc::new(FusedTextAndRule))
        .build();
    SessionContext::new_with_state(state)
}

/// True if any expression in `plan` calls a UDF named `name`.
fn calls_udf(plan: &LogicalPlan, name: &str) -> bool {
    let mut found = false;
    plan.apply_with_subqueries(|node| {
        node.apply_expressions(|expr| {
            expr.apply(|e| {
                if let Expr::ScalarFunction(function) = e
                    && function.func.name() == name
                {
                    found = true;
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })
    })
    .unwrap();
    found
}

/// A conjunct produced by the multi-literal OR rule (`compiled_any_of`) or the
/// text-function rewrite (`compiled_lower_like` and friends) no longer blocks
/// fusion of the other same-column legs, and results still match stock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fusion_sees_through_or_and_text_func_udfs() {
    let dir = TempDir::new().unwrap();
    let stock = make_session(Mode::Stock, 64);
    let full = make_full_session(64);
    for ctx in [&stock, &full] {
        register_all(ctx, &dir).await;
    }
    let cases = [
        (
            "s ILIKE '%e%' AND (s ILIKE '%disk%' OR s ILIKE '%kelvin%') AND s NOT ILIKE '%x%'",
            "compiled_any_of",
        ),
        (
            // DataFusion pushes the NOT through the OR, so every conjunct is
            // a plain leg and all of them fuse.
            "s ILIKE '%e%' AND NOT (s ILIKE '%disk%' OR s ILIKE '%kelvin%') AND s NOT ILIKE '%x%'",
            "fused_text_and",
        ),
        (
            "(s LIKE '%err%' OR s LIKE '%DISK%' OR s ~ 'kelvin') AND s ILIKE '%r%' AND s ~* 'o'",
            "compiled_any_of",
        ),
        (
            "s ILIKE '%e%' AND lower(s) LIKE '%rr%' AND s NOT ILIKE '%x%'",
            "compiled_lower_like",
        ),
        (
            "s ILIKE '%e%' AND upper(s) NOT LIKE '%DISK%' AND s ~ 'r'",
            "compiled_upper_not_like",
        ),
        (
            "lower(o) LIKE '%e%' AND s ILIKE '%r%' AND s NOT ILIKE '%\u{212A}%' \
             AND (o ILIKE '%a%' OR o ILIKE '%\u{017F}%')",
            "compiled_lower_like",
        ),
    ];
    for (predicate, udf) in cases {
        for table in all_tables() {
            let sql = format!("SELECT count(*) FROM {table} WHERE {predicate}");
            let plan = optimized_plan(&full, &sql).await;
            // The OR / text-function rules may leave dictionary columns to
            // the per-leg rules; every other table must get the UDF.
            assert!(
                table.starts_with("t_dict") || calls_udf(&plan, udf),
                "{predicate} on {table}: no {udf}\n{plan}"
            );
            assert!(
                !fused_calls(&plan).is_empty(),
                "{predicate} on {table} must fuse:\n{plan}"
            );
            for shape in 0..6 {
                assert_same(&stock, &full, &query(shape, table, predicate)).await;
            }
        }
    }

    // An OR / text-function UDF over an input that may fail still blocks.
    let blocked = [
        "s ILIKE '%e%' AND lower(s || CAST(1 / (id - id) AS VARCHAR)) LIKE '%rr%' \
         AND s NOT ILIKE '%x%'",
        "s ILIKE '%e%' AND (s ~ o OR s ILIKE '%disk%') AND s NOT ILIKE '%x%'",
    ];
    for predicate in blocked {
        let sql = format!("SELECT count(*) FROM t_utf8 WHERE {predicate}");
        let plan = optimized_plan(&full, &sql).await;
        assert!(
            fused_calls(&plan).is_empty(),
            "{predicate} must not fuse:\n{plan}"
        );
    }
}
