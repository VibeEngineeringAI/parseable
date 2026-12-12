// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;

fn series(metric: &str, attributes: &[(&str, &str)], samples: &[(i64, f64)]) -> Series {
    let mut labels: Labels = attributes
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    labels.insert("__name__".into(), metric.into());
    Series {
        histograms: Vec::new(),
        labels,
        samples: samples
            .iter()
            .map(|(timestamp_ms, value)| Sample {
                timestamp_ms: *timestamp_ms,
                value: *value,
            })
            .collect(),
    }
}

fn instant(query: &str, data: &[Series], timestamp_ms: i64) -> QueryValue {
    evaluate(&QueryPlan::parse(query).unwrap(), data, timestamp_ms).unwrap()
}

fn point(query: &str, data: &[Series], timestamp_ms: i64) -> InstantSample {
    let QueryValue::Vector(mut points) = instant(query, data, timestamp_ms) else {
        panic!("expected instant vector")
    };
    assert_eq!(points.len(), 1);
    points.remove(0)
}

fn near(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-10,
        "actual {actual}, expected {expected}"
    );
}

#[test]
fn selectors_use_left_open_right_closed_windows() {
    let data = vec![series(
        "requests_total",
        &[],
        &[(0, 10.0), (60_000, 20.0), (120_000, 30.0)],
    )];
    let QueryValue::Matrix(matrix) = instant("requests_total[2m]", &data, 120_000) else {
        panic!("matrix")
    };
    assert_eq!(
        matrix[0]
            .samples
            .iter()
            .map(|s| s.timestamp_ms)
            .collect::<Vec<_>>(),
        [60_000, 120_000]
    );
    assert_eq!(
        point("requests_total", &data, 120_000).sample,
        Sample {
            timestamp_ms: 120_000,
            value: 30.0
        }
    );
    assert_eq!(
        instant("requests_total", &data, 420_000),
        QueryValue::Vector(Vec::new())
    );
    assert_eq!(point("requests_total", &data, 419_999).sample.value, 30.0);
}

#[test]
fn regex_is_anchored_dotall_and_missing_labels_are_empty() {
    let data = vec![
        series("cpu", &[("job", "api")], &[(1000, 1.0)]),
        series("cpu", &[("job", "api-worker")], &[(1000, 2.0)]),
        series(
            "cpu",
            &[("job", "line\nbreak"), ("zone", "us")],
            &[(1000, 3.0)],
        ),
    ];
    assert_eq!(point("cpu{job=~\"api\"}", &data, 1000).sample.value, 1.0);
    assert_eq!(
        point("cpu{job=~\"line.break\"}", &data, 1000).sample.value,
        3.0
    );
    let QueryValue::Vector(points) = instant("cpu{zone=\"\"}", &data, 1000) else {
        panic!("vector")
    };
    assert_eq!(points.len(), 2);
    assert_eq!(point("cpu{job!~\"api.*\"}", &data, 1000).sample.value, 3.0);
}

