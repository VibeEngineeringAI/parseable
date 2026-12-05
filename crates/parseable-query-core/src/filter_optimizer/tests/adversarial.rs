//! Adversarial tests for the LIKE / ILIKE fast paths, written by an independent reviewer.
//!
//! Every test compares against Arrow's own `like` / `ilike` kernels (what stock
//! DataFusion 55 calls) or against a stock `SessionContext` without the rule.

use super::*;

use std::collections::BTreeMap;

use datafusion::arrow::buffer::{Buffer, NullBuffer, ScalarBuffer};
use datafusion::arrow::compute::cast;

/// Every string over `alphabet` of up to `max_len` atoms (including "").
fn all_strings(alphabet: &[&str], max_len: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut frontier = vec![String::new()];
    for _ in 0..max_len {
        let mut next = Vec::with_capacity(frontier.len() * alphabet.len());
        for s in &frontier {
            for a in alphabet {
                next.push(format!("{s}{a}"));
            }
        }
        out.extend(next.iter().cloned());
        frontier = next;
    }
    out
}

/// Wildcards, the escape character (so `\%`, `\_`, `\\`, `\a` and trailing `\`
/// all occur), ASCII letters with and without non-ASCII fold partners, and a
/// fold partner itself.
const PATTERN_ALPHABET: &[&str] = &["a", "k", "S", "%", "_", "\\", "\u{212A}"];
/// Haystack characters: both cases, both fold partners, `\n`, LIKE syntax
/// characters as data, 2- and 4-byte characters.
const HAYSTACK_ALPHABET: &[&str] = &[
    "a",
    "K",
    "k",
    "\u{212A}",
    "s",
    "\u{017F}",
    "\n",
    "%",
    "\\",
    "_",
    "\u{00E9}",
    "\u{1F680}",
];
/// Long enough to push rows out of line (> 12 bytes) and onto the 32-byte SIMD
/// scans of the contains kernels / prefilter.
const PAD: &str = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

fn haystack_rows(alphabet: &[&str]) -> Vec<Option<String>> {
    let mut rows = vec![None];
    for h in all_strings(alphabet, 3) {
        rows.push(Some(format!("{PAD}{h}")));
        rows.push(Some(format!("{h}{PAD}")));
        rows.push(Some(format!("{h}{PAD}{h}")));
        rows.push(Some(h));
    }
    rows
}

fn kind_name(kind: &MatcherKind) -> &'static str {
    match kind {
        MatcherKind::MatchAll => "MatchAll",
        MatcherKind::AsciiExact(_) => "AsciiExact",
        MatcherKind::AsciiStartsWith(_) => "AsciiStartsWith",
        MatcherKind::AsciiEndsWith(_) => "AsciiEndsWith",
        MatcherKind::AsciiContains(_) => "AsciiContains",
        MatcherKind::LiteralChain(_) => "LiteralChain",
        MatcherKind::Prefiltered { .. } => "Prefiltered",
        MatcherKind::Regex(_) => "Regex",
    }
}

