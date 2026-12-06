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

use datafusion::arrow::array::{
    ArrayRef, DictionaryArray, Int32Array, LargeStringArray, StringArray, StringViewBuilder,
};
use datafusion::arrow::compute::kernels::comparison::{ilike, like};
use datafusion::arrow::compute::kernels::regexp::regexp_is_match_scalar;
use datafusion::arrow::datatypes::{Int32Type, Schema};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use proptest::prelude::*;
use tempfile::TempDir;

use crate::filter_optimizer::CompiledILikeRule;
use crate::regex_optimizer::CompiledRegexRule;

const KELVIN: &str = "\u{212A}";
const LONG_S: &str = "\u{017F}";

// ---------------------------------------------------------------------------
// Sessions and data
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rules {
    /// Stock DataFusion.
    Stock,
    /// The fork's compiled LIKE and regex rules, without this rule.
    Fork,
    /// The production order: this rule, then the compiled LIKE and regex rules.
    ForkWithFusion,
}

fn make_session(rules: Rules, batch_size: usize) -> SessionContext {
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
    if rules == Rules::ForkWithFusion {
        builder = builder.with_optimizer_rule(Arc::new(MultiLiteralOrRule));
    }
    if rules != Rules::Stock {
        builder = builder
            .with_optimizer_rule(Arc::new(CompiledILikeRule))
            .with_optimizer_rule(Arc::new(CompiledRegexRule));
    }
    SessionContext::new_with_state(builder.build())
}

fn all_types() -> Vec<DataType> {
    vec![
        DataType::Utf8,
        DataType::LargeUtf8,
        DataType::Utf8View,
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::LargeUtf8)),
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
    ]
}

fn corpus() -> Vec<Option<String>> {
    let mut values: Vec<Option<String>> = [
        "",
        " ",
        "a",
        "ab",
        "abc",
        "AB",
        "aBc",
        "b",
        "k",
        "K",
        KELVIN,
        "s",
        "S",
        LONG_S,
        "\u{0130}",
        "\u{0131}",
        "i",
        "I",
        "\u{00DF}",
        "err",
        "error",
        "ERROR",
        "Error: disk full",
        "di\u{017F}k",
        "DI\u{017F}\u{212A} full",
        "\u{212A}elvin",
        "kelvin",
        "warn",
        "WARNING",
        "timeout after 1234ms",
        "TIMEOUT AFTER 99MS",
        "connection reset by peer",
        "Connection Refused",
        "deadline exceeded",
        "caf\u{00E9}",
        "CAF\u{00C9}",
        "\u{65E5}\u{672C}\u{8A9E} ERROR",
        "prefix\nerror\nsuffix",
        "100% done_now\\end",
        "a%b_c\\d",
        "a.b+c*d?e(f)[g]{h}^i$j|k",
        "panic: \u{1F680} at line 7",
    ]
    .iter()
    .map(|s| Some((*s).to_owned()))
    .collect();
    values.push(None);
    values.insert(7, None);
    // Long rows exercise the SIMD loops and Teddy's main path.
    values.push(Some(format!(
        "{}connection reset{}",
        "x".repeat(70),
        "y".repeat(30)
    )));
    values.push(Some(format!(
        "{}Di\u{017F}K{}",
        "z".repeat(40),
        "w".repeat(40)
    )));
    values.push(Some(format!("{}WARN{}", "q".repeat(33), "r".repeat(33))));
    values.push(Some("abab".repeat(40)));
    values
}

fn string_array(dt: &DataType, rows: &[Option<String>]) -> ArrayRef {
    let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
    match dt {
        DataType::Utf8 => Arc::new(StringArray::from(refs)),
        DataType::LargeUtf8 => Arc::new(LargeStringArray::from(refs)),
        DataType::Utf8View => Arc::new(StringViewArray::from(refs)),
        DataType::Dictionary(_, value) => {
            // A NULL dictionary value and NULL keys both appear.
            let mut values: Vec<Option<&str>> = vec![None];
            let keys: Vec<Option<i32>> = refs
                .iter()
                .enumerate()
                .map(|(i, r)| match r {
                    None if i % 2 == 0 => None,
                    None => Some(0),
                    Some(s) => {
                        values.push(Some(s));
                        Some(values.len() as i32 - 1)
                    }
                })
                .collect();
            let values: ArrayRef = match value.as_ref() {
                DataType::Utf8 => Arc::new(StringArray::from(values)),
                DataType::LargeUtf8 => Arc::new(LargeStringArray::from(values)),
                DataType::Utf8View => Arc::new(StringViewArray::from(values)),
                other => panic!("unexpected dictionary value type {other}"),
            };
            Arc::new(DictionaryArray::<Int32Type>::try_new(Int32Array::from(keys), values).unwrap())
        }
        other => panic!("unexpected type {other}"),
    }
}

