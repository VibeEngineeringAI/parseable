// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::{RollingInput, STALE_NAN_BITS, evaluate_range, partition::ScanPlan};
use proptest::{prelude::*, test_runner::RngSeed};

const QUERY: &str = "topk(2, sum by (job) (rate(c[8s])))";

fn node(
    plan: &QueryPlan,
    partition: Partition,
    shard: SeriesShard,
    data: &[Series],
) -> Result<Vec<u8>, PromqlError> {
    let mut budget = ExecutionBudget::default();
    let mut input = RollingInput::new(|| panic!("unexpected spill"));
    let mut labels = vec![];
    let mut n = 0;
    for (id, series) in data.iter().enumerate().rev() {
        if !shard.owns(u64::MAX - id as u64) {
            continue;
        }
        let index = labels.len();
        for sample in series.samples.iter().rev().filter(|s| {
            (partition.sample_from_ms..=partition.sample_through_ms).contains(&s.timestamp_ms)
        }) {
            if labels.len() == index {
                labels.push(series.labels.clone());
            }
            input.push(index, sample.clone(), &mut budget)?;
            n += 1;
        }
    }
    plan.rolling()
        .unwrap()
        .evaluate_partial(input, labels, partition, shard, n, n, &mut budget)?
        .encode()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, rng_seed: RngSeed::Fixed(0x51a2de26), ..ProptestConfig::default() })]
    #[test]
    fn sparse_series_delivery_simulation(events in prop::collection::vec(any::<u8>(), 1..128),
        schedule in crate::delivery_test::schedule(9),
        times in 1..=5usize,
        step in prop_oneof![Just(2000i64), Just(8000), Just(12000)],
        offset in prop_oneof![Just(""), Just(" offset 4s"), Just(" offset -4s")],
    ) {
        let plan = QueryPlan::parse(&QUERY.replace("[8s]", &format!("[8s]{offset}"))).unwrap();
        let grid = ScanPlan::new(&plan, 8000, 63001, step, times).unwrap();
        let mut data = vec![];
        for id in 0..16 {
            let mut samples = vec![];
            let mut value = 0.0;
            for i in 0..16 {
                let event = events[(i * 16 + id) % events.len()];
                if event % 5 == 0 {continue;}
                value = if event % 7 == 0 { 0.0 } else {value + f64::from(event % 9)};
                samples.push(Sample{ timestamp_ms: i as i64 * 4000, value: if event % 11 == 0 { f64::from_bits(STALE_NAN_BITS) } else {value} });
            }
            let labels = Labels::from([("__name__".into(),"c".into()),("job".into(),(id % 4).to_string()),("host".into(),id.to_string())]);
            data.push(Series{labels, samples,histograms: vec![]});
        }
        let count = schedule.nodes();
        let packets: Vec<Vec<_>> = grid.partitions().iter().map(|&part| {
            (0..count).map(|i| node(&plan, part, SeriesShard::new(i,count).unwrap(), &data).unwrap()).collect()
        }).collect();
        let deliver = |inject| -> Result<_,PromqlError> {
            let mut collector = grid.collector();
            // A fault in the final delivery must invalidate earlier slices too.
            for (time, packets) in packets.iter().enumerate().rev() {
                let mut replies = vec![];
                for (index,bytes) in schedule.deliveries(packets,inject && time == 0) {
                    let reply = ShardReply::decode(bytes)?;
                    if reply.shard != SeriesShard::new(index,count)? {
                        return Err(evaluation("misrouted series shard"));
                    }
                    replies.push(reply);
                }
                collector = collector.accept_shards(&plan, time, count, replies)?;
            }
            Ok(collector.finish()?.0)
        };
        prop_assert_eq!(deliver(false).unwrap(),evaluate_range(&plan,&data,8000,63001,step).unwrap());
        prop_assert!(deliver(true).is_err());
    }
}

#[test]
fn rejects_logical_series_split_between_physical_hashes() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let part = ScanPlan::new(&plan, 8000, 16000, 2000, 1)
        .unwrap()
        .partitions()[0];
    let mut replies = vec![];
    for i in 0..2 {
        let shard = SeriesShard::new(i, 2).unwrap();
        let mut reply = ShardReply::new(part, shard, 1, 1).unwrap();
        let mut labels = Labels::from([("__name__".into(), "c".into())]);
        if i == 1 {
            labels.insert("empty".into(), String::new());
        }
        reply
            .identify(&[labels], &mut ExecutionBudget::default())
            .unwrap();
        replies.push(reply);
    }
    assert!(merge(&plan, part, 2, replies, &mut ExecutionBudget::default()).is_err());
}

