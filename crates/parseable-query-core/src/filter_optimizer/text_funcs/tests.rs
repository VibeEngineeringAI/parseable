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
    ArrayRef, DictionaryArray, Int32Array, LargeStringArray, NullArray, Scalar, StringArray,
    StringViewArray,
};
use datafusion::arrow::compute::kernels::comparison::{like, nlike};
use datafusion::arrow::datatypes::{Int32Type, Schema};
use datafusion::arrow::record_batch::RecordBatch;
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

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Which optimizer rules a session runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Stock DataFusion.
    Stock,
    /// The fork before this rule: compiled LIKE / ILIKE and regex rules.
    Fork,
    /// This rule alone: its output must already be correct stock DataFusion.
    TextOnly,
    /// Production order: this rule, then the two compiled-matcher rules.
    Full,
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
    if matches!(mode, Mode::TextOnly | Mode::Full) {
        // As in production: before CSE, see `with_text_func_rewrite_rule`.
        builder = builder.with_optimizer_rules(with_text_func_rewrite_rule(
            datafusion::optimizer::Optimizer::new().rules,
        ));
    }
    if matches!(mode, Mode::Fork | Mode::Full) {
        builder = builder
            .with_optimizer_rule(Arc::new(CompiledILikeRule))
            .with_optimizer_rule(Arc::new(CompiledRegexRule));
    }
    SessionContext::new_with_state(builder.build())
}

fn all_types() -> [DataType; 6] {
    [
        DataType::Utf8,
        DataType::LargeUtf8,
        DataType::Utf8View,
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::LargeUtf8)),
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
    ]
}

fn corpus_values() -> Vec<Option<String>> {
    let mut values: Vec<Option<String>> = [
        "",
        " ",
        "a",
        "A",
        "i",
        "I",
        "\u{0130}",        // İ: lowercases to two characters
        "\u{0131}",        // ı: uppercases to I, folds to nothing
        "i\u{0307}",       // what lower('İ') returns
        "\u{0307}",        // combining dot above alone
        "\u{0130}stanbul", // İstanbul
        "istanbul",
        "ISTANBUL",
        "\u{0131}stanbul",
        "an ERROR in \u{0130}zmir",
        "k",
        "K",
        "\u{212A}", // Kelvin sign: lowercases to k, folds to k
        "\u{212A}elvin",
        "kelvin",
        "KELVIN",
        "s",
        "S",
        "\u{017F}", // ſ: folds to s, lowercases to itself, uppercases to S
        "di\u{017F}k",
        "DI\u{017F}K",
        "di\u{212A}",
        "disk",
        "DISK full",
        "\u{A7CE}x", // lowercases to U+A7CF in std, not case-folded by `regex`
        "\u{A7CF}x",
        "\u{03A3}", // Σ: final-sigma rule
        "\u{03C3}",
        "\u{03C2}",
        "\u{03A3}\u{0391}\u{03A3}",         // ΣΑΣ
        "\u{03C3}\u{03B1}\u{03C2}",         // σας
        "\u{039F}\u{0394}\u{039F}\u{03A3}", // ΟΔΟΣ
        "\u{03BF}\u{03B4}\u{03BF}\u{03C2}", // οδος
        "\u{03B8}",                         // θ
        "\u{03D1}",                         // ϑ folds to θ, lowercases to itself
        "\u{0398}",                         // Θ
        "\u{03F4}",                         // ϴ lowercases to θ
        "\u{00B5}",                         // micro sign folds to μ
        "\u{03BC}",
        "\u{039C}",
        "\u{00DF}", // ß uppercases to SS
        "\u{1E9E}", // ẞ lowercases to ß
        "STRASSE",
        "Stra\u{00DF}e",
        "STRA\u{1E9E}E",
        "\u{FB00}", // ﬀ uppercases to FF
        "FF",
        "\u{01C4}", // Ǆ
        "\u{01C5}", // ǅ
        "\u{01C6}", // ǆ
        "caf\u{00E9}",
        "CAF\u{00C9}",
        "\u{01F0}", // ǰ uppercases to J + U+030C
        "\u{0149}", // ŉ uppercases to ʼN
        "error",
        "ERROR",
        "Error",
        "err or",
        "errxor",
        "ERR-OR",
        "100% done_now\\end",
        "1000 doneXnow\\end",
        "a\\",
        "a_b",
        "a!b",
        "AXB",
        "timeout after 1234ms",
        "TIMEOUT AFTER 9999MS",
        "prefix\nERROR\nsuffix",
        "a\nb",
        "\u{65E5}\u{672C}\u{8A9E} ERROR \u{30C6}\u{30B9}\u{30C8}",
        "\u{1F680} disk",
    ]
    .iter()
    .map(|s| Some((*s).to_owned()))
    .collect();
    // Out-of-line views and long rows for the SIMD kernels.
    values.push(Some(format!(
        "{}\u{0130}{}",
        "x".repeat(40),
        "y".repeat(20)
    )));
    values.push(Some(format!(
        "prefix \u{017F} suffix long enough for an out-of-line view {}",
        "z".repeat(30)
    )));
    values.push(Some(format!("{}ERROR{}", "x".repeat(33), "y".repeat(33))));
    values.push(Some(format!("{}error kelvin", "q".repeat(50))));
    values.insert(0, None);
    values.insert(values.len() / 2, None);
    values.push(None);
    values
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

/// Builds an array of `dt`. Dictionaries get both NULL keys and keys pointing
/// at a NULL dictionary value.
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
                        let existing = dict_values
                            .iter()
                            .position(|v| v.as_deref() == Some(s.as_str()));
                        let index = existing.unwrap_or_else(|| {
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

/// Registers `t(id, s <dt> NULL, nn Utf8 NOT NULL)`.
fn register_values(ctx: &SessionContext, name: &str, dt: &DataType, values: &[Option<String>]) {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", dt.clone(), true),
        Field::new("nn", DataType::Utf8, false),
    ]));
    let mut batches = Vec::new();
    for (chunk_index, chunk) in values.chunks(13).enumerate() {
        let base = (chunk_index * 13) as i32;
        let ids = Arc::new(Int32Array::from_iter_values(
            base..base + chunk.len() as i32,
        )) as ArrayRef;
        let non_null: Vec<Option<String>> = chunk
            .iter()
            .map(|v| Some(v.clone().unwrap_or_default()))
            .collect();
        batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    ids,
                    array_of(dt, chunk),
                    plain_array(&DataType::Utf8, &non_null),
                ],
            )
            .unwrap(),
        );
    }
    ctx.register_table(
        name,
        Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
    )
    .unwrap();
}

