//! Differential tests for `ESCAPE '<c>'` normalization against stock DataFusion
//! running the hand-converted backslash pattern (PostgreSQL's `like_escape()`
//! algorithm, ported independently), written by an independent reviewer.

use super::*;

use datafusion::arrow::array::{
    ArrayRef, DictionaryArray, Int32Array, LargeStringArray, StringArray, StringViewArray,
};
use datafusion::arrow::compute::kernels::comparison::{ilike, like};
use datafusion::arrow::datatypes::{Int32Type, Schema};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::parquet::file::properties::WriterProperties;
use datafusion::prelude::{ParquetReadOptions, SessionConfig, SessionContext};
use tempfile::TempDir;

/// PostgreSQL `do_like_escape` (src/backend/utils/adt/like_match.c), ported:
/// every escape char becomes `\`, a backslash not right after an escape
/// char is doubled. `None` where PostgreSQL's matcher would raise "LIKE
/// pattern must not end with escape character".
fn pg_like_escape(pattern: &str, escape: char) -> Option<String> {
    let mut out = String::new();
    let mut after_escape = false;
    for c in pattern.chars() {
        if c == escape && !after_escape {
            out.push('\\');
            after_escape = true;
        } else if c == '\\' {
            out.push('\\');
            if !after_escape {
                out.push('\\');
            }
            after_escape = false;
        } else {
            out.push(c);
            after_escape = false;
        }
    }
    (!after_escape).then_some(out)
}

fn make_session(with_rule: bool) -> SessionContext {
    let mut config = SessionConfig::default()
        .with_batch_size(7)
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
        builder = builder.with_optimizer_rule(Arc::new(CompiledILikeRule));
    }
    SessionContext::new_with_state(builder.build())
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[(self.next() % xs.len() as u64) as usize]
    }
}

const ROW_ATOMS: &[&str] = &[
    "a", "A", "b", "B", "k", "K", "\u{212A}", "s", "\u{017F}", "%", "_", "\\", "!", "#", "'", ".",
    "*", "[", "$", "\u{00E9}", "\u{00C9}", "\u{65E5}", "\n", " ", "x", "1",
];

fn rows(rng: &mut Rng, n: usize) -> Vec<Option<String>> {
    let mut out: Vec<Option<String>> = vec![None, Some(String::new())];
    while out.len() < n {
        let len = (rng.next() % 9) as usize;
        out.push(Some((0..len).map(|_| *rng.pick(ROW_ATOMS)).collect()));
    }
    out
}

fn quote(s: &str) -> String {
    s.replace('\'', "''")
}

async fn run(ctx: &SessionContext, sql: &str) -> Result<String> {
    let batches = ctx.sql(sql).await?.collect().await?;
    Ok(pretty_format_batches(&batches)?.to_string())
}