#[test]
fn global_winner_can_lose_every_local_ranking() {
    let plan = QueryPlan::parse("topk(1,sum by (job)(rate(c[8s])))").unwrap();
    let part = ScanPlan::new(&plan, 8000, 16000, 2000, 1)
        .unwrap()
        .partitions()[0];
    let mut replies = vec![];
    for (i, other) in ["a", "b"].into_iter().enumerate() {
        let mut reply = ShardReply::new(part, SeriesShard::new(i, 2).unwrap(), 4, 4).unwrap();
        reply.identities = vec![(2 * i) as u64, (2 * i + 1) as u64];
        for (key, v) in [(other, 9.0_f64), ("shared", 6.0)] {
            reply.rows.push((
                Labels::from([("job".into(), key.into())]),
                vec![(0, v.to_bits(), 0)],
            ));
        }
        replies.push(reply);
    }
    let QueryValue::Matrix(rows) =
        merge(&plan, part, 2, replies, &mut ExecutionBudget::default()).unwrap()
    else {
        panic!()
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].labels["job"], "shared");
    assert_eq!(rows[0].samples[0].value, 12.0);
}

#[test]
fn left_open_windows_need_two_live_samples_and_preserve_absent_steps() {
    let plan = QueryPlan::parse("topk(1,sum(rate(c[8s])))").unwrap();
    let scan = ScanPlan::new(&plan, 8000, 20000, 4000, 2).unwrap();
    let labels = Labels::from([("__name__".into(), "c".into())]);
    let points = [
        (0, 0.0),
        (4000, 4.0),
        (8000, f64::from_bits(STALE_NAN_BITS)),
        (12000, 0.0),
        (16000, 8.0),
    ];
    let data = vec![Series {
        labels,
        samples: points
            .into_iter()
            .map(|(timestamp_ms, value)| Sample {
                timestamp_ms,
                value,
            })
            .collect(),
        histograms: vec![],
    }];
    let mut collector = scan.collector();
    for &part in scan.partitions().iter().rev() {
        let replies = (0..3)
            .rev()
            .map(|i| {
                let shard = SeriesShard::new(i, 3).unwrap();
                ShardReply::decode(&node(&plan, part, shard, &data).unwrap()).unwrap()
            })
            .collect();
        collector = collector
            .accept_shards(&plan, part.index, 3, replies)
            .unwrap();
    }
    let (actual, receipts) = collector.finish().unwrap();
    // The sample at 12s is read in both partitions.
    assert_eq!(
        receipts.iter().map(|r| r.scanned).collect::<Vec<_>>(),
        [3, 2]
    );
    assert_eq!(
        actual,
        evaluate_range(&plan, &data, 8000, 20000, 4000).unwrap()
    );
    let QueryValue::Matrix(rows) = actual else {
        panic!()
    };
    assert_eq!(rows[0].samples.len(), 1);
    assert_eq!(rows[0].samples[0].timestamp_ms, 16000);
}

#[test]
fn rejects_invalid_receipt_counts_bounds_and_partial_ordinals() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let grid = ScanPlan::new(&plan, 8000, 12000, 2000, 1).unwrap();
    let part = grid.partitions()[0];
    let shard = SeriesShard::new(0, 1).unwrap();
    let create = |part, scanned, matched| {
        let labels = Labels::from([("__name__".into(), "c".into())]);
        let mut input = RollingInput::new(|| panic!());
        let mut budget = ExecutionBudget::default();
        for t in [1000, 5000] {
            input
                .push(
                    0,
                    Sample {
                        timestamp_ms: t,
                        value: 1.0,
                    },
                    &mut budget,
                )
                .unwrap();
        }
        plan.rolling().unwrap().evaluate_partial(
            input,
            vec![labels],
            part,
            shard,
            scanned,
            matched,
            &mut budget,
        )
    };
    assert!(create(part, 2, 1).is_err());
    assert!(
        create(
            Partition {
                sample_from_ms: 0,
                ..part
            },
            2,
            2
        )
        .is_err()
    );
    // One stored histogram can expand to several samples.
    let (_, receipts) = grid
        .collector()
        .accept_shards(&plan, 0, 1, vec![create(part, 1, 2).unwrap()])
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!((receipts[0].scanned, receipts[0].matched), (1, 2));
    let mut reply = create(part, 1, 2).unwrap();
    reply.rows[0].0.insert("host".into(), "unexpected".into());
    assert!(merge(&plan, part, 1, vec![reply], &mut ExecutionBudget::default()).is_err());
    let mut reply = create(part, 1, 2).unwrap();
    reply.rows[0].1[0].0 = 20;
    assert!(merge(&plan, part, 1, vec![reply], &mut ExecutionBudget::default()).is_err());
}

