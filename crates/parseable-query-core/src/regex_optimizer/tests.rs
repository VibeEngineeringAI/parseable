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
use datafusion::arrow::compute::kernels::regexp::regexp_is_match_scalar;
use datafusion::arrow::datatypes::{Int32Type, Int64Type, Schema};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::parquet::file::properties::WriterProperties;
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use proptest::prelude::*;
use tempfile::TempDir;

const KELVIN: &str = "\u{212A}";
const LONG_S_STR: &str = "\u{017F}";

fn compile_count(pattern: &str, case_insensitive: bool) -> usize {
    COMPILE_COUNTS
        .get(&(pattern.to_owned(), case_insensitive))
        .map(|v| *v.value())
        .unwrap_or(0)
}

fn make_session(with_rule: bool, batch_size: usize) -> SessionContext {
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
    if with_rule {
        builder = builder.with_optimizer_rule(Arc::new(CompiledRegexRule));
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
        "e",
        "k",
        "K",
        KELVIN,
        "s",
        "S",
        LONG_S_STR,
        "\u{0130}",
        "\u{0131}",
        "\x00",
        "0",
        "err",
        "ERR",
        "error",
        "Error",
        "disk",
        "DISK",
        "di\u{017F}k",
        "di\u{017F}\u{212A}",
        "prefix_di\u{017F}\u{212A} full",
        "\u{212A}elvin",
        "kelvin",
        "KELVIN",
        "caf\u{00E9}",
        "\u{65E5}\u{672C}\u{8A9E} ERROR \u{30C6}\u{30B9}\u{30C8}",
        "prefix\nERROR\nsuffix",
        "a\nb",
        "A\nB\n",
        "b",
        "a\r\nb",
        "100% done_now\\end",
        "a.b+c*d?e(f)[g]{h}^i$j|k\\l#m&n-o~p",
        "aaaa",
        "AA",
        "timeout after 1234ms",
        "timeout after 123ms",
        "timeout after 12345ms calling payments",
        "TIMEOUT AFTER 9999MS",
        "\u{1F680} timeout after 0000ms \u{1F680}",
        "rpc deadline exceeded: timeout after 250ms",
        "rpc deadline exceeded: timeout after ms",
        " rpc deadline exceeded: timeout after 250ms",
        "upstream: rpc deadline exceeded: timeout after 7ms",
        "connection reset by peer",
        "deadline exceeded",
        "Connection Reset",
        "1234ms calling inventory",
        "999ms calling inventory",
        "retry 3 of 5",
        "x timeout",
        "timeout",
        "time out after 1234ms",
        "long-prefix-12345-middle-long-suffix-12345",
    ]
    .iter()
    .map(|s| Some((*s).to_owned()))
    .collect();
    values.push(Some(format!("{}ERROR{}", "x".repeat(31), "y".repeat(20))));
    values.push(Some(format!(
        "{}timeout after 4321ms{}",
        "z".repeat(40),
        "w".repeat(40)
    )));
    values.push(Some("q".repeat(95)));
    values.push(Some("x".repeat(31)));
    // NULLs at both ends and in the middle.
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
                        // Reuse an existing slot for repeats, like a real dictionary.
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

fn register_corpus(ctx: &SessionContext, name: &str, dt: &DataType) {
    let values = corpus_values();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", dt.clone(), true),
    ]));
    let mut batches = Vec::new();
    for (chunk_index, chunk) in values.chunks(13).enumerate() {
        let base = (chunk_index * 13) as i32;
        let ids = Arc::new(Int32Array::from_iter_values(
            base..base + chunk.len() as i32,
        )) as ArrayRef;
        batches.push(
            RecordBatch::try_new(Arc::clone(&schema), vec![ids, array_of(dt, chunk)]).unwrap(),
        );
    }
    ctx.register_table(
        name,
        Arc::new(MemTable::try_new(schema, vec![batches]).unwrap()),
    )
    .unwrap();
}

/// What stock arrow returns for a plain string array, as logical values.
fn stock_logical(
    values: &[Option<String>],
    pattern: &str,
    case_insensitive: bool,
    negated: bool,
) -> std::result::Result<Vec<Option<bool>>, String> {
    let array = StringArray::from(values.iter().map(|v| v.as_deref()).collect::<Vec<_>>());
    let flag = case_insensitive.then_some("i");
    let result = regexp_is_match_scalar(&array, pattern, flag).map_err(|e| e.to_string())?;
    Ok(result.iter().map(|v| v.map(|b| b != negated)).collect())
}

fn logical(array: &BooleanArray) -> Vec<Option<bool>> {
    array.iter().collect()
}

/// Sorted `(id, rendered value)` rows of a result, or the error text.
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

const DIFFERENTIAL_PATTERNS: &[&str] = &[
    "timeout after [0-9]{4}ms",
    "(deadline exceeded|connection reset)",
    "^rpc deadline exceeded: timeout after [0-9]+ms",
    "[0-9]{4}ms calling",
    "e.",
    "e",
    "",
    ".*",
    ".+",
    "^$",
    "disk",
    "d[i\u{131}]sk [a-z]*",
    "(?i)kelvin.",
    "kelvin.?",
    "(?s)a.b",
    "(?m)^b$",
    "(?m)^ERROR$",
    "a.b",
    "\\bERROR\\b",
    "\\berror\\b",
    "^\\s*$",
    "k+",
    "[ks]",
    "s$",
    "\\d+ms",
    "err(or)?$",
    "(?x) e r r \\d*",
    "[[:upper:]]{2,}",
    "\\p{Han}+ ERROR",
    "\\\\end",
    "100%.*end",
    "a\\.b\\+c",
    "x{31}",
    "\u{212A}.",
    "\u{017F}\\w",
    "[Tt]imeout after [0-9]+",
    "time ?out",
    "(timeout after )+[0-9]",
    "(?-i:TIMEOUT) AFTER [0-9]+",
    "^(rpc )?deadline",
    "^ rpc",
    "calling (payments|inventory)$",
    "prefix_dis",
    "status|disk [f]ull",
    "di[s\u{017F}]k",
];

#[tokio::test]
async fn differential_regex_operators_match_native_datafusion_across_all_types() {
    for dt in all_types() {
        let native = make_session(false, 5);
        let opt = make_session(true, 5);
        register_corpus(&native, "t", &dt);
        register_corpus(&opt, "t", &dt);

        for pattern in DIFFERENTIAL_PATTERNS {
            for predicate in [
                format!("s ~ '{pattern}'"),
                format!("s !~ '{pattern}'"),
                format!("s ~* '{pattern}'"),
                format!("s !~* '{pattern}'"),
            ] {
                for sql in [
                    format!("SELECT id, {predicate} FROM t"),
                    format!("SELECT id FROM t WHERE {predicate}"),
                    format!("SELECT id FROM t WHERE NOT ({predicate}) OR id % 7 = 0"),
                ] {
                    let expected = run_sql(&native, &sql).await;
                    let actual = run_sql(&opt, &sql).await;
                    assert_eq!(expected, actual, "type {dt:?}: `{sql}`");
                }
            }
        }

        // The differential above is only meaningful if the rule fired.
        for (predicate, udf) in [
            ("s ~ 'timeout after [0-9]{4}ms'", "compiled_regex_match("),
            (
                "s !~ 'timeout after [0-9]{4}ms'",
                "compiled_regex_not_match(",
            ),
            ("s ~* 'timeout after [0-9]{4}ms'", "compiled_regex_imatch("),
            (
                "s !~* 'timeout after [0-9]{4}ms'",
                "compiled_regex_not_imatch(",
            ),
        ] {
            let plan = explain(&opt, &format!("SELECT id FROM t WHERE {predicate}")).await;
            assert!(plan.contains(udf), "type {dt:?}: `{predicate}`:\n{plan}");
            let plan = explain(&native, &format!("SELECT id FROM t WHERE {predicate}")).await;
            assert!(!plan.contains("compiled_regex"), "{plan}");
        }
    }
}