/// Random `[NOT] [I]LIKE <p> ESCAPE '<e>'` over Utf8 / Utf8View / LargeUtf8 /
/// Dictionary columns with NULLs, in projections, filters, CASE and
/// aggregates: the rule's result must equal stock DataFusion on the
/// PostgreSQL-converted backslash pattern, or (where stock DataFusion's
/// simplifier already removed the LIKE) the stock result of the same query.
#[tokio::test]
async fn differential_escape_vs_stock_backslash() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let data = rows(&mut rng, 40);
    let refs: Vec<Option<&str>> = data.iter().map(|r| r.as_deref()).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::Utf8, true),
        Field::new("v", DataType::Utf8View, true),
        Field::new("l", DataType::LargeUtf8, true),
        Field::new(
            "d",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        ),
    ]));
    let dict: DictionaryArray<Int32Type> = refs.iter().copied().collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from_iter_values(0..refs.len() as i32)) as ArrayRef,
            Arc::new(StringArray::from(refs.clone())),
            Arc::new(StringViewArray::from(refs.clone())),
            Arc::new(LargeStringArray::from(refs.clone())),
            Arc::new(dict),
        ],
    )
    .unwrap();
    let native = make_session(false);
    let opt = make_session(true);
    for ctx in [&native, &opt] {
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
    }

    let escapes = ['!', '#', '%', '_', 'a', 'K', '\'', '.', '*', '[', '$'];
    let pattern_atoms: &[&str] = &[
        "a", "A", "b", "k", "s", "%", "%", "_", "_", "\\", "!", "#", "'", ".", "*", "[", "$",
        "\u{00E9}", "\u{65E5}", "\n", " ", "x",
    ];
    let mut checked = (0usize, 0usize, 0usize); // (translated, error, simplifier-removed)
    for case in 0..600 {
        let escape = *rng.pick(&escapes);
        let len = (rng.next() % 8) as usize;
        let mut pattern = String::new();
        for _ in 0..len {
            if rng.next().is_multiple_of(4) {
                pattern.push(escape);
            } else {
                pattern.push_str(rng.pick(pattern_atoms));
            }
        }
        let col = *rng.pick(&["s", "v", "l", "d", "CAST(s AS VARCHAR)"]);
        let op = *rng.pick(&["LIKE", "NOT LIKE", "ILIKE", "NOT ILIKE"]);
        let shape = case % 4;
        let render = |pat: &str, esc: Option<char>| {
            let esc = esc
                .map(|e| format!(" ESCAPE '{}'", quote(&e.to_string())))
                .unwrap_or_default();
            let pred = format!("{col} {op} '{}'{esc}", quote(pat));
            match shape {
                0 => format!("SELECT id, {pred} AS m FROM t ORDER BY id"),
                1 => format!("SELECT id FROM t WHERE {pred} ORDER BY id"),
                2 => format!(
                    "SELECT id, CASE WHEN {pred} THEN 'y' WHEN {col} IS NULL THEN 'n' ELSE 'z' END AS m FROM t ORDER BY id"
                ),
                _ => format!(
                    "SELECT {pred} AS m, COUNT(*) AS c, COUNT(*) FILTER (WHERE {pred}) AS f FROM t GROUP BY 1 ORDER BY 1"
                ),
            }
        };
        let esc_sql = render(&pattern, Some(escape));
        let native_esc = run(&native, &esc_sql).await;
        let opt_esc = run(&opt, &esc_sql).await;
        match pg_like_escape(&pattern, escape) {
            Some(hand) => {
                let hand_sql = render(&hand, None);
                let want = run(&native, &hand_sql)
                    .await
                    .unwrap_or_else(|e| panic!("stock failed on `{hand_sql}`: {e}"));
                let got = opt_esc
                    .as_ref()
                    .unwrap_or_else(|e| panic!("rule failed on `{esc_sql}`: {e}"));
                assert_eq!(got, &want, "`{esc_sql}` vs stock `{hand_sql}`");
                if let Ok(native_esc) = &native_esc {
                    assert_eq!(got, native_esc, "`{esc_sql}` vs stock simplifier result");
                    checked.2 += 1;
                }
                checked.0 += 1;
            }
            None => match (&native_esc, &opt_esc) {
                (Ok(n), Ok(o)) => {
                    assert_eq!(n, o, "{esc_sql}");
                    checked.2 += 1;
                }
                (Err(_), Err(e)) => {
                    assert!(e.to_string().contains("escape_char"), "{esc_sql}: {e}");
                    checked.1 += 1;
                }
                (n, o) => panic!("`{esc_sql}`: stock {n:?} vs rule {o:?}"),
            },
        }
    }
    eprintln!("r4 differential: translated/error/simplifier-removed = {checked:?}");
    assert!(checked.0 > 300 && checked.1 > 10, "{checked:?}");
}