#[test]
fn skewed_owner_accounts_for_dense_series_and_sparse_peers() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let part = ScanPlan::new(&plan, 8000, 63000, 1000, 1)
        .unwrap()
        .partitions()[0];
    let data: Vec<_> = (0..64)
        .map(|id| {
            // Every eighth series belongs to the same physical shard. All other
            // owners see only a singleton per series, insufficient for a rate.
            let samples = if id % 8 == 0 { 64 } else { 1 };
            Series {
                labels: Labels::from([
                    ("__name__".into(), "c".into()),
                    ("job".into(), (id % 3).to_string()),
                    ("host".into(), id.to_string()),
                ]),
                samples: (1..=samples)
                    .map(|i| Sample {
                        timestamp_ms: i * 1000,
                        value: (i * 4) as f64,
                    })
                    .collect(),
                histograms: vec![],
            }
        })
        .collect();
    let replies: Vec<_> = (0..8)
        .rev()
        .map(|i| {
            let shard = SeriesShard::new(i, 8).unwrap();
            let reply = ShardReply::decode(&node(&plan, part, shard, &data).unwrap()).unwrap();
            if shard.owns(u64::MAX) {
                assert_eq!(reply.matched, 8 * 63);
            } else {
                assert_eq!(reply.matched, 8);
                assert!(reply.rows.is_empty());
            }
            reply
        })
        .collect();
    let actual = merge(&plan, part, 8, replies, &mut ExecutionBudget::default()).unwrap();
    assert_eq!(
        actual,
        evaluate_range(&plan, &data, 8000, 63000, 1000).unwrap()
    );
}

#[test]
fn mixed_groups_preserve_gaps_corrections_ties_and_bounds() {
    let plan = QueryPlan::parse("topk(1,sum by (job)(rate(c[8s])))").unwrap();
    let part = ScanPlan::new(&plan, 8000, 14000, 2000, 1)
        .unwrap()
        .partitions()[0];
    let make = |bad_step| {
        let point = |i, value: f64, correction: f64| (i, value.to_bits(), correction.to_bits());
        let mut replies = Vec::new();
        for i in (0..3).rev() {
            let mut reply = ShardReply::new(part, SeriesShard::new(i, 3).unwrap(), 10, 10).unwrap();
            reply.identities = vec![2 * i as u64, 2 * i as u64 + 1];
            let dense = match i {
                0 => vec![point(0, 1e25, 0.25)],
                1 => vec![
                    point(0, 1.0, 0.0),
                    point(1, 3.0, 0.0),
                    point(2, -1.0, 0.0),
                    point(3, 2.0, 0.0),
                ],
                _ => vec![
                    point(0, -1e25, 0.0),
                    point(if bad_step { 4 } else { 3 }, 1.0, 0.0),
                ],
            };
            let sparse = match i {
                0 => vec![point(0, 1.0, 0.0), point(1, 1e25, 0.5)],
                1 => vec![point(1, 3.0, 0.0), point(3, 3.0, 0.0)],
                _ => vec![point(1, -1e25, 0.0)],
            };
            reply.rows = vec![
                (Labels::from([("job".into(), "a".into())]), dense),
                (Labels::from([("job".into(), "b".into())]), sparse),
            ];
            replies.push(reply);
        }
        replies
    };
    let mut budget = ExecutionBudget::default();
    let QueryValue::Matrix(rows) = merge(&plan, part, 3, make(false), &mut budget).unwrap() else {
        panic!()
    };
    assert_eq!(rows.len(), 2);
    let points = |row: &Series| {
        row.samples
            .iter()
            .map(|s| (s.timestamp_ms, s.value))
            .collect::<Vec<_>>()
    };
    assert_eq!(rows[0].labels["job"], "a");
    assert_eq!(
        points(&rows[0]),
        [(8000, 1.25), (12000, -1.0), (14000, 3.0)]
    );
    assert_eq!(rows[1].labels["job"], "b");
    assert_eq!(points(&rows[1]), [(10000, 3.5)]);
    assert!(merge(&plan, part, 3, make(true), &mut ExecutionBudget::default()).is_err());

    // Near the limit, the sparse fallback must admit exactly the same data.
    let mut exact = ExecutionBudget::default();
    let reserve = exact.remaining() - budget.peak_state_bytes();
    exact.charge_state(reserve).unwrap();
    assert_eq!(
        merge(&plan, part, 3, make(false), &mut exact).unwrap(),
        QueryValue::Matrix(rows)
    );
    assert_eq!(exact.remaining(), 0);
    let mut short = ExecutionBudget::default();
    short.charge_state(reserve + 1).unwrap();
    assert!(matches!(
        merge(&plan, part, 3, make(false), &mut short),
        Err(PromqlError::Limit(_))
    ));
}

