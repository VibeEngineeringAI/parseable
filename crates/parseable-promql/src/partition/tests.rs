// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::{RollingInput, STALE_NAN_BITS, evaluate_range};
use proptest::{prelude::*, test_runner::RngSeed};

const QUERY: &str = "topk(2, sum by (bucket) (rate(c[15s])))";

fn data(events: &[u8]) -> Vec<Series> {
    (0..8)
        .map(|id| {
            let mut counter = 10.;
            let mut samples = Vec::new();
            for i in 0..80 {
                let event = events[(i * 8 + id) % events.len()];
                match event % 11 {
                    0 => continue,
                    1 => counter = 0.,
                    _ => counter += f64::from(event % 7),
                }
                samples.push(Sample {
                    timestamp_ms: i as i64 * 2500,
                    value: if event % 11 == 2 {
                        f64::from_bits(STALE_NAN_BITS)
                    } else {
                        counter
                    },
                });
            }
            Series {
                labels: Labels::from([
                    ("__name__".into(), "c".into()),
                    ("bucket".into(), (id / 2).to_string()),
                    ("host".into(), id.to_string()),
                ]),
                samples,
                histograms: vec![],
            }
        })
        .collect()
}

// A simulated node sees only the rows in its SQL predicate. Feed them into
// the real external sorter newest first, with duplicated batch boundaries.
fn node(query: &QueryPlan, part: Partition, rows: &[Series]) -> Result<Vec<u8>, PromqlError> {
    let mut input = RollingInput::new(|| panic!("unexpected spill"));
    let mut labels = Vec::new();
    let mut budget = ExecutionBudget::default();
    let mut n = 0;
    for row in rows.iter().rev() {
        let mut seen = false;
        for s in
            row.samples.iter().rev().filter(|s| {
                (part.sample_from_ms..=part.sample_through_ms).contains(&s.timestamp_ms)
            })
        {
            if !seen {
                labels.push(row.labels.clone());
                seen = true;
            }
            input.push(labels.len() - 1, s.clone(), &mut budget)?;
            n += 1;
            if s.timestamp_ms % 10000 == 0 {
                input.push(labels.len() - 1, s.clone(), &mut budget)?;
                n += 1;
            }
        }
    }
    let result = query.rolling().unwrap().evaluate(
        input,
        labels,
        part.start_ms,
        part.end_ms,
        Some(part.step_ms),
        &mut budget,
    )?;
    ScanReply::new(part, n, n, result)?.encode()
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256, rng_seed: RngSeed::Fixed(0x5ca1_2026), ..ProptestConfig::default()
    })]

    #[test]
    fn deterministic_scan_simulation(
        events in prop::collection::vec(any::<u8>(), 1..128),
        delays in prop::collection::vec(0u16..500, 1..12),
        phase in 0i64..2500,
        stride in prop_oneof![Just(5000i64), Just(15000), Just(30000), 2500..20000i64],
        offset in prop_oneof![Just(""), Just(" offset 5s"), Just(" offset -5s")],
        fault in 0usize..4, target in any::<usize>(),
    ) {
        let query = QueryPlan::parse(&QUERY.replace("[15s]", &format!("[15s]{offset}"))).unwrap();
        let rows = data(&events);
        let start = 20000 + phase;
        let end = 175001;
        let count = delays.len().min(step_count(start, end, stride).unwrap() as usize);
        let plan = ScanPlan::new(&query,start,end,stride,count).unwrap();
        let grid: Vec<_> = plan.partitions().iter().flat_map(|p|
            (p.start_ms..=p.end_ms).step_by(stride as usize)).collect();
        prop_assert_eq!(grid, (start..=end).step_by(stride as usize).collect::<Vec<_>>());

        let (left, right) = query.selectors()[0].sample_bounds(start, end, Some(stride)).unwrap();
        prop_assert_eq!(plan.parts[0].sample_from_ms, left);
        prop_assert_eq!(plan.parts[count-1].sample_through_ms, right);
        for pair in plan.parts.windows(2) {
            let overlap = pair[0].sample_through_ms + 1 - pair[1].sample_from_ms;
            prop_assert_eq!(overlap, (15000-stride).max(0));
        }

        // Logical delivery time is generated independently of scan order.
        // Equal times have a stable index tie-break. No real clocks or sleeps.
        let mut queue = Vec::new();
        for &part in plan.partitions() {
            let bytes = node(&query, part, &rows).unwrap();
            queue.push((delays[part.index],part.index,bytes));
        }
        queue.sort_unstable_by_key(|&(at,i,_)| (at,i));
        let mut collector = plan.collector();
        for (_,i,bytes) in &queue {
            collector = collector.accept(*i,bytes).unwrap();
        }
        let (actual, receipts) = collector.finish().unwrap();
        let oracle = evaluate_range(&query,&rows,start,end,stride).unwrap();
        prop_assert_eq!(actual, oracle);
        prop_assert_eq!(receipts.len(), count);

        let deliver = || -> Result<_,PromqlError> {
            let mut collector = plan.collector();
            for (_,i,bytes) in &queue {
                if *i == target % count {
                    match fault {
                        0 => continue, // node lost before acknowledgement
                        1 => collector = collector.accept(*i, bytes)?, // duplicate delivery
                        2 => return collector.accept(*i, &bytes[..bytes.len()/2])?.finish(),
                        _ => return collector.accept(i+1, bytes)?.finish(),
                    }
                }
                collector = collector.accept(*i,bytes)?;
            }
            collector.finish()
        };
        prop_assert!(deliver().is_err());
    }
}