#[tokio::test]
async fn differential_regexp_like_and_compound_queries() {
    for dt in [
        DataType::Utf8,
        DataType::Utf8View,
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
    ] {
        let native = make_session(false, 7);
        let opt = make_session(true, 7);
        register_corpus(&native, "t", &dt);
        register_corpus(&opt, "t", &dt);

        for pattern in DIFFERENTIAL_PATTERNS {
            for predicate in [
                format!("regexp_like(s, '{pattern}')"),
                format!("regexp_like(s, '{pattern}', 'i')"),
                format!("regexp_like(s, '{pattern}', '')"),
                // Flags without an operator equivalent stay with DataFusion.
                format!("regexp_like(s, '{pattern}', 's')"),
                format!("regexp_like(s, '{pattern}', 'im')"),
                format!("NOT regexp_like(s, '{pattern}')"),
            ] {
                for sql in [
                    format!("SELECT id, {predicate} AS hit FROM t"),
                    format!("SELECT id FROM t WHERE {predicate}"),
                ] {
                    let expected = run_sql(&native, &sql).await;
                    let actual = run_sql(&opt, &sql).await;
                    assert_eq!(expected, actual, "type {dt:?}: `{sql}`");
                }
            }
        }

        let plan = explain(
            &opt,
            "SELECT id FROM t WHERE regexp_like(s, 'timeout after [0-9]{4}ms')",
        )
        .await;
        assert!(plan.contains("compiled_regex_match("), "{plan}");
        let plan = explain(
            &opt,
            "SELECT id FROM t WHERE regexp_like(s, 'timeout after [0-9]{4}ms', 'i')",
        )
        .await;
        assert!(plan.contains("compiled_regex_imatch("), "{plan}");
        let plan = explain(
            &opt,
            "SELECT id FROM t WHERE regexp_like(s, 'timeout after [0-9]{4}ms', 's')",
        )
        .await;
        assert!(!plan.contains("compiled_regex"), "{plan}");

        for sql in [
            "SELECT id, CASE WHEN s ~ 'time ?out' THEN 1 ELSE 0 END FROM t",
            "SELECT id, s ~ 'time ?out' AND s !~* 'ERROR.' FROM t",
            "SELECT id, s ~ 'time ?out' OR s ~* '^rpc .*ms$' FROM t",
            "SELECT id, (s ~ '[0-9]+ms') IS NULL, (s !~ '[0-9]+ms') IS NOT TRUE FROM t",
            "SELECT id FROM t WHERE s ~ 'time ?out' AND id % 2 = 0",
            "SELECT id FROM t WHERE (s ~* 'error.*' OR s IS NULL) AND s !~ '^x+'",
            "SELECT id, coalesce(s, 'timeout after 1234ms') ~ 'after [0-9]{4}ms' FROM t",
            "SELECT id, upper(s) ~ 'TIMEOUT AFTER [0-9]+' FROM t",
            "SELECT id, 'timeout after 1234ms' ~ 'after [0-9]{4}ms' FROM t",
            "SELECT id, s ~ NULL FROM t",
            "SELECT id, s ~ s FROM t WHERE s IN ('a', 'e', 'err')",
            "SELECT count(*)::int AS id FROM t WHERE s ~ 'timeout after [0-9]+ms'",
            "SELECT count(*)::int AS id, s ~ '[0-9]{3,}ms' AS k FROM t GROUP BY s ~ '[0-9]{3,}ms'",
        ] {
            let expected = run_sql(&native, sql).await;
            let actual = run_sql(&opt, sql).await;
            assert_eq!(expected, actual, "type {dt:?}: `{sql}`");
            assert!(expected.is_ok(), "`{sql}` should run: {expected:?}");
        }
    }
}

#[tokio::test]
async fn patterns_that_do_not_compile_keep_datafusion_errors() {
    let native = make_session(false, 5);
    let opt = make_session(true, 5);
    register_corpus(&native, "t", &DataType::Utf8View);
    register_corpus(&opt, "t", &DataType::Utf8View);

    for pattern in [
        // Syntax errors.
        "(",
        "a{2",
        "[a-",
        "(?P<n>a)(?P<n>b)",
        "\\",
        // Parses, but the compiled program exceeds the default size limit.
        "\\pL{2000}",
        "(?:\\w{50}){50}",
    ] {
        for op in ["~", "!~", "~*", "!~*"] {
            for sql in [
                format!("SELECT id FROM t WHERE s {op} '{pattern}'"),
                format!("SELECT id, s {op} '{pattern}' FROM t"),
            ] {
                let expected = run_sql(&native, &sql).await;
                let actual = run_sql(&opt, &sql).await;
                assert!(expected.is_err(), "`{sql}` should fail: {expected:?}");
                assert_eq!(expected, actual, "`{sql}`");
            }
        }
        assert!(CompiledRegex::try_new(pattern, false).is_err());
        // The failure is remembered instead of being rebuilt on every pass.
        assert!(get_or_compile_regex(pattern, false).is_none());
        assert!(matches!(
            REGEX_CACHE[0].get(pattern).map(|v| v.value().is_none()),
            Some(true)
        ));
    }
}

#[tokio::test]
async fn heavy_patterns_are_rewritten_but_never_retained() {
    let native = make_session(false, 5);
    let opt = make_session(true, 5);
    register_corpus(&native, "t", &DataType::Utf8View);
    register_corpus(&opt, "t", &DataType::Utf8View);

    // Valid, but large once compiled (20 000 copies of a class).
    let pattern = "(?:[a-z]{100}){200}x{50}|timeout after [0-9]{4}ms";
    for op in ["~", "!~", "~*", "!~*"] {
        let sql = format!("SELECT id FROM t WHERE s {op} '{pattern}'");
        let expected = run_sql(&native, &sql).await;
        assert!(expected.is_ok(), "{expected:?}");
        assert_eq!(expected, run_sql(&opt, &sql).await, "`{sql}`");
        assert!(explain(&opt, &sql).await.contains("compiled_regex_"));
    }
    let compiled = CompiledRegex::try_new(pattern, false).unwrap();
    assert!(!compiled.is_retainable(), "{}", compiled.estimated_weight());
    for cache in REGEX_CACHE.iter() {
        assert!(cache.get(pattern).is_none());
    }
}