fn partial_bits() -> impl Strategy<Value = u64> {
    // Uniform random bits almost never produce infinities or signed zeros.
    prop_oneof![
        8 => any::<u64>(),
        2 => Just(0),
        1 => Just((-0.0f64).to_bits()),
        1 => Just(f64::INFINITY.to_bits()),
        1 => Just(f64::NEG_INFINITY.to_bits()),
        1 => Just(f64::NAN.to_bits()),
        1 => Just(0xfff8_0000_0000_0101),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 192, rng_seed: RngSeed::Fixed(0x1e55b00d), ..ProptestConfig::default() })]
    #[test]
    fn ordered_merge_matches_per_step_tree(
        rows in prop::collection::vec(
            prop::collection::btree_map(0..19usize, (partial_bits(), partial_bits()), 1..12), 1..17),
        dense_shard in prop::option::of(0..16usize)
    ) {
        let mut partials: Vec<PartialPoints> = Vec::new();
        let mut expected = BTreeMap::<usize, CompensatedSum>::new();
        for (n, mut row) in rows.into_iter().enumerate() {
            if Some(n) == dense_shard {
                for i in 0..19 {
                    row.entry(i).or_insert((1.0f64.to_bits(), 0));
                }
            }
            let mut points = Vec::new();
            for (i, (value, correction)) in row {
                let sum = expected.entry(i).or_default();
                sum.add(f64::from_bits(value));
                sum.add(f64::from_bits(correction));
                points.push((i, value, correction));
            }
            partials.push(points);
        }
        let mut actual = Vec::new();
        let mut budget = ExecutionBudget::default();
        GroupMerger::default().fold(Group::Pending(partials.iter().collect()), 19, &mut budget, |i, sum, _| {
            actual.push((i, sum.total()));
            Ok(())
        }).unwrap();
        actual.sort_unstable_by_key(|point| point.0);
        prop_assert_eq!(budget.peak_state_bytes(), expected.len() * size_of::<(usize, CompensatedSum)>());
        prop_assert_eq!(actual.len(), expected.len());
        for ((i, value), (step, sum)) in actual.into_iter().zip(expected) {
            prop_assert_eq!(i, step);
            // Arithmetic on two NaNs may propagate either payload. The wire
            // test checks exact bits for values transported without arithmetic.
            let reference = sum.total();
            if reference.is_nan() {
                prop_assert!(value.is_nan());
            } else {
                prop_assert_eq!(value.to_bits(), reference.to_bits());
            }
        }
    }
}

#[test]
fn exhausted_earlier_shard_precedes_later_duplicate_identity() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let part = ScanPlan::new(&plan, 8000, 14000, 2000, 1)
        .unwrap()
        .partitions()[0];
    let mut first = ShardReply::new(part, SeriesShard::new(0, 2).unwrap(), 2, 2).unwrap();
    let mut later = ShardReply::new(part, SeriesShard::new(1, 2).unwrap(), 2, 2).unwrap();
    first.identities.push(1);
    later.identities.push(1);
    let labels = Labels::from([("job".into(), "a".into())]);
    let label_cost = label_bytes(&labels) + size_of::<Series>();
    first.rows.push((labels, vec![(0, 1.0f64.to_bits(), 0)]));
    // The remaining space fits both identity checks, but the first shard's
    // group step exhausts it before the duplicate can be examined.
    let available =
        first.resident_bytes() + later.resident_bytes() + label_cost + 2 * size_of::<u64>();
    let mut budget = ExecutionBudget::default();
    budget.charge_state(budget.remaining() - available).unwrap();
    let error = merge(&plan, part, 2, vec![later, first], &mut budget).unwrap_err();
    assert!(matches!(error, PromqlError::Limit(_)), "{error}");
}