/// Sorted `(id, rendered value)` rows of a result plus the schema, or the
/// error text.
async fn run_sql(ctx: &SessionContext, sql: &str) -> std::result::Result<Vec<String>, String> {
    let df = ctx.sql(sql).await.map_err(|e| e.to_string())?;
    let schema = format!("{:?}", df.schema().as_arrow());
    let batches = df.collect().await.map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for batch in &batches {
        let ids = batch.column(0).as_primitive::<Int32Type>();
        for row in 0..batch.num_rows() {
            let mut rendered = format!("{:08}", ids.value(row));
            for column in batch.columns().iter().skip(1) {
                let cell =
                    datafusion::arrow::util::display::array_value_to_string(column, row).unwrap();
                rendered.push('|');
                rendered.push_str(if column.is_null(row) { "NULL" } else { &cell });
            }
            rows.push(rendered);
        }
    }
    rows.sort();
    // The schema line also proves output names and nullability are preserved.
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

/// Runs `sql` in every mode and asserts identical output (rows, schema or
/// error text).
async fn assert_same_everywhere(sessions: &[(Mode, SessionContext)], sql: &str, context: &str) {
    let expected = run_sql(&sessions[0].1, sql).await;
    for (mode, ctx) in &sessions[1..] {
        assert_eq!(
            expected,
            run_sql(ctx, sql).await,
            "{mode:?} differs from {:?} for `{sql}` ({context})",
            sessions[0].0
        );
    }
}

fn sessions_for(dt: &DataType, values: &[Option<String>]) -> Vec<(Mode, SessionContext)> {
    [Mode::Stock, Mode::Fork, Mode::TextOnly, Mode::Full]
        .into_iter()
        .map(|mode| {
            let ctx = make_session(mode, 7);
            register_values(&ctx, "t", dt, values);
            (mode, ctx)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// lower / upper LIKE: SQL differential
// ---------------------------------------------------------------------------

/// `(predicate, rewritten)`: whether `TextFuncRewriteRule` must take it over.
const CASE_FOLD_CASES: &[(&str, bool)] = &[
    ("lower(s) LIKE '%error%'", true),
    ("lower(s) NOT LIKE '%error%'", true),
    ("lower(s) LIKE 'error'", true),
    ("lower(s) = 'error'", true),
    ("lower(s) <> 'error'", true),
    ("'error' = lower(s)", true),
    ("lower(s) = '\u{0130}stanbul'", false),
    ("lower(s) = 'i\u{0307}stanbul'", true),
    ("lower(s) = 'a_b'", true),
    ("lower(s) = '100% done_now\\end'", true),
    ("upper(s) = 'STRASSE'", true),
    ("upper(s) <> 'DISK FULL'", true),
    ("lower(s) LIKE '%disk%'", true),
    ("lower(s) LIKE '%kelvin%'", true),
    ("lower(s) LIKE 'k%'", true),
    ("lower(s) LIKE 'i%'", true),
    ("lower(s) LIKE '%istanbul'", true),
    ("lower(s) LIKE '_'", true),
    ("lower(s) NOT LIKE '_'", true),
    ("lower(s) LIKE '__'", true),
    ("lower(s) LIKE '_stanbul'", true),
    ("lower(s) LIKE '%i_%'", true),
    ("lower(s) LIKE '%s%'", true),
    ("lower(s) LIKE 's'", true),
    ("lower(s) LIKE '%k%'", true),
    ("lower(s) LIKE '%stra\u{00DF}e%'", true),
    ("lower(s) LIKE '%caf\u{00E9}%'", true),
    ("lower(s) LIKE '%\u{01C6}%'", true),
    ("lower(s) LIKE '%\u{0307}%'", true),
    ("lower(s) LIKE 'i\u{0307}%'", true),
    ("lower(s) LIKE '%\u{03BF}\u{03B4}\u{03BF}%'", true),
    ("lower(s) LIKE '%\\_%'", true),
    ("lower(s) LIKE '100\\%%'", true),
    ("lower(s) LIKE '%'", false), // simplified to a NULL test
    ("lower(s) LIKE ''", true),
    ("lower(s) LIKE 'a\\'", true),
    ("lower(s) LIKE '%a!_b%' ESCAPE '!'", true),
    ("lower(s) LIKE '%err%or%'", true),
    ("lower(s) LIKE '%timeout after ____ms'", true),
    ("lower(lower(s)) LIKE '%error%'", true),
    ("lower(concat(s, 'X')) LIKE '%rx'", true),
    ("upper(s) LIKE '%ERROR%'", true),
    ("upper(s) NOT LIKE '%ERROR%'", true),
    ("upper(s) LIKE 'STRASSE'", true),
    ("upper(s) LIKE '%SS%'", true),
    ("upper(s) LIKE '_'", true),
    ("upper(s) LIKE '__'", true),
    ("upper(s) LIKE '%K%'", true),
    ("upper(s) LIKE '%S%'", true),
    ("upper(s) LIKE 'I%'", true),
    ("upper(s) LIKE '%DI_K%'", true),
    ("upper(s) LIKE '%FF%'", true),
    ("upper(s) LIKE '%100\\%%'", true),
    ("upper(s) LIKE '%'", false),
    // Declined: the pattern's case cannot match the function's output, or
    // the orbit of a literal contains characters `lower` does not map to it.
    ("lower(s) LIKE '%Error%'", false),
    ("lower(s) LIKE '%ERROR%'", false),
    ("lower(s) NOT LIKE '%ERROR%'", false),
    ("lower(s) LIKE '%\u{03C3}%'", false),
    ("lower(s) LIKE '%\u{03C2}%'", false),
    ("lower(s) LIKE '%\u{03BF}\u{03B4}\u{03BF}\u{03C2}%'", false),
    ("lower(s) LIKE '%\u{03B8}%'", false),
    ("lower(s) LIKE '%\u{00B5}%'", false),
    ("lower(s) LIKE '%\u{03BC}%'", false),
    ("lower(s) LIKE '%\u{017F}%'", false),
    ("lower(s) LIKE '%\u{0130}%'", false),
    ("lower(s) LIKE '%\u{212A}%'", false),
    ("lower(s) LIKE '%\u{A7CF}%'", false),
    ("lower(s) = '\u{A7CF}x'", false),
    ("upper(s) LIKE '%error%'", false),
    ("upper(s) LIKE '%Error%'", false),
    ("upper(s) LIKE '%\u{00C9}%'", false),
    ("upper(s) LIKE '%\u{00DF}%'", false),
    ("upper(s) LIKE '%\u{1E9E}%'", false),
    // Declined: not a case-sensitive constant pattern.
    ("lower(s) ILIKE '%error%'", false),
    ("upper(s) ILIKE '%error%'", false),
    ("lower(s) LIKE s", false),
    ("lower(s) LIKE NULL", false),
    ("lower(s) LIKE CAST(NULL AS VARCHAR)", false),
    ("lower(s) SIMILAR TO '%error%'", false),
    ("lower(s) = 'Error'", false),
    ("upper(s) = 'error'", false),
    ("lower(s) = s", false),
    ("lower(s) > 'error'", false),
    ("lower(s) = NULL", false),
];

#[tokio::test]
async fn lower_and_upper_like_match_stock_on_every_type_in_filters_and_projections() {
    let values = corpus_values();
    for dt in all_types() {
        let sessions = sessions_for(&dt, &values);
        let full = &sessions[3].1;
        for &(predicate, rewritten) in CASE_FOLD_CASES {
            let context = format!("{dt}");
            // Stock DataFusion rejects `ESCAPE '<c>'` other than the backslash;
            // the fork (CompiledILikeRule) runs it, so compare with the fork.
            let baseline = if predicate.contains("ESCAPE") { 1 } else { 0 };
            for sql in [
                format!("SELECT id FROM t WHERE {predicate}"),
                format!("SELECT id FROM t WHERE NOT ({predicate})"),
                format!("SELECT id, {predicate} FROM t"),
                format!("SELECT id, {predicate} AS m FROM t WHERE id % 3 <> 1"),
                format!("SELECT CAST(count(*) AS INT) AS id FROM t WHERE {predicate}"),
            ] {
                assert_same_everywhere(&sessions[baseline..], &sql, &context).await;
            }
            let plan = explain(full, &format!("SELECT id FROM t WHERE {predicate}")).await;
            let has_udf = plan.contains("compiled_lower_") || plan.contains("compiled_upper_");
            assert_eq!(
                has_udf, rewritten,
                "rewrite expectation for `{predicate}` on {dt}:\n{plan}"
            );
        }
    }
}

#[tokio::test]
async fn lower_like_on_dictionary_unwraps_to_the_dictionary_column() {
    let dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
    let ctx = make_session(Mode::Full, 7);
    register_values(&ctx, "t", &dt, &corpus_values());
    let plan = explain(&ctx, "SELECT id FROM t WHERE lower(s) LIKE '%error%'").await;
    assert!(
        plan.contains("compiled_lower_like(t.s") || plan.contains("compiled_lower_like(s@"),
        "{plan}"
    );
}

#[tokio::test]
async fn rewrite_is_idempotent_and_keeps_output_names() {
    let ctx = make_session(Mode::Full, 7);
    register_values(&ctx, "t", &DataType::Utf8View, &corpus_values());
    let sql = "SELECT lower(s) LIKE '%error%', upper(s) NOT LIKE 'ERR%', \
               regexp_count(s, 'e.r') > 0, regexp_match(s, 'k+') IS NOT NULL FROM t";
    let df = ctx.sql(sql).await.unwrap();
    let names: Vec<String> = df
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let stock = make_session(Mode::Stock, 7);
    register_values(&stock, "t", &DataType::Utf8View, &corpus_values());
    let stock_names: Vec<String> = stock
        .sql(sql)
        .await
        .unwrap()
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    assert_eq!(names, stock_names);

    // Running the rule again on its own output changes nothing.
    let optimized = df.into_optimized_plan().unwrap();
    let again = TextFuncRewriteRule
        .rewrite(
            optimized.clone(),
            &datafusion::optimizer::OptimizerContext::new(),
        )
        .unwrap();
    assert!(!again.transformed);
    assert_eq!(again.data, optimized);
}

// ---------------------------------------------------------------------------
// lower / upper LIKE: Unicode proofs
// ---------------------------------------------------------------------------

fn all_scalars() -> impl Iterator<Item = char> {
    (0..=0x10FFFFu32).filter_map(char::from_u32)
}

/// A pattern that matches exactly the one-character string `c`.
fn literal_pattern(c: char) -> String {
    match c {
        '%' | '_' | '\\' => format!("\\{c}"),
        c => c.to_string(),
    }
}

fn orbit(c: char) -> Vec<char> {
    simple_fold_orbit(c).unwrap()
}

#[test]
fn every_scalar_but_dotted_capital_i_lowercases_to_one_char_of_its_own_fold_orbit() {
    let mut multi = Vec::new();
    let mut skewed = Vec::new();
    for y in all_scalars() {
        let lower: Vec<char> = y.to_lowercase().collect();
        // `str::to_lowercase` agrees with the per-character mapping on a
        // one-character string (the final-sigma rule needs a preceding letter).
        assert_eq!(
            y.to_string().to_lowercase(),
            lower.iter().collect::<String>(),
            "U+{:04X}",
            y as u32
        );
        match lower.as_slice() {
            [l] if orbit(*l).contains(&y) => {}
            [l] => {
                // std knows a case pair `regex` does not: the rule must reject
                // patterns with that lowercase as a literal.
                assert!(
                    LOWERCASE_FOLD_SKEW.binary_search(l).is_ok(),
                    "U+{:04X} lowercases to U+{:04X} outside its fold orbit",
                    y as u32,
                    *l as u32
                );
                assert!(!l.is_ascii());
                assert_eq!(case_fold_fallback(&format!("%{l}%"), CaseFn::Lower), None);
                skewed.push((y, *l));
            }
            _ => multi.push((y, lower)),
        }
    }
    assert_eq!(multi, vec![('\u{0130}', vec!['i', '\u{0307}'])]);
    // The skew table holds exactly those lowercases, and stays small.
    let mut lowers: Vec<char> = skewed.iter().map(|(_, l)| *l).collect();
    lowers.sort_unstable();
    lowers.dedup();
    assert_eq!(*LOWERCASE_FOLD_SKEW, lowers);
    assert!(skewed.len() < 64, "{skewed:?}");
    println!(
        "std/regex case-table skew: {:?}",
        skewed
            .iter()
            .map(|(y, l)| format!("U+{:04X}->U+{:04X}", *y as u32, *l as u32))
            .collect::<Vec<_>>()
    );
    // Final sigma: the contextual lowercase of Σ is in the same orbit too.
    assert!(orbit('\u{03C2}').contains(&'\u{03A3}'));
    assert_eq!("A\u{03A3}".to_lowercase(), "a\u{03C2}");
    // Orbits are equivalence classes.
    for c in [
        'k', 's', 'i', '\u{03C3}', '\u{00DF}', '\u{01C5}', '\u{03B8}',
    ] {
        for y in orbit(c) {
            assert_eq!(orbit(y), orbit(c), "U+{:04X}", y as u32);
        }
    }
    // Neither guard character is in the orbit of anything else that matters.
    assert_eq!(orbit('\u{0130}'), vec!['\u{0130}']);
    assert_eq!(orbit('s'), vec!['S', 's', '\u{017F}']);
}

/// Exhaustive over every scalar value `y` and every one-character pattern that
/// could match it either way: `lower(y) LIKE c` and `y ILIKE c` agree whenever
/// the rule accepts `c` and `y` is not a fallback row, and `_` counts one
/// character.
#[test]
fn single_character_lower_like_decisions_agree_with_stock_for_every_scalar() {
    let mut checked = 0usize;
    for y in all_scalars() {
        let lower: String = y.to_lowercase().collect();
        let mut candidates = orbit(y);
        for l in lower.chars() {
            candidates.push(l);
            candidates.extend(orbit(l));
        }
        candidates.sort_unstable();
        candidates.dedup();
        let row = y.to_string();
        for c in candidates {
            let Some(fallback) = case_fold_fallback(&literal_pattern(c), CaseFn::Lower) else {
                continue;
            };
            if fallback.applies(row.as_bytes()) {
                continue;
            }
            let stock = lower == c.to_string();
            let folded = orbit(c).contains(&y);
            assert_eq!(
                stock, folded,
                "row U+{:04X}, pattern U+{:04X}",
                y as u32, c as u32
            );
            checked += 1;
        }
        let one = case_fold_fallback("_", CaseFn::Lower).unwrap();
        if !one.applies(row.as_bytes()) {
            assert_eq!(lower.chars().count(), 1, "U+{:04X}", y as u32);
        }
    }
    assert!(checked > 2_000, "{checked}");
}

#[test]
fn single_character_upper_like_decisions_agree_with_stock_on_ascii_rows() {
    for y in (0u8..=0x7F).map(char::from) {
        let upper: String = y.to_uppercase().collect();
        for c in (0u8..=0x7F).map(char::from) {
            if case_fold_fallback(&literal_pattern(c), CaseFn::Upper).is_none() {
                assert!(c.is_ascii_lowercase());
                continue;
            }
            assert_eq!(upper == c.to_string(), orbit(c).contains(&y), "{y:?} {c:?}");
        }
    }
}

#[test]
fn pattern_acceptance_follows_the_derived_condition() {
    let lower = |p: &str| case_fold_fallback(p, CaseFn::Lower);
    let upper = |p: &str| case_fold_fallback(p, CaseFn::Upper);
    let chars = |dotted_capital_i, long_s| {
        Some(Fallback::Chars {
            dotted_capital_i,
            long_s,
        })
    };
    assert_eq!(lower("%error%"), chars(false, false));
    assert_eq!(lower("%timeout%"), chars(true, false));
    assert_eq!(lower("%disk%"), chars(true, true));
    assert_eq!(lower("%sk%"), chars(false, true));
    assert_eq!(lower("%kelvin%"), chars(true, false));
    assert_eq!(lower("a_b"), chars(true, false));
    assert_eq!(lower("%\u{0307}%"), chars(true, false));
    assert_eq!(lower("%\\_%"), chars(false, false));
    assert_eq!(lower("%\\%%"), chars(false, false));
    assert_eq!(lower("%"), chars(false, false));
    assert_eq!(lower(""), chars(false, false));
    assert_eq!(lower("stra\u{00DF}e"), chars(false, true));
    assert_eq!(lower("\u{01C6}"), chars(false, false));
    assert_eq!(lower("caf\u{00E9}"), chars(false, false));
    for rejected in [
        "%Error%",
        "E",
        "\\E",
        "%\u{03C3}%",
        "%\u{03C2}%",
        "\u{03B8}",
        "\u{00B5}",
        "\u{03BC}",
        "\u{017F}",
        "\u{0130}",
        "\u{212A}",
        "\u{01C5}",
        "\u{1E9E}",
        "\u{00C9}",
        // Lowercase targets std knows but `regex`'s fold tables do not link
        // (`LOWERCASE_FOLD_SKEW`): U+A7CE -> U+A7CF, U+16EA0 -> U+16EBB.
        "\u{A7CF}",
        "%\u{16EBB}%",
    ] {
        assert_eq!(lower(rejected), None, "{rejected:?}");
    }
    assert!(LOWERCASE_FOLD_SKEW.contains(&'\u{A7CF}'));
    assert!(LOWERCASE_FOLD_SKEW.contains(&'\u{16EBB}'));
    assert_eq!(upper("%ERROR%"), Some(Fallback::NonAscii));
    assert_eq!(upper("%_%\\%"), Some(Fallback::NonAscii));
    assert_eq!(upper("123"), Some(Fallback::NonAscii));
    for rejected in [
        "%error%", "E%r", "\u{00C9}", "\u{00DF}", "\u{212A}", "\u{0130}",
    ] {
        assert_eq!(upper(rejected), None, "{rejected:?}");
    }

    // Exhaustively: an accepted literal's whole orbit (bar the fallback
    // characters) lowercases to it.
    for c in all_scalars() {
        if lower(&literal_pattern(c)).is_some() {
            for y in orbit(c) {
                assert!(
                    y == '\u{017F}' || y == '\u{0130}' || lowercases_to(y, c),
                    "U+{:04X} accepted but U+{:04X} lowercases elsewhere",
                    c as u32,
                    y as u32
                );
            }
        }
    }
}

fn udf_for(pattern: &str, case_fn: CaseFn, negated: bool) -> Option<CaseFoldLikeUdf> {
    let fallback = case_fold_fallback(pattern, case_fn)?;
    Some(CaseFoldLikeUdf {
        pattern: pattern.to_owned(),
        case_fn,
        negated,
        fallback,
        folded: get_or_compile_matcher(pattern, true).ok()?,
        exact: get_or_compile_matcher(pattern, false).ok()?,
        signature: Signature::user_defined(Volatility::Immutable),
    })
}

/// DataFusion's `lower` / `upper`: `str::to_lowercase` / `str::to_uppercase`
/// per row (its ASCII fast path gives the same strings).
fn stock_convert(rows: &[Option<String>], case_fn: CaseFn) -> StringArray {
    rows.iter()
        .map(|row| {
            row.as_deref().map(|s| match case_fn {
                CaseFn::Lower => s.to_lowercase(),
                CaseFn::Upper => s.to_uppercase(),
            })
        })
        .collect()
}

/// Arrow's `like` / `nlike` on already converted rows.
fn stock_like(converted: &StringArray, pattern: &str, negated: bool) -> Vec<Option<bool>> {
    let pattern = Scalar::new(StringArray::from(vec![pattern]));
    let result = if negated {
        nlike(converted, &pattern)
    } else {
        like(converted, &pattern)
    }
    .unwrap();
    result.iter().collect()
}

/// Stock `<case_fn>(rows) [NOT] LIKE pattern`.
fn stock_case_like(
    rows: &[Option<String>],
    pattern: &str,
    case_fn: CaseFn,
    negated: bool,
) -> Vec<Option<bool>> {
    stock_like(&stock_convert(rows, case_fn), pattern, negated)
}

fn udf_result(udf: &CaseFoldLikeUdf, array: &dyn Array) -> Vec<Option<bool>> {
    udf.eval_array(array).unwrap().iter().collect()
}

/// End to end over every scalar value as its own row (plus NULL), on the real
/// kernels, for one-character and short patterns.
#[test]
fn lower_and_upper_like_udfs_match_stock_on_every_scalar_value() {
    let mut rows: Vec<Option<String>> = all_scalars().map(|c| Some(c.to_string())).collect();
    rows.push(None);
    rows.push(Some(String::new()));
    let utf8 = StringArray::from(rows.iter().map(|r| r.as_deref()).collect::<Vec<_>>());
    let view = StringViewArray::from(rows.iter().map(|r| r.as_deref()).collect::<Vec<_>>());
    let cases: &[(&str, CaseFn)] = &[
        ("_", CaseFn::Lower),
        ("__", CaseFn::Lower),
        ("%", CaseFn::Lower),
        ("i", CaseFn::Lower),
        ("i%", CaseFn::Lower),
        ("k", CaseFn::Lower),
        ("s", CaseFn::Lower),
        ("\u{00DF}", CaseFn::Lower),
        ("\u{00E9}", CaseFn::Lower),
        ("\u{01C6}", CaseFn::Lower),
        ("\u{0307}", CaseFn::Lower),
        ("%\u{0307}", CaseFn::Lower),
        ("\u{03B1}", CaseFn::Lower),
        ("_", CaseFn::Upper),
        ("__", CaseFn::Upper),
        ("S", CaseFn::Upper),
        ("SS", CaseFn::Upper),
        ("K", CaseFn::Upper),
        ("I", CaseFn::Upper),
        ("%S%", CaseFn::Upper),
        ("F_", CaseFn::Upper),
    ];
    let lowered = stock_convert(&rows, CaseFn::Lower);
    let uppered = stock_convert(&rows, CaseFn::Upper);
    for &(pattern, case_fn) in cases {
        let converted = match case_fn {
            CaseFn::Lower => &lowered,
            CaseFn::Upper => &uppered,
        };
        for negated in [false, true] {
            let udf = udf_for(pattern, case_fn, negated).expect(pattern);
            let expected = stock_like(converted, pattern, negated);
            assert_eq!(
                udf_result(&udf, &utf8),
                expected,
                "{pattern:?} {case_fn:?} Utf8"
            );
            assert_eq!(
                udf_result(&udf, &view),
                expected,
                "{pattern:?} {case_fn:?} view"
            );
        }
    }
}

#[test]
fn null_empty_sliced_and_scalar_inputs() {
    let udf = udf_for("%i%", CaseFn::Lower, false).unwrap();
    let not_udf = udf_for("%i%", CaseFn::Lower, true).unwrap();

    assert_eq!(
        udf.eval_array(&StringArray::from(Vec::<&str>::new()))
            .unwrap()
            .len(),
        0
    );
    let nulls = udf.eval_array(&NullArray::new(3)).unwrap();
    assert_eq!(nulls.null_count(), 3);
    let all_null = StringArray::from(vec![None::<&str>, None]);
    assert_eq!(udf.eval_array(&all_null).unwrap().null_count(), 2);

    // A slice whose first offset is not 0, with the fallback row inside and
    // outside the slice.
    let rows = [
        Some("\u{0130}"),
        Some("x"),
        None,
        Some("\u{0130}"),
        Some("I"),
        Some("abc"),
    ];
    for dt in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
        let owned: Vec<Option<String>> = rows.iter().map(|r| r.map(str::to_owned)).collect();
        let array = plain_array(&dt, &owned);
        let sliced = array.slice(1, 4);
        let expected = stock_case_like(&owned[1..5], "%i%", CaseFn::Lower, false);
        assert_eq!(udf_result(&udf, sliced.as_ref()), expected, "{dt}");
        let expected = stock_case_like(&owned[1..5], "%i%", CaseFn::Lower, true);
        assert_eq!(udf_result(&not_udf, sliced.as_ref()), expected, "{dt}");
        let sliced = array.slice(1, 2);
        assert_eq!(
            udf_result(&udf, sliced.as_ref()),
            vec![Some(false), None],
            "{dt}: no fallback row in the slice"
        );
    }

    // Null rows keep a cleared value bit after patching.
    let patched = udf
        .eval_array(&StringArray::from(vec![None, Some("\u{0130}")]))
        .unwrap();
    assert!(!patched.values().value(0));
    assert_eq!(patched.iter().collect::<Vec<_>>(), vec![None, Some(true)]);

    for (scalar, expected) in [
        (ScalarValue::Utf8(Some("\u{0130}x".into())), Some(true)),
        (ScalarValue::LargeUtf8(Some("I".into())), Some(true)),
        (ScalarValue::Utf8View(Some("x".into())), Some(false)),
        (ScalarValue::Utf8(None), None),
        (ScalarValue::Null, None),
        (
            ScalarValue::Dictionary(
                Box::new(DataType::Int32),
                Box::new(ScalarValue::Utf8(Some("\u{0130}".into()))),
            ),
            Some(true),
        ),
    ] {
        assert_eq!(
            udf.eval_scalar(&scalar).unwrap(),
            ScalarValue::Boolean(expected),
            "{scalar:?}"
        );
    }
    assert!(udf.eval_scalar(&ScalarValue::Int32(Some(1))).is_err());
    assert!(udf.eval_array(&Int32Array::from(vec![1])).is_err());
}

#[test]
fn fallback_scan_finds_exactly_the_guard_characters() {
    let both = Fallback::Chars {
        dotted_capital_i: true,
        long_s: true,
    };
    let only_i = Fallback::Chars {
        dotted_capital_i: true,
        long_s: false,
    };
    let only_s = Fallback::Chars {
        dotted_capital_i: false,
        long_s: true,
    };
    let mut buf = [0u8; 4];
    for c in all_scalars() {
        let bytes = c.encode_utf8(&mut buf).as_bytes();
        assert_eq!(both.applies(bytes), c == '\u{0130}' || c == '\u{017F}');
        assert_eq!(only_i.applies(bytes), c == '\u{0130}');
        assert_eq!(only_s.applies(bytes), c == '\u{017F}');
        assert_eq!(Fallback::NonAscii.applies(bytes), !c.is_ascii());
    }
    // Lead bytes of other characters next to a guard tail do not count.
    assert!(!both.applies(&"\u{0131}\u{0130}".as_bytes()[..2]));
    assert!(both.applies("\u{0131}\u{0130}".as_bytes()));
    assert!(!both.applies(b"\xC4"));
    assert!(both.applies("x\u{017F}".as_bytes()));
}

// ---------------------------------------------------------------------------
// lower / upper LIKE: property tests
// ---------------------------------------------------------------------------

fn row_token() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "a",
        "b",
        "e",
        "i",
        "I",
        "k",
        "K",
        "s",
        "S",
        "r",
        "o",
        "x",
        "_",
        "%",
        "\\",
        " ",
        "\n",
        "\u{0130}",
        "\u{0131}",
        "\u{017F}",
        "\u{212A}",
        "\u{0307}",
        "\u{03A3}",
        "\u{03C3}",
        "\u{03C2}",
        "\u{00DF}",
        "\u{1E9E}",
        "\u{FB00}",
        "\u{01C4}",
        "\u{01C5}",
        "\u{01C6}",
        "\u{00E9}",
        "\u{00C9}",
        "\u{03B8}",
        "\u{03D1}",
        "\u{00B5}",
        "\u{03BC}",
        "\u{039C}",
        "\u{1F680}",
        "\u{01F0}",
        "\u{0149}",
        "\u{0390}",
        "error",
        "ERROR",
        "disk",
        "Kelvin",
        " \u{0130}stanbul ",
        "\u{03A3}\u{0391}\u{03A3}",
    ])
}