#[test]
fn kernel_matches_arrow_regexp_is_match_scalar_on_every_array_type() {
    let values = corpus_values();
    for pattern in DIFFERENTIAL_PATTERNS {
        for case_insensitive in [false, true] {
            let compiled = CompiledRegex::try_new(pattern, case_insensitive).unwrap();
            for negated in [false, true] {
                let expected = stock_logical(&values, pattern, case_insensitive, negated).unwrap();
                for dt in all_types() {
                    let array = array_of(&dt, &values);
                    let actual = compiled.evaluate(array.as_ref(), negated).unwrap();
                    assert_eq!(
                        expected,
                        logical(&actual),
                        "pattern {pattern:?} ci={case_insensitive} negated={negated} type {dt:?} \
                         prefilter {}",
                        compiled.prefilter_description()
                    );
                    // Sliced input (non-zero offset, shifted null bitmap).
                    let sliced = array.slice(3, values.len() - 5);
                    let actual = compiled.evaluate(sliced.as_ref(), negated).unwrap();
                    assert_eq!(
                        expected[3..values.len() - 2],
                        logical(&actual)[..],
                        "sliced: pattern {pattern:?} ci={case_insensitive} type {dt:?}"
                    );
                }
                for value in &values {
                    let expected_scalar = stock_logical(
                        std::slice::from_ref(value),
                        pattern,
                        case_insensitive,
                        negated,
                    )
                    .unwrap()[0];
                    let actual = value.as_deref().map(|s| compiled.is_match(s) != negated);
                    assert_eq!(expected_scalar, actual, "{pattern:?} on {value:?}");
                }
            }
        }
    }
}

#[test]
fn empty_null_and_scalar_inputs() {
    let empty = CompiledRegex::try_new("", false).unwrap();
    assert!(matches!(empty.matcher, Matcher::MatchAll));
    let values = corpus_values();
    for dt in all_types() {
        let array = array_of(&dt, &values);
        for negated in [false, true] {
            assert_eq!(
                stock_logical(&values, "", false, negated).unwrap(),
                logical(&empty.evaluate(array.as_ref(), negated).unwrap()),
            );
        }
    }

    // `~* ''` compiles `(?i)`, which matches everything; NULLs stay NULL.
    let empty_ci = CompiledRegex::try_new("", true).unwrap();
    assert!(matches!(empty_ci.matcher, Matcher::Regex { .. }));
    let array = array_of(&DataType::Utf8View, &values);
    assert_eq!(
        stock_logical(&values, "", true, true).unwrap(),
        logical(&empty_ci.evaluate(array.as_ref(), true).unwrap()),
    );

    let compiled = Arc::new(CompiledRegex::try_new("a[0-9]+", false).unwrap());
    for dt in all_types() {
        let zero = array_of(&dt, &[]);
        assert_eq!(compiled.evaluate(zero.as_ref(), false).unwrap().len(), 0);
        let nulls = array_of(&dt, &[None, None, None]);
        let out = compiled.evaluate(nulls.as_ref(), true).unwrap();
        assert_eq!(logical(&out), vec![None, None, None]);
    }
    let null_array = datafusion::arrow::array::NullArray::new(4);
    assert_eq!(
        compiled.evaluate(&null_array, false).unwrap().null_count(),
        4
    );
    assert!(
        compiled
            .evaluate(&Int32Array::from(vec![1, 2]), false)
            .is_err()
    );
    // An all-NULL array of an unsupported type is still a type error.
    assert!(
        compiled
            .evaluate(&Int32Array::from(vec![None, None]), false)
            .is_err()
    );
    // One huge literal is not analysed for a prefilter, and a long but light
    // pattern is charged for its text so it is never retained.
    let huge_literal = "a".repeat(MAX_PREFILTER_ATOMS + 1);
    let huge = CompiledRegex::try_new(&huge_literal, false).unwrap();
    assert!(huge.is_match(&huge_literal) && !huge.is_match("aaa"));
    let long_light = format!("(?x)a{}", " ".repeat(40_000));
    let long_light = CompiledRegex::try_new(&long_light, false).unwrap();
    assert!(!long_light.is_retainable());
    assert!(long_light.is_match("xax") && !long_light.is_match("xbx"));

    for (negated, expected) in [(false, true), (true, false)] {
        let udf = CompiledRegexUdf::new(Arc::clone(&compiled), negated);
        for scalar in [
            ScalarValue::Utf8(Some("xa12".to_owned())),
            ScalarValue::LargeUtf8(Some("xa12".to_owned())),
            ScalarValue::Utf8View(Some("xa12".to_owned())),
            ScalarValue::Dictionary(
                Box::new(DataType::Int32),
                Box::new(ScalarValue::Utf8(Some("xa12".to_owned()))),
            ),
        ] {
            assert_eq!(
                udf.eval_scalar(&scalar).unwrap(),
                ScalarValue::Boolean(Some(expected))
            );
        }
        for scalar in [
            ScalarValue::Utf8(None),
            ScalarValue::Utf8View(None),
            ScalarValue::Null,
        ] {
            assert_eq!(
                udf.eval_scalar(&scalar).unwrap(),
                ScalarValue::Boolean(None)
            );
        }
        assert!(udf.eval_scalar(&ScalarValue::Int32(Some(1))).is_err());
    }
}