#[test]
fn validates_request_before_scheduling() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    for (start, end, step, count) in [
        (0, 10, 0, 1),
        (0, 10, 1, 0),
        (0, 10, 1, 12),
        (0, 1000, 1, MAX_PARTITIONS + 1),
        (i64::MIN, i64::MAX, 1, 2),
        (0, 11000, 1, 2),
    ] {
        assert!(ScanPlan::new(&plan, start, end, step, count).is_err());
    }
    for expr in ["c", "rate(c[1m])", "topk(2,sum(rate(c[15s] @ end())))"] {
        let plan = QueryPlan::parse(expr).unwrap();
        assert!(ScanPlan::new(&plan, 0, 100, 10, 2).is_err());
    }
}

#[test]
fn inconsistent_or_impossible_replies_are_terminal() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let scan = ScanPlan::new(&plan, 20000, 40000, 5000, 2).unwrap();
    let bytes = node(&plan, scan.parts[0], &data(&[6])).unwrap();
    let corrupt = |change: fn(&mut ScanReply)| {
        let mut reply: ScanReply = serde_json::from_slice(&bytes).unwrap();
        change(&mut reply);
        assert!(
            scan.collector()
                .accept(0, &reply.encode().unwrap())
                .is_err()
        );
    };
    corrupt(|r| r.receipt.output_samples += 1);
    corrupt(|r| r.receipt.scanned = MAX_ROLLING_SAMPLES + 1);
    corrupt(|r| r.receipt.matched += 1);
    corrupt(|r| r.rows[0].1[0].0 += 1);
    corrupt(|r| r.rows[0].1[0].0 = r.receipt.partition.end_ms + 5000);
    corrupt(|r| r.rows[0].1[1].0 = r.rows[0].1[0].0);
    corrupt(|r| r.rows[1].0 = r.rows[0].0.clone());
    corrupt(|r| {
        let mut extra = r.rows[1].clone();
        extra.0.insert("bucket".into(), "zz".into());
        r.receipt.output_samples += extra.1.len();
        r.receipt.output_series += 1;
        r.rows.push(extra);
    });
}

#[test]
fn conflicts_between_nonoverlapping_windows_are_still_seen() {
    let query = QueryPlan::parse(QUERY).unwrap();
    let plan = ScanPlan::new(&query, 20000, 50000, 30000, 2).unwrap();
    let mut rows = data(&[6]);
    // Outside both 15s windows, inside the original SQL time predicate.
    rows[0].samples.push(Sample {
        timestamp_ms: 30000,
        value: -1.,
    });
    assert!(matches!(
        node(&query, plan.parts[0], &rows),
        Err(PromqlError::Evaluation(_))
    ));
}

#[test]
fn output_limits_span_all_replies_and_empty_partitions_must_acknowledge() {
    let query = QueryPlan::parse(QUERY).unwrap();
    let plan = ScanPlan::new(&query, 20000, 50000, 5000, 2).unwrap();
    let empty = node(&query, plan.parts[0], &[]).unwrap();
    let mut collector = plan.collector().accept(0, &empty).unwrap();
    collector.points = MAX_OUTPUT_SAMPLES;
    let bytes = node(&query, plan.parts[1], &data(&[6])).unwrap();
    assert!(matches!(
        collector.accept(1, &bytes),
        Err(PromqlError::Limit(_))
    ));
    assert!(
        plan.collector()
            .accept(0, &empty)
            .unwrap()
            .finish()
            .is_err()
    );
}

#[test]
fn oversized_reply_is_refused_during_encoding_and_before_decode() {
    let plan = QueryPlan::parse(QUERY).unwrap();
    let scan = ScanPlan::new(&plan, 20000, 40000, 5000, 2).unwrap();
    let bytes = node(&plan, scan.parts[0], &data(&[6])).unwrap();
    let mut reply: ScanReply = serde_json::from_slice(&bytes).unwrap();
    reply.rows[0]
        .0
        .insert("large".into(), "\0".repeat(MAX_REPLY_BYTES / 5));
    assert!(matches!(reply.encode(), Err(PromqlError::Limit(_))));
    assert!(
        scan.collector()
            .accept(0, &vec![0; MAX_REPLY_BYTES + 1])
            .is_err()
    );
}