fn batches_for(dt: &DataType, rows: &[Option<String>]) -> (Arc<Schema>, Vec<RecordBatch>) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", dt.clone(), true),
        Field::new("t", dt.clone(), true),
    ]));
    let batches = rows
        .chunks(13)
        .enumerate()
        .map(|(chunk, part)| {
            let base = (chunk * 13) as i32;
            let ids: ArrayRef =
                Arc::new(Int32Array::from_iter_values(base..base + part.len() as i32));
            // `t` is `s` shifted by one row, so cross-column ORs are not trivial.
            let mut shifted = part.to_vec();
            shifted.rotate_left(1);
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![ids, string_array(dt, part), string_array(dt, &shifted)],
            )
            .unwrap()
        })
        .collect();
    (schema, batches)
}

async fn register(ctx: &SessionContext, schema: &Arc<Schema>, batches: &[RecordBatch]) {
    ctx.register_table(
        "t",
        Arc::new(MemTable::try_new(Arc::clone(schema), vec![batches.to_vec()]).unwrap()),
    )
    .unwrap();
}

/// `(id, value)` pairs, sorted by id, of a two-column result.
fn id_values(batches: &[RecordBatch]) -> Vec<(i32, Option<bool>)> {
    let mut out = Vec::new();
    for batch in batches {
        let ids = batch.column(0).as_primitive::<Int32Type>();
        let flags = batch.column(1).as_boolean();
        for i in 0..batch.num_rows() {
            out.push((ids.value(i), flags.is_valid(i).then(|| flags.value(i))));
        }
    }
    out.sort_by_key(|(id, _)| *id);
    out
}

fn ids(batches: &[RecordBatch]) -> Vec<i32> {
    let mut out: Vec<i32> = batches
        .iter()
        .flat_map(|b| {
            let ids = b.column(0).as_primitive::<Int32Type>();
            (0..b.num_rows()).map(|i| ids.value(i)).collect::<Vec<_>>()
        })
        .collect();
    out.sort_unstable();
    out
}

async fn optimized_plan(ctx: &SessionContext, sql: &str) -> String {
    ctx.sql(sql)
        .await
        .unwrap()
        .into_optimized_plan()
        .unwrap()
        .display_indent()
        .to_string()
}

/// Asserts the fused session agrees with `reference` on `predicate`, as a
/// projection and as a filter, and returns whether the fused plan used the UDF.
async fn assert_same(
    reference: &SessionContext,
    fused: &SessionContext,
    predicate: &str,
    context: &str,
) -> bool {
    let projection = format!("SELECT id, ({predicate}) AS m FROM t");
    let filter = format!("SELECT id FROM t WHERE {predicate}");
    let expected = reference.sql(&projection).await.unwrap();
    let actual = fused.sql(&projection).await.unwrap();
    assert_eq!(
        expected.schema().fields(),
        actual.schema().fields(),
        "schema mismatch for {context}: {projection}"
    );
    assert_eq!(
        id_values(&expected.collect().await.unwrap()),
        id_values(&actual.collect().await.unwrap()),
        "projection mismatch for {context}: {projection}"
    );
    assert_eq!(
        ids(&reference
            .sql(&filter)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap()),
        ids(&fused.sql(&filter).await.unwrap().collect().await.unwrap()),
        "filter mismatch for {context}: {filter}"
    );
    let plan = optimized_plan(fused, &filter).await;
    plan.contains("compiled_any_of(") || plan.contains("compiled_none_of(")
}

// ---------------------------------------------------------------------------
// SQL differential tests
// ---------------------------------------------------------------------------

/// Predicates the rule fuses (the plan must contain the fused UDF).
const FUSED: &[&str] = &[
    "s LIKE '%ab%' OR s LIKE '%abc%'",
    "s LIKE '%abc%' OR s LIKE '%ab%'",
    "s LIKE '%err%' OR s LIKE '%warn%' OR s LIKE '%timeout%' OR s LIKE '%reset%'",
    "s ILIKE '%err%' OR s ILIKE '%warn%'",
    "s ILIKE '%error%' OR s ILIKE '%disk%' OR s ILIKE '%kelvin%' OR s ILIKE '%refused%'",
    "s ILIKE '%k%' OR s ILIKE '%s%' OR s ILIKE '%i%'",
    "s ILIKE '%ab%' OR s LIKE '%ERR%'",
    "s LIKE '%caf\u{00E9}%' OR s LIKE '%\u{65E5}%'",
    r"s LIKE '%a\%b%' OR s LIKE '%\_c%'",
    r"s LIKE '%\\d%' OR s ILIKE '%done\_now%'",
    r"s ILIKE '%done!_now%' ESCAPE '!' OR s ILIKE '%zz%' ESCAPE '!'",
    "s LIKE '%a%' OR s LIKE '%b%' OR s LIKE '%c%' OR s LIKE '%d%' OR s LIKE '%e%' OR s LIKE '%f%' OR s LIKE '%g%' OR s LIKE '%h%'",
    "s ILIKE '%a%' OR s ILIKE '%b%' OR s ILIKE '%c%' OR s ILIKE '%d%' OR s ILIKE '%e%' OR s ILIKE '%f%' OR s ILIKE '%g%' OR s ILIKE '%h%'",
    "s ~ '(err|warn)' OR s LIKE '%reset%'",
    "s ~* '(err|warn)' OR s ILIKE '%DISK%'",
    "s ~ '(error)' OR s ~ '(ERROR)'",
    "(s LIKE '%ab%' OR s LIKE '%warn%') AND id > 3",
    "id > 40 OR (s ILIKE '%ab%' OR s ILIKE '%warn%')",
    "s LIKE '%ab%' OR s LIKE '%warn%' OR t LIKE '%err%'",
    "(s LIKE '%ab%' OR s LIKE '%warn%') OR (t LIKE '%err%' OR t LIKE '%reset%')",
    // Regex alternations of literals on their own.
    "s ~ '(err|warn)'",
    "s ~ 'err|warn|reset|timeout|deadline'",
    "s ~* '(error|kelvin)'",
    "s ~* 'a|b|c|d|e|f'",
    "s ~* '(disk|\u{017F}erver)'",
    "s ~ 'err(or|no)'",
    "s ~ '[0-9]|ab'",
    "s !~ '(err|warn)'",
    "s !~* '(error|kelvin)'",
    "s ~* '(?-i:ERR)|warn'",
    // Regex alternations with a literal prefilter in front of the regex.
    r"s ~ '(timeout|reset) (after|by)'",
    r"s ~ '(error|warn)\w*'",
    r"s ~* '(timeout|reset).*(ms|peer)'",
    r"s ~* '\b(kelvin|disk)\b'",
    r"s !~* '(timeout|reset).*(ms|peer)'",
];