/// All patterns of up to 4 atoms over [`PATTERN_ALPHABET`] (2801) against
/// ~7.5k haystacks: array kernels (Utf8 + Utf8View), the scalar path, and the
/// prefilter checked directly as a necessary condition (the adaptive bypass
/// would otherwise hide a prefilter false negative on large batches).
fn check_exhaustive(
    case_insensitive: bool,
    pattern_alphabet: &[&str],
    pattern_len: usize,
    haystack_alphabet: &[&str],
) {
    let rows = haystack_rows(haystack_alphabet);
    let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
    let utf8: ArrayRef = Arc::new(StringArray::from(refs.clone()));
    let view: ArrayRef = Arc::new(StringViewArray::from(refs.clone()));
    let mut failures: Vec<String> = Vec::new();
    let mut kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut prefilter_checks = 0usize;

    for pattern in all_strings(pattern_alphabet, pattern_len) {
        let want = arrow_like(utf8.as_ref(), &pattern, case_insensitive, false);
        let matcher = Arc::new(CompiledMatcher::try_new(&pattern, case_insensitive).unwrap());
        *kinds.entry(kind_name(&matcher.kind)).or_default() += 1;
        let udf = CompiledILikeUdf::new(
            pattern.clone(),
            case_insensitive,
            false,
            Arc::clone(&matcher),
        );
        for (layout, array) in [("Utf8", &utf8), ("Utf8View", &view)] {
            let got = udf.eval_array(array.as_ref()).unwrap();
            if got != want {
                let row = (0..want.len())
                    .find(|&i| {
                        got.is_valid(i) != want.is_valid(i)
                            || (want.is_valid(i) && got.value(i) != want.value(i))
                    })
                    .unwrap();
                failures.push(format!(
                    "{layout} ci={case_insensitive} pattern={pattern:?} row={:?} stock={:?} new={:?} kind={}",
                    refs[row],
                    want.is_valid(row).then(|| want.value(row)),
                    got.is_valid(row).then(|| got.value(row)),
                    kind_name(&matcher.kind)
                ));
            }
        }
        for (i, row) in refs.iter().enumerate() {
            let Some(row) = row else { continue };
            let stock = want.value(i);
            if matcher.is_match(row).unwrap() != stock {
                failures.push(format!(
                    "scalar ci={case_insensitive} pattern={pattern:?} row={row:?} stock={stock}"
                ));
            }
            if let MatcherKind::Prefiltered { prefilter, .. } = &matcher.kind {
                prefilter_checks += 1;
                if stock && !prefilter.may_match(row.as_bytes()) {
                    failures.push(format!(
                        "prefilter false negative ci={case_insensitive} pattern={pattern:?} row={row:?}"
                    ));
                }
            }
        }
        if failures.len() > 50 {
            break;
        }
    }
    eprintln!(
        "r3 exhaustive ci={case_insensitive}: rows={} kinds={kinds:?} prefilter_checks={prefilter_checks}",
        rows.len()
    );
    assert!(
        failures.is_empty(),
        "{} mismatches, first: {:#?}",
        failures.len(),
        &failures[..failures.len().min(20)]
    );
}

#[test]
fn exhaustive_small_alphabet_case_sensitive() {
    check_exhaustive(false, PATTERN_ALPHABET, 5, HAYSTACK_ALPHABET);
}

const PATTERN_ALPHABET_B: &[&str] = &["b", "s", "%", "_", "\\", "\u{00E9}", "\n"];
const HAYSTACK_ALPHABET_B: &[&str] = &[
    "b", "B", "s", "S", "\u{017F}", "\u{00E9}", "\u{00C9}", "\n", "\\", "%", "_", "\u{65E5}",
];

#[test]
fn exhaustive_alphabet_b_case_sensitive() {
    check_exhaustive(false, PATTERN_ALPHABET_B, 5, HAYSTACK_ALPHABET_B);
}

#[test]
fn exhaustive_alphabet_b_case_insensitive() {
    check_exhaustive(true, PATTERN_ALPHABET_B, 5, HAYSTACK_ALPHABET_B);
}

#[test]
fn exhaustive_small_alphabet_case_insensitive() {
    check_exhaustive(true, PATTERN_ALPHABET, 5, HAYSTACK_ALPHABET);
}

/// Hand-built string view for `bytes` stored at `buffer[offset..]`.
fn make_view(bytes: &[u8], buffer_index: u32, offset: u32) -> u128 {
    let len = bytes.len() as u32;
    let mut raw = [0u8; 16];
    raw[..4].copy_from_slice(&len.to_le_bytes());
    if bytes.len() <= 12 {
        raw[4..4 + bytes.len()].copy_from_slice(bytes);
    } else {
        raw[4..8].copy_from_slice(&bytes[..4]);
        raw[8..12].copy_from_slice(&buffer_index.to_le_bytes());
        raw[12..16].copy_from_slice(&offset.to_le_bytes());
    }
    u128::from_le_bytes(raw)
}

