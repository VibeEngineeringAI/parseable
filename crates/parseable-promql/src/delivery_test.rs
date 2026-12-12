// SPDX-License-Identifier: AGPL-3.0-or-later

use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Fault {
    Drop,
    Duplicate,
    Truncate,
    Misroute,
}

#[derive(Debug)]
pub(crate) struct Schedule {
    delays: Vec<u16>,
    target: usize,
    fault: Fault,
}

/// The caller's fixed proptest seed reproduces both the workload and delivery.
pub(crate) fn schedule(max_nodes: usize) -> impl Strategy<Value = Schedule> {
    let fault = prop_oneof![
        Just(Fault::Drop),
        Just(Fault::Duplicate),
        Just(Fault::Truncate),
        Just(Fault::Misroute),
    ];
    (
        prop::collection::vec(0u16..500, 1..=max_nodes),
        any::<usize>(),
        fault,
    )
        .prop_map(|(delays, target, fault)| Schedule {
            delays,
            target,
            fault,
        })
}

impl Schedule {
    pub(crate) fn nodes(&self) -> usize {
        self.delays.len()
    }

    pub(crate) fn deliveries<'a>(
        &self,
        replies: &'a [Vec<u8>],
        inject_fault: bool,
    ) -> Vec<(usize, &'a [u8])> {
        assert!(!replies.is_empty() && replies.len() <= self.nodes());
        let target = self.target % replies.len();
        let mut order: Vec<_> = (0..replies.len()).collect();
        order.sort_unstable_by_key(|&i| (self.delays[i], i));
        let mut result = Vec::with_capacity(replies.len() + 1);
        for i in order {
            let bytes = replies[i].as_slice();
            if inject_fault && i == target {
                match self.fault {
                    Fault::Drop => continue,
                    Fault::Duplicate => result.push((i, bytes)),
                    Fault::Truncate => {
                        result.push((i, &bytes[..bytes.len() / 2]));
                        continue;
                    }
                    Fault::Misroute => {
                        result.push((i + 1, bytes));
                        continue;
                    }
                }
            }
            result.push((i, bytes));
        }
        result
    }
}