#[test]
fn regex_digit_class_uses_re2_ascii_semantics() {
    let data = vec![
        series("m", &[("code", "123")], &[(0, 1.0)]),
        series("m", &[("code", "١٢٣")], &[(0, 2.0)]),
    ];
    assert_eq!(point(r#"m{code=~"\\d+"}"#, &data, 0).sample.value, 1.0);
    assert_eq!(point(r#"m{code=~"[\\D]+"}"#, &data, 0).sample.value, 2.0);
}

#[test]
fn regex_literal_braces_follow_go_semantics() {
    let data = vec![
        series("m", &[("path", "/api/{id}")], &[(0, 1.0)]),
        series("m", &[("path", "/api/aa")], &[(0, 2.0)]),
    ];
    assert_eq!(point(r#"m{path=~"/api/{id}"}"#, &data, 0).sample.value, 1.0);
    assert_eq!(point(r#"m{path=~"/api/a{2}"}"#, &data, 0).sample.value, 2.0);
    assert_eq!(
        point(r#"m{path=~"/api/a{1,}"}"#, &data, 0).sample.value,
        2.0
    );
}

#[test]
fn repeated_selector_matcher_operators_stay_distinct() {
    let data = vec![
        series("m", &[("job", "a")], &[(0, 2.0)]),
        series("m", &[("job", "b")], &[(0, 7.0)]),
    ];
    let QueryValue::Scalar(sample) =
        instant("scalar(m{job=\"a\"}) + scalar(m{job!=\"a\"})", &data, 0)
    else {
        panic!("scalar")
    };
    assert_eq!(sample.value, 9.0);
}

#[test]
fn regex_word_boundaries_are_ascii_and_non_re2_features_are_rejected() {
    let data = vec![
        series("m", &[("word", "abc")], &[(0, 1.0)]),
        series("m", &[("word", "éabc")], &[(0, 2.0)]),
    ];
    assert_eq!(point(r#"m{word=~".\\babc"}"#, &data, 0).sample.value, 2.0);
    for query in [r#"m{word=~"[a&&b]"}"#, r#"m{word=~"(?x)a b"}"#] {
        assert!(matches!(
            QueryPlan::parse(query),
            Err(PromqlError::Unsupported(_))
        ));
    }
}

#[test]
fn counter_rate_corrects_resets_and_extrapolates() {
    let data = vec![series(
        "requests_total",
        &[("job", "api")],
        &[
            (60_000, 10.0),
            (120_000, 20.0),
            (180_000, 5.0),
            (240_000, 15.0),
            (300_000, 25.0),
        ],
    )];
    // Observed increase is (25-10)+20=35 over 240s. The zero point is
    // 240*10/35=68.57s before the first sample, beyond the left 60s gap.
    // Full extrapolation yields 35*300/240=43.75, verified with promtool.yml.
    near(
        point("increase(requests_total[5m])", &data, 300_000)
            .sample
            .value,
        43.75,
    );
    near(
        point("rate(requests_total[5m])", &data, 300_000)
            .sample
            .value,
        43.75 / 300.0,
    );
    near(
        point("irate(requests_total[5m])", &data, 300_000)
            .sample
            .value,
        1.0 / 6.0,
    );
    assert_eq!(
        point("resets(requests_total[5m])", &data, 300_000)
            .sample
            .value,
        1.0
    );
    near(
        point("delta(requests_total[5m])", &data, 300_000)
            .sample
            .value,
        18.75,
    );
    let QueryValue::Vector(points) = instant("rate(requests_total[30s])", &data, 300_000) else {
        panic!("vector")
    };
    assert!(points.is_empty());
}

#[test]
fn counter_extrapolation_clips_at_zero_and_large_gaps() {
    let data = vec![series("counter", &[], &[(60_000, 0.0), (120_000, 10.0)])];
    near(
        point("increase(counter[2m])", &data, 120_000).sample.value,
        10.0,
    );
    let data = vec![series(
        "counter",
        &[],
        &[(180_000, 100.0), (240_000, 110.0)],
    )];
    // Start gap exceeds 1.1*spacing, so extrapolate only half a sample interval.
    near(
        point("increase(counter[5m])", &data, 300_000).sample.value,
        25.0,
    );
}

#[test]
fn aggregations_and_binary_matching_preserve_prometheus_labels() {
    let data = vec![
        series(
            "requests_total",
            &[("job", "api"), ("instance", "one")],
            &[(0, 10.0)],
        ),
        series(
            "requests_total",
            &[("job", "api"), ("instance", "two")],
            &[(0, 20.0)],
        ),
        series(
            "limits",
            &[("job", "api"), ("instance", "one")],
            &[(0, 5.0)],
        ),
    ];
    let sum = point("sum by (job) (requests_total)", &data, 0);
    assert_eq!(sum.labels, BTreeMap::from([("job".into(), "api".into())]));
    assert_eq!(sum.sample.value, 30.0);
    assert_eq!(
        point("sum without (instance) (requests_total)", &data, 0).labels,
        sum.labels
    );
    let ratio = point("requests_total / limits", &data, 0);
    assert_eq!(ratio.sample.value, 2.0);
    assert!(!ratio.labels.contains_key("__name__"));
    let comparison = point("requests_total > ignoring (nonexistent) limits", &data, 0);
    assert_eq!(comparison.labels["__name__"], "requests_total");
    assert_eq!(comparison.sample.value, 10.0);
    let matched = point(
        "requests_total{instance=\"one\"} + on (job) limits",
        &data,
        0,
    );
    assert_eq!(matched.labels, sum.labels);
    assert_eq!(matched.sample.value, 15.0);
}

#[test]
fn scalar_vector_comparison_filters_vector_values_and_bool_returns_zero_one() {
    let data = vec![
        series("cpu", &[("instance", "one")], &[(0, 3.0)]),
        series("cpu", &[("instance", "two")], &[(0, 8.0)]),
    ];
    let filtered = point("5 < cpu", &data, 0);
    assert_eq!(filtered.sample.value, 8.0);
    assert_eq!(filtered.labels["__name__"], "cpu");
    let QueryValue::Vector(points) = instant("cpu > bool 5", &data, 0) else {
        panic!("vector")
    };
    assert_eq!(
        points.iter().map(|p| p.sample.value).collect::<Vec<_>>(),
        [0.0, 1.0]
    );
    assert!(points.iter().all(|p| !p.labels.contains_key("__name__")));
}

#[test]
fn one_to_one_matching_only_rejects_left_duplicates_that_match() {
    let data = vec![
        series("cpu", &[("host", "a"), ("core", "0")], &[(0, 1.0)]),
        series("cpu", &[("host", "a"), ("core", "1")], &[(0, 2.0)]),
        series("cpu", &[("host", "b"), ("core", "0")], &[(0, 6.0)]),
        series("limit", &[("host", "b")], &[(0, 3.0)]),
    ];
    let ratio = point("cpu / on (host) limit", &data, 0);
    assert_eq!(ratio.labels, BTreeMap::from([("host".into(), "b".into())]));
    assert_eq!(ratio.sample.value, 2.0);

    let data = vec![
        series("cpu", &[("host", "a"), ("core", "0")], &[(0, 1.0)]),
        series("cpu", &[("host", "a"), ("core", "1")], &[(0, 8.0)]),
        series("limit", &[("host", "a")], &[(0, 5.0)]),
    ];
    assert_eq!(point("cpu > on (host) limit", &data, 0).sample.value, 8.0);
    assert!(matches!(
        evaluate(
            &QueryPlan::parse("cpu / on (host) limit").unwrap(),
            &data,
            0
        ),
        Err(PromqlError::Evaluation(_))
    ));
}

#[test]
fn timestamp_uses_source_time_for_selectors_and_evaluation_time_for_computations() {
    let data = vec![series("cpu", &[], &[(1000, 2.0)])];
    assert_eq!(point("timestamp(cpu)", &data, 2000).sample.value, 1.0);
    assert_eq!(point("timestamp(cpu + 0)", &data, 2000).sample.value, 2.0);
    assert_eq!(point("timestamp(-cpu)", &data, 2000).sample.value, 2.0);
    assert_eq!(
        point("last_over_time(cpu[1m])", &data, 2000).labels["__name__"],
        "cpu"
    );
}

#[test]
fn range_queries_evaluate_inclusive_steps_and_emit_matrix() {
    let plan = QueryPlan::parse("time()").unwrap();
    let QueryValue::Matrix(matrix) = evaluate_range(&plan, &[], 1000, 3000, 1000).unwrap() else {
        panic!("matrix")
    };
    assert_eq!(matrix.len(), 1);
    assert_eq!(
        matrix[0].samples,
        vec![
            Sample {
                timestamp_ms: 1000,
                value: 1.0
            },
            Sample {
                timestamp_ms: 2000,
                value: 2.0
            },
            Sample {
                timestamp_ms: 3000,
                value: 3.0
            }
        ]
    );
    assert!(evaluate_range(&QueryPlan::parse("cpu[1m]").unwrap(), &[], 0, 1000, 1000).is_err());
}

#[test]
fn promql_json_uses_string_values_and_unix_seconds() {
    assert_eq!(
        instant("1 / 0", &[], 1500).into_json(),
        json!({"resultType":"scalar", "result":[1.5,"+Inf"]})
    );
    assert_eq!(
        instant("0 / 0", &[], 1500).into_json(),
        json!({"resultType":"scalar", "result":[1.5,"NaN"]})
    );
    assert_eq!(point("vector(-1)", &[], 1500).sample.value, -1.0);
}

#[test]
fn stale_markers_remove_instant_series_and_are_ignored_in_ranges() {
    let data = vec![series(
        "cpu",
        &[],
        &[(0, 1.0), (1000, f64::from_bits(STALE_NAN_BITS))],
    )];
    assert_eq!(instant("cpu", &data, 1000), QueryValue::Vector(vec![]));
    assert_eq!(
        point("count_over_time(cpu[1m])", &data, 1000).sample.value,
        1.0
    );
}

#[test]
fn unsupported_features_and_invalid_inputs_fail_explicitly() {
    for query in ["histogram_stddev(cpu)", "sort_by_label(cpu, \"job\")"] {
        assert!(
            matches!(QueryPlan::parse(query), Err(PromqlError::Unsupported(_))),
            "query {query}"
        );
    }
    let data = vec![series("cpu", &[], &[(1000, 1.0), (1000, 2.0)])];
    assert!(matches!(
        evaluate(&QueryPlan::parse("cpu").unwrap(), &data, 1000),
        Err(PromqlError::Evaluation(_))
    ));
    let data = vec![
        series("cpu", &[("instance", "one")], &[(0, 1.0)]),
        series("cpu", &[("instance", "two")], &[(0, 2.0)]),
        series("other", &[], &[(0, 3.0)]),
    ];
    assert!(matches!(
        evaluate(&QueryPlan::parse("cpu + on () other").unwrap(), &data, 0),
        Err(PromqlError::Evaluation(_))
    ));
}

#[test]
fn query_bounds_apply_before_evaluation() {
    assert!(matches!(
        QueryPlan::parse(&"a".repeat(MAX_QUERY_BYTES + 1)),
        Err(PromqlError::Limit(_))
    ));
    assert!(matches!(
        QueryPlan::parse(&format!("{}cpu{}", "(".repeat(65), ")".repeat(65))),
        Err(PromqlError::Limit(_))
    ));
    let plan = QueryPlan::parse("time()").unwrap();
    assert!(matches!(
        evaluate_range(&plan, &[], 0, 11_000, 1),
        Err(PromqlError::Limit(_))
    ));
    assert!(matches!(
        evaluate_range(&plan, &[], 0, i64::MAX, 1),
        Err(PromqlError::Limit(_))
    ));
    assert!(evaluate_range(&plan, &[], 0, 1000, 0).is_err());
    assert_eq!(
        QueryPlan::parse("rate(cpu[30m])")
            .unwrap()
            .required_history_ms(),
        1_800_000
    );
}

#[test]
fn aggregations_compensate_cancellation_and_avoid_mean_overflow() {
    let data = vec![
        series("m", &[("id", "a")], &[(0, 1e16)]),
        series("m", &[("id", "b")], &[(0, 1.0)]),
        series("m", &[("id", "c")], &[(0, -1e16)]),
    ];
    assert_eq!(point("sum(m)", &data, 0).sample.value, 1.0);
    near(point("avg(m)", &data, 0).sample.value, 1.0 / 3.0);
    let data = vec![
        series("m", &[("id", "a")], &[(0, 1e308)]),
        series("m", &[("id", "b")], &[(0, 1e308)]),
    ];
    assert_eq!(point("avg(m)", &data, 0).sample.value, 1e308);
    assert_eq!(point("stdvar(m)", &data, 0).sample.value, 0.0);
    assert_eq!(point("stddev(m)", &data, 0).sample.value, 0.0);
    let data = vec![series("m", &[], &[(0, 1e16), (1000, 1.0), (2000, -1e16)])];
    assert_eq!(point("sum_over_time(m[1m])", &data, 2000).sample.value, 1.0);
    near(
        point("avg_over_time(m[1m])", &data, 2000).sample.value,
        1.0 / 3.0,
    );
    let data = vec![series("m", &[], &[(0, 1e308), (1000, 1e308)])];
    assert_eq!(
        point("avg_over_time(m[1m])", &data, 1000).sample.value,
        1e308
    );
    assert_eq!(aggregate("sum", &[f64::INFINITY, 1.0]), f64::INFINITY);
    assert_eq!(aggregate("avg", &[f64::INFINITY, 1.0]), f64::INFINITY);
    assert!(aggregate("avg", &[f64::INFINITY, f64::NEG_INFINITY]).is_nan());
    assert!(aggregate("stdvar", &[f64::INFINITY]).is_nan());
    near(
        aggregate("stdvar", &[1e12, 1e12 + 1.0, 1e12 + 2.0]),
        2.0 / 3.0,
    );
}

#[test]
fn work_budget_counts_label_bytes_before_regex_matching_and_cloning() {
    let mut data = series("m", &[], &[(0, 1.0)]);
    data.labels
        .insert("payload".into(), "x".repeat(MAX_WORK + 1));
    for query in ["m", "m{payload=~\".*\"}"] {
        assert!(matches!(
            evaluate(
                &QueryPlan::parse(query).unwrap(),
                std::slice::from_ref(&data),
                0
            ),
            Err(PromqlError::Limit(_))
        ));
    }
}

#[test]
fn query_range_24h_100_series_with_regex_matcher_does_not_hit_work_limit() {
    // Regression test for DS-38: a normal 24h range query (1,440 steps at 60s)
    // over 100 series with realistic labels and regex matchers previously
    // re-ran selector matching and re-charged label_work on every step (>200M > MAX_WORK).
    let start_ms = 1_700_000_000_000i64;
    let step_ms = 60_000i64;
    let steps = 1_440i64;
    let end_ms = start_ms + (steps - 1) * step_ms;

    let mut input = Vec::with_capacity(100);
    for s in 0..100usize {
        let mut labels = Labels::new();
        labels.insert("__name__".into(), "http_requests_total".into());
        labels.insert("job".into(), format!("api-service-{}", s % 5));
        labels.insert(
            "instance".into(),
            format!("10.0.{}.{}:8080", s / 10, s % 10),
        );
        labels.insert("env".into(), "production".into());
        labels.insert("region".into(), "us-east-1".into());
        labels.insert("cluster".into(), "prod-k8s-main-01".into());
        labels.insert("pod".into(), format!("api-server-pod-{s:03}"));
        labels.insert("container".into(), "gateway".into());
        labels.insert("method".into(), "GET".into());
        labels.insert("status".into(), "200".into());

        // 1 sample every 5 minutes across 24h (289 samples/series = 28,900 total samples)
        let samples = (0..=288i64)
            .map(|i| Sample {
                timestamp_ms: start_ms + i * 300_000,
                value: (i * 10 + s as i64) as f64,
            })
            .collect();
        input.push(Series {
            labels,
            samples,
            histograms: Vec::new(),
        });
    }

    let plan =
        QueryPlan::parse(r#"http_requests_total{job=~"api-service-.*",env="production"}"#).unwrap();
    let result = evaluate_range(&plan, &input, start_ms, end_ms, step_ms).unwrap();
    let QueryValue::Matrix(out) = result else {
        panic!("expected matrix");
    };
    assert_eq!(out.len(), 100);
    assert_eq!(out[0].samples.len(), steps as usize);

    // Also verify rate() over the same 24h 100-series dataset (strips __name__ via Arc cache).
    let rate_plan = QueryPlan::parse(
        r#"rate(http_requests_total{job=~"api-service-.*",env="production"}[10m])"#,
    )
    .unwrap();
    let rate_res = evaluate_range(&rate_plan, &input, start_ms, end_ms, step_ms).unwrap();
    let QueryValue::Matrix(rate_out) = rate_res else {
        panic!("expected rate matrix");
    };
    assert_eq!(rate_out.len(), 100);
    assert!(!rate_out[0].labels.contains_key("__name__"));
}

#[test]
fn editor_capabilities_match_planner() {
    let editor: Value = serde_json::from_str(include_str!(
        "../../../frontend/src/components/promql/capabilities.json"
    ))
    .unwrap();
    assert_eq!(
        editor,
        json!({"functions": FUNCTIONS, "aggregations": AGGREGATIONS})
    );
}

#[test]
fn ranking_plans_and_evaluates_the_scalar_parameter_at_each_step() {
    let plan = QueryPlan::parse("topk(scalar(last_over_time(limit_metric[30m])), cpu)").unwrap();
    assert_eq!(plan.required_history_ms(), 1_800_000);
    assert_eq!(
        plan.selectors()
            .iter()
            .map(|s| s.metric.as_deref())
            .collect::<Vec<_>>(),
        [Some("limit_metric"), Some("cpu")]
    );
    let data = [
        series("limit_metric", &[], &[(-600_000, 1.0), (10_000, 2.0)]),
        series("cpu", &[("id", "a")], &[(0, 3.0), (10_000, 1.0)]),
        series("cpu", &[("id", "b")], &[(0, 2.0)]),
        series("cpu", &[("id", "c")], &[(10_000, 4.0)]),
    ];
    assert_eq!(
        evaluate_range(&plan, &data, 0, 10_000, 10_000).unwrap(),
        QueryValue::Matrix(vec![
            series("cpu", &[("id", "a")], &[(0, 3.0)]),
            series("cpu", &[("id", "b")], &[(10_000, 2.0)]),
            series("cpu", &[("id", "c")], &[(10_000, 4.0)]),
        ])
    );
    let shifted = QueryPlan::parse("topk(scalar(cpu offset 1m), cpu)").unwrap();
    assert_eq!(
        shifted.selectors()[0].sample_bounds(0, 0, None).unwrap().1,
        -60_000
    );
    for invalid in [
        "topk(cpu, cpu)",
        "bottomk(1, 2)",
        "sort(cpu[1m])",
        "sort_desc(cpu, cpu)",
    ] {
        assert!(
            matches!(QueryPlan::parse(invalid), Err(PromqlError::Invalid(_))),
            "{invalid}"
        );
    }
}

#[test]
fn ranking_preserves_labels_and_orders_non_numbers_last() {
    let data = [
        ("nan", f64::NAN),
        ("a", 0.0),
        ("max", f64::INFINITY),
        ("b", -0.0),
        ("min", f64::NEG_INFINITY),
    ]
    .map(|(id, value)| series("cpu", &[("id", id)], &[(0, value)]));
    for (query, order) in [
        ("sort(cpu)", vec!["min", "a", "b", "max", "nan"]),
        ("sort_desc(cpu)", vec!["max", "a", "b", "min", "nan"]),
        ("bottomk(99, cpu)", vec!["min", "a", "b", "max", "nan"]),
        ("topk(5, cpu)", vec!["max", "a", "b", "min", "nan"]),
        ("topk(2.9, cpu)", vec!["max", "a"]),
        ("bottomk(2, cpu)", vec!["min", "a"]),
        ("topk(0, cpu)", vec![]),
        ("bottomk(-2, cpu)", vec![]),
        ("topk(1, missing)", vec![]),
    ] {
        let QueryValue::Vector(points) = instant(query, &data, 1000) else {
            panic!("vector")
        };
        assert_eq!(
            points
                .iter()
                .map(|p| p.labels["id"].as_str())
                .collect::<Vec<_>>(),
            order,
            "{query}"
        );
        for p in points {
            assert_eq!(p.labels["__name__"], "cpu");
            assert_eq!(p.sample.timestamp_ms, 1000);
        }
    }
    assert_eq!(
        point("timestamp(sort(topk(1,cpu)))", &data, 1000)
            .sample
            .value,
        1.0
    );
    for query in ["topk(NaN, cpu)", "bottomk(+Inf, cpu)", "topk(1e30, cpu)"] {
        assert!(
            matches!(
                evaluate(&QueryPlan::parse(query).unwrap(), &data, 0),
                Err(PromqlError::Evaluation(_))
            ),
            "{query}"
        );
    }
}

#[test]
fn ranking_groups_choose_independent_winners_and_keep_original_labels() {
    let data = [
        series("cpu", &[("zone", "east"), ("id", "a")], &[(0, 3.0)]),
        series("cpu", &[("zone", "east"), ("id", "b")], &[(0, 5.0)]),
        series("cpu", &[("zone", "west"), ("id", "c")], &[(0, 7.0)]),
    ];
    for (query, indices) in [
        ("topk by(zone) (1, cpu)", [1, 2]),
        ("bottomk without(id) (1, cpu)", [0, 2]),
    ] {
        let QueryValue::Vector(points) = instant(query, &data, 0) else {
            panic!("vector")
        };
        assert_eq!(points.len(), 2);
        for (point, index) in points.iter().zip(indices) {
            assert_eq!(point.labels, data[index].labels);
            assert_eq!(point.sample, data[index].samples[0]);
        }
    }
}

#[test]
fn ranking_matches_full_sort_and_charges_each_step() {
    for size in [100, 2_000, MAX_SERIES] {
        let data: Vec<_> = (0..size)
            .map(|i| {
                series(
                    "cpu",
                    &[("id", &i.to_string())],
                    &[(0, ((i * 97) % 211) as f64)],
                )
            })
            .collect();
        let QueryValue::Vector(mut sorted) = instant("sort_desc(cpu)", &data, 0) else {
            panic!("vector")
        };
        sorted.truncate(5);
        let plan = QueryPlan::parse("topk(5, cpu)").unwrap();
        assert_eq!(
            evaluate(&plan, &data, 0).unwrap(),
            QueryValue::Vector(sorted)
        );
        let mut budget = ExecutionBudget::default();
        let mut ctx = Context::new(&plan, &data, 0, 0, &mut budget).unwrap();
        // Leave enough for the selector and scalar on a second step, but
        // not enough to pay for ordering all of the candidates again.
        ctx.eval(&plan.expr).unwrap();
        ctx.timestamp_ms += 1000;
        ctx.work = MAX_WORK - 2 * size;
        assert!(matches!(ctx.eval(&plan.expr), Err(PromqlError::Limit(_))));
    }
}

#[test]
fn tied_ranks_and_missing_series_match_promtool() {
    let data = [
        series("cpu", &[("id", "a")], &[(0, 3.0), (10_000, 1.0)]),
        series(
            "cpu",
            &[("id", "b")],
            &[(0, 3.0), (10_000, f64::from_bits(STALE_NAN_BITS))],
        ),
        series("cpu", &[("id", "c")], &[(10_000, 4.0)]),
        series("limit_metric", &[], &[(0, 2.0), (10_000, 1.0)]),
    ];
    let plan = QueryPlan::parse("topk(scalar(limit_metric), cpu)").unwrap();
    assert_eq!(
        evaluate_range(&plan, &data, 0, 10_000, 10_000).unwrap(),
        QueryValue::Matrix(vec![
            series("cpu", &[("id", "a")], &[(0, 3.0)]),
            series("cpu", &[("id", "b")], &[(0, 3.0)]),
            series("cpu", &[("id", "c")], &[(10_000, 4.0)]),
        ])
    );
    let loser = point("bottomk(1, sort_desc(cpu))", &data, 10_000);
    assert_eq!(loser.labels, data[0].labels);
    assert_eq!(loser.sample, data[0].samples[1]);
}

#[test]
fn statistics_match_promtool_and_evaluate_fraction_at_each_step() {
    let data = [
        series(
            "g",
            &[("job", "api"), ("id", "a")],
            &[(0, 1.), (10_000, 3.), (20_000, 5.)],
        ),
        series(
            "g",
            &[("job", "api"), ("id", "b")],
            &[(0, 3.), (10_000, 3.), (20_000, 9.)],
        ),
        series("fraction", &[], &[(0, 0.), (10_000, 0.5), (20_000, 0.25)]),
    ];
    let plan = QueryPlan::parse("quantile by(job) (scalar(fraction), g)").unwrap();
    let QueryValue::Matrix(result) = evaluate_range(&plan, &data, 0, 20_000, 10_000).unwrap()
    else {
        panic!("matrix")
    };
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].labels,
        Labels::from([("job".into(), "api".into())])
    );
    assert_eq!(
        result[0]
            .samples
            .iter()
            .map(|s| (s.timestamp_ms, s.value))
            .collect::<Vec<_>>(),
        [(0, 1.), (10_000, 3.), (20_000, 6.)]
    );
    for (expr, expected, id) in [
        (
            r#"quantile_over_time(scalar(fraction), g{id="a"}[30s])"#,
            2.,
            "a",
        ),
        (r#"stdvar_over_time(g{id="a"}[20s])"#, 1., "a"),
        (r#"stddev_over_time(g{id="b"}[20s])"#, 3., "b"),
    ] {
        let p = point(expr, &data, 20_000);
        assert_eq!(
            p.labels,
            Labels::from([("id".into(), id.into()), ("job".into(), "api".into())])
        );
        assert_eq!(
            p.sample,
            Sample {
                timestamp_ms: 20_000,
                value: expected
            }
        );
    }
    let p = point(r#"count_values by(job) ("id", g)"#, &data, 10_000);
    assert_eq!(p.sample.value, 2.);
    assert_eq!(
        p.labels,
        Labels::from([("id".into(), "3".into()), ("job".into(), "api".into())])
    );
    let p = point(r#"count_values without(id) ("id", g)"#, &data, 20_000);
    assert_eq!(p.sample.value, 2.);
    assert_eq!(p.labels, result[0].labels);
}

#[test]
fn statistics_handle_special_values_empty_windows_and_label_collisions() {
    let data = [series(
        "g",
        &[],
        &[
            (0, f64::NAN),
            (1000, 1.),
            (2000, 5.),
            (3000, f64::from_bits(STALE_NAN_BITS)),
        ],
    )];
    for name in [
        "quantile_over_time(0.5, ",
        "stddev_over_time(",
        "stdvar_over_time(",
    ] {
        let expr = format!("{name}g[1s])");
        assert_eq!(instant(&expr, &data, 3000), QueryValue::Vector(vec![]));
        assert!(point(&expr, &data, 0).sample.value.is_nan());
    }
    for (q, expected) in [
        ("-1", f64::NEG_INFINITY),
        ("0.5", 1.),
        ("0.75", 3.),
        ("2", f64::INFINITY),
    ] {
        assert_eq!(
            point(&format!("quantile_over_time({q}, g[4s])"), &data, 3000)
                .sample
                .value,
            expected
        );
    }
    assert!(point("quantile(NaN, g)", &data, 2000).sample.value.is_nan());
    for (arg, expected) in [
        ("+Inf", "+Inf"),
        ("-Inf", "-Inf"),
        ("NaN", "NaN"),
        ("1e-7", "0.0000001"),
    ] {
        let p = point(&format!(r#"count_values("v", vector({arg}))"#), &[], 0);
        assert_eq!(p.labels["v"], expected);
    }
    for expr in [
        r#"count_values("", g)"#,
        "count_values(1, g)",
        "quantile(g, g)",
        "quantile_over_time(1, g)",
    ] {
        assert!(QueryPlan::parse(expr).is_err(), "{expr}");
    }
    let duplicates = [series("a", &[], &[(0, 1.)]), series("b", &[], &[(0, 2.)])];
    let plan = QueryPlan::parse(r#"stddev_over_time({__name__=~"a|b"}[1m])"#).unwrap();
    assert!(matches!(
        evaluate(&plan, &duplicates, 0),
        Err(PromqlError::Evaluation(_))
    ));
}

#[test]
fn selector_windows_keep_step_time_separate_from_sample_time() {
    let data = [series(
        "g",
        &[],
        &[
            (0, 1.),
            (10_000, 3.),
            (20_000, 5.),
            (25_000, 8.),
            (30_000, 10.),
        ],
    )];
    for (expr, expected) in [
        ("g offset 10s", 3.),
        ("g offset -10s", 10.),
        ("g @ 10", 3.),
        ("g @ 10 offset -10s", 5.),
        ("g offset 10s @ 10", 1.),
        ("timestamp(g @ 10)", 10.),
        ("timestamp(g offset 10s)", 10.),
        ("sum_over_time(g[20s] @ 20)", 8.),
        ("sum_over_time(g[20s] offset 10s)", 4.),
        ("g @ start() + g @ end()", 10.),
    ] {
        let result = point(expr, &data, 20_000);
        assert_eq!(
            result.sample,
            Sample {
                timestamp_ms: 20_000,
                value: expected
            },
            "{expr}"
        );
    }
    assert_eq!(instant("g @ 330", &data, 0), QueryValue::Vector(vec![]));
    assert_eq!(point("g @ 329.999", &data, 0).sample.value, 10.);
    let plan = QueryPlan::parse("g @ end() - g @ start() + time()").unwrap();
    let QueryValue::Matrix(rows) = evaluate_range(&plan, &data, 10_000, 25_000, 10_000).unwrap()
    else {
        panic!("matrix")
    };
    assert_eq!(
        rows[0].samples,
        [
            Sample {
                timestamp_ms: 10_000,
                value: 15.
            },
            Sample {
                timestamp_ms: 20_000,
                value: 25.
            }
        ]
    );
}

#[test]
fn scan_bounds_are_per_selector_and_checked() {
    let plan =
        QueryPlan::parse("sum_over_time(g[20s] @ end() offset 5s) + g offset -10s + g @ start()")
            .unwrap();
    let bounds: Vec<_> = plan
        .selectors()
        .iter()
        .map(|s| s.sample_bounds(10_000, 25_000, Some(10_000)).unwrap())
        .collect();
    assert_eq!(
        bounds,
        [(1, 20_000), (-279_999, 30_000), (-289_999, 10_000)]
    );
    let future = QueryPlan::parse("g offset -1ms").unwrap();
    assert!(
        future.selectors()[0]
            .sample_bounds(i64::MAX, i64::MAX, None)
            .is_err()
    );
    assert!(evaluate(&future, &[], i64::MAX).is_err());
    let past = QueryPlan::parse("g offset 1ms").unwrap();
    assert!(evaluate(&past, &[], i64::MIN).is_err());
    let pre_epoch = QueryPlan::parse("g @ -0.125").unwrap();
    assert_eq!(
        pre_epoch.selectors()[0].sample_bounds(0, 0, None).unwrap(),
        (-300_124, -125)
    );
}

#[test]
fn rate_extrapolation_uses_the_shifted_window_even_when_evaluation_is_later() {
    let data = [series(
        "ctr",
        &[],
        &[(0, 0.), (10_000, 10.), (20_000, 20.), (30_000, 1.)],
    )];
    for expr in [
        "rate(ctr[20s] offset 10s)",
        "rate(ctr[20s] @ 20)",
        "rate(ctr[20s] @ end() offset 10s)",
    ] {
        let p = point(expr, &data, 30_000);
        near(p.sample.value, 1.);
        assert_eq!(p.sample.timestamp_ms, 30_000);
    }
}

#[test]
fn classic_histogram_quantiles_match_promtool_and_preserve_non_bucket_labels() {
    let buckets = [("1.0", 20., 20.), ("2.0", 100., 19.), ("+Inf", 100., 40.)].map(|(le, a, b)| {
        series(
            "latency_bucket",
            &[("le", le), ("job", "api")],
            &[(0, a), (1000, b)],
        )
    });
    for (q, time, expected) in [(0.5, 0, 1.375), (0.99, 0, 1.9875), (0.75, 1000, 2.)] {
        let result = point(
            &format!("histogram_quantile({q}, latency_bucket)"),
            &buckets,
            time,
        );
        assert_eq!(result.labels, Labels::from([("job".into(), "api".into())]));
        assert_eq!(result.sample.timestamp_ms, time);
        near(result.sample.value, expected);
    }
    assert!(
        point("histogram_quantile(0.5, latency_bucket)", &buckets[..2], 0)
            .sample
            .value
            .is_nan()
    );
    let infinite = [
        series("b", &[("le", "2")], &[(0, 1.)]),
        series("b", &[("le", "+Inf")], &[(0, f64::INFINITY)]),
    ];
    near(
        point("histogram_quantile(0.5,b)", &infinite, 0)
            .sample
            .value,
        2.,
    );
    let zero = [
        series("b", &[("le", "2")], &[(0, 0.)]),
        series("b", &[("le", "+Inf")], &[(0, 0.)]),
    ];
    assert!(
        point("histogram_quantile(0.5,b)", &zero, 0)
            .sample
            .value
            .is_nan()
    );
    assert_eq!(
        instant("histogram_quantile(0.5,vector(1))", &[], 0),
        QueryValue::Vector(vec![])
    );
}

#[test]
fn absence_infers_only_unambiguous_nonempty_equalities() {
    let data = [series(
        "g",
        &[("job", "api"), ("host", "a")],
        &[
            (0, 2.),
            (5000, 12.),
            (10000, 22.),
            (15000, f64::from_bits(STALE_NAN_BITS)),
        ],
    )];
    let job = Labels::from([("job".into(), "api".into())]);
    for (expr, time, labels) in [
        (
            r#"absent(g{job="api",host=~"b.*",zone!="eu"})"#,
            10000,
            job.clone(),
        ),
        (
            r#"absent((g{job="api",host="b"}))"#,
            10000,
            Labels::from([("job".into(), "api".into()), ("host".into(), "b".into())]),
        ),
        (
            r#"absent(g{job="api",job=~".*",host="b",empty=""})"#,
            10000,
            Labels::from([("host".into(), "b".into())]),
        ),
        (r#"absent(sum(g{host="b"}))"#, 10000, Labels::new()),
        (r#"absent(g{job="api"})"#, 15000, job.clone()),
        (r#"absent_over_time(g{job="api"}[5s])"#, 15000, job),
    ] {
        let result = point(expr, &data, time);
        assert_eq!(result.labels, labels, "{expr}");
        assert_eq!(result.sample.timestamp_ms, time);
        near(result.sample.value, 1.);
    }
    for (expr, time) in [("absent(g)", 10000), ("absent_over_time(g[10s])", 15000)] {
        assert_eq!(instant(expr, &data, time), QueryValue::Vector(vec![]));
    }
    let plan = QueryPlan::parse("absent_over_time(g[10s])").unwrap();
    let QueryValue::Matrix(rows) = evaluate_range(&plan, &data, 10000, 25000, 5000).unwrap() else {
        panic!()
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]
            .samples
            .iter()
            .map(|s| s.timestamp_ms)
            .collect::<Vec<_>>(),
        [20000, 25000]
    );
}

#[test]
fn linear_regression_uses_relative_seconds_and_evaluation_time() {
    let base = 1_755_000_000_000;
    let data = [series(
        "g",
        &[("host", "a")],
        &[(base, 2.), (base + 5000, 12.), (base + 10000, 22.)],
    )];
    for (expr, value) in [
        ("deriv(g[15s] offset 5s)", 2.),
        ("predict_linear(g[15s] offset 5s,10)", 52.),
        ("predict_linear(g[15s],scalar(vector(-5)))", 22.),
        ("clamp(g,scalar(vector(10)),15)", 15.),
    ] {
        let p = point(expr, &data, base + 15000);
        assert_eq!(p.labels, Labels::from([("host".into(), "a".into())]));
        near(p.sample.value, value);
    }
    assert_eq!(
        instant("deriv(g[1s])", &data, base),
        QueryValue::Vector(vec![])
    );
    let data = [series("g", &[], &[(base, 1.), (base + 1, 2.)])];
    near(point("deriv(g[1s])", &data, base + 1).sample.value, 1000.);
    let data = [series("g", &[], &[(0, f64::INFINITY), (1, f64::INFINITY)])];
    assert!(
        point("predict_linear(g[1s], 1)", &data, 1)
            .sample
            .value
            .is_nan()
    );
}

#[test]
fn math_calendar_and_trig_preserve_prometheus_semantics() {
    for (expr, value) in [
        ("round(vector(-2.5))", -2.),
        ("round(vector(1.25),0.5)", 1.5),
        ("clamp_min(vector(-1),0)", 0.),
        ("clamp_max(vector(5),3)", 3.),
        ("sgn(vector(-99))", -1.),
        ("sgn(vector(-0))", 0.),
        ("year()", 1970.),
        ("month()", 1.),
        ("day_of_month()", 1.),
        ("day_of_week() + days_in_month(vector(1709164800))", 33.),
        ("day_of_year(vector(1709164800))", 60.),
        ("hour(vector(3660))", 1.),
        ("minute(vector(3660))", 1.),
        ("sin(vector(pi()/2))", 1.),
        ("deg(rad(vector(17)))", 17.),
        ("asin(sin(vector(0.5)))", 0.5),
        ("acos(cos(vector(0.5)))", 0.5),
        ("atan(tan(vector(0.5)))", 0.5),
        ("asinh(sinh(vector(0.5)))", 0.5),
        ("acosh(cosh(vector(0.5)))", 0.5),
        ("atanh(tanh(vector(0.5)))", 0.5),
    ] {
        let p = point(expr, &[], 0);
        assert!(p.labels.is_empty());
        near(p.sample.value, value);
    }
    assert_eq!(
        instant("clamp(vector(1),2,1)", &[], 0),
        QueryValue::Vector(vec![])
    );
    for expr in [
        "clamp(vector(1),0/0,1)",
        "clamp_max(vector(0/0),1)",
        "sgn(vector(0/0))",
        "round(vector(1),0)",
    ] {
        assert!(point(expr, &[], 0).sample.value.is_nan(), "{expr}");
    }
    for expr in [
        "clamp(vector(1),0)",
        "round(vector(1),vector(1))",
        "deriv(g)",
        "absent(g[1m])",
    ] {
        assert!(QueryPlan::parse(expr).is_err(), "{expr}");
    }
}

fn join_fixture() -> Vec<Series> {
    vec![
        series("cpu", &[("host", "a"), ("core", "0")], &[(0, 8.)]),
        series("cpu", &[("host", "a"), ("core", "1")], &[(0, 4.)]),
        series("quota", &[("host", "a"), ("zone", "eu")], &[(0, 5.)]),
        series("quota", &[("host", "b"), ("zone", "us")], &[(0, 9.)]),
    ]
}

#[test]
fn signatures_equate_missing_and_empty_without_mutating_inputs() {
    let data = [
        series("a", &[("host", "a"), ("zone", "")], &[(0, 3.)]),
        series("b", &[("host", "a")], &[(0, 2.)]),
    ];
    for expr in ["a / b", "a / on(host,zone) b", "a / ignoring(other) b"] {
        near(point(expr, &data, 0).sample.value, 1.5);
    }
    assert_eq!(
        point("a and on(host,zone) b", &data, 0).labels,
        data[0].labels
    );
    assert_eq!(
        instant("a and on(__name__) b", &data, 0),
        QueryValue::Vector(vec![])
    );
}

#[test]
fn set_membership_preserves_both_sides_and_never_multiplies_rows() {
    let mut data = join_fixture();
    data.push(series(
        "quota",
        &[("host", "b"), ("zone", "ca")],
        &[(0, 2.)],
    ));
    data.push(series(
        "quota",
        &[("host", "a"), ("zone", "ca")],
        &[(0, 1.)],
    ));
    for (expr, expected) in [
        ("cpu and on(host) quota", vec![0, 1]),
        ("quota unless ignoring(zone,core) cpu", vec![3, 4]),
        ("cpu or on(host) quota", vec![0, 1, 3, 4]),
        ("cpu or on() quota", vec![0, 1]),
        ("cpu and missing", vec![]),
        ("missing unless cpu", vec![]),
        ("cpu unless missing", vec![0, 1]),
        ("missing or cpu", vec![0, 1]),
        ("cpu or missing", vec![0, 1]),
    ] {
        let QueryValue::Vector(points) = instant(expr, &data, 1000) else {
            panic!()
        };
        assert_eq!(points.len(), expected.len(), "{expr}");
        for (p, i) in points.iter().zip(expected) {
            assert_eq!(p.labels, data[i].labels, "{expr}");
            near(p.sample.value, data[i].samples[0].value);
            assert_eq!(p.sample.timestamp_ms, 1000);
        }
    }
    for expr in [
        "cpu and on(host) group_left quota",
        "cpu or 1",
        "cpu unless bool quota",
    ] {
        assert!(QueryPlan::parse(expr).is_err(), "{expr}");
    }
}

#[test]
fn grouped_joins_keep_many_side_labels_and_original_operand_order() {
    let data = join_fixture();
    for (expr, values) in [
        ("cpu - on(host) group_left(zone) quota", [3., -1.]),
        ("quota - on(host) group_right(zone) cpu", [-3., 1.]),
        ("cpu > bool on(host) group_left(zone) quota", [1., 0.]),
        ("quota < bool on(host) group_right(zone) cpu", [1., 0.]),
    ] {
        let QueryValue::Vector(points) = instant(expr, &data, 1000) else {
            panic!()
        };
        assert_eq!(points.len(), 2);
        for (i, p) in points.iter().enumerate() {
            let mut labels = data[i].labels.clone();
            labels.remove("__name__");
            labels.insert("zone".into(), "eu".into());
            assert_eq!(p.labels, labels, "{expr}");
            near(p.sample.value, values[i]);
            assert_eq!(p.sample.timestamp_ms, 1000);
        }
    }
    for (expr, value) in [
        ("quota < on(host) group_right(zone) cpu", 5.),
        ("cpu > on(host) group_left(zone) quota", 8.),
    ] {
        let p = point(expr, &data, 0);
        let mut labels = data[0].labels.clone();
        labels.insert("zone".into(), "eu".into());
        assert_eq!(p.labels, labels);
        near(p.sample.value, value);
    }
    let p = point("cpu > ignoring(core,zone) group_left(core) quota", &data, 0);
    assert!(!p.labels.contains_key("core"));
}

#[test]
fn joins_reject_ambiguous_keys_and_colliding_output_labels() {
    let data = join_fixture();
    for expr in [
        "cpu / on() group_left quota",
        "quota / on() group_right cpu",
        "cpu / on(host) group_left(core) quota",
        "quota / on(host) group_right(core) cpu",
    ] {
        assert!(
            matches!(
                evaluate(&QueryPlan::parse(expr).unwrap(), &data, 0),
                Err(PromqlError::Evaluation(_))
            ),
            "{expr}"
        );
    }
    assert!(QueryPlan::parse("cpu / on(host) group_left(host) quota").is_err());
}

#[test]
fn label_functions_match_promtool_and_leave_cached_selectors_untouched() {
    let data = [series(
        "up",
        &[("host", "web:80"), ("zone", "west")],
        &[(0, 7.)],
    )];
    for (query, name, value) in [
        (
            r#"label_join(up,"route","/","zone","missing","host")"#,
            "route",
            "west//web:80",
        ),
        (
            r#"label_replace(up,"host","${name}-$2","host","(?P<name>.*):([0-9]+)")"#,
            "host",
            "web-80",
        ),
        (r#"label_replace(up,"zone","","host",".*:80")"#, "zone", ""),
        (
            r#"label_replace(up,"zone","other","host","web")"#,
            "zone",
            "west",
        ),
        (
            r#"label_replace(up,"__name__","down","unknown","^$")"#,
            "__name__",
            "down",
        ),
        (r#"label_join(up,"zone",",")"#, "zone", ""),
        (
            r#"label_join(up,"service.name","/","__name__","host")"#,
            "service.name",
            "up/web:80",
        ),
    ] {
        let plan = QueryPlan::parse(query).unwrap();
        assert_eq!(plan.selectors().len(), 1);
        let QueryValue::Matrix(rows) = evaluate_range(&plan, &data, 0, 1000, 1000).unwrap() else {
            panic!()
        };
        let mut expected = data[0].labels.clone();
        if value.is_empty() {
            expected.remove(name);
        } else {
            expected.insert(name.into(), value.into());
        }
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].labels, expected, "{query}");
        assert_eq!(
            rows[0].samples,
            [
                Sample {
                    timestamp_ms: 0,
                    value: 7.
                },
                Sample {
                    timestamp_ms: 1000,
                    value: 7.
                }
            ]
        );
    }
    let query = r#"abs(label_replace(label_join(up,"route","/","zone","host"),"host","$1","route","(.*):80")) + on(zone) group_left up"#;
    let p = point(query, &data, 0);
    assert_eq!(p.labels["host"], "west/web");
    assert_eq!(p.labels["route"], "west/web:80");
    assert!(!p.labels.contains_key("__name__"));
    near(p.sample.value, 14.);
}

#[test]
fn label_operations_reject_invalid_arguments_collisions_and_excessive_expansion() {
    for expr in [
        r#"label_join(up,"","/","host")"#,
        r#"label_join(up,"route","/","")"#,
        r#"label_replace(up,"zone","x","host","(")"#,
        r#"label_replace(up,"zone","x","host","[a-z&&x]")"#,
        r#"label_replace(up,"zone","x","host","(?=x)")"#,
    ] {
        assert!(QueryPlan::parse(expr).is_err(), "{expr}");
    }
    let data = [
        series("up", &[("host", "a")], &[(0, 1.)]),
        series("up", &[("host", "b")], &[(0, 2.)]),
    ];
    for expr in [
        r#"label_join(up,"host","/","missing")"#,
        r#"label_replace(up,"host","same","host",".*")"#,
    ] {
        assert!(matches!(
            evaluate(&QueryPlan::parse(expr).unwrap(), &data, 0),
            Err(PromqlError::Evaluation(_))
        ));
    }
    let data = [series("up", &[("host", &"a".repeat(100_000))], &[(0, 1.)])];
    let expr = format!(
        r#"label_replace(up,"zone","{}","host","(.*)")"#,
        "$1".repeat(300)
    );
    assert!(matches!(
        evaluate(&QueryPlan::parse(&expr).unwrap(), &data, 0),
        Err(PromqlError::Limit(_))
    ));
}

#[test]
fn subqueries_align_to_epoch_and_match_reference_at_nested_boundaries() {
    let data = [
        series(
            "g",
            &[("host", "a")],
            &[
                (0, 1.),
                (5000, 2.),
                (10000, 3.),
                (15000, 4.),
                (20000, 5.),
                (25000, 6.),
                (30000, 7.),
            ],
        ),
        series(
            "g",
            &[("host", "b")],
            &[
                (0, 10.),
                (5000, 20.),
                (10000, 30.),
                (15000, 40.),
                (20000, 50.),
                (25000, 60.),
                (30000, 70.),
            ],
        ),
    ];
    for (expr, time, expected) in [
        ("sum_over_time(sum(g)[15s:5s])", 21000, 132.),
        ("sum_over_time(sum(g)[15s:5s])", 20000, 132.),
        (
            "sum_over_time(sum(g offset 5s)[15s:5s] offset 5s)",
            25000,
            99.,
        ),
        ("sum_over_time(sum(g)[15s:5s] @ 20)", 30000, 132.),
        (
            "sum_over_time(sum_over_time(sum(g)[10s:5s])[10s:5s])",
            20000,
            176.,
        ),
        ("sum_over_time(vector(time())[15s:5s])", 21000, 45.),
        ("sum_over_time(vector(time())[15s:5s])", -1, -30.),
        ("sum_over_time(vector(time())[2m:])", 121000, 180.),
        ("sum_over_time(sum(g)[15s:5s] offset -5s)", 15000, 132.),
        ("rate(sum(g)[15s:5s])", 20000, 2.2),
    ] {
        let p = point(expr, &data, time);
        assert_eq!(p.sample.timestamp_ms, time);
        assert!(p.labels.is_empty(), "{expr}");
        near(p.sample.value, expected);
    }
    let QueryValue::Vector(points) = instant("last_over_time(g[10s:5s])", &data, 21000) else {
        panic!()
    };
    assert_eq!(points.len(), 2);
    for (p, s) in points.iter().zip(&data) {
        assert_eq!(p.labels, s.labels);
        near(p.sample.value, s.samples[4].value);
    }
    let QueryValue::Matrix(rows) = instant("sum(g)[10s:5s]", &data, 21000) else {
        panic!()
    };
    assert_eq!(
        rows[0].samples,
        [
            Sample {
                timestamp_ms: 15000,
                value: 44.
            },
            Sample {
                timestamp_ms: 20000,
                value: 55.
            }
        ]
    );
    assert_eq!(
        instant("g[1s:5s]", &data, 23000),
        QueryValue::Matrix(vec![])
    );
}

#[test]
fn subquery_scan_bounds_and_anchors_follow_outer_request() {
    let plan = QueryPlan::parse("sum_over_time(sum(g offset 5s)[15s:5s] offset 5s)").unwrap();
    assert_eq!(plan.required_history_ms(), 315_000);
    assert_eq!(
        plan.selectors()[0]
            .sample_bounds(25_000, 36_000, Some(10_000))
            .unwrap(),
        (-294999, 25000)
    );
    let plan = QueryPlan::parse("sum_over_time(sum_over_time(g[10s:5s])[10s:5s] @ end())").unwrap();
    assert_eq!(
        plan.selectors()[0]
            .sample_bounds(10_000, 21_000, Some(10_000))
            .unwrap(),
        (-289999, 20000)
    );
    let data = [series("g", &[], &[(10000, 1.), (20000, 3.), (21000, 7.)])];
    let plan =
        QueryPlan::parse("sum_over_time((g @ end() - g @ start())[10s:5s]) + time()").unwrap();
    let QueryValue::Matrix(rows) = evaluate_range(&plan, &data, 10000, 21000, 10000).unwrap()
    else {
        panic!()
    };
    assert_eq!(
        rows[0].samples,
        [
            Sample {
                timestamp_ms: 10000,
                value: 22.
            },
            Sample {
                timestamp_ms: 20000,
                value: 32.
            }
        ]
    );
}

#[test]
fn subquery_intermediate_work_and_cancellation_are_bounded() {
    assert!(matches!(
        QueryPlan::parse("sum_over_time(up[1h:1ms])"),
        Err(PromqlError::Limit(_))
    ));
    let plan = QueryPlan::parse("sum_over_time(up[10s:1ms])").unwrap();
    let data: Vec<_> = (0..26)
        .map(|i| series("up", &[("id", &i.to_string())], &[(0, 1.)]))
        .collect();
    let mut budget = ExecutionBudget::default();
    assert!(
        matches!(evaluate_with_budget(&plan,&data,10000,&mut budget),Err(PromqlError::Limit(message)) if message.contains("intermediate"))
    );
    assert!(budget.peak_state_bytes() < 5 * 1024 * 1024);
    let (mut budget, guard) = ExecutionBudget::cancellable();
    let mut context = Context::new(&plan, &data, 0, 10000, &mut budget).unwrap();
    drop(guard);
    let Expr::Call(call) = plan.expr.as_ref() else {
        panic!()
    };
    let Expr::Subquery(sub) = call.args.args[0].as_ref() else {
        panic!()
    };
    assert!(matches!(context.subquery(sub), Err(PromqlError::Cancelled)));
}

fn native_point(timestamp_ms: i64, scale: i32, buckets: &[f64], sum: f64) -> HistogramSample {
    HistogramSample {
        timestamp_ms,
        histogram: Arc::new(
            NativeHistogram::from_otlp(
                scale,
                0.,
                0.,
                buckets.iter().sum(),
                Some(sum),
                (0, buckets),
                (0, &[]),
            )
            .unwrap(),
        ),
    }
}

#[test]
fn native_histograms_match_promtool_across_scales_and_types() {
    // Same distributions as native-histograms in promtool.yml. OTLP counts
    // from the lower edge, so its offset is one less than Prometheus's.
    let mut a = series("latency", &[("job", "api"), ("host", "a")], &[]);
    a.histograms = vec![
        native_point(0, 0, &[2., 2.], 10.),
        native_point(5000, 0, &[4., 4.], 20.),
        native_point(10000, 0, &[6., 6.], 30.),
    ];
    let mut b = series("latency", &[("job", "api"), ("host", "b")], &[]);
    b.histograms.push(native_point(0, 1, &[1.; 4], 10.));
    let data = [
        a,
        b,
        series("latency", &[("job", "other"), ("host", "c")], &[(0, 9.)]),
    ];
    let QueryValue::Vector(counts) = instant("histogram_count(latency)", &data, 0) else {
        panic!("vector")
    };
    assert_eq!(counts.len(), 2);
    for p in counts {
        assert_eq!(p.sample.value, 4.);
        assert!(!p.labels.contains_key("__name__"));
        assert!(p.histogram.is_none());
    }
    for (query, expected) in [
        ("histogram_sum(sum by(job) (latency))", 20.),
        ("histogram_avg(sum by(job) (latency))", 2.5),
        (
            "histogram_quantile(0.25, sum by(job) (latency))",
            2f64.sqrt(),
        ),
        ("histogram_fraction(1, 2, sum by(job) (latency))", 0.5),
        ("histogram_count(avg by(job) (latency))", 4.),
    ] {
        let p = point(query, &data, 0);
        assert_eq!(p.labels, Labels::from([("job".into(), "api".into())]));
        near(p.sample.value, expected);
    }
    near(
        point(
            r#"histogram_count(rate(latency{host="a"}[15s]))"#,
            &data,
            10000,
        )
        .sample
        .value,
        0.8,
    );
    assert_eq!(
        instant("sum(latency)", &data, 0),
        QueryValue::Vector(vec![])
    );
    assert_eq!(point("sort(latency)", &data, 0).sample.value, 9.);
    assert_eq!(point("count(latency)", &data, 0).sample.value, 3.);
}

#[test]
fn native_mixed_windows_and_staleness() {
    let mut row = series(
        "mixed",
        &[("job", "api")],
        &[(0, 1.), (10000, f64::from_bits(STALE_NAN_BITS))],
    );
    row.histograms.push(native_point(5000, 0, &[2.], 3.));
    let data = [row];
    for query in [
        "rate(mixed[10s])",
        "sum_over_time(mixed[10s])",
        "avg_over_time(mixed[10s])",
    ] {
        assert_eq!(instant(query, &data, 5000), QueryValue::Vector(vec![]));
    }
    for (query, expected) in [
        ("histogram_count(last_over_time(mixed[10s]))", 2.),
        ("count_over_time(mixed[10s])", 2.),
        ("changes(mixed[10s])", 1.),
        ("resets(mixed[10s])", 1.),
        ("histogram_sum(mixed)", 3.),
        ("timestamp(mixed)", 5.),
    ] {
        near(point(query, &data, 5000).sample.value, expected);
    }
    assert_eq!(instant("mixed", &data, 10000), QueryValue::Vector(vec![]));
    let plan = QueryPlan::parse("mixed").unwrap();
    let QueryValue::Matrix(rows) = evaluate_range(&plan, &data, 0, 10000, 5000).unwrap() else {
        panic!("matrix")
    };
    assert_eq!(rows[0].samples.len(), 1);
    assert_eq!(rows[0].histograms, data[0].histograms);
}

#[test]
fn native_signed_and_widened_zero_buckets() {
    let mut row = series("signed_h", &[], &[]);
    row.histograms.push(HistogramSample {
        timestamp_ms: 0,
        histogram: Arc::new(
            NativeHistogram::from_otlp(0, 0.5, 4., 8., Some(0.), (0, &[2.]), (0, &[2.])).unwrap(),
        ),
    });
    let mut data = vec![row];
    near(
        point("histogram_quantile(0.125, signed_h)", &data, 0)
            .sample
            .value,
        -2f64.sqrt(),
    );
    near(
        point("histogram_fraction(-0.25, 0.25, signed_h)", &data, 0)
            .sample
            .value,
        0.25,
    );
    let mut small = series("signed_h", &[("host", "b")], &[]);
    small.histograms.push(HistogramSample {
        timestamp_ms: 0,
        histogram: Arc::new(
            NativeHistogram::from_otlp(1, 0., 0., 4., None, (-3, &[2., 0., 2.]), (0, &[])).unwrap(),
        ),
    });
    data.push(small);
    // Index -3 folds into zero, -1 stays in (0.5, 1] after downscaling.
    near(
        point("histogram_fraction(-0.5, 0.5, sum(signed_h))", &data, 0)
            .sample
            .value,
        0.5,
    );
    near(
        point("histogram_fraction(0.5, 1, sum(signed_h))", &data, 0)
            .sample
            .value,
        2. / 12.,
    );
    assert!(
        point("histogram_sum(sum(signed_h))", &data, 0)
            .sample
            .value
            .is_nan()
    );
}

#[test]
fn native_reset_checks_buckets_after_downscaling() {
    let mut row = series("h", &[], &[]);
    row.histograms = vec![
        native_point(0, 1, &[1.; 4], 10.),
        native_point(5000, 0, &[2., 3.], 13.),
        native_point(10000, 0, &[1., 5.], 16.),
    ];
    let data = [row];
    near(point("resets(h[15s])", &data, 5000).sample.value, 0.);
    near(point("resets(h[15s])", &data, 10000).sample.value, 1.);
    near(
        point("histogram_count(irate(h[15s]))", &data, 10000)
            .sample
            .value,
        1.2,
    );
    near(
        point("histogram_count(sum_over_time(h[15s:5s]))", &data, 10000)
            .sample
            .value,
        15.,
    );
}

#[test]
fn native_rejects_malformed_and_over_budget_inputs_and_results() {
    for (scale, offset, n) in [
        (21, 0, 1.),
        (0, i32::MAX, 1.),
        (0, 0, 0.5),
        (0, 0, 2.),
        (0, 0, -1.),
    ] {
        assert!(
            NativeHistogram::from_otlp(scale, 0., 0., 1., None, (offset, &[n]), (0, &[])).is_err()
        );
    }
    let mut row = series("h", &[], &[]);
    let h = native_point(0, 5, &[1.; 1024], 10000.);
    row.histograms.push(h.clone());
    let plan = QueryPlan::parse("h").unwrap();
    assert!(matches!(
        evaluate_range(&plan, std::slice::from_ref(&row), 0, 1500, 1),
        Err(PromqlError::Limit(_))
    ));
    row.histograms
        .extend((1..=1500).map(|timestamp_ms| HistogramSample {
            timestamp_ms,
            histogram: h.histogram.clone(),
        }));
    assert!(matches!(
        evaluate(&plan, &[row], 0),
        Err(PromqlError::Limit(_))
    ));
}

#[test]
fn native_instant_rate_uses_only_the_last_pair_across_type_transitions() {
    let mut row = series("transition", &[], &[(0, 1.), (15000, 10.), (20000, 15.)]);
    row.histograms = vec![
        native_point(5000, 0, &[2.], 3.),
        native_point(10000, 0, &[4.], 6.),
    ];
    let data = [row];
    near(
        point("histogram_count(irate(transition[30s]))", &data, 10000)
            .sample
            .value,
        0.4,
    );
    assert_eq!(
        instant("irate(transition[30s])", &data, 15000),
        QueryValue::Vector(vec![])
    );
    near(
        point("irate(transition[30s])", &data, 20000).sample.value,
        1.,
    );
    assert_eq!(
        instant("rate(transition[30s])", &data, 20000),
        QueryValue::Vector(vec![])
    );
}