/// Optimizing an already optimized plan changes nothing, and the optimized
/// plan keeps the unoptimized output schema (column names).
#[tokio::test]
async fn idempotent_and_name_preserving() {
    let opt = make_session(true);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef,
            Arc::new(StringArray::from(vec![Some("a_b"), None])),
        ],
    )
    .unwrap();
    opt.register_table(
        "t",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    for sql in [
        "SELECT s LIKE 'a!_b' ESCAPE '!', s ILIKE '%!%%' ESCAPE '!' FROM t",
        "SELECT s NOT LIKE '%a!_%' ESCAPE '!' AS x FROM t WHERE s LIKE 'a!_%' ESCAPE '!'",
        "SELECT s LIKE 'a#b' ESCAPE '#', COUNT(*) FROM t GROUP BY s LIKE 'a#b' ESCAPE '#'",
    ] {
        let df = opt.sql(sql).await.unwrap();
        let before = df.schema().clone();
        let plan = df.into_optimized_plan().unwrap();
        assert_eq!(plan.schema().field_names(), before.field_names(), "{sql}");
        let again = opt.state().optimize(&plan).unwrap();
        assert_eq!(
            plan.display_indent().to_string(),
            again.display_indent().to_string(),
            "{sql}"
        );
        // No LIKE in the optimized plan still carries the escape character
        // (the preserved output names do, so the rendered plan cannot be used).
        let mut live_escape = false;
        plan.apply(|node| {
            for expr in node.expressions() {
                live_escape |= expr.exists(|e| {
                    Ok(matches!(e, Expr::Like(like) if like.escape_char.is_some_and(|c| c != '\\')))
                })?;
            }
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap();
        assert!(!live_escape, "{sql}:\n{}", plan.display_indent());
    }
}

/// `LIKE 'prefix%' ESCAPE '!'` keeps a prunable `Expr::Like` and prunes the
/// same row groups (and returns the same rows) as the backslash form.
#[tokio::test]
async fn prefix_like_with_escape_still_prunes() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("p.parquet");
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("msg", DataType::Utf8, true),
    ]));
    let mut values: Vec<String> = Vec::new();
    for prefix in ["a%b", "a\\b", "a_b", "aab", "axb", "b!c"] {
        for i in 0..4 {
            values.push(format!("{prefix}{i}"));
        }
    }
    values.sort();
    let props = WriterProperties::builder()
        .set_max_row_group_row_count(Some(4))
        .build();
    let mut writer = ArrowWriter::try_new(
        std::fs::File::create(&file).unwrap(),
        Arc::clone(&schema),
        Some(props),
    )
    .unwrap();
    writer
        .write(
            &RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from_iter_values(0..values.len() as i32)) as ArrayRef,
                    Arc::new(StringArray::from(
                        values.iter().map(String::as_str).collect::<Vec<_>>(),
                    )),
                ],
            )
            .unwrap(),
        )
        .unwrap();
    writer.close().unwrap();
    let native = make_session(false);
    let opt = make_session(true);
    let url = format!("{}/", dir.path().display());
    for ctx in [&native, &opt] {
        ctx.register_parquet("logs", &url, ParquetReadOptions::default())
            .await
            .unwrap();
    }
    for (esc, hand) in [
        ("a!_b%", r"a\_b%"),
        ("a!%b%", r"a\%b%"),
        (r"a\b%", r"a\\b%"),
        ("b!!c%", "b!c%"),
        ("a!_b1", r"a\_b1"),
    ] {
        for op in ["LIKE", "NOT LIKE"] {
            let esc_sql = format!(
                "SELECT id FROM logs WHERE msg {op} '{}' ESCAPE '!' ORDER BY id",
                quote(esc)
            );
            let hand_sql = format!(
                "SELECT id FROM logs WHERE msg {op} '{}' ORDER BY id",
                quote(hand)
            );
            assert_eq!(
                run(&opt, &esc_sql).await.unwrap(),
                run(&native, &hand_sql).await.unwrap(),
                "{esc_sql}"
            );
            let metrics = |s: String| {
                s.lines()
                    .filter(|l| l.contains("DataSourceExec"))
                    .flat_map(|l| {
                        l.split(", ")
                            .filter(|m| {
                                m.contains("row_groups_pruned_statistics")
                                    || m.contains("pruning_predicate")
                            })
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            let got = metrics(
                run(&opt, &format!("EXPLAIN ANALYZE {esc_sql}"))
                    .await
                    .unwrap(),
            );
            let want = metrics(
                run(&native, &format!("EXPLAIN ANALYZE {hand_sql}"))
                    .await
                    .unwrap(),
            );
            eprintln!("{esc_sql}\n  rule:  {got:?}\n  stock: {want:?}");
            assert_eq!(got, want, "{esc_sql}");
        }
    }
}

/// NULL / folded / non-constant patterns, SIMILAR TO, joins and
/// subqueries, and the Expr API with a multi-byte escape character.
#[tokio::test]
async fn edge_cases() {
    use datafusion::prelude::{col, lit};
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("s", DataType::Utf8, true),
    ]));
    let vals = vec![
        Some("a_b"),
        Some("axb"),
        Some("a%b"),
        Some("aé%b"),
        Some("aéxyb"),
        Some(r"a\b"),
        None,
        Some(""),
    ];
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from_iter_values(0..vals.len() as i32)) as ArrayRef,
            Arc::new(StringArray::from(vals)),
        ],
    )
    .unwrap();
    let native = make_session(false);
    let opt = make_session(true);
    for ctx in [&native, &opt] {
        ctx.register_table(
            "t",
            Arc::new(MemTable::try_new(Arc::clone(&schema), vec![vec![batch.clone()]]).unwrap()),
        )
        .unwrap();
    }
    // Identical behaviour (result or error class) to stock.
    for sql in [
        "SELECT id, s LIKE NULL ESCAPE '!' AS m FROM t ORDER BY id",
        "SELECT id, s ILIKE CAST(NULL AS VARCHAR) ESCAPE '!' AS m FROM t ORDER BY id",
        "SELECT id, s SIMILAR TO 'a!%b' ESCAPE '!' AS m FROM t ORDER BY id",
        "SELECT id, s LIKE '%' ESCAPE '%' AS m FROM t ORDER BY id",
        "SELECT id, s LIKE 'a\\b' ESCAPE '!' AS m FROM t ORDER BY id",
    ] {
        let n = run(&native, sql).await;
        let o = run(&opt, sql).await;
        match (&n, &o) {
            (Ok(n), Ok(o)) => assert_eq!(n, o, "{sql}"),
            (Err(_), Err(_)) => {}
            _ => panic!("{sql}: stock {n:?} vs rule {o:?}"),
        }
        eprintln!("{sql}: stock_ok={} rule_ok={}", n.is_ok(), o.is_ok());
    }
    // Newly accepted shapes equal stock on the hand-converted pattern.
    for (esc, hand) in [
        (
            "SELECT id FROM t WHERE s LIKE CONCAT('a', '!_', '%') ESCAPE '!' ORDER BY id",
            r"SELECT id FROM t WHERE s LIKE CONCAT('a', '\_', '%') ORDER BY id",
        ),
        (
            "SELECT t1.id FROM t t1 JOIN t t2 ON t1.id = t2.id AND t2.s LIKE '%!%%' ESCAPE '!' ORDER BY 1",
            r"SELECT t1.id FROM t t1 JOIN t t2 ON t1.id = t2.id AND t2.s LIKE '%\%%' ORDER BY 1",
        ),
        (
            "SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE s NOT ILIKE 'A!_%' ESCAPE '!') ORDER BY id",
            r"SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE s NOT ILIKE 'A\_%') ORDER BY id",
        ),
        (
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t u WHERE u.id = t.id AND u.s LIKE '_!_%' ESCAPE '!') ORDER BY id",
            r"SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t u WHERE u.id = t.id AND u.s LIKE '_\_%') ORDER BY id",
        ),
    ] {
        assert_eq!(
            run(&opt, esc).await.unwrap(),
            run(&native, hand).await.unwrap(),
            "{esc}"
        );
    }
    // Expr API: multi-byte escape character (the SQL front end rejects these).
    let mk = |escape: Option<char>, pattern: &str| {
        Expr::Like(Like::new(
            false,
            Box::new(col("s")),
            Box::new(lit(pattern.to_owned())),
            escape,
            false,
        ))
    };
    let got = opt
        .table("t")
        .await
        .unwrap()
        .filter(mk(Some('é'), "aéé%b"))
        .unwrap()
        .collect()
        .await
        .unwrap();
    let want = native
        .table("t")
        .await
        .unwrap()
        .filter(mk(None, "aé%b"))
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(
        pretty_format_batches(&got).unwrap().to_string(),
        pretty_format_batches(&want).unwrap().to_string()
    );
    // Error text for a dangling escape character.
    let err = run(&opt, "SELECT id FROM t WHERE s LIKE 'a!' ESCAPE '!'")
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("escape"),
        "dangling escape error: {err}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The rule's translation and PostgreSQL's `like_escape` agree on
    /// whether a pattern is translatable and, through Arrow's own LIKE /
    /// ILIKE kernels, on every haystack.
    #[test]
    fn translation_matches_postgres_like_escape(
        escape in prop::sample::select(vec!['!', '#', '%', '_', 'a', 'K', '.', '\u{00E9}', '\u{65E5}']),
        atoms in prop::collection::vec(
            prop::sample::select(vec![
                "a", "A", "K", "k", "%", "%", "_", "\\", "\\", "!", "!", "#", ".", "\u{00E9}",
                "\u{65E5}", "\n", "x",
            ]),
            0..12,
        ),
        hay in prop::collection::vec(
            prop::collection::vec(
                prop::sample::select(vec![
                    "a", "A", "K", "k", "\u{212A}", "%", "_", "\\", "!", "#", ".", "\u{00E9}",
                    "\u{00C9}", "\u{65E5}", "\n", "x",
                ]),
                0..10,
            ),
            1..16,
        ),
    ) {
        let pattern = atoms.concat();
        let ours = backslash_escaped_pattern(&pattern, escape);
        let pg = pg_like_escape(&pattern, escape);
        prop_assert_eq!(ours.is_some(), pg.is_some(), "{:?} ESCAPE {:?}", pattern, escape);
        let (Some(ours), Some(pg)) = (ours, pg) else { return Ok(()); };
        let hay: Vec<String> = hay.iter().map(|h| h.concat()).collect();
        let array = StringArray::from(hay.iter().map(String::as_str).collect::<Vec<_>>());
        for kernel in [like, ilike] {
            let a = kernel(&array, &StringArray::new_scalar(ours.as_str())).unwrap();
            let b = kernel(&array, &StringArray::new_scalar(pg.as_str())).unwrap();
            prop_assert_eq!(&a, &b, "{:?} ESCAPE {:?}: ours {:?} pg {:?} on {:?}", pattern, escape, ours, pg, hay);
        }
    }
}