fn row() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        1 => Just(None),
        8 => prop::collection::vec(row_token(), 0..8).prop_map(|t| Some(t.concat())),
    ]
}

fn pattern_token() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "%",
        "%",
        "_",
        "a",
        "e",
        "i",
        "k",
        "s",
        "r",
        "o",
        "x",
        "I",
        "K",
        "S",
        "E",
        "R",
        "\\%",
        "\\_",
        "\\\\",
        "\\",
        "\u{00DF}",
        "\u{00E9}",
        "\u{03C3}",
        "\u{03C2}",
        "\u{01C6}",
        "\u{0307}",
        "\u{0130}",
        "\u{017F}",
        "\u{212A}",
        "error",
        "ERROR",
        "SS",
        " ",
        "\u{03B1}",
        "\u{1F680}",
    ])
}

fn pattern() -> impl Strategy<Value = String> {
    prop::collection::vec(pattern_token(), 0..6).prop_map(|t| t.concat())
}

fn arrays_of_every_type(rows: &[Option<String>]) -> Vec<ArrayRef> {
    all_types().iter().map(|dt| array_of(dt, rows)).collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn random_rows_and_patterns_match_stock(
        rows in prop::collection::vec(row(), 1..40),
        pattern in pattern(),
        upper in any::<bool>(),
        negated in any::<bool>(),
    ) {
        let case_fn = if upper { CaseFn::Upper } else { CaseFn::Lower };
        if let Some(udf) = udf_for(&pattern, case_fn, negated) {
            let expected = stock_case_like(&rows, &pattern, case_fn, negated);
            for array in arrays_of_every_type(&rows) {
                prop_assert_eq!(
                    udf_result(&udf, array.as_ref()),
                    expected.clone(),
                    "{:?} {:?} {:?} {}",
                    rows,
                    pattern,
                    case_fn,
                    array.data_type()
                );
            }
        }
    }

    #[test]
    fn case_conversion_matches_std(
        text in prop::collection::vec(row_token(), 0..12).prop_map(|t| t.concat()),
    ) {
        let mut out = String::from("stale");
        convert_case_into(CaseFn::Lower, &text, &mut out);
        prop_assert_eq!(&out, &text.to_lowercase());
        convert_case_into(CaseFn::Upper, &text, &mut out);
        prop_assert_eq!(&out, &text.to_uppercase());
    }

    #[test]
    fn untrusted_patterns_never_panic(raw in prop::collection::vec(any::<char>(), 0..32)) {
        let pattern: String = raw.into_iter().collect();
        for case_fn in [CaseFn::Lower, CaseFn::Upper] {
            if let Some(udf) = udf_for(&pattern, case_fn, false) {
                let rows = corpus_values();
                let expected = stock_case_like(&rows, &pattern, case_fn, false);
                let array = plain_array(&DataType::Utf8View, &rows);
                prop_assert_eq!(udf_result(&udf, array.as_ref()), expected);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Regex functions: SQL differential
// ---------------------------------------------------------------------------

const REGEX_PATTERNS: &[&str] = &[
    "timeout after [0-9]{4}ms",
    "error",
    "ERROR",
    "^$",
    "",
    "a.b",
    "k+",
    "\\berror\\b",
    "(?i)kelvin",
    "^(e|E)rr",
    "\u{212A}",
    "(",
    "[",
];

const FLAG_CHOICES: &[Option<&str>] = &[
    None,
    Some("i"),
    Some("s"),
    Some("is"),
    Some(""),
    Some("g"),
    Some("q"),
    Some("-i"),
];

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The predicate shapes, for one pattern and optional flags: `(sql, shape)`.
fn regex_predicates(p: &str, flags: Option<&str>) -> Vec<String> {
    let p = quote(p);
    let mut out = Vec::new();
    match flags {
        None => {
            out.push(format!("regexp_match(s, {p}) IS NOT NULL"));
            out.push(format!("regexp_match(s, {p}) IS NULL"));
            out.push(format!("regexp_like(s, {p})"));
            out.push(format!("regexp_count(s, {p}) > 0"));
            out.push(format!("regexp_count(s, {p}) = 0"));
            out.push(format!("regexp_count(s, {p}, 1) >= 1"));
            out.push(format!("regexp_instr(s, {p}) > 0"));
            out.push(format!("0 = regexp_instr(s, {p}, 1, 1)"));
        }
        Some(f) => {
            let f = quote(f);
            out.push(format!("regexp_match(s, {p}, {f}) IS NOT NULL"));
            out.push(format!("regexp_match(s, {p}, {f}) IS NULL"));
            out.push(format!("regexp_like(s, {p}, {f})"));
            out.push(format!("NOT regexp_like(s, {p}, {f})"));
            out.push(format!("regexp_count(s, {p}, 1, {f}) <> 0"));
            out.push(format!("regexp_count(s, {p}, 1, {f}) < 1"));
            out.push(format!("regexp_instr(s, {p}, 1, 1, {f}) > 0"));
            out.push(format!("1 > regexp_instr(s, {p}, 1, 1, {f}, 0)"));
        }
    }
    out
}

/// The regex text the function compiles for `predicate` (one of
/// [`regex_predicates`]).
fn function_regex_text(predicate: &str, pattern: &str, flags: Option<&str>) -> String {
    let count_rules = predicate.contains("regexp_count") || predicate.contains("regexp_instr");
    match flags {
        None => pattern.to_owned(),
        Some("") if count_rules => pattern.to_owned(),
        Some(f) => format!("(?{f}){pattern}"),
    }
}

#[tokio::test]
async fn regex_functions_match_stock_on_every_type_including_errors() {
    let values = corpus_values();
    for dt in all_types() {
        let sessions: Vec<(Mode, SessionContext)> = sessions_for(&dt, &values)
            .into_iter()
            .filter(|(mode, _)| *mode != Mode::Fork)
            .collect();
        let full = &sessions[2].1;
        // Every pattern and flag on one type, a cross-section on the others.
        let (patterns, flag_choices) = if dt == DataType::Utf8View {
            (REGEX_PATTERNS, FLAG_CHOICES)
        } else {
            (&REGEX_PATTERNS[..4], &FLAG_CHOICES[..5])
        };
        for &pattern in patterns {
            for &flags in flag_choices {
                for predicate in regex_predicates(pattern, flags) {
                    let context = format!("{dt}");
                    for sql in [
                        format!("SELECT id FROM t WHERE {predicate}"),
                        format!("SELECT id, {predicate} FROM t"),
                    ] {
                        assert_same_everywhere(&sessions, &sql, &context).await;
                    }
                    // DataFusion's simplifier already lowers regexp_like with
                    // no, empty or 'i' flags to an operator.
                    if predicate.contains("regexp_like")
                        && matches!(flags, None | Some("") | Some("i"))
                    {
                        continue;
                    }
                    // Valid patterns and flags are always rewritten; invalid
                    // ones keep the function (and its error).
                    let valid = flags.is_none_or(|f| !f.contains('g'))
                        && Regex::new(&function_regex_text(&predicate, pattern, flags)).is_ok();
                    let df = full
                        .sql(&format!("SELECT id FROM t WHERE {predicate}"))
                        .await
                        .unwrap();
                    let plan = format!("{}", df.into_optimized_plan().unwrap().display_indent());
                    assert_eq!(
                        !plan.contains("regexp_"),
                        valid,
                        "`{predicate}` on {dt}: rewritten iff valid:\n{plan}"
                    );
                }
            }
        }
    }
}

/// Shapes that do not mean "matches" / "does not match" are left alone.
#[tokio::test]
async fn regex_shapes_that_are_not_match_tests_are_left_alone() {
    let values = corpus_values();
    let sessions = sessions_for(&DataType::Utf8View, &values);
    let full = &sessions[3].1;
    for predicate in [
        "regexp_count(s, 'e') > 1",
        "regexp_count(s, 'e') >= 2",
        "regexp_count(s, 'e') = 1",
        "regexp_count(s, 'e') > -1",
        "regexp_count(s, 'e') <> 1",
        "regexp_count(s, 'e', 2) > 0",
        "regexp_count(s, 'e', 0) > 0",
        "regexp_count(s, 'e', 1, NULL) > 0",
        "regexp_count(s, s) > 0",
        "regexp_count(s, NULL) > 0",
        "regexp_count(s, 'e') > id",
        "regexp_count(s, 'e') + 1 > 1",
        "regexp_instr(s, 'e') > 1",
        "regexp_instr(s, 'e', 2) > 0",
        "regexp_instr(s, 'e', 1, 2) > 0",
        "regexp_instr(s, 'e', 1, 0) > 0",
        "regexp_instr(s, '(e)', 1, 1, '', 1) > 0",
        "regexp_instr(s, 'e', 1, 1, NULL) > 0",
        "regexp_match(s, 'e') IS NOT DISTINCT FROM NULL",
        "regexp_match(s, s) IS NOT NULL",
        "regexp_match(s, 'e', NULL) IS NOT NULL",
        "regexp_match(s, NULL) IS NOT NULL",
        "regexp_match(s, 'e')[1] = 'e'",
        "regexp_like(s, s, 's')",
        "regexp_like(s, 'e', NULL)",
        "regexp_like(s, 'e', s)",
        "regexp_replace(s, 'e', 'x') = 'x'",
    ] {
        for sql in [
            format!("SELECT id FROM t WHERE {predicate}"),
            format!("SELECT id, {predicate} FROM t"),
        ] {
            assert_same_everywhere(&sessions, &sql, "Utf8View").await;
        }
        if let Ok(df) = full
            .sql(&format!("SELECT id FROM t WHERE {predicate}"))
            .await
            && let Ok(plan) = df.into_optimized_plan()
        {
            let plan = format!("{}", plan.display_indent());
            assert!(
                plan.contains("regexp_"),
                "`{predicate}` must not be rewritten:\n{plan}"
            );
        }
    }
}

/// A projection over a non-nullable column keeps the function, because the
/// operator would report a non-nullable column where the function reports a
/// nullable one; the same predicate in a filter is rewritten.
#[tokio::test]
async fn projections_keep_their_schema_nullability() {
    let values = corpus_values();
    let sessions = sessions_for(&DataType::Utf8, &values);
    let full = &sessions[3].1;
    for predicate in [
        "regexp_like(nn, 'e.r', 's')",
        "regexp_count(nn, 'e.r') > 0",
        "regexp_instr(nn, 'e.r') = 0",
    ] {
        let projection = format!("SELECT id, {predicate} FROM t");
        let filter = format!("SELECT id FROM t WHERE {predicate}");
        assert_same_everywhere(&sessions, &projection, "nn").await;
        assert_same_everywhere(&sessions, &filter, "nn").await;
        let plan = explain(full, &projection).await;
        assert!(plan.contains("regexp_"), "{plan}");
        let plan = explain(full, &filter).await;
        assert!(!plan.contains("regexp_"), "{plan}");
        assert!(plan.contains("compiled_regex_"), "{plan}");
    }
    // `IS NOT NULL` -> `IS TRUE` is non-nullable either way.
    let plan = explain(full, "SELECT id, regexp_match(nn, 'e') IS NOT NULL FROM t").await;
    assert!(plan.contains("compiled_regex_match"), "{plan}");
    // `lower(...) LIKE` reports nullable like the stock expression.
    let sql = "SELECT id, lower(nn) LIKE '%e%' FROM t";
    assert_same_everywhere(&sessions, sql, "nn").await;
    assert!(explain(full, sql).await.contains("compiled_lower_like"));
}

#[tokio::test]
async fn regex_functions_become_compiled_operators() {
    let ctx = make_session(Mode::Full, 7);
    register_values(&ctx, "t", &DataType::Utf8View, &corpus_values());
    for (predicate, expected) in [
        (
            "regexp_match(s, 'e.r') IS NOT NULL",
            "compiled_regex_match(t.s",
        ),
        ("regexp_match(s, 'e.r') IS NULL", "compiled_regex_match(t.s"),
        (
            "regexp_match(s, 'e.r', 'i') IS NOT NULL",
            "compiled_regex_imatch(t.s",
        ),
        ("regexp_like(s, 'e.r', 's')", "compiled_regex_match(t.s"),
        ("regexp_like(s, 'e.r', 'i')", "compiled_regex_imatch(t.s"),
        ("regexp_count(s, 'e.r') > 0", "compiled_regex_match(t.s"),
        ("regexp_count(s, 'e.r') = 0", "compiled_regex_not_match(t.s"),
        (
            "regexp_count(s, 'e.r', 1, 'i') = 0",
            "compiled_regex_not_imatch(t.s",
        ),
        (
            "regexp_count(s, 'e.r', 1, '') > 0",
            "compiled_regex_match(t.s",
        ),
        ("regexp_instr(s, 'e.r') > 0", "compiled_regex_match(t.s"),
        (
            "regexp_instr(s, 'e.r', 1, 1, 'is', 0) > 0",
            "compiled_regex_match(t.s",
        ),
        ("regexp_match(s, 'e.r', 's') IS NOT NULL", "IS TRUE"),
    ] {
        let plan = explain(&ctx, &format!("SELECT id FROM t WHERE {predicate}")).await;
        assert!(
            plan.contains(expected),
            "`{predicate}`: expected `{expected}`:\n{plan}"
        );
        assert!(!plan.contains("regexp_"), "`{predicate}`:\n{plan}");
    }
}

// ---------------------------------------------------------------------------
// Regex functions: property test
// ---------------------------------------------------------------------------

fn regex_piece() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "a", "e", "k", "s", "r", "error", "ERROR", ".", ".*", "^", "$", "[0-9]", "\\d", "(", ")",
        "|", "?", "+", "{2}", "\\b", "\u{212A}", "\u{017F}", "\u{0130}", "(?i)", "\\", "[",
    ])
}

fn flags() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        1 => Just(None),
        3 => prop::collection::vec(
            prop::sample::select(vec!['i', 'm', 's', 'U', 'x', 'R', 'g', 'q', '-']),
            0..3,
        )
        .prop_map(|f| Some(f.into_iter().collect())),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn random_regex_function_calls_match_stock(
        pieces in prop::collection::vec(regex_piece(), 0..5),
        flags in flags(),
        shape in 0usize..8,
        dict in any::<bool>(),
    ) {
        let pattern = pieces.concat();
        let predicate = regex_predicates(&pattern, flags.as_deref()).swap_remove(shape);
        let dt = if dict {
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
        } else {
            DataType::Utf8View
        };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let stock = make_session(Mode::Stock, 7);
            let full = make_session(Mode::Full, 7);
            register_values(&stock, "t", &dt, &corpus_values());
            register_values(&full, "t", &dt, &corpus_values());
            for sql in [
                format!("SELECT id FROM t WHERE {predicate}"),
                format!("SELECT id, {predicate} FROM t"),
            ] {
                prop_assert_eq!(run_sql(&stock, &sql).await, run_sql(&full, &sql).await, "{}", sql);
            }
            Ok(())
        })?;
    }

    #[test]
    fn random_lower_upper_sql_matches_stock(
        rows in prop::collection::vec(row(), 1..30),
        pattern in pattern(),
        upper in any::<bool>(),
        negated in any::<bool>(),
        dt_index in 0usize..6,
    ) {
        let dt = all_types()[dt_index].clone();
        let func = if upper { "upper" } else { "lower" };
        let not = if negated { "NOT " } else { "" };
        let predicate = format!("{func}(s) {not}LIKE {}", quote(&pattern));
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let stock = make_session(Mode::Stock, 4);
            let full = make_session(Mode::Full, 4);
            register_values(&stock, "t", &dt, &rows);
            register_values(&full, "t", &dt, &rows);
            for sql in [
                format!("SELECT id FROM t WHERE {predicate}"),
                format!("SELECT id, {predicate} FROM t"),
            ] {
                prop_assert_eq!(run_sql(&stock, &sql).await, run_sql(&full, &sql).await, "{}", sql);
            }
            Ok(())
        })?;
    }
}