/// Predicates whose fused shape depends on DataFusion's simplifier (which
/// may rewrite `LIKE '%'`, regexes and negations first): results only.
const CHECKED: &[&str] = &[
    "s LIKE '%%' OR s LIKE '%zzz%'",
    "s ILIKE '%' OR s ILIKE '%q%'",
    "NOT (s ILIKE '%ab%' OR s ILIKE '%warn%')",
    "s ~ 'a|'",
    "s ~ 'err' OR s ~ 'warn'",
    "s ~* 'err' OR s ~* 'warn' OR s ILIKE '%reset%'",
    "s !~ 'err|warn'",
];

/// Predicates the rule must leave alone.
const UNTOUCHED: &[&str] = &[
    "s LIKE '%ab%'",
    "s ILIKE '%ab%'",
    "s LIKE 'ab%' OR s LIKE '%warn%'",
    "s LIKE '%ab' OR s LIKE '%warn%'",
    "s LIKE '%a_b%' OR s LIKE '%warn%'",
    "s LIKE '%a%b%' OR s LIKE '%warn%'",
    "s ILIKE '%caf\u{00E9}%' OR s ILIKE '%warn%'",
    "s LIKE '%ab%' OR t LIKE '%warn%'",
    "s NOT LIKE '%ab%' OR s NOT LIKE '%warn%'",
    "s LIKE '%ab%' OR s IS NULL",
    "(s LIKE '%ab%' OR id = 3) OR s LIKE '%warn%'",
    "s LIKE '%ab%' AND s LIKE '%warn%'",
    "s ~ '^(err|warn)'",
    "s ~ '(err|warn)$'",
    "s ~ '(e|w)\\d'",
    "upper(s) LIKE '%AB%' OR s LIKE '%warn%'",
];

#[tokio::test]
async fn fused_predicates_match_stock_datafusion_for_every_string_type() {
    let rows = corpus();
    for dt in all_types() {
        let (schema, batches) = batches_for(&dt, &rows);
        let stock = make_session(Rules::Stock, 7);
        let fork = make_session(Rules::Fork, 7);
        let fused = make_session(Rules::ForkWithFusion, 7);
        for ctx in [&stock, &fork, &fused] {
            register(ctx, &schema, &batches).await;
        }
        for predicate in FUSED {
            // Stock DataFusion rejects a non-backslash ESCAPE; the fork
            // translates it, so compare with the fork there.
            let reference = if predicate.contains("ESCAPE") {
                &fork
            } else {
                &stock
            };
            let context = format!("{dt}");
            assert!(
                assert_same(reference, &fused, predicate, &context).await,
                "{dt}: expected a fused plan for `{predicate}`:\n{}",
                optimized_plan(&fused, &format!("SELECT id FROM t WHERE {predicate}")).await
            );
            assert_same(&fork, &fused, predicate, &context).await;
        }
        for predicate in CHECKED {
            assert_same(&stock, &fused, predicate, &format!("{dt}")).await;
        }
        for predicate in UNTOUCHED {
            let context = format!("{dt}");
            assert!(
                !assert_same(&stock, &fused, predicate, &context).await,
                "{dt}: `{predicate}` must not be fused:\n{}",
                optimized_plan(&fused, &format!("SELECT id FROM t WHERE {predicate}")).await
            );
        }
    }
}

#[tokio::test]
async fn fused_predicates_match_stock_on_parquet_with_row_filter_pushdown() {
    let rows: Vec<Option<String>> = corpus().into_iter().cycle().take(5_000).collect();
    let (schema, batches) = batches_for(&DataType::Utf8, &rows);
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("t.parquet");
    let mut writer =
        ArrowWriter::try_new(std::fs::File::create(&path).unwrap(), schema, None).unwrap();
    for batch in &batches {
        writer.write(batch).unwrap();
    }
    writer.close().unwrap();

    let stock = make_session(Rules::Stock, 512);
    let fused = make_session(Rules::ForkWithFusion, 512);
    for ctx in [&stock, &fused] {
        ctx.register_parquet("t", path.to_str().unwrap(), ParquetReadOptions::default())
            .await
            .unwrap();
    }
    for predicate in FUSED.iter().filter(|p| !p.contains("ESCAPE")) {
        assert!(assert_same(&stock, &fused, predicate, "parquet").await);
    }
}