const MEMO_PATTERNS: &[&str] = &[
    "%needle_994821%",
    "%needle\\_994821%",
    "%NEEDLE%",
    "%needle%tail%",
    "%_eedle%",
    "%k%",
    "%s%",
    "%ks%",
    "%tail_AAAA",
    "%AAAA",
    "%tail%B_BB",
    "needle%",
    "_eedle%",
    "%\u{212A}%",
    "%e%e%e%e%",
    "%needle%needle%",
    "%x_x%",
    "%%",
    "_%",
];

/// One `StringViewArray` that mixes inline and out-of-line views, the same
/// strings in two different buffers (equal content, different views), long
/// strings with the same length and 4-byte prefix that differ only later,
/// NULL slots whose views point at matching strings, and enough repeats to
/// keep the memo on and the prefilter probe past 1024 rows; then slices.
#[test]
fn view_memo_adversarial_layouts() {
    let distinct: Vec<String> = vec![
        "needle_994821 tail AAAA".into(),
        "needle_994821 tail BBBB".into(),
        "needle-994821 tail AAAA".into(),
        "NEEDLE_994821 tail B\u{212A}BB".into(),
        "needle_99482 tail sAAAA".into(),
        "nee\u{017F}dle tail AAAA xx".into(),
        "needleneedle tail AAAA".into(),
        "x\nx needle tail \u{1F680}".into(),
        "short k".into(),
        "s".into(),
        "".into(),
        "needle_99482".into(),  // 12 bytes: largest inline view
        "needle_994821".into(), // 13 bytes: smallest out-of-line view
        "\u{212A}\u{212A}\u{212A}\u{212A}".into(), // 12 bytes inline, non-ASCII
    ];
    // Buffer 0: strings in order; buffer 1: reversed, with a leading gap.
    let mut buf0 = Vec::new();
    let mut buf1 = vec![b'#'; 7];
    let mut views0 = Vec::new();
    let mut views1 = vec![0u128; distinct.len()];
    for s in &distinct {
        views0.push(make_view(s.as_bytes(), 0, buf0.len() as u32));
        buf0.extend_from_slice(s.as_bytes());
    }
    for (j, s) in distinct.iter().enumerate().rev() {
        views1[j] = make_view(s.as_bytes(), 1, buf1.len() as u32);
        buf1.extend_from_slice(s.as_bytes());
    }

    let n_rows = 6000usize;
    let mut views = Vec::with_capacity(n_rows);
    let mut valid = Vec::with_capacity(n_rows);
    let mut logical: Vec<Option<String>> = Vec::with_capacity(n_rows);
    for i in 0..n_rows {
        let j = (i * 7 + i / 13) % distinct.len();
        let v = if i % 3 == 0 { views1[j] } else { views0[j] };
        if i % 5 == 0 {
            // NULL slot whose (valid) view is the view of the first string,
            // which matches most patterns.
            views.push(views0[0]);
            valid.push(false);
            logical.push(None);
        } else {
            views.push(v);
            valid.push(true);
            logical.push(Some(distinct[j].clone()));
        }
    }
    let array = StringViewArray::try_new(
        ScalarBuffer::from(views),
        vec![Buffer::from_vec(buf0), Buffer::from_vec(buf1)],
        Some(NullBuffer::from(valid)),
    )
    .unwrap();
    let plain = StringArray::from(logical.iter().map(|s| s.as_deref()).collect::<Vec<_>>());

    let mut failures = Vec::new();
    for (offset, len) in [
        (0usize, n_rows),
        (1, n_rows - 1),
        (7, 1500),
        (129, 4000),
        (1023, 2048),
        (1025, 10),
        (5999, 1),
    ] {
        let view_slice = array.slice(offset, len);
        let plain_slice = plain.slice(offset, len);
        for pattern in MEMO_PATTERNS {
            for case_insensitive in [false, true] {
                for negated in [false, true] {
                    let stock = arrow_like(&view_slice, pattern, case_insensitive, negated);
                    let stock_plain = arrow_like(&plain_slice, pattern, case_insensitive, negated);
                    assert_eq!(
                        stock, stock_plain,
                        "arrow disagrees with itself on {pattern:?}"
                    );
                    let got = compiled_like(&view_slice, pattern, case_insensitive, negated);
                    if got != stock {
                        failures.push(format!(
                            "slice=({offset},{len}) pattern={pattern:?} ci={case_insensitive} neg={negated}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Dictionary arrays (NULL keys, a NULL value slot, unreferenced values, values
/// with repeated views) against Arrow on the materialized column.
#[test]
fn dictionaries_match_materialized_arrow() {
    let values = StringViewArray::from(vec![
        None,
        Some("needle_994821 tail AAAA"),
        Some("unreferenced needle value"),
        Some("NEEDLE_994821 tail B\u{212A}BB"),
        Some("needle_994821 tail AAAA"),
        Some("s"),
        Some(""),
    ]);
    let keys = Int32Array::from(
        (0..3000)
            .map(|i| match i % 9 {
                0 => None,
                1 => Some(0),
                n => Some([1, 3, 4, 5, 6, 1, 4][n as usize - 2]),
            })
            .collect::<Vec<_>>(),
    );
    for values in [
        Arc::new(values.clone()) as ArrayRef,
        cast(&values, &DataType::Utf8).unwrap(),
        cast(&values, &DataType::LargeUtf8).unwrap(),
    ] {
        let dict = DictionaryArray::<Int32Type>::try_new(keys.clone(), values).unwrap();
        let materialized = cast(&dict, &DataType::Utf8).unwrap();
        for pattern in MEMO_PATTERNS {
            for case_insensitive in [false, true] {
                for negated in [false, true] {
                    let stock = arrow_like(&materialized, pattern, case_insensitive, negated);
                    let got = compiled_like(&dict, pattern, case_insensitive, negated);
                    assert_eq!(
                        got, stock,
                        "dict pattern={pattern:?} ci={case_insensitive} neg={negated}"
                    );
                }
            }
        }
    }
}

/// A pattern whose literal is too large for the regex crate's default size
/// limit makes stock DataFusion fail the query. The regex-free kernels never
/// build a regex, so the rule must leave oversized patterns alone.
#[test]
fn oversized_patterns_are_left_to_stock() {
    let rows = StringArray::from(vec![Some("a b c"), None]);
    for n in [4_090usize, 100_000, 400_000, 1_000_000] {
        let pattern = format!("%{}%c%", "ab".repeat(n / 2));
        let stock = like(&rows, &StringArray::new_scalar(pattern.as_str()));
        for case_insensitive in [false, true] {
            let rewritable = like_is_rewritable(&pattern, case_insensitive);
            assert_eq!(rewritable, pattern.len() <= 4096, "len={}", pattern.len());
            // Whatever the rule does take over must compile in stock too.
            assert!(!rewritable || stock.is_ok(), "len={}", pattern.len());
        }
    }
    // Still rewritten right at the limit, for every regex-free kernel.
    for pattern in [
        format!("%{}%c%", "a".repeat(4092)),
        format!(r"%{}\_%", "a".repeat(4092)),
    ] {
        assert_eq!(pattern.len(), 4096);
        assert!(like_is_rewritable(&pattern, false));
        assert!(like_is_rewritable(&pattern, true));
        assert!(like(&rows, &StringArray::new_scalar(pattern.as_str())).is_ok());
        assert!(ilike(&rows, &StringArray::new_scalar(pattern.as_str())).is_ok());
    }
}

/// The same end to end through SQL: stock and the rule agree on erroring.
#[tokio::test]
async fn oversized_literal_pattern_sql_parity() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("abab c"), None])),
        ],
    )
    .unwrap();
    let pattern = format!("%{}%c%", "ab".repeat(500_000));
    let sql = format!("SELECT id FROM t WHERE s LIKE '{pattern}'");
    let mut outcomes = Vec::new();
    for with_rule in [false, true] {
        let ctx = make_session(with_rule, 16);
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
        let result = match ctx.sql(&sql).await {
            Ok(df) => df.collect().await.map(|b| collect_ids(&b)),
            Err(e) => Err(e),
        };
        outcomes.push(match result {
            Ok(ids) => format!("ok({ids:?})"),
            Err(e) => {
                let e = e.to_string();
                format!("err({})", &e[..e.len().min(120)])
            }
        });
    }
    eprintln!("stock={} new={}", outcomes[0], outcomes[1]);
    assert_eq!(
        outcomes[0].starts_with("ok"),
        outcomes[1].starts_with("ok"),
        "stock={} new={}",
        outcomes[0],
        outcomes[1]
    );
}

/// SQL differential on large, repetitive batches (memo on, prefilter probe
/// past 1024 rows) for random patterns, all four operators, all string types.
#[test]
fn sql_differential_random_patterns_large_batches() {
    use proptest::test_runner::{Config, TestRunner};

    let pool: Vec<Option<String>> = vec![
        None,
        Some("needle_994821 seq with the needle".into()),
        Some("connection reset by peer".into()),
        Some("Kelvin \u{212A} and long \u{017F} s".into()),
        Some("a\nb%c_d\\e".into()),
        Some("".into()),
        Some("ab".into()),
        Some("\u{00C9}t\u{00E9} \u{1F680} \u{65E5}".into()),
        Some("x".repeat(40)),
        Some("aKs".into()),
    ];
    let n_rows = 3000usize;
    let rows: Vec<Option<String>> = (0..n_rows)
        .map(|i| pool[(i * 7 + i / 11) % pool.len()].clone())
        .collect();
    let refs: Vec<Option<&str>> = rows.iter().map(|r| r.as_deref()).collect();
    let ids: ArrayRef = Arc::new(Int32Array::from_iter_values(0..n_rows as i32));
    let utf8 = StringArray::from(refs.clone());
    let dict_keys = Int32Array::from(
        (0..n_rows)
            .map(|i| {
                rows[i]
                    .as_ref()
                    .map(|_| ((i * 7 + i / 11) % pool.len()) as i32)
            })
            .collect::<Vec<_>>(),
    );
    let dict_values = StringArray::from(pool.iter().map(|s| s.as_deref()).collect::<Vec<_>>());
    let columns: Vec<(DataType, ArrayRef)> = vec![
        (DataType::Utf8, Arc::new(utf8.clone())),
        (
            DataType::LargeUtf8,
            cast(&utf8, &DataType::LargeUtf8).unwrap(),
        ),
        (
            DataType::Utf8View,
            Arc::new(StringViewArray::from(refs.clone())),
        ),
        (
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    dict_keys.clone(),
                    Arc::new(dict_values.clone()),
                )
                .unwrap(),
            ),
        ),
        (
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8View)),
            Arc::new(
                DictionaryArray::<Int32Type>::try_new(
                    dict_keys,
                    cast(&dict_values, &DataType::Utf8View).unwrap(),
                )
                .unwrap(),
            ),
        ),
    ];
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut sessions = Vec::new();
    for (dt, col) in &columns {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("s", dt.clone(), true),
        ]));
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![ids.clone(), col.clone()]).unwrap();
        let stock = make_session(false, 4096);
        let new = make_session(true, 4096);
        for ctx in [&stock, &new] {
            ctx.register_table(
                "t",
                Arc::new(
                    MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap(),
                ),
            )
            .unwrap();
        }
        sessions.push((dt.clone(), stock, new));
    }

    let mut runner = TestRunner::new(Config {
        cases: 200,
        ..Config::default()
    });
    runner
        .run(&pattern_strategy(), |pattern| {
            let sql_lit = pattern.replace('\'', "''");
            for (dt, stock, new) in &sessions {
                for op in ["LIKE", "NOT LIKE", "ILIKE", "NOT ILIKE"] {
                    let sql = format!("SELECT id, s {op} '{sql_lit}' FROM t");
                    let (a, b) = runtime.block_on(async {
                        let a = stock.sql(&sql).await.unwrap().collect().await.unwrap();
                        let b = new.sql(&sql).await.unwrap().collect().await.unwrap();
                        (collect_id_bool(&a), collect_id_bool(&b))
                    });
                    prop_assert_eq!(a, b, "{:?} `{}`", dt, sql);
                }
            }
            Ok(())
        })
        .unwrap();
}