#[test]
fn prefilter_extraction_takes_only_required_literals() {
    for (pattern, case_insensitive, expected) in [
        (
            "timeout after [0-9]{4}ms",
            false,
            "contains(\"timeout after \")",
        ),
        ("(deadline exceeded|connection reset)", false, "none"),
        (
            "^rpc deadline exceeded: timeout after [0-9]+ms",
            false,
            "starts_with(\"rpc deadline exceeded: timeout after \", folded_letters=0, \
             unicode_partners=false)",
        ),
        ("[0-9]{4}ms calling", false, "contains(\"ms calling\")"),
        // Multi-line `^` is not the start of the haystack.
        ("(?m)^foo bar[0-9]", false, "contains(\"foo bar\")"),
        ("\\Afoo bar[0-9]", false, "starts_with(\"foo bar\""),
        ("foo|barbaz", false, "none"),
        ("(foo)?barbaz[0-9]", false, "contains(\"barbaz\")"),
        ("(foo)*barbaz[0-9]", false, "contains(\"barbaz\")"),
        ("(foo){0,3}barbaz[0-9]", false, "contains(\"barbaz\")"),
        // A repetition that must match once contributes its own literal,
        // not one joined with its neighbours.
        ("(?:abcd)+ef[0-9]", false, "contains(\"abcd\")"),
        ("(?:abcd){2,}[0-9]", false, "contains(\"abcd\")"),
        // Capture groups are transparent.
        ("(foo)(bar)[0-9]", false, "contains(\"foobar\")"),
        ("((foo)bar)+", false, "contains(\"foobar\")"),
        ("\\bfoo\\b[0-9]", false, "contains(\"foo\")"),
        ("foo\\bbar[0-9]", false, "contains(\"foo\")"),
        ("ab[0-9]", false, "none"),
        ("^ab[0-9]", false, "starts_with(\"ab\""),
        ("^a?bcd[0-9]", false, "contains(\"bcd\")"),
        ("x^abc[0-9]", false, "contains(\"abc\")"),
        ("(?:^abc)+[0-9]", false, "contains(\"abc\")"),
        ("(^abc|d)[0-9]", false, "none"),
        (
            "[Tt]imeout after [0-9]",
            false,
            "contains(\"imeout after \")",
        ),
        // An exact part wins unless the folded run is more than twice as long.
        ("[Tt][Ii][Mm]eout[0-9]", false, "contains(\"eout\")"),
        (
            "[Tt][Ii][Mm][Ee]out[0-9]",
            false,
            "contains_folded(\"timeout\", folded_letters=4, unicode_partners=false)",
        ),
        (
            "timeout after [0-9]{4}ms",
            true,
            "contains_folded(\"timeout after \", folded_letters=12, unicode_partners=false)",
        ),
        (
            "disk [0-9]+",
            true,
            "contains_folded(\"disk \", folded_letters=4, unicode_partners=true)",
        ),
        (
            "^Kernel panic [0-9]+",
            true,
            "starts_with(\"kernel panic \", folded_letters=11, unicode_partners=true)",
        ),
        // Inline flags are reflected in the parsed pattern.
        ("(?i)err[0-9]", false, "contains_folded(\"err\""),
        ("(?-i:ERR)or[0-9]", true, "contains(\"ERR\")"),
        ("(?i-u)disk[0-9]", false, "unicode_partners=false"),
        // A part without `k`/`s` avoids the second pass for fold partners.
        (
            "[0-9]{4}ms calling",
            true,
            "contains_folded(\" calling\", folded_letters=7, unicode_partners=false)",
        ),
        // Non-ASCII literal text is fine for an exact needle, not a folded one.
        (
            "\u{65E5}\u{672C}err[0-9]",
            true,
            "contains(\"\u{65E5}\u{672C}\")",
        ),
        (
            "\u{65E5}error log[0-9]",
            true,
            "contains_folded(\"error log\"",
        ),
        ("404 [0-9]+", true, "contains(\"404 \")"),
        ("(?x) e r r o r [0-9]", false, "contains(\"error\")"),
        ("(?s)err.or", false, "contains(\"err\")"),
        // Classes that are not a single folded letter split runs.
        ("ab[cC\u{00E7}]defg", false, "contains(\"defg\")"),
        ("ab[k\u{212A}]defg", false, "contains(\"defg\")"),
    ] {
        let compiled = CompiledRegex::try_new(pattern, case_insensitive).unwrap();
        let description = compiled.prefilter_description();
        assert!(
            description.contains(expected),
            "pattern {pattern:?} ci={case_insensitive}: got {description}, expected {expected}"
        );
    }

    // Folded needles are capped; any part of a required run is required.
    let long = CompiledRegex::try_new(&format!("{}[0-9]", "ab".repeat(40)), true).unwrap();
    assert_eq!(long.matcher_prefilter().min_len(), MAX_FOLDED_NEEDLE_LEN);
}

impl CompiledRegex {
    fn matcher_prefilter(&self) -> &Prefilter {
        match &self.matcher {
            Matcher::Regex { prefilter, .. } => prefilter,
            Matcher::MatchAll => &Prefilter::None,
        }
    }

    fn matcher_regex(&self) -> &Regex {
        match &self.matcher {
            Matcher::Regex { regex, .. } => regex,
            Matcher::MatchAll => panic!("no regex for the empty pattern"),
        }
    }
}

#[test]
fn folded_needle_handles_unicode_fold_partners() {
    // `(?i)disk ` is matched by `diſK ` and friends; the prefilter must pass them.
    let compiled = CompiledRegex::try_new("disk [0-9]", true).unwrap();
    let prefilter = compiled.matcher_prefilter();
    for (haystack, expected_regex) in [
        ("disk 1", true),
        ("DISK 1", true),
        ("dISk 1", true),
        ("di\u{017F}k 1", true),
        ("di\u{017F}\u{212A} 1", true),
        ("xx DI\u{017F}\u{212A} 9", true),
        ("di\u{017F}k", false),
        ("\u{212A} disc 1", false),
        ("dis 1", false),
        ("", false),
        ("dik 1", false),
    ] {
        let regex_result = compiled.matcher_regex().is_match(haystack);
        assert_eq!(regex_result, expected_regex, "{haystack:?}");
        if regex_result {
            assert!(prefilter.may_match(haystack.as_bytes()), "{haystack:?}");
        }
        assert_eq!(compiled.is_match(haystack), regex_result, "{haystack:?}");
    }
    // ASCII haystacks without the needle are rejected without the regex.
    assert!(!prefilter.may_match(b"plain ascii line without the word"));
    assert!(!prefilter.may_match(b"dis"));

    let anchored = CompiledRegex::try_new("^kelvin [0-9]", true).unwrap();
    let prefilter = anchored.matcher_prefilter();
    for haystack in ["kelvin 1", "KELVIN 2", "\u{212A}elvin 3", "\u{212A}ELVIN 3"] {
        assert!(anchored.matcher_regex().is_match(haystack));
        assert!(prefilter.may_match(haystack.as_bytes()), "{haystack:?}");
    }
    assert!(!prefilter.may_match(b"x kelvin 1"));
    // The Kelvin sign far beyond the prefix window does not make it pass.
    assert!(!prefilter.may_match("x kelvin 1 ..................... \u{212A}".as_bytes()));
}

#[test]
fn folded_letter_classes_have_only_the_two_known_non_ascii_partners() {
    // The folded-needle soundness argument reads the class the parser
    // produced, so it does not depend on this table; the test documents what
    // the classes look like today and catches a change in `regex-syntax`.
    for letter in b'a'..=b'z' {
        let hir = parse_like_regex_crate(&format!("(?i){}", letter as char)).unwrap();
        let HirKind::Class(class) = hir.kind() else {
            panic!("(?i){} is not a class", letter as char);
        };
        let atom = folded_letter_atom(class).expect("folded letter");
        assert_eq!(
            atom,
            Atom::Byte {
                byte: letter,
                mask: 0x20,
                unicode: letter == b'k' || letter == b's',
            }
        );
    }
    for not_folded in ["[a-c]", "[aAbB]", "[a\u{00E4}]", "[k\u{212A}]", "\\d", "."] {
        let hir = parse_like_regex_crate(not_folded).unwrap();
        let HirKind::Class(class) = hir.kind() else {
            panic!("{not_folded} is not a class");
        };
        assert_eq!(folded_letter_atom(class), None, "{not_folded}");
    }
}

#[tokio::test]
async fn regex_is_compiled_once_across_many_batches_and_queries() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("msg", DataType::Utf8View, true),
    ]));
    let batches: Vec<RecordBatch> = (0..30)
        .map(|b| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(vec![b * 2, b * 2 + 1])),
                    Arc::new(StringViewArray::from(vec![
                        Some("compile-once probe: timeout after 1234ms calling x"),
                        Some("compile-once probe: nothing to see here"),
                    ])),
                ],
            )
            .unwrap()
        })
        .collect();

    let ctx = make_session(true, 2);
    ctx.register_table(
        "t",
        Arc::new(MemTable::try_new(Arc::clone(&schema), vec![batches]).unwrap()),
    )
    .unwrap();

    let pattern = "compile-once probe: timeout after [0-9]{4}ms";
    for (op, case_insensitive, expected) in [
        ("~", false, 30),
        ("!~", false, 30),
        ("~*", true, 30),
        ("!~*", true, 30),
    ] {
        for _ in 0..3 {
            let out = ctx
                .sql(&format!(
                    "SELECT COUNT(*) FROM t WHERE msg {op} '{pattern}'"
                ))
                .await
                .unwrap()
                .collect()
                .await
                .unwrap();
            assert_eq!(
                out[0].column(0).as_primitive::<Int64Type>().value(0),
                expected
            );
        }
        // 30 batches x 3 queries x 2 operators per case sensitivity: one compile.
        assert_eq!(compile_count(pattern, case_insensitive), 1, "{op}");
    }
}