// ---------------------------------------------------------------------------
// Parquet pushdown
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parquet_filter_pushdown_is_preserved() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("part.parquet");
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("msg", DataType::Utf8, true),
    ]));
    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(8))
        .build();
    let mut writer = ArrowWriter::try_new(
        std::fs::File::create(&file).unwrap(),
        Arc::clone(&schema),
        Some(props),
    )
    .unwrap();
    let values = corpus_values();
    let ids = Arc::new(Int32Array::from_iter_values(0..values.len() as i32)) as ArrayRef;
    writer
        .write(
            &RecordBatch::try_new(
                Arc::clone(&schema),
                vec![ids, plain_array(&DataType::Utf8, &values)],
            )
            .unwrap(),
        )
        .unwrap();
    writer.close().unwrap();

    let stock = make_session(Mode::Stock, 8);
    let full = make_session(Mode::Full, 8);
    let url = file.display().to_string();
    for ctx in [&stock, &full] {
        ctx.register_parquet("logs", &url, ParquetReadOptions::default())
            .await
            .unwrap();
    }
    for (predicate, expected_udf) in [
        ("lower(msg) LIKE '%error%'", "compiled_lower_like("),
        (
            "lower(msg) NOT LIKE '%istanbul%'",
            "compiled_lower_not_like(",
        ),
        ("upper(msg) LIKE '%DISK%'", "compiled_upper_like("),
        (
            "regexp_match(msg, 'e.r') IS NOT NULL",
            "compiled_regex_match(",
        ),
        ("regexp_like(msg, 'e.r', 'is')", "compiled_regex_match("),
        ("regexp_count(msg, 'e.r') > 0", "compiled_regex_match("),
        (
            "regexp_instr(msg, 'e.r', 1, 1, 'i') > 0",
            "compiled_regex_imatch(",
        ),
    ] {
        for sql in [
            format!("SELECT id FROM logs WHERE {predicate}"),
            format!("SELECT id, msg FROM logs WHERE {predicate}"),
        ] {
            let plan = explain(&full, &sql).await;
            let pushed = plan.split("predicate=").nth(1).unwrap_or_default();
            assert!(
                pushed.contains(expected_udf),
                "expected `{expected_udf}` in the Parquet predicate for `{sql}`:\n{plan}"
            );
            assert!(
                !plan.contains("FilterExec:"),
                "not pushed down: `{sql}`:\n{plan}"
            );
            assert_eq!(
                run_sql(&stock, &sql).await,
                run_sql(&full, &sql).await,
                "Parquet mismatch for `{sql}`"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Independent tester (fts round 2): adversarial differential tests
// ---------------------------------------------------------------------------

/// Deterministic xorshift64* so failures replay from `TFR_SEED`.
struct TesterRng(u64);

impl TesterRng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn tester_env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Every scalar value with any case behaviour: a different lowercase or
/// uppercase, or a non-trivial simple fold orbit.
static TESTER_CASED: Lazy<Vec<char>> = Lazy::new(|| {
    all_scalars()
        .filter(|&c| {
            let mut l = c.to_lowercase();
            let mut u = c.to_uppercase();
            let same_lower = l.next() == Some(c) && l.next().is_none();
            let same_upper = u.next() == Some(c) && u.next().is_none();
            !(same_lower && same_upper) || orbit(c).len() > 1
        })
        .collect()
});

/// Characters picked by hand: length-changing maps, final sigma, Turkish,
/// ligatures, combining marks, the std/regex skew pairs.
const TESTER_SPECIALS: &[&str] = &[
    "\u{0130}",
    "\u{0131}",
    "i\u{0307}",
    "\u{0307}",
    "\u{017F}",
    "\u{212A}",
    "\u{212B}",
    "\u{2126}",
    "\u{00DF}",
    "\u{1E9E}",
    "SS",
    "ss",
    "\u{FB01}",
    "\u{FB00}",
    "\u{FB05}",
    "\u{FB06}",
    "\u{0149}",
    "\u{01F0}",
    "\u{0390}",
    "\u{1FB3}",
    "\u{1FBC}",
    "\u{0345}",
    "\u{03B9}",
    "\u{1FBE}",
    "\u{03A3}",
    "\u{03C3}",
    "\u{03C2}",
    "\u{0391}\u{03A3}",
    "\u{0391}\u{03A3} ",
    "\u{0391}\u{03A3}\u{0391}",
    " \u{03A3} ",
    "\u{0391}.\u{03A3}",
    "\u{0391}\u{03A3}\u{0307}",
    "\u{01C4}",
    "\u{01C5}",
    "\u{01C6}",
    "\u{03D1}",
    "\u{03F4}",
    "\u{00B5}",
    "\u{A7CE}",
    "\u{A7CF}",
    "\u{A7D2}",
    "\u{A7D3}",
    "\u{A7D4}",
    "\u{A7D5}",
    "\u{16EA0}",
    "\u{16EBB}",
    "\u{13A0}",
    "\u{AB70}",
    "\u{1C90}",
    "\u{10D0}",
    "\u{10400}",
    "\u{10428}",
    "\u{1E900}",
    "\u{1E922}",
    "%",
    "_",
    "\\",
];

fn tester_random_char(rng: &mut TesterRng) -> char {
    match rng.below(10) {
        0..=3 => *rng.pick(TESTER_CASED.as_slice()),
        4..=6 => char::from(b'a' + rng.below(26) as u8),
        7 => char::from(b'A' + rng.below(26) as u8),
        8 => *rng.pick(&[' ', '.', '-', '1', '\n', '\u{1F680}', '\u{65E5}']),
        _ => rng.pick(TESTER_SPECIALS).chars().next().unwrap(),
    }
}

fn tester_random_row(rng: &mut TesterRng) -> Option<String> {
    if rng.below(12) == 0 {
        return None;
    }
    let mut s = String::new();
    let tokens = rng.below(9);
    for _ in 0..tokens {
        if rng.below(4) == 0 {
            s.push_str(rng.pick(TESTER_SPECIALS));
        } else {
            s.push(tester_random_char(rng));
        }
    }
    // Some rows long enough for out-of-line views and the SIMD kernels.
    if rng.below(8) == 0 {
        let pad = "x".repeat(16 + rng.below(40));
        s = format!("{pad}{s}{pad}");
    }
    Some(s)
}

/// A pattern literal that the function's output could plausibly contain.
fn tester_pattern_literal(rng: &mut TesterRng, case_fn: CaseFn) -> String {
    let c = tester_random_char(rng);
    let mapped: String = match (case_fn, rng.below(5)) {
        (_, 0) => c.to_string(),
        (CaseFn::Lower, _) => c.to_lowercase().collect(),
        (CaseFn::Upper, _) => c.to_uppercase().collect(),
    };
    mapped
        .chars()
        .map(literal_pattern)
        .collect::<Vec<_>>()
        .concat()
}

fn tester_random_pattern(rng: &mut TesterRng, case_fn: CaseFn) -> String {
    let mut p = String::new();
    for _ in 0..rng.below(6) {
        match rng.below(10) {
            0 | 1 => p.push('%'),
            2 => p.push('_'),
            3 => p.push_str(rng.pick(&["\\%", "\\_", "\\\\", "\\a", "\\A"])),
            _ => p.push_str(&tester_pattern_literal(rng, case_fn)),
        }
    }
    // A dangling escape now and then.
    if rng.below(40) == 0 {
        p.push('\\');
    }
    p
}

fn tester_arrays(rows: &[Option<String>]) -> Vec<ArrayRef> {
    [
        DataType::Utf8,
        DataType::LargeUtf8,
        DataType::Utf8View,
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
    ]
    .iter()
    .map(|dt| array_of(dt, rows))
    .collect()
}

/// Massive randomized differential of the real kernels against stock
/// `str::to_{lower,upper}case` + Arrow `like`. `TFR_ITERS` scales it up.
#[test]
fn tester_massive_random_case_fold_differential() {
    let iters = tester_env("TFR_ITERS", 4_000);
    let mut rng = TesterRng(tester_env("TFR_SEED", 0x5EED_CAFE_F00D_0001) | 1);
    let (mut accepted, mut fallback_rows, mut compared_rows) = (0u64, 0u64, 0u64);
    for iter in 0..iters {
        let case_fn = if rng.below(3) == 0 {
            CaseFn::Upper
        } else {
            CaseFn::Lower
        };
        let negated = rng.below(4) == 0;
        let pattern = tester_random_pattern(&mut rng, case_fn);
        let Some(udf) = udf_for(&pattern, case_fn, negated) else {
            continue;
        };
        accepted += 1;
        let rows: Vec<Option<String>> = (0..48).map(|_| tester_random_row(&mut rng)).collect();
        let expected = stock_case_like(&rows, &pattern, case_fn, negated);
        fallback_rows += rows
            .iter()
            .flatten()
            .filter(|r| udf.fallback.applies(r.as_bytes()))
            .count() as u64;
        for array in tester_arrays(&rows) {
            compared_rows += rows.len() as u64;
            assert_eq!(
                udf_result(&udf, array.as_ref()),
                expected,
                "iter {iter}: {case_fn:?} negated={negated} pattern={pattern:?} on {}\nrows={rows:?}",
                array.data_type()
            );
        }
    }
    println!(
        "tester random differential: {iters} patterns, {accepted} accepted, \
         {compared_rows} row verdicts compared, {fallback_rows} fallback rows"
    );
    assert!(
        accepted * 5 >= iters,
        "too few accepted patterns: {accepted}"
    );
}

/// Exhaustive over every cased scalar `c` as a pattern literal, in every
/// kernel shape (exact, prefix, suffix, contains, literal chain, `_` next to
/// it), on rows built from everything that lowercases or folds to `c`.
#[test]
fn tester_every_cased_literal_in_every_kernel_shape() {
    let mut preimage: std::collections::HashMap<char, Vec<char>> = Default::default();
    for y in all_scalars() {
        let mut it = y.to_lowercase();
        if let (Some(l), None) = (it.next(), it.next())
            && l != y
        {
            preimage.entry(l).or_default().push(y);
        }
        let mut it = y.to_uppercase();
        if let (Some(u), None) = (it.next(), it.next())
            && u != y
        {
            preimage.entry(u).or_default().push(y);
        }
    }
    let mut targets: std::collections::BTreeSet<char> = preimage.keys().copied().collect();
    targets.extend(TESTER_CASED.iter().copied());
    targets.extend(('A'..='Z').chain('a'..='z').chain(['%', '_', '\\', '1']));

    let (mut accepted_lower, mut accepted_upper, mut verdicts) = (0u64, 0u64, 0u64);
    for c in targets {
        let mut related: Vec<char> = orbit(c);
        related.push(c);
        related.extend(preimage.get(&c).into_iter().flatten());
        related.extend(c.to_lowercase());
        related.extend(c.to_uppercase());
        related.extend(['\u{0130}', '\u{017F}', '\u{0131}', '\u{0307}', '\u{03A3}']);
        let snapshot = related.clone();
        for r in snapshot {
            related.extend(orbit(r));
        }
        related.sort_unstable();
        related.dedup();

        let mut rows: Vec<Option<String>> = vec![None, Some(String::new())];
        for &r in &related {
            for row in [
                format!("{r}"),
                format!("x{r}"),
                format!("{r}x"),
                format!("ab{r}cd"),
                format!("{r}{r}"),
                format!("x{r}z{r}"),
                format!("{r}z"),
                format!("{}{r}{}", "q".repeat(17), "w".repeat(17)),
                format!("\u{0130}{r}"),
                format!("{r}\u{03A3}"),
            ] {
                rows.push(Some(row));
            }
        }
        let arrays = tester_arrays(&rows);
        let lowered = stock_convert(&rows, CaseFn::Lower);
        let uppered = stock_convert(&rows, CaseFn::Upper);

        let l = literal_pattern(c);
        let shapes = [
            l.clone(),
            format!("%{l}%"),
            format!("{l}%"),
            format!("%{l}"),
            format!("_{l}%"),
            format!("%{l}_"),
            format!("%x{l}%"),
            format!("%{l}x%"),
            format!("%{l}%z%"),
            format!("{l}{l}"),
            format!("%{l}%{l}%"),
            format!("{l}_"),
            format!("x{l}z{l}"),
            format!("%ab{l}cd%"),
        ];
        for pattern in &shapes {
            for case_fn in [CaseFn::Lower, CaseFn::Upper] {
                let converted = match case_fn {
                    CaseFn::Lower => &lowered,
                    CaseFn::Upper => &uppered,
                };
                for negated in [false, true] {
                    let Some(udf) = udf_for(pattern, case_fn, negated) else {
                        continue;
                    };
                    match case_fn {
                        CaseFn::Lower => accepted_lower += 1,
                        CaseFn::Upper => accepted_upper += 1,
                    }
                    let expected = stock_like(converted, pattern, negated);
                    for array in &arrays {
                        verdicts += rows.len() as u64;
                        assert_eq!(
                            udf_result(&udf, array.as_ref()),
                            expected,
                            "U+{:04X} pattern {pattern:?} {case_fn:?} negated={negated} on {}",
                            c as u32,
                            array.data_type()
                        );
                    }
                }
            }
        }
    }
    println!(
        "tester shapes: {accepted_lower} lower / {accepted_upper} upper UDFs, {verdicts} verdicts"
    );
    assert!(accepted_lower > 10_000, "{accepted_lower}");
    assert!(accepted_upper > 500, "{accepted_upper}");
}

/// Tries to break the runtime-derived skew guard: for every scalar whose
/// single-character lowercase differs from it, the lowercase used as a
/// literal is either declined or matches that scalar through the real
/// compiled ILIKE matcher (not regex-syntax's class folding).
#[test]
fn tester_skew_guard_agrees_with_the_compiled_matcher() {
    let mut declined_skew = Vec::new();
    for y in all_scalars() {
        let mut it = y.to_lowercase();
        let (Some(l), None) = (it.next(), it.next()) else {
            continue;
        };
        if l == y {
            continue;
        }
        let pattern = literal_pattern(l);
        for p in [
            pattern.clone(),
            format!("%{pattern}%"),
            format!("{pattern}%"),
        ] {
            let Some(udf) = udf_for(&p, CaseFn::Lower, false) else {
                declined_skew.push(l);
                continue;
            };
            let rows = vec![Some(y.to_string()), Some(format!("x{y}x"))];
            let expected = stock_case_like(&rows, &p, CaseFn::Lower, false);
            assert_eq!(
                expected[0],
                Some(true),
                "stock: lower(U+{:04X}) LIKE {p:?}",
                y as u32
            );
            for array in tester_arrays(&rows) {
                assert_eq!(
                    udf_result(&udf, array.as_ref()),
                    expected,
                    "U+{:04X} lowercases to U+{:04X}; pattern {p:?} on {}",
                    y as u32,
                    l as u32,
                    array.data_type()
                );
            }
        }
    }
    declined_skew.sort_unstable();
    declined_skew.dedup();
    // Every skew target is declined; other declines are for other reasons
    // (uppercase partners that lowercase elsewhere, sigma, ...).
    for skew in LOWERCASE_FOLD_SKEW.iter() {
        assert!(
            declined_skew.binary_search(skew).is_ok(),
            "U+{:04X}",
            *skew as u32
        );
    }
    println!(
        "tester skew: {} skew targets, {} declined lowercase literals",
        LOWERCASE_FOLD_SKEW.len(),
        declined_skew.len()
    );
}

/// Extra rows for the SQL tests: final sigma, ligatures, length-changing maps.
fn tester_sql_values() -> Vec<Option<String>> {
    let mut values = corpus_values();
    for s in [
        "\u{0391}\u{03A3}",
        "\u{0391}\u{03A3} \u{0391}",
        "\u{03A3}",
        "\u{0130}\u{03A3}\u{0391}\u{03A3}",
        "\u{017F}\u{0391}\u{03A3}",
        "\u{FB01}le",
        "FILE",
        "file",
        "stra\u{00DF}e",
        "STRASSE",
        "SS",
        "\u{00DF}",
        "a%b",
        "A%B",
        "a_b",
        "aXb",
        "a\\b",
        "A\\B",
        "i\u{0307}stanbul",
        "\u{0130}STANBUL",
        "\u{A7CE}",
        "\u{A7CF}",
        "\u{16EA0}",
        "\u{16EBB}",
        "\u{1FB3}",
        "\u{1FBC}",
        "\u{0390}",
        "error\u{0130}",
    ] {
        values.push(Some(s.to_owned()));
    }
    values.push(None);
    values
}

/// `=` / `<>` / `IN` / ESCAPE / nested and cast-wrapped shapes, filters and
/// projections, compared with stock on Utf8 and Utf8View.
#[tokio::test]
async fn tester_sql_equality_nesting_and_casts_match_stock() {
    let values = tester_sql_values();
    let predicates = [
        "lower(s) = 'a%b'",
        "lower(s) = 'a_b'",
        "lower(s) = 'a\\b'",
        "'a_b' = lower(s)",
        "lower(s) <> 'a%b'",
        "lower(s) = ''",
        "lower(s) IN ('istanbul', 'i\u{0307}stanbul', 'file')",
        "lower(s) NOT IN ('istanbul', 'i\u{0307}stanbul', 'file')",
        "upper(s) = 'SS'",
        "upper(s) = 'FILE'",
        "upper(s) IN ('SS', 'STRASSE', 'FILE')",
        "upper(s) LIKE 'S_'",
        "upper(s) LIKE '_'",
        "upper(s) LIKE 'FI%'",
        "upper(s) LIKE 'A\\%B'",
        "upper(s) LIKE 'A\\\\B'",
        "lower(s) LIKE 'a\\\\b'",
        "lower(s) LIKE 'a\\%b'",
        "lower(s) LIKE '%\\'",
        "lower(s) LIKE '\\'",
        "lower(s) LIKE 'i%' ESCAPE '\\'",
        "lower(s) LIKE '_stanbul'",
        "lower(s) LIKE '__stanbul'",
        "lower(s) LIKE '%\u{03B1}_'",
        "lower(s) LIKE '\u{03B1}%'",
        "lower(s) LIKE '%\u{1FB3}%'",
        "lower(s) LIKE '%\u{0390}%'",
        "lower(upper(s)) LIKE '%ss%'",
        "lower(upper(s)) = 'file'",
        "upper(lower(s)) LIKE '%I%'",
        "upper(lower(s)) = 'SS'",
        "lower(arrow_cast(s, 'LargeUtf8')) LIKE '%i%'",
        "arrow_cast(lower(s), 'LargeUtf8') LIKE '%i%'",
        "arrow_cast(lower(s), 'Utf8') LIKE '%i%'",
        "arrow_cast(upper(s), 'Utf8View') LIKE '%S%'",
        "CAST(lower(s) AS VARCHAR) LIKE '%s%'",
        "lower(s) LIKE '%i%' OR lower(s) LIKE '%s%'",
        "lower(s) LIKE '%i%' AND lower(s) NOT LIKE '%k%'",
        "CASE WHEN lower(s) LIKE '%i%' THEN upper(s) = 'SS' ELSE lower(s) = 'file' END",
        "coalesce(lower(s) LIKE '%e%', false)",
    ];
    for dt in [DataType::Utf8View, DataType::Utf8] {
        let sessions = sessions_for(&dt, &values);
        for predicate in predicates {
            for sql in [
                format!("SELECT id FROM t WHERE {predicate}"),
                format!("SELECT id, {predicate} FROM t"),
                format!("SELECT id FROM t WHERE ({predicate}) IS NOT TRUE"),
                format!("SELECT CAST(count(*) FILTER (WHERE {predicate}) AS INT) AS id FROM t"),
            ] {
                assert_same_everywhere(&sessions, &sql, &format!("{dt}")).await;
            }
        }
        // GROUP BY on a rewritten expression keeps its name and groups.
        assert_same_everywhere(
            &sessions,
            "SELECT CAST(count(*) AS INT) AS id, lower(s) LIKE '%i%' AS m FROM t GROUP BY lower(s) LIKE '%i%'",
            "group by",
        )
        .await;
    }
}

const TESTER_REGEX_PATTERNS: &[&str] = &[
    "",
    "e",
    "(a)|(b)",
    "(x)?e",
    "(?<n>e)(r)",
    "e*",
    "^",
    "$",
    "^$",
    "\\b",
    "(?m)^b$",
    "(?s)a.b",
    "a\\nb",
    "\\d+",
    "\\p{Greek}",
    "\u{212A}",
    "(?i)K",
    "[[:alpha:]]+",
    "(",
    "[",
    "\\p{NoSuchClass}",
    "a{2000000}",
    "\\",
];

const TESTER_REGEX_FLAGS: &[Option<&str>] = &[
    None,
    Some(""),
    Some("i"),
    Some("c"),
    Some("n"),
    Some("s"),
    Some("m"),
    Some("x"),
    Some("U"),
    Some("R"),
    Some("u"),
    Some("is"),
    Some("si"),
    Some("-i"),
    Some("i-s"),
    Some("ii"),
    Some("I"),
    Some(" "),
    Some("g"),
    Some("gi"),
    Some("ig"),
    Some("i)|(?s"),
];

fn tester_regex_predicates(p: &str, flags: Option<&str>) -> Vec<String> {
    let p = quote(p);
    match flags {
        None => vec![
            format!("regexp_match(s, {p}) IS NOT NULL"),
            format!("regexp_match(s, {p}) IS NULL"),
            format!("regexp_like(s, {p})"),
            format!("regexp_count(s, {p}) > 0"),
            format!("regexp_count(s, {p}) <= 0"),
            format!("0 < regexp_count(s, {p}, 1)"),
            format!("regexp_instr(s, {p}) >= 1"),
            format!("regexp_instr(s, {p}, 1, 1) = 0"),
        ],
        Some(f) => {
            let f = quote(f);
            vec![
                format!("regexp_match(s, {p}, {f}) IS NOT NULL"),
                format!("regexp_match(s, {p}, {f}) IS NULL"),
                format!("regexp_like(s, {p}, {f})"),
                format!("regexp_count(s, {p}, 1, {f}) > 0"),
                format!("regexp_count(s, {p}, 1, {f}) = 0"),
                format!("regexp_instr(s, {p}, 1, 1, {f}) > 0"),
                format!("regexp_instr(s, {p}, 1, 1, {f}, 0) <> 0"),
                format!("1 > regexp_instr(s, {p}, 1, 1, {f})"),
            ]
        }
    }
}

/// Every pattern x flag x shape, filter and projection, rows or error text
/// identical to stock (NULL rows, empty rows, newlines included).
#[tokio::test]
async fn tester_regex_function_matrix_matches_stock() {
    let mut values = tester_sql_values();
    values.extend([
        Some("a\nb".to_owned()),
        Some("b".to_owned()),
        Some("ab".to_owned()),
    ]);
    let mut rewritten = 0usize;
    let mut total = 0usize;
    for dt in [DataType::Utf8View, DataType::LargeUtf8] {
        let stock = make_session(Mode::Stock, 7);
        let full = make_session(Mode::Full, 7);
        register_values(&stock, "t", &dt, &values);
        register_values(&full, "t", &dt, &values);
        // Full matrix on Utf8View, a cross-section on LargeUtf8.
        let (patterns, flag_choices) = if dt == DataType::Utf8View {
            (TESTER_REGEX_PATTERNS, TESTER_REGEX_FLAGS)
        } else {
            (&TESTER_REGEX_PATTERNS[..8], &TESTER_REGEX_FLAGS[..8])
        };
        for &pattern in patterns {
            for &flags in flag_choices {
                for predicate in tester_regex_predicates(pattern, flags) {
                    for sql in [
                        format!("SELECT id FROM t WHERE {predicate}"),
                        format!("SELECT id, ({predicate}) IS NULL FROM t"),
                    ] {
                        total += 1;
                        assert_eq!(
                            run_sql(&stock, &sql).await,
                            run_sql(&full, &sql).await,
                            "`{sql}` on {dt}"
                        );
                    }
                    if let Ok(df) = full
                        .sql(&format!("SELECT id FROM t WHERE {predicate}"))
                        .await
                        && let Ok(plan) = df.into_optimized_plan()
                        && !format!("{}", plan.display_indent()).contains("regexp_")
                    {
                        rewritten += 1;
                    }
                }
            }
        }
    }
    println!("tester regex matrix: {total} queries, {rewritten} rewritten predicates");
    assert!(rewritten > 500, "{rewritten}");
}

/// Two `lower(s)` predicates on one column: DataFusion's common-subexpression
/// elimination would hoist `lower(s)` into a projection the rule cannot see
/// through, so the rule must run before it.
#[tokio::test]
async fn tester_repeated_lower_predicates_are_still_rewritten() {
    let ctx = make_session(Mode::Full, 7);
    register_values(&ctx, "t", &DataType::Utf8View, &corpus_values());
    let mut missed = Vec::new();
    for predicate in [
        "lower(s) LIKE '%error%' OR lower(s) LIKE '%disk%'",
        "lower(s) LIKE '%error%' AND lower(s) NOT LIKE '%disk%'",
        "regexp_count(s, 'e') > 0 OR regexp_count(s, 'k') > 0",
    ] {
        let plan = explain(&ctx, &format!("SELECT id FROM t WHERE {predicate}")).await;
        if plan.contains("__common_expr") || plan.contains("regexp_count") {
            missed.push(format!("{predicate}\n{plan}"));
        }
    }
    assert!(
        missed.is_empty(),
        "not rewritten:\n{}",
        missed.join("\n---\n")
    );
}

/// The narrowing cast `case_function_arg` looks through. Stock fails with an
/// offset overflow once one batch of `lower(s)` exceeds i32::MAX bytes; the
/// rewrite answers. Needs about 5 GB of memory, so it is ignored by default:
/// `cargo test -p parseable-query-core --lib tester_narrowing_cast -- --ignored`.
#[tokio::test]
#[ignore = "tester reproduction: needs ~5 GB RAM"]
async fn tester_narrowing_cast_over_lower_hides_the_stock_overflow_error() {
    let big = "a".repeat(1_200 * 1024 * 1024);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::LargeUtf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef,
            Arc::new(LargeStringArray::from(vec![big.as_str(), big.as_str()])) as ArrayRef,
        ],
    )
    .unwrap();
    drop(big);
    let sql = "SELECT id FROM t WHERE arrow_cast(lower(s), 'Utf8') LIKE '%b%'";
    let mut outcomes = Vec::new();
    for mode in [Mode::Stock, Mode::Full] {
        let ctx = make_session(mode, 8192);
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
        let plan = explain(&ctx, sql).await;
        let outcome = match ctx.sql(sql).await.unwrap().collect().await {
            Ok(batches) => format!(
                "ok: {} rows",
                batches.iter().map(|b| b.num_rows()).sum::<usize>()
            ),
            Err(e) => format!("error: {e}"),
        };
        println!("{mode:?}: {outcome}\n{plan}");
        outcomes.push(outcome);
    }
    assert_eq!(
        outcomes[0], outcomes[1],
        "stock and rewritten outcomes differ"
    );
}

/// Same class without any cast: `lower` itself grows U+023A (2 bytes) into
/// U+2C65 (3 bytes), so a Utf8 batch under 2 GiB lowercases past i32::MAX and
/// stock fails, while the rewrite never materialises `lower(s)`. Tightening
/// the cast look-through cannot restore error parity here; this is the
/// accepted residual difference (module docs): stock errors, the rewrite
/// returns the correct rows.
#[tokio::test]
#[ignore = "tester reproduction: needs ~5 GB RAM"]
async fn tester_lower_growth_overflow_is_also_hidden() {
    let big = "\u{023A}".repeat(380 * 1024 * 1024);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef,
            Arc::new(StringArray::from(vec![big.as_str(), big.as_str()])) as ArrayRef,
        ],
    )
    .unwrap();
    drop(big);
    let sql = "SELECT id FROM t WHERE lower(s) LIKE '%b%'";
    let mut outcomes = Vec::new();
    for mode in [Mode::Stock, Mode::Full] {
        let ctx = make_session(mode, 8192);
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
        let outcome = match ctx.sql(sql).await.unwrap().collect().await {
            Ok(batches) => format!(
                "ok: {} rows",
                batches.iter().map(|b| b.num_rows()).sum::<usize>()
            ),
            Err(e) => format!("error: {e}"),
        };
        println!("{mode:?}: {outcome}");
        outcomes.push(outcome);
    }
    assert!(
        outcomes[0].starts_with("error:") && outcomes[0].contains("overflow"),
        "{outcomes:?}"
    );
    assert_eq!(outcomes[1], "ok: 0 rows", "{outcomes:?}");
}