/// A panic inside `with_local`, nested use of the same regex on one thread, and
/// more distinct regexes than the per-thread cache holds never change results.
#[test]
fn shared_regex_panic_nesting_and_eviction() {
    use like_kernels::SharedRegex;

    let re = SharedRegex::new(Regex::new("^a.c$").unwrap());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        re.with_local(|_| panic!("boom"));
    }));
    assert!(caught.is_err());
    assert!(re.with_local(|r| r.is_match("abc")));
    // Nested use of the same regex on one thread.
    let nested = re.with_local(|outer| {
        let inner = re.with_local(|inner| inner.is_match("axc"));
        inner && outer.is_match("abc") && !outer.is_match("abd")
    });
    assert!(nested);
    // Many regexes cycled on one thread (cache holds 4).
    let many: Vec<SharedRegex> = (0..9)
        .map(|d| SharedRegex::new(Regex::new(&format!("^{d}.$")).unwrap()))
        .collect();
    for round in 0..50 {
        for (d, r) in many.iter().enumerate() {
            let hay = format!("{d}{round}");
            assert_eq!(r.with_local(|r| r.is_match(&hay)), round < 10);
        }
    }
}

/// ILIKE needles around the 64-byte AsciiContains / prefilter truncation
/// limit, with every position replaced by a fold partner, an upper-case letter
/// or deleted, embedded in padding on either side.
#[test]
fn long_ilike_needles_around_truncation_limit() {
    let base = "kSaxsKbyskzqsKwk-0123456789_abcdefghijklmnopqrstuvwxyzKSKSKSksksks!";
    let mut failures = Vec::new();
    for len in [62usize, 63, 64, 65, 66, 70] {
        let run: String = base.chars().cycle().take(len).collect();
        let escaped = run.replace('_', "\\_");
        let mut rows: Vec<Option<String>> = vec![None, Some(run.clone())];
        let chars: Vec<char> = run.chars().collect();
        for i in 0..chars.len() {
            let replace = |with: &str| -> String {
                let mut s: String = chars[..i].iter().collect();
                s.push_str(with);
                s.extend(chars[i + 1..].iter());
                s
            };
            let c = chars[i];
            if c.eq_ignore_ascii_case(&'k') {
                rows.push(Some(replace("\u{212A}")));
            }
            if c.eq_ignore_ascii_case(&'s') {
                rows.push(Some(replace("\u{017F}")));
            }
            rows.push(Some(replace(&c.to_ascii_uppercase().to_string())));
            rows.push(Some(replace("")));
            rows.push(Some(replace("\u{00E9}")));
        }
        let mut all = rows.clone();
        for r in rows.iter().flatten() {
            all.push(Some(format!("{PAD}{r}")));
            all.push(Some(format!("{r}{PAD}")));
            all.push(Some(format!("{PAD}{r}\n{PAD}")));
        }
        let refs: Vec<Option<&str>> = all.iter().map(|r| r.as_deref()).collect();
        let utf8 = StringArray::from(refs.clone());
        let view = StringViewArray::from(refs);
        for pattern in [
            format!("%{escaped}%"),
            format!("{escaped}%"),
            format!("%{escaped}"),
            escaped.clone(),
            format!("%{escaped}_%"),
            format!("%_{escaped}%"),
            format!("%{}%{}%", &escaped[..20], &escaped[30..]),
        ] {
            for case_insensitive in [true, false] {
                let stock = arrow_like(&utf8, &pattern, case_insensitive, false);
                for (layout, arr) in [("Utf8", &utf8 as &dyn Array), ("Utf8View", &view)] {
                    let got = compiled_like(arr, &pattern, case_insensitive, false);
                    if got != stock {
                        failures.push(format!(
                            "{layout} len={len} ci={case_insensitive} {pattern:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