#[test]
fn each_thread_reuses_one_warm_clone_across_batches() {
    let values = corpus_values();
    let array = array_of(&DataType::Utf8View, &values);
    let compiled = CompiledRegex::try_new("timeout after [0-9]{4}ms", false).unwrap();
    let expected = stock_logical(&values, compiled.pattern(), false, false).unwrap();

    let before = LOCAL_CLONE_COUNT.with(|c| c.get());
    for _ in 0..40 {
        assert_eq!(
            expected,
            logical(&compiled.evaluate(array.as_ref(), false).unwrap())
        );
    }
    assert_eq!(LOCAL_CLONE_COUNT.with(|c| c.get()) - before, 1);

    // Another thread gets its own clone, and also only one.
    let compiled = Arc::new(compiled);
    let worker = {
        let compiled = Arc::clone(&compiled);
        let array = Arc::clone(&array);
        let expected = expected.clone();
        std::thread::spawn(move || {
            for _ in 0..40 {
                assert_eq!(
                    expected,
                    logical(&compiled.evaluate(array.as_ref(), false).unwrap())
                );
            }
            LOCAL_CLONE_COUNT.with(|c| c.get())
        })
    };
    assert_eq!(worker.join().unwrap(), 1);
    assert_eq!(LOCAL_CLONE_COUNT.with(|c| c.get()) - before, 1);
}

#[test]
fn thread_local_clones_are_bounded_and_never_cross_patterns() {
    let values = corpus_values();
    let array = array_of(&DataType::Utf8, &values);
    let patterns: Vec<String> = (0..MAX_LOCAL_REGEXES + 3)
        .map(|i| format!("[a-z]{{{}}}[0-9]*", i + 1))
        .collect();
    let compiled: Vec<CompiledRegex> = patterns
        .iter()
        .map(|p| CompiledRegex::try_new(p, false).unwrap())
        .collect();
    let ids: std::collections::HashSet<u64> = compiled.iter().map(|c| c.id).collect();
    assert_eq!(ids.len(), compiled.len(), "ids are unique");

    for round in 0..4 {
        for (pattern, one) in patterns.iter().zip(&compiled) {
            let expected = stock_logical(&values, pattern, false, false).unwrap();
            assert_eq!(
                expected,
                logical(&one.evaluate(array.as_ref(), false).unwrap()),
                "round {round} pattern {pattern}"
            );
            LOCAL_REGEXES.with(|cell| {
                let local = cell.borrow();
                assert!(local.len() <= MAX_LOCAL_REGEXES);
                let total: usize = local.iter().map(|entry| entry.weight).sum();
                assert!(total <= MAX_LOCAL_TOTAL_WEIGHT);
                // Every retained clone is a clone of the regex compiled under its id.
                for LocalRegex { id, regex, .. } in local.iter() {
                    if let Some(owner) = compiled.iter().find(|c| c.id == *id) {
                        assert_eq!(regex.as_str(), owner.matcher_regex().as_str());
                    }
                }
            });
        }
    }

    // A pattern too heavy to retain never enters the thread-local map.
    let heavy = CompiledRegex::try_new("\\pL{40}x", false).unwrap();
    assert!(!heavy.is_retainable());
    let before = LOCAL_CLONE_COUNT.with(|c| c.get());
    for _ in 0..3 {
        assert_eq!(
            stock_logical(&values, heavy.pattern(), false, false).unwrap(),
            logical(&heavy.evaluate(array.as_ref(), false).unwrap())
        );
    }
    assert_eq!(LOCAL_CLONE_COUNT.with(|c| c.get()) - before, 3);
    LOCAL_REGEXES.with(|cell| assert!(cell.borrow().iter().all(|entry| entry.id != heavy.id)));
    assert!(get_or_compile_regex("\\pL{40}x", false).is_some());
    assert!(REGEX_CACHE[0].get("\\pL{40}x").is_none());
}

/// A `StringViewArray` in which equal strings share one view, as arrays
/// decoded from Parquet dictionary pages do.
fn deduplicated_views(values: &[Option<String>]) -> StringViewArray {
    let mut builder = StringViewBuilder::new().with_deduplicate_strings();
    for value in values {
        builder.append_option(value.as_deref());
    }
    builder.finish()
}

#[test]
fn repeated_view_memo_and_adaptive_prefilter_keep_results_identical() {
    let messages = [
        "rpc deadline exceeded: timeout after 250ms calling payments",
        "timeout after 1234ms calling inventory-service",
        "connection reset by peer while reading response body",
        "request completed in 12ms status=200",
        "short",
        "timeout after 12ms",
        "",
        "retry 3 of 5 for upstream cluster auth-service",
    ];
    // Low cardinality (memo stays on), then a high-cardinality tail (memo turns
    // itself off), with NULLs sprinkled in.
    let mut values: Vec<Option<String>> = Vec::new();
    for i in 0..3000usize {
        values.push(if i % 97 == 0 {
            None
        } else {
            Some(messages[(i * 7 + i / 13) % messages.len()].to_owned())
        });
    }
    for i in 0..3000usize {
        values.push(Some(format!(
            "request {i} timeout after {}ms calling shard-{}",
            1000 + (i * 37) % 9000,
            i % 11
        )));
    }
    // And back to repeats, after the memo was switched off.
    for i in 0..600usize {
        values.push(Some(messages[i % 3].to_owned()));
    }
    let array = deduplicated_views(&values);
    let distinct: std::collections::HashSet<u128> = array.views().iter().copied().collect();
    assert!(
        distinct.len() < 3100,
        "views must repeat: {}",
        distinct.len()
    );

    for (pattern, case_insensitive) in [
        ("timeout after [0-9]{4}ms", false),
        ("timeout after [0-9]{4}ms", true),
        ("^rpc deadline exceeded: timeout after [0-9]+ms", false),
        ("(deadline exceeded|connection reset)", false),
        // High pass rate: the prefilter switches itself off after the probe.
        ("request [0-9]+ timeout", false),
        ("re[a-z]+ ", false),
        ("[0-9]{4}ms calling", false),
        ("e.", false),
        ("^$", false),
    ] {
        let compiled = CompiledRegex::try_new(pattern, case_insensitive).unwrap();
        for negated in [false, true] {
            let expected = stock_logical(&values, pattern, case_insensitive, negated).unwrap();
            assert_eq!(
                expected,
                logical(&compiled.evaluate(&array, negated).unwrap()),
                "views: {pattern:?} ci={case_insensitive} negated={negated}"
            );
            for dt in [DataType::Utf8, DataType::LargeUtf8] {
                let plain = plain_array(&dt, &values);
                assert_eq!(
                    expected,
                    logical(&compiled.evaluate(plain.as_ref(), negated).unwrap()),
                    "{dt:?}: {pattern:?} ci={case_insensitive} negated={negated}"
                );
            }
        }
    }
}