/// Small-scale counterpart of the ignored overflow reproduction: a cast
/// around `lower` / `upper` is looked through only when it cannot fail.
#[tokio::test]
async fn cast_look_through_only_for_casts_that_cannot_fail() {
    // Stock's simplifier may unwrap a string cast compared with a literal
    // (`lower(s) = 'b'`); then stock never casts either, and the rewrite is
    // expected exactly when stock's plan has no cast left.
    const EQ: Option<bool> = None;
    for (column, predicate, rewritten) in [
        (
            DataType::LargeUtf8,
            "arrow_cast(lower(s), 'Utf8') LIKE '%b%'",
            Some(false),
        ),
        (
            DataType::LargeUtf8,
            "arrow_cast(lower(s), 'Utf8') = 'b'",
            EQ,
        ),
        (
            DataType::Utf8View,
            "arrow_cast(lower(s), 'Utf8') LIKE '%b%'",
            Some(false),
        ),
        (DataType::Utf8View, "arrow_cast(upper(s), 'Utf8') = 'B'", EQ),
        (
            DataType::LargeUtf8,
            "arrow_cast(arrow_cast(lower(s), 'Utf8'), 'LargeUtf8') LIKE '%b%'",
            Some(false),
        ),
        (
            DataType::Utf8,
            "arrow_cast(lower(s), 'Utf8') LIKE '%b%'",
            Some(true),
        ),
        (
            DataType::Utf8,
            "arrow_cast(lower(s), 'LargeUtf8') LIKE '%b%'",
            Some(true),
        ),
        (
            DataType::Utf8View,
            "arrow_cast(lower(s), 'LargeUtf8') = 'b'",
            Some(true),
        ),
        (
            DataType::LargeUtf8,
            "arrow_cast(upper(s), 'Utf8View') LIKE '%B%'",
            Some(true),
        ),
        (
            DataType::Utf8,
            "CAST(lower(s) AS VARCHAR) LIKE '%b%'",
            Some(true),
        ),
    ] {
        let values = corpus_values();
        let stock = make_session(Mode::Stock, 7);
        let full = make_session(Mode::Full, 7);
        register_values(&stock, "t", &column, &values);
        register_values(&full, "t", &column, &values);
        let sql = format!("SELECT id FROM t WHERE {predicate} ORDER BY id");
        let plan = explain(&full, &sql).await;
        let stock_plan = explain(&stock, &sql).await;
        let rewritten = rewritten.unwrap_or(!stock_plan.contains("CAST"));
        assert_eq!(
            plan.contains("compiled_lower_like") || plan.contains("compiled_upper_like"),
            rewritten,
            "{column} `{predicate}`:\n{plan}"
        );
        assert_eq!(
            run_sql(&stock, &sql).await,
            run_sql(&full, &sql).await,
            "{column} `{predicate}`"
        );
    }
}