#[tokio::test]
async fn output_names_and_nullability_are_preserved() {
    let (schema, batches) = batches_for(&DataType::Utf8View, &corpus());
    let stock = make_session(Rules::Stock, 64);
    let fused = make_session(Rules::ForkWithFusion, 64);
    for ctx in [&stock, &fused] {
        register(ctx, &schema, &batches).await;
    }
    let sql = "SELECT s LIKE '%ab%' OR s LIKE '%warn%', s ~ '(a|b)' FROM t";
    let expected = stock.sql(sql).await.unwrap();
    let actual = fused.sql(sql).await.unwrap();
    assert_eq!(expected.schema(), actual.schema());
}

/// Deterministic generator for the randomized differential test.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next() as usize % items.len()]
    }
}

/// Needle fragments: overlapping (`ab`/`abc`), empty, case variants,
/// non-ASCII, fold partners and LIKE/regex metacharacters.
const FRAGMENTS: &[&str] = &[
    "", "a", "ab", "abc", "AB", "b", "bc", "k", "K", "s", "S", "i", "err", "Err", "warn", "disk",
    "elvin", "\u{212A}", "\u{017F}", "\u{0130}", "\u{00E9}", "\u{65E5}", "%", "_", "\\", ".", "|",
    " ", "\n", "reset", "Z", "z@", "[`{",
];

fn random_row(rng: &mut Lcg) -> Option<String> {
    if rng.next().is_multiple_of(9) {
        return None;
    }
    let parts = rng.next() % 5;
    Some((0..parts).map(|_| *rng.pick(FRAGMENTS)).collect())
}