#[test]
fn view_memo_returns_cached_verdicts_and_switches_off_on_misses() {
    let mut memo = ViewMemo::new();
    let mut computed = 0;
    // Two keys, alternating verdicts: computed once each.
    for round in 0..10u32 {
        for (key, verdict) in [(7u128, true), (u128::MAX - 3, false)] {
            let got = memo.lookup_or_insert(key, || {
                computed += 1;
                verdict
            });
            assert_eq!(got, verdict, "round {round}");
        }
    }
    assert_eq!(computed, 2);
    assert!(memo.enabled);

    // A slot is keyed by the full view: a colliding key recomputes and
    // replaces, and the old key is recomputed when it comes back.
    let mut memo = ViewMemo::new();
    let slot_of = |view: u128| {
        (((view as u64) ^ ((view >> 64) as u64)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize
    };
    let first = 1u128;
    let colliding = (2u128..)
        .find(|candidate| slot_of(*candidate) == slot_of(first))
        .unwrap();
    assert!(memo.lookup_or_insert(first, || true));
    assert!(!memo.lookup_or_insert(colliding, || false));
    assert!(!memo.lookup_or_insert(colliding, || panic!("cached")));
    assert!(memo.lookup_or_insert(first, || true));
    assert!(memo.lookup_or_insert(first, || panic!("cached")));

    // All-distinct keys: off after the first window.
    let mut memo = ViewMemo::new();
    for key in 0..VIEW_MEMO_WINDOW as u128 {
        assert!(memo.enabled);
        memo.lookup_or_insert(key << 64 | key, || key % 2 == 0);
    }
    assert!(!memo.enabled);
}

#[test]
fn null_rows_keep_false_value_bits_and_tail_bits_stay_clear() {
    // 70 rows: crosses a 64-bit word and leaves a partial last word.
    let values: Vec<Option<String>> = (0..70)
        .map(|i| match i % 3 {
            0 => None,
            1 => Some(format!("timeout after {}ms", 1000 + i)),
            _ => Some("nothing".to_owned()),
        })
        .collect();
    let compiled = CompiledRegex::try_new("timeout after [0-9]{4}ms", false).unwrap();
    for dt in [DataType::Utf8, DataType::LargeUtf8, DataType::Utf8View] {
        let array = plain_array(&dt, &values);
        for negated in [false, true] {
            let out = compiled.evaluate(array.as_ref(), negated).unwrap();
            for row in 0..values.len() {
                let expected = match row % 3 {
                    0 => false,
                    1 => !negated,
                    _ => negated,
                };
                assert_eq!(out.values().value(row), expected, "{dt:?} row {row}");
                assert_eq!(out.is_null(row), row % 3 == 0);
            }
            // The raw bitmap has no stray bits past the last row.
            let set_bits: u32 = out
                .values()
                .inner()
                .as_slice()
                .iter()
                .map(|byte| byte.count_ones())
                .sum();
            assert_eq!(set_bits as usize, out.values().count_set_bits());
        }
    }
}

#[test]
fn prefilter_probe_switches_off_only_when_it_mostly_passes() {
    let compiled = CompiledRegex::try_new("timeout after [0-9]{4}ms", false).unwrap();
    let prefilter = compiled.matcher_prefilter();
    let regex = compiled.matcher_regex();

    let mut eval = RowEval::new(regex, prefilter);
    for i in 0..PREFILTER_PROBE_ROWS {
        assert!(eval.mode == PrefilterMode::Probing);
        assert!(!eval.matches(&format!("request {i} completed without incident")));
    }
    assert!(eval.mode == PrefilterMode::On);
    assert!(eval.matches("x timeout after 1234ms"));
    assert!(!eval.matches("x timeout after 12ms"));

    let mut eval = RowEval::new(regex, prefilter);
    for i in 0..PREFILTER_PROBE_ROWS {
        // The literal is present in every row; only some match.
        let haystack = format!("timeout after {}ms", 900 + i);
        assert_eq!(eval.matches(&haystack), 900 + i >= 1000);
    }
    assert!(eval.mode == PrefilterMode::Off);
    assert!(eval.matches("x timeout after 1234ms"));
    assert!(!eval.matches("no literal here at all"));

    let unfiltered = CompiledRegex::try_new("(a|b)[0-9]", false).unwrap();
    let eval = RowEval::new(unfiltered.matcher_regex(), unfiltered.matcher_prefilter());
    assert!(eval.mode == PrefilterMode::Off);
}

#[tokio::test]
async fn parquet_filter_pushdown_is_preserved() {
    let dir = TempDir::new().unwrap();
    let file1 = dir.path().join("part1.parquet");
    let file2 = dir.path().join("part2.parquet");

    // File 1: several small row groups.
    let schema1 = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("msg", DataType::Utf8, true),
    ]));
    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(8))
        .build();
    let mut writer1 = ArrowWriter::try_new(
        std::fs::File::create(&file1).unwrap(),
        Arc::clone(&schema1),
        Some(props),
    )
    .unwrap();
    let values = corpus_values();
    let ids = Arc::new(Int32Array::from_iter_values(0..values.len() as i32)) as ArrayRef;
    let msgs = plain_array(&DataType::Utf8, &values);
    writer1
        .write(&RecordBatch::try_new(Arc::clone(&schema1), vec![ids, msgs]).unwrap())
        .unwrap();
    writer1.close().unwrap();

    // File 2: schema evolution, `msg` is missing (all NULL).
    let schema2 = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
    let mut writer2 = ArrowWriter::try_new(
        std::fs::File::create(&file2).unwrap(),
        Arc::clone(&schema2),
        None,
    )
    .unwrap();
    let extra_ids = Arc::new(Int32Array::from(vec![1000, 1001, 1002])) as ArrayRef;
    writer2
        .write(&RecordBatch::try_new(Arc::clone(&schema2), vec![extra_ids]).unwrap())
        .unwrap();
    writer2.close().unwrap();

    let native = make_session(false, 8);
    let opt = make_session(true, 8);
    let dir_url = format!("{}/", dir.path().display());
    for ctx in [&native, &opt] {
        ctx.register_parquet("logs", &dir_url, ParquetReadOptions::default())
            .await
            .unwrap();
    }

    for (sql, expected_udf) in [
        (
            "SELECT id, msg FROM logs WHERE msg ~ 'timeout after [0-9]{4}ms'",
            "compiled_regex_match(",
        ),
        (
            "SELECT id FROM logs WHERE msg ~ 'timeout after [0-9]{4}ms'",
            "compiled_regex_match(",
        ),
        (
            "SELECT id FROM logs WHERE msg !~ '^rpc .*[0-9]+ms$'",
            "compiled_regex_not_match(",
        ),
        (
            "SELECT id FROM logs WHERE msg ~* 'error.'",
            "compiled_regex_imatch(",
        ),
        (
            "SELECT id FROM logs WHERE msg !~* 'error.'",
            "compiled_regex_not_imatch(",
        ),
        (
            "SELECT id FROM logs WHERE regexp_like(msg, '[0-9]{4}ms calling')",
            "compiled_regex_match(",
        ),
    ] {
        let plan = explain(&opt, sql).await;
        assert!(
            plan.contains("DataSourceExec:") && plan.contains("predicate="),
            "expected a Parquet DataSourceExec predicate for `{sql}`:\n{plan}"
        );
        let predicate = plan.split("predicate=").nth(1).unwrap_or_default();
        assert!(
            predicate.contains(expected_udf),
            "expected `{expected_udf}` inside the Parquet predicate for `{sql}`:\n{plan}"
        );
        assert!(
            !plan.contains("FilterExec:"),
            "filter was not pushed down for `{sql}`:\n{plan}"
        );
        // Stock DataFusion pushes the operator down the same way.
        let native_plan = explain(&native, sql).await;
        assert!(!native_plan.contains("FilterExec:"), "{native_plan}");

        assert_eq!(
            run_sql(&native, sql).await,
            run_sql(&opt, sql).await,
            "Parquet execution mismatch for `{sql}`"
        );
    }

    for sql in [
        "SELECT id FROM logs WHERE msg ~ '(deadline exceeded|connection reset)'",
        "SELECT id FROM logs WHERE msg !~ '(deadline exceeded|connection reset)'",
        "SELECT id FROM logs WHERE msg ~* 'k+elvin.?' OR msg ~ '^$'",
        "SELECT id FROM logs WHERE msg !~* 'di[s]k.' AND id < 40",
        "SELECT id FROM logs WHERE msg ~ 'e.'",
        "SELECT id FROM logs WHERE msg !~ 'e.'",
    ] {
        assert_eq!(
            run_sql(&native, sql).await,
            run_sql(&opt, sql).await,
            "Parquet execution mismatch for `{sql}`"
        );
    }
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