/// The Utf8View batch pre-check: a guard character inline (<= 12 bytes) or
/// in a data buffer sends the batch to the per-row pass; sliced arrays and
/// buffers much larger than their views stay correct.
#[test]
fn utf8view_fallback_precheck_finds_inline_and_buffered_guards() {
    let udf = udf_for("%is%", CaseFn::Lower, false).unwrap();
    assert!(!udf.fallback.is_never());
    let long_plain = "plain text well over twelve bytes";
    let check = |rows: Vec<Option<&str>>| {
        let array = StringViewArray::from(rows);
        udf.view_array_may_need_fallback(&array)
    };
    assert!(!check(vec![Some("short"), None, Some(long_plain)]));
    assert!(check(vec![Some("\u{0130}s"), Some(long_plain)]));
    assert!(check(vec![Some("x\u{017F}"), Some(long_plain)]));
    assert!(check(vec![
        Some("short"),
        Some("a long row with \u{0130} in its buffer")
    ]));

    // A slice whose buffer holds a guard row outside the slice may take the
    // per-row pass; its verdicts must still be right.
    let mut rows: Vec<Option<String>> = vec![Some(format!("\u{0130}S {long_plain}"))];
    rows.extend((0..300).map(|i| Some(format!("row {i} {long_plain} \u{017F}is"))));
    rows.push(Some(format!("this {long_plain}")));
    let full = StringViewArray::from(rows.clone());
    for (offset, len) in [(0, rows.len()), (1, 3), (rows.len() - 1, 1), (2, 0)] {
        let sliced = full.slice(offset, len);
        let got: Vec<Option<bool>> = udf.eval_array(&sliced).unwrap().iter().collect();
        let expected = stock_like(
            &stock_convert(&rows[offset..offset + len], CaseFn::Lower),
            "%is%",
            false,
        );
        assert_eq!(got, expected, "slice {offset}+{len}");
    }
}