/// A LIKE-pattern-escaped literal.
fn like_literal(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn random_leg(rng: &mut Lcg) -> String {
    let literal: String = (0..1 + rng.next() % 2)
        .map(|_| *rng.pick(FRAGMENTS))
        .collect();
    let sql = |s: &str| s.replace('\'', "''");
    match rng.next() % 6 {
        0 | 1 => format!("s LIKE '%{}%'", sql(&like_literal(&literal))),
        2 | 3 => format!("s ILIKE '%{}%'", sql(&like_literal(&literal))),
        op => {
            let other: String = (0..1 + rng.next() % 2)
                .map(|_| *rng.pick(FRAGMENTS))
                .collect();
            let op = if op == 4 { "~" } else { "~*" };
            format!(
                "s {op} '({}|{})'",
                sql(&regex::escape(&literal)),
                sql(&regex::escape(&other))
            )
        }
    }
}

#[tokio::test]
async fn randomized_or_chains_match_stock_datafusion() {
    let mut rng = Lcg(0x5EED_0F01);
    let rows: Vec<Option<String>> = (0..300).map(|_| random_row(&mut rng)).collect();
    for dt in all_types() {
        let (schema, batches) = batches_for(&dt, &rows);
        let stock = make_session(Rules::Stock, 50);
        let fused = make_session(Rules::ForkWithFusion, 50);
        for ctx in [&stock, &fused] {
            register(ctx, &schema, &batches).await;
        }
        let mut fused_count = 0;
        for _ in 0..40 {
            let legs = 2 + rng.next() as usize % 7;
            let predicate = (0..legs)
                .map(|_| random_leg(&mut rng))
                .collect::<Vec<_>>()
                .join(" OR ");
            fused_count +=
                usize::from(assert_same(&stock, &fused, &predicate, &format!("{dt}")).await);
        }
        assert!(
            fused_count >= 20,
            "{dt}: only {fused_count} of 40 chains were fused"
        );
    }
}

// ---------------------------------------------------------------------------
// Kernel-level tests
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum TestLeg {
    Like { pattern: String, ci: bool },
    Regex { pattern: String, ci: bool },
}

/// What stock DataFusion computes for one leg over a string array.
fn stock_leg(array: &dyn Array, leg: &TestLeg) -> BooleanArray {
    match leg {
        TestLeg::Like { pattern, ci } => {
            let kernel = |left: &dyn datafusion::arrow::array::Datum,
                          right: &dyn datafusion::arrow::array::Datum| {
                if *ci {
                    ilike(left, right)
                } else {
                    like(left, right)
                }
            };
            match array.data_type() {
                DataType::Utf8 => kernel(
                    array.as_string::<i32>(),
                    &StringArray::new_scalar(pattern.as_str()),
                ),
                DataType::LargeUtf8 => kernel(
                    array.as_string::<i64>(),
                    &LargeStringArray::new_scalar(pattern.as_str()),
                ),
                DataType::Utf8View => kernel(
                    array.as_string_view(),
                    &StringViewArray::new_scalar(pattern.as_str()),
                ),
                other => panic!("unexpected {other}"),
            }
            .unwrap()
        }
        TestLeg::Regex { pattern, ci } => {
            let flags = ci.then_some("i");
            match array.data_type() {
                DataType::Utf8 => regexp_is_match_scalar(array.as_string::<i32>(), pattern, flags),
                DataType::LargeUtf8 => {
                    regexp_is_match_scalar(array.as_string::<i64>(), pattern, flags)
                }
                DataType::Utf8View => {
                    regexp_is_match_scalar(array.as_string_view(), pattern, flags)
                }
                other => panic!("unexpected {other}"),
            }
            .unwrap()
        }
    }
}

/// SQL three-valued OR of the stock legs.
fn stock_or(array: &dyn Array, legs: &[TestLeg]) -> Vec<Option<bool>> {
    let results: Vec<BooleanArray> = legs.iter().map(|leg| stock_leg(array, leg)).collect();
    (0..array.len())
        .map(|i| {
            let values: Vec<Option<bool>> = results
                .iter()
                .map(|r| r.is_valid(i).then(|| r.value(i)))
                .collect();
            if values.contains(&Some(true)) {
                Some(true)
            } else if values.contains(&None) {
                None
            } else {
                Some(false)
            }
        })
        .collect()
}

/// The needles the rule derives for `legs`, or `None` if it would not fuse them.
fn spec_for(legs: &[TestLeg]) -> Option<MatcherSpec> {
    let mut needles = Vec::new();
    for leg in legs {
        match leg {
            TestLeg::Like { pattern, ci } => {
                needles.push(like_contains_needle(pattern, '\\', *ci)?)
            }
            TestLeg::Regex { pattern, ci } => match analyze_regex(pattern, *ci)?.as_ref() {
                RegexAnalysis::Exact(n) => needles.extend(n.iter().cloned()),
                RegexAnalysis::Prefiltered { .. } => return None,
            },
        }
    }
    MatcherSpec::new(needles, None)
}

fn as_options(array: &BooleanArray) -> Vec<Option<bool>> {
    (0..array.len())
        .map(|i| array.is_valid(i).then(|| array.value(i)))
        .collect()
}

/// Every string layout of `rows`, including a deduplicated Utf8View (repeated
/// views, so the view memo is used) and a dictionary.
fn layouts(rows: &[Option<String>]) -> Vec<(String, ArrayRef)> {
    let mut out: Vec<(String, ArrayRef)> = all_types()
        .iter()
        .map(|dt| (dt.to_string(), string_array(dt, rows)))
        .collect();
    let mut dedup = StringViewBuilder::new().with_deduplicate_strings();
    for row in rows {
        dedup.append_option(row.as_deref());
    }
    out.push(("Utf8View(dedup)".to_owned(), Arc::new(dedup.finish())));
    out
}

/// Asserts that every strategy of the fused matcher equals the stock OR.
fn assert_kernel_matches_stock(rows: &[Option<String>], legs: &[TestLeg]) -> bool {
    let Some(spec) = spec_for(legs) else {
        return false;
    };
    for (name, array) in layouts(rows) {
        // Stock reference on the plain (non-dictionary) values.
        let plain: ArrayRef = match array.as_any_dictionary_opt() {
            Some(_) => string_array(&DataType::Utf8, rows),
            None => Arc::clone(&array),
        };
        let expected = stock_or(plain.as_ref(), legs);
        for lowered in [false, true] {
            let matcher =
                AnyOfMatcher::with_strategy(&spec, spec.key(), Some(lowered), Some(lowered))
                    .unwrap();
            let actual = as_options(&matcher.eval_array(array.as_ref(), false).unwrap());
            assert_eq!(actual, expected, "{name} lowered={lowered} legs={legs:?}");
            let negated = as_options(&matcher.eval_array(array.as_ref(), true).unwrap());
            let flipped: Vec<Option<bool>> = expected.iter().map(|v| v.map(|b| !b)).collect();
            assert_eq!(
                negated, flipped,
                "{name} negated lowered={lowered} legs={legs:?}"
            );
            for (i, row) in rows.iter().enumerate() {
                if let Some(row) = row {
                    assert_eq!(
                        Some(matcher.eval_scalar(row)),
                        expected[i],
                        "scalar {row:?}"
                    );
                }
            }
        }
    }
    true
}

fn like_leg(pattern: &str, ci: bool) -> TestLeg {
    TestLeg::Like {
        pattern: pattern.to_owned(),
        ci,
    }
}

fn re_leg(pattern: &str, ci: bool) -> TestLeg {
    TestLeg::Regex {
        pattern: pattern.to_owned(),
        ci,
    }
}

#[test]
fn kernel_matches_stock_on_hand_picked_leg_sets() {
    let rows = corpus();
    let cases: Vec<Vec<TestLeg>> = vec![
        vec![like_leg("%ab%", false), like_leg("%abc%", false)],
        vec![
            like_leg("%ab%", true),
            like_leg("%abc%", true),
            like_leg("%b%", false),
        ],
        vec![
            like_leg("%disk%", true),
            like_leg("%kelvin%", true),
            like_leg("%s%", true),
        ],
        vec![
            like_leg("%k%", true),
            like_leg("%warn%", true),
            like_leg("%err%", true),
            like_leg("%x%", true),
        ],
        vec![like_leg("%%", false), like_leg("%zz%", false)],
        vec![like_leg("%", true), like_leg("%q%", true)],
        vec![
            like_leg(r"%a\%b%", false),
            like_leg(r"%\_c%", false),
            like_leg(r"%\\d%", false),
        ],
        vec![
            like_leg("%caf\u{00E9}%", false),
            like_leg("%\u{65E5}%", false),
        ],
        vec![re_leg("(err|warn)", false), like_leg("%reset%", false)],
        vec![re_leg("(error|kelvin)", true), like_leg("%DISK%", true)],
        vec![
            re_leg("(?:disk|\u{017F}erver)", true),
            re_leg("a|b|c|d|e", true),
        ],
        vec![re_leg("[kK]elvin|zz", false), like_leg("%ab%", true)],
        vec![re_leg("(?-i:ERR)|warn", true), like_leg("%q%", true)],
        vec![re_leg("a|", false), like_leg("%ab%", false)],
        vec![re_leg("\u{212A}|x", false), like_leg("%ab%", false)],
    ];
    for legs in &cases {
        assert!(
            assert_kernel_matches_stock(&rows, legs),
            "expected {legs:?} to be fusible"
        );
    }
}

#[test]
fn like_patterns_outside_the_contains_shape_are_rejected() {
    for (pattern, ci) in [
        ("ab", false),
        ("ab%", false),
        ("%ab", false),
        ("%a_b%", false),
        ("%a%b%", true),
        ("%caf\u{00E9}%", true),
        (r"%a\%", false),
        ("", false),
    ] {
        assert!(
            like_contains_needle(pattern, '\\', ci).is_none(),
            "{pattern:?} ci={ci}"
        );
    }
    let long = format!("%{}%", "x".repeat(MAX_NEEDLE_LEN + 1));
    assert!(like_contains_needle(&long, '\\', false).is_none());
    // Non-backslash escapes: `!%` is a literal `%`, a dangling `!` is invalid.
    assert_eq!(
        like_contains_needle("%a!%b%", '!', false),
        Some(Needle::exact(b"a%b"))
    );
    assert_eq!(
        like_contains_needle(r"%a\b%", '!', false),
        Some(Needle::exact(br"a\b"))
    );
    assert!(like_contains_needle("%ab!", '!', false).is_none());
    assert!(like_contains_needle("%ab%", '%', false).is_none());
    // A trailing lone backslash is a literal backslash (arrow-string).
    assert!(like_contains_needle(r"%ab\", '\\', false).is_none());
}

#[test]
fn regex_analysis_classifies_patterns() {
    let exact = |p: &str, ci: bool| {
        matches!(
            analyze_regex(p, ci).as_deref(),
            Some(RegexAnalysis::Exact(_))
        )
    };
    let prefiltered = |p: &str, ci: bool| {
        matches!(
            analyze_regex(p, ci).as_deref(),
            Some(RegexAnalysis::Prefiltered { .. })
        )
    };
    for (p, ci) in [
        ("a|b", false),
        ("(a|b)", false),
        ("(?i)error|exception", false),
        ("error|exception", true),
        ("err(or|no)", false),
        ("[0-9]", false),
        ("a|", false),
    ] {
        assert!(exact(p, ci), "{p} ci={ci} should be exact");
    }
    for (p, ci) in [
        (r"(timeout|reset) (after|by)\d", false),
        (r"(error|warn)\w*", false),
        (r"(timeout|reset).*(ms|peer)", true),
        (r"\b(kelvin|disk)\b", true),
    ] {
        assert!(prefiltered(p, ci), "{p} ci={ci} should be prefiltered");
    }
    for (p, ci) in [
        ("^(err|warn)", false),
        ("(err|warn)$", false),
        (r"(e|w)\d", false),
        (".*", false),
        (r"\w+", false),
        // The compiled regex rule already has a prefilter for this one.
        (r"connection (reset|refused)\d", false),
        ("(", false),
        ("", false),
    ] {
        assert!(
            !exact(p, ci) && !prefiltered(p, ci),
            "{p} ci={ci} should be left alone"
        );
    }
    // Too many alternatives / too long.
    let many = (0..MAX_NEEDLES + 1)
        .map(|i| format!("n{i}x"))
        .collect::<Vec<_>>()
        .join("|");
    assert!(analyze_regex(&many, false).is_none());
    let long = format!("{}|b", "x".repeat(MAX_NEEDLE_LEN + 1));
    assert!(analyze_regex(&long, false).is_none());
}

#[test]
fn needle_sets_above_the_bounds_are_not_fused() {
    let too_many: Vec<Needle> = (0..=MAX_NEEDLES)
        .map(|i| Needle::exact(format!("n{i}").as_bytes()))
        .collect();
    assert!(MatcherSpec::new(too_many, None).is_none());
    let too_big: Vec<Needle> = (0..20)
        .map(|i| Needle::exact(format!("{i:>60}").as_bytes()))
        .collect();
    assert!(MatcherSpec::new(too_big, None).is_none());
}

#[test]
fn implied_needles_are_dropped() {
    let spec = MatcherSpec::new(
        vec![
            Needle::exact(b"abc"),
            Needle::exact(b"ab"),
            Needle::exact(b"ERRor"),
            Needle::folded(b"err"),
            Needle::folded(b"errno"),
            Needle::exact(b"ab"),
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        spec.needles,
        vec![Needle::exact(b"ab"), Needle::folded(b"err")]
    );
}

fn row_strategy() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        1 => Just(None),
        8 => proptest::collection::vec(proptest::sample::select(FRAGMENTS.to_vec()), 0..6)
            .prop_map(|parts| Some(parts.concat())),
        1 => "\\PC{0,40}".prop_map(Some),
    ]
}

fn leg_strategy() -> impl Strategy<Value = TestLeg> {
    let literal = proptest::collection::vec(proptest::sample::select(FRAGMENTS.to_vec()), 0..3)
        .prop_map(|parts| parts.concat());
    (literal.clone(), literal, 0u8..4).prop_map(|(a, b, kind)| match kind {
        0 => like_leg(&format!("%{}%", like_literal(&a)), false),
        1 => like_leg(&format!("%{}%", like_literal(&a)), true),
        2 => re_leg(
            &format!("({}|{})", regex::escape(&a), regex::escape(&b)),
            false,
        ),
        _ => re_leg(
            &format!("({}|{})", regex::escape(&a), regex::escape(&b)),
            true,
        ),
    })
}

#[test]
fn randomized_leg_sets_match_stock_and_mostly_fuse() {
    let mut rng = Lcg(0xC0FF_EE11);
    let rows: Vec<Option<String>> = (0..200).map(|_| random_row(&mut rng)).collect();
    let mut fused = 0;
    for _ in 0..300 {
        let legs: Vec<TestLeg> = (0..2 + rng.next() % 7)
            .map(|_| {
                let a: String = (0..rng.next() % 3).map(|_| *rng.pick(FRAGMENTS)).collect();
                let b: String = (0..rng.next() % 3).map(|_| *rng.pick(FRAGMENTS)).collect();
                match rng.next() % 4 {
                    0 => like_leg(&format!("%{}%", like_literal(&a)), false),
                    1 => like_leg(&format!("%{}%", like_literal(&a)), true),
                    2 => re_leg(
                        &format!("({}|{})", regex::escape(&a), regex::escape(&b)),
                        false,
                    ),
                    _ => re_leg(
                        &format!("({}|{})", regex::escape(&a), regex::escape(&b)),
                        true,
                    ),
                }
            })
            .collect();
        fused += usize::from(assert_kernel_matches_stock(&rows, &legs));
    }
    // Non-ASCII ILIKE needles and mixed-case regex sequences stay unfused.
    assert!(fused >= 100, "only {fused} of 300 leg sets fused");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn fused_kernel_equals_stock_or(
        rows in proptest::collection::vec(row_strategy(), 1..40),
        legs in proptest::collection::vec(leg_strategy(), 2..9),
    ) {
        assert_kernel_matches_stock(&rows, &legs);
    }

    #[test]
    fn untrusted_patterns_never_panic(pattern in "\\PC{0,24}", ci in any::<bool>()) {
        let _ = analyze_regex(&pattern, ci);
        let _ = like_contains_needle(&pattern, '\\', ci);
        let _ = like_contains_needle(&pattern, '!', ci);
    }
}

#[test]
fn prefiltered_regex_matches_stock() {
    let rows = corpus();
    for (pattern, ci) in [
        (r"(timeout|reset) (after|by)\d", false),
        (r"(error|warn)\w*", false),
        (r"(timeout|reset).*(ms|peer)", true),
        (r"\b(kelvin|disk)\b", true),
        (r"(di\x{17F}k|kelvin)s?", true),
    ] {
        let Some(analysis) = analyze_regex(pattern, ci) else {
            panic!("{pattern} not analysed")
        };
        let RegexAnalysis::Prefiltered { needles, complete } = analysis.as_ref() else {
            panic!("{pattern}: expected a prefilter");
        };
        let spec = MatcherSpec::new(needles.to_vec(), Some(complete.clone())).unwrap();
        let leg = re_leg(pattern, ci);
        for (name, array) in layouts(&rows) {
            let plain: ArrayRef = match array.as_any_dictionary_opt() {
                Some(_) => string_array(&DataType::Utf8, &rows),
                None => Arc::clone(&array),
            };
            let expected = stock_or(plain.as_ref(), std::slice::from_ref(&leg));
            for lowered in [false, true] {
                let matcher =
                    AnyOfMatcher::with_strategy(&spec, spec.key(), Some(lowered), Some(lowered))
                        .unwrap();
                assert_eq!(
                    as_options(&matcher.eval_array(array.as_ref(), false).unwrap()),
                    expected,
                    "{pattern} {name} lowered={lowered}"
                );
            }
        }
    }
}

#[test]
fn prefilter_switches_off_when_most_rows_pass_and_stays_exact() {
    // Every row contains a needle, only some match the regex.
    let rows: Vec<Option<String>> = (0..5_000)
        .map(|i| {
            Some(format!(
                "timeout after {}{}",
                i % 97,
                if i % 3 == 0 { "ms" } else { "s" }
            ))
        })
        .collect();
    let pattern = r"(timeout|reset).*(ms|peer)";
    let Some(analysis) = analyze_regex(pattern, false) else {
        panic!("not analysed")
    };
    let RegexAnalysis::Prefiltered { needles, complete } = analysis.as_ref() else {
        panic!("expected a prefilter")
    };
    let spec = MatcherSpec::new(needles.to_vec(), Some(complete.clone())).unwrap();
    let matcher = AnyOfMatcher::new(&spec, spec.key()).unwrap();
    let array = string_array(&DataType::Utf8View, &rows);
    let expected = stock_or(array.as_ref(), &[re_leg(pattern, false)]);
    assert_eq!(
        as_options(&matcher.eval_array(array.as_ref(), false).unwrap()),
        expected
    );
}

#[test]
fn fused_kernel_allocates_only_its_result() {
    let rows: Vec<Option<String>> = (0..20_000usize)
        .map(|i| {
            Some(format!(
                "GET /api/v2/orders/{i} completed status_ok=true shard={}",
                i % 16
            ))
        })
        .collect();
    let array = string_array(&DataType::Utf8View, &rows);
    // One bit per row rounded up to Arrow's 64-byte granularity, plus one
    // row-sized scratch buffer for the lowered strategy.
    let budget = 20_000 / 8 + 64 + 128 + 1024;
    for (exact, folded) in [
        (&["status_ok", "shard=3"][..], &[][..]),
        (&[][..], &["STATUS_OK", "Shard=3"][..]),
        (&[][..], &["deadline", "reset", "kelvin", "disk"][..]),
        (&["completed"][..], &["kelvin", "disk", "x"][..]),
    ] {
        let matcher = bench::matcher(exact, folded, None, None);
        // The first call on a thread may clone a regex into the thread-local cache.
        drop(matcher.evaluate(array.as_ref()).unwrap());
        let ((), allocated) = parseable_test_util::measure(|| {
            drop(matcher.evaluate(array.as_ref()).unwrap());
        });
        assert!(
            allocated.peak <= budget && allocated.retained == 0,
            "{exact:?} {folded:?}: {allocated:?}"
        );
    }
}

#[test]
fn fused_kernel_scales_linearly_on_adversarial_input() {
    // Every position is a candidate for every needle and fails at the last
    // byte: work must stay proportional to the haystack.
    let needles: Vec<String> = (0..8)
        .map(|i| format!("{}{}", "a".repeat(MAX_NEEDLE_LEN - 1), char::from(b'b' + i)))
        .collect();
    let refs: Vec<&str> = needles.iter().map(String::as_str).collect();
    let elapsed = |n: usize, exact: &[&str], folded: &[&str], lowered: Option<bool>| {
        let matcher = bench::matcher(exact, folded, lowered, lowered);
        let array = string_array(&DataType::Utf8, &[Some("a".repeat(n))]);
        let start = std::time::Instant::now();
        for _ in 0..5 {
            assert_eq!(matcher.evaluate(array.as_ref()).unwrap().true_count(), 0);
        }
        start.elapsed()
    };
    for (exact, folded, lowered) in [
        (&refs[..], &[][..], None),
        (&[][..], &refs[..], Some(true)),
        (&[][..], &refs[..2], Some(false)),
    ] {
        let _warm = elapsed(1_000, exact, folded, lowered);
        let (small, large) = (
            elapsed(5_000, exact, folded, lowered),
            elapsed(100_000, exact, folded, lowered),
        );
        // 20x the input: allow 60x before calling it quadratic (400x).
        assert!(
            large <= small * 60 + std::time::Duration::from_millis(20),
            "superlinear scaling: {small:?} -> {large:?}"
        );
    }
}

#[test]
fn ascii_lowercasing_only_touches_ascii_uppercase() {
    let all: Vec<u8> = (0..=255u8).collect();
    let mut out = Vec::new();
    ascii_lowercase_into(&all, &mut out);
    assert_eq!(out, all.to_ascii_lowercase());
}

#[test]
fn folded_letters_require_the_case_partner_set_of_case_insensitive_regex() {
    assert_eq!(folded_letter(&['A', 'a']), Some(b'a'));
    assert_eq!(folded_letter(&['K', 'k', '\u{212A}']), Some(b'k'));
    assert_eq!(folded_letter(&['S', 's', '\u{017F}']), Some(b's'));
    // `[kK]` without the Kelvin sign is two exact needles, not a folded `k`.
    assert_eq!(folded_letter(&['K', 'k']), None);
    assert_eq!(folded_letter(&['A', 'a', '\u{212A}']), None);
    assert_eq!(folded_letter(&['A', 'b']), None);
    // What `(?i)` actually produces for every ASCII letter.
    for letter in b'a'..=b'z' {
        let hir = regex_syntax::parse(&format!("(?i){}", char::from(letter))).unwrap();
        let seqs = expand(&hir).unwrap();
        assert_eq!(
            seqs,
            vec![vec![Ch {
                byte: letter,
                folded: true
            }]],
            "{}",
            char::from(letter)
        );
    }
}