fn haystack_token() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "a",
        "b",
        "c",
        "e",
        "k",
        "K",
        "s",
        "S",
        "x",
        "1",
        "7",
        " ",
        "-",
        ".",
        "\n",
        "\r\n",
        "\0",
        "\u{212A}",
        "\u{017F}",
        "\u{00E9}",
        "\u{65E5}",
        "\u{1F680}",
        "err",
        "ERR",
        "disk",
        "DISK",
        "di\u{017F}\u{212A}",
        "timeout",
        "Timeout",
        "ks",
        "abc",
    ])
}

fn haystack() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        1 => Just(None),
        9 => prop::collection::vec(haystack_token(), 0..8).prop_map(|tokens| Some(tokens.concat())),
    ]
}

/// Random pattern text from a small regex grammar. Includes fragments that do
/// not compile; those must fail exactly like stock.
fn pattern_text() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        8 => prop::sample::select(vec![
            "a", "b", "c", "e", "k", "K", "s", "S", "x", "1", "7", " ", "-", "err", "ERR", "disk",
            "timeout", "ks", "abc", "\u{212A}", "\u{017F}", "\u{00E9}", "\u{65E5}",
        ])
        .prop_map(str::to_owned),
        4 => prop::sample::select(vec![
            ".", "\\d", "\\w", "\\s", "\\S", "\\.", "\\\\", "\\n", "\\x00", "[a-c]", "[^a]",
            "[kK]", "[sS]", "[0-9]", "[[:alpha:]]", "\\p{Lu}", "[k\u{212A}]", "[eE\u{00E9}]",
        ])
        .prop_map(str::to_owned),
        2 => prop::sample::select(vec!["^", "$", "\\b", "\\B", "\\A", "\\z"]).prop_map(str::to_owned),
        1 => prop::sample::select(vec!["(?i)", "(?s)", "(?m)", "(?x)", "(?-u)", "(?U)", "(?R)"])
            .prop_map(str::to_owned),
        // Fragments that are usually syntax errors.
        1 => prop::sample::select(vec!["(", ")", "[", "{2", "*", "\\", "(?", "a{3,1}"])
            .prop_map(str::to_owned),
    ];
    leaf.prop_recursive(4, 24, 4, |inner| {
        prop_oneof![
            4 => prop::collection::vec(inner.clone(), 2..5).prop_map(|parts| parts.concat()),
            2 => (inner.clone(), inner.clone()).prop_map(|(a, b)| format!("{a}|{b}")),
            2 => inner.clone().prop_map(|a| format!("({a})")),
            1 => inner.clone().prop_map(|a| format!("(?:{a})")),
            1 => inner.clone().prop_map(|a| format!("(?i:{a})")),
            1 => inner.clone().prop_map(|a| format!("(?-i:{a})")),
            1 => inner.clone().prop_map(|a| format!("(?s:{a})")),
            1 => inner.clone().prop_map(|a| format!("(?m:{a})")),
            3 => (inner.clone(), prop::sample::select(vec!["*", "+", "?", "*?", "+?", "{2}", "{1,3}", "{0,2}", "{2,}"]))
                .prop_map(|(a, op)| format!("(?:{a}){op}")),
            1 => (inner, prop::sample::select(vec!["*", "+", "?", "{2}"]))
                .prop_map(|(a, op)| format!("{a}{op}")),
        ]
    })
}

/// A pattern together with a string it matches when used case-sensitively.
#[derive(Clone, Debug)]
struct Piece {
    pattern: String,
    sample: String,
}

fn piece() -> impl Strategy<Value = Piece> {
    let leaf = prop_oneof![
        6 => prop::sample::select(vec![
            "a", "k", "s", "x", "7", " ", "-", ".", "err", "ERR", "disk", "Disk", "timeout",
            "ks", "sk", "abc", "\u{00E9}", "\u{65E5}", "a.b", "[x]", "100%",
        ])
        .prop_map(|literal| Piece {
            pattern: regex::escape(literal),
            sample: literal.to_owned(),
        }),
        3 => prop::sample::select(vec![
            ("[0-9]", "5"),
            ("\\d", "7"),
            ("\\w", "x"),
            (".", "q"),
            ("[a-c]", "b"),
            ("[kK]", "k"),
            ("[sS]", "S"),
            ("\\s", " "),
            ("[^0-9]", "k"),
        ])
        .prop_map(|(pattern, sample)| Piece {
            pattern: pattern.to_owned(),
            sample: sample.to_owned(),
        }),
    ];
    leaf.prop_recursive(4, 24, 4, |inner| {
        prop_oneof![
            5 => prop::collection::vec(inner.clone(), 2..5).prop_map(|parts| Piece {
                pattern: parts.iter().map(|p| p.pattern.as_str()).collect(),
                sample: parts.iter().map(|p| p.sample.as_str()).collect(),
            }),
            2 => (inner.clone(), inner.clone(), any::<bool>()).prop_map(|(a, b, left)| Piece {
                pattern: format!("(?:{}|{})", a.pattern, b.pattern),
                sample: if left { a.sample } else { b.sample },
            }),
            2 => inner.clone().prop_map(|a| Piece {
                pattern: format!("({})", a.pattern),
                sample: a.sample,
            }),
            3 => (inner.clone(), prop::sample::select(vec![
                ("+", 1usize), ("+", 2), ("*", 0), ("*", 2), ("?", 0), ("?", 1), ("{2}", 2),
                ("{1,3}", 3), ("{0,2}", 0), ("{2,}", 3), ("+?", 1),
            ]))
            .prop_map(|(a, (op, repeats))| Piece {
                pattern: format!("(?:{}){op}", a.pattern),
                sample: a.sample.repeat(repeats),
            }),
            1 => inner.clone().prop_map(|a| Piece {
                pattern: format!("(?s:{})", a.pattern),
                sample: a.sample,
            }),
            1 => inner.prop_map(|a| Piece {
                pattern: format!("(?-i:{})", a.pattern),
                sample: a.sample,
            }),
        ]
    })
}

/// Rewrites `sample` into a string that is equal to it under Unicode simple
/// case folding, driven by `choices`.
fn refold(sample: &str, choices: &[u8]) -> String {
    sample
        .chars()
        .enumerate()
        .map(|(i, c)| {
            let choice = choices.get(i % choices.len().max(1)).copied().unwrap_or(0);
            match (choice % 4, c) {
                (1, _) if c.is_ascii_lowercase() => c.to_ascii_uppercase(),
                (1, _) if c.is_ascii_uppercase() => c.to_ascii_lowercase(),
                (2, 'k' | 'K') => '\u{212A}',
                (2, 's' | 'S') => '\u{017F}',
                _ => c,
            }
        })
        .collect()
}

fn check_kernel_against_stock(
    values: &[Option<String>],
    pattern: &str,
) -> std::result::Result<(), TestCaseError> {
    for case_insensitive in [false, true] {
        let stock = stock_logical(values, pattern, case_insensitive, false);
        let compiled = CompiledRegex::try_new(pattern, case_insensitive);
        match (&stock, &compiled) {
            (Err(_), Err(_)) => continue,
            (Ok(_), Ok(_)) => {}
            _ => {
                return Err(TestCaseError::fail(format!(
                    "compile disagreement for {pattern:?} ci={case_insensitive}: stock ok={} ours ok={}",
                    stock.is_ok(),
                    compiled.is_ok()
                )));
            }
        }
        let (stock, compiled) = (stock.unwrap(), compiled.unwrap());

        // prefilter rejects => regex does not match
        if let Matcher::Regex {
            regex, prefilter, ..
        } = &compiled.matcher
        {
            for value in values.iter().flatten() {
                if !prefilter.may_match(value.as_bytes()) {
                    prop_assert!(
                        !regex.is_match(value),
                        "prefilter {} rejected {value:?}, which matches {pattern:?} ci={case_insensitive}",
                        prefilter.describe()
                    );
                }
                prop_assert!(
                    value.len() >= prefilter.min_len() || !regex.is_match(value),
                    "min_len {} is wrong for {value:?} / {pattern:?}",
                    prefilter.min_len()
                );
            }
        }

        for negated in [false, true] {
            let expected: Vec<Option<bool>> =
                stock.iter().map(|v| v.map(|b| b != negated)).collect();
            for dt in all_types() {
                let array = array_of(&dt, values);
                let actual = compiled.evaluate(array.as_ref(), negated).unwrap();
                prop_assert_eq!(
                    &expected,
                    &logical(&actual),
                    "pattern {:?} ci={} negated={} type {:?} prefilter {}",
                    pattern,
                    case_insensitive,
                    negated,
                    dt,
                    compiled.prefilter_description()
                );
            }
            let views = deduplicated_views(values);
            prop_assert_eq!(
                &expected,
                &logical(&compiled.evaluate(&views, negated).unwrap())
            );
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn random_patterns_behave_like_stock(
        pattern in pattern_text(),
        values in prop::collection::vec(haystack(), 0..24),
    ) {
        check_kernel_against_stock(&values, &pattern)?;
    }

    /// Haystacks built around a string the pattern is known to match, so the
    /// "prefilter rejects => no match" direction is exercised on real matches.
    #[test]
    fn prefilter_never_rejects_a_match(
        piece in piece(),
        anchored in any::<bool>(),
        inline_flag in prop::sample::select(vec!["", "", "(?i)", "(?m)", "(?s)", "(?x)"]),
        prefix in prop::collection::vec(haystack_token(), 0..4),
        suffix in prop::collection::vec(haystack_token(), 0..4),
        choices in prop::collection::vec(any::<u8>(), 1..12),
        noise in prop::collection::vec(haystack(), 0..6),
    ) {
        let pattern = format!(
            "{inline_flag}{}{}",
            if anchored { "^" } else { "" },
            piece.pattern
        );
        let prefix = if anchored { String::new() } else { prefix.concat() };
        let suffix = suffix.concat();
        let mut values = vec![
            Some(format!("{prefix}{}{suffix}", piece.sample)),
            Some(format!("{prefix}{}{suffix}", refold(&piece.sample, &choices))),
            Some(piece.sample.clone()),
            Some(refold(&piece.sample, &choices)),
            Some(piece.sample.to_uppercase()),
            Some(format!("{suffix}{prefix}")),
        ];
        // Near misses: the sample with one character removed.
        if let Some((cut, c)) = piece.sample.char_indices().nth(choices[0] as usize % piece.sample.chars().count().max(1)) {
            let mut near = piece.sample.clone();
            near.replace_range(cut..cut + c.len_utf8(), "");
            values.push(Some(format!("{prefix}{near}{suffix}")));
        }
        values.extend(noise);

        // The generator's own contract: the sample matches case-sensitively
        // (free-spacing mode changes what the literal text means).
        if inline_flag != "(?x)" {
            let regex = Regex::new(&pattern).unwrap();
            prop_assert!(regex.is_match(&piece.sample), "{pattern:?} vs {:?}", piece.sample);
        }
        check_kernel_against_stock(&values, &pattern)?;
    }

    #[test]
    fn untrusted_pattern_text_never_panics(
        chars in prop::collection::vec(any::<char>(), 0..48),
        ascii in "[ -~]{0,48}",
        values in prop::collection::vec(haystack(), 0..6),
    ) {
        for pattern in [chars.into_iter().collect::<String>(), ascii] {
            check_kernel_against_stock(&values, &pattern)?;
        }
    }

    #[test]
    fn long_low_and_high_cardinality_batches_match_stock(
        piece in piece(),
        pool in prop::collection::vec(haystack(), 1..40),
        picks in prop::collection::vec(any::<u16>(), 1300..1700),
        distinct_tail in any::<bool>(),
    ) {
        // More than one probe window and one memo window of rows.
        let mut values: Vec<Option<String>> = picks
            .iter()
            .enumerate()
            .map(|(i, pick)| {
                let base = pool[*pick as usize % pool.len()].clone();
                if i % 5 == 0 {
                    Some(format!("{}{}", base.unwrap_or_default(), piece.sample))
                } else {
                    base
                }
            })
            .collect();
        if distinct_tail {
            for (i, value) in values.iter_mut().enumerate().skip(700) {
                if let Some(v) = value {
                    let _ = write!(v, " #{i}");
                }
            }
        }
        check_kernel_against_stock(&values, &piece.pattern)?;
    }
}
