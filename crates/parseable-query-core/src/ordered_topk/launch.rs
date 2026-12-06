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

//! How many partitions of bounded units [`super::ProgressiveTopKExec`] runs at
//! once.
//!
//! The width only schedules work: which units run, the threshold and pruning
//! rules, and the merge are unchanged, so results never depend on it.
//!
//! * The first bounded unit runs alone. Nothing is known about the predicate
//!   yet, and a unit that fills the limit prunes every older unit unopened.
//! * While fewer than `fetch` rows are held, every completed bounded unit
//!   refines a *recent* rate (rows returned per partition run, decayed so the
//!   last few units dominate). The width is the number of partitions expected
//!   to return the missing rows at that rate, plus a quarter for headroom,
//!   clamped to `[2, budget]`. A common term launches only the few units it
//!   needs instead of every remaining unit.
//! * A unit that returns less than half the recent rate shows the estimate is
//!   stale (a burst in the newest files, then a sparse tail): the width jumps
//!   to the whole budget, as the old ramp did on its second completion, so a
//!   burst never pins the rest of the scan at a narrow width.
//! * When no completed bounded unit returned a row, the predicate is rare or
//!   absent and nothing can be pruned soon: the width is the whole budget, so
//!   every core stays busy.
//! * Once `fetch` rows are held, the threshold prunes, and only units that may
//!   still beat it remain. The width is 2 if the threshold formed on the first
//!   completion (the old ramp's second step), and the whole budget otherwise.

/// Extra launch headroom over the observed rate, as `HEADROOM_NUM /
/// HEADROOM_DEN`: a unit returning slightly fewer rows than its predecessors
/// should not cost a whole extra round.
const HEADROOM_NUM: usize = 5;
const HEADROOM_DEN: usize = 4;

/// The smallest width once a bounded unit has completed (the old ramp's second
/// step), so no query starts slower than before.
const MIN_WIDTH: usize = 2;

/// Fixed-point scale of the decayed rate sums, so the decay keeps fractions of
/// a single partition.
const RATE_SCALE: usize = 16;

/// Each completion keeps `1 - 1 / RATE_DECAY` of the previous rate sums: the
/// rate mostly reflects the last few units, not the whole query.
const RATE_DECAY: usize = 4;

#[derive(Debug)]
pub(super) struct LaunchWidth {
    fetch: usize,
    budget: usize,
    /// Completed bounded units.
    completed: usize,
    /// Whether any completed bounded unit returned a row.
    matched: bool,
    /// Decayed rows returned by recent completed bounded units, times
    /// `RATE_SCALE` (each unit's rows capped at `fetch`).
    rate_rows: usize,
    /// Decayed partitions of recent completed bounded units, times
    /// `RATE_SCALE`; the recent rate is `rate_rows / rate_partitions`.
    rate_partitions: usize,
    width: usize,
}

impl LaunchWidth {
    /// `budget` is the shared partition budget (`target_partitions`).
    pub(super) fn new(fetch: usize, budget: usize) -> Self {
        Self {
            fetch,
            budget: budget.max(MIN_WIDTH),
            completed: 0,
            matched: false,
            rate_rows: 0,
            rate_partitions: 0,
            width: 1,
        }
    }

    /// The most partitions bounded units may use at once. The first bounded
    /// unit always starts, whatever its partition count.
    pub(super) fn width(&self) -> usize {
        self.width
    }

    /// Records a bounded unit that ran to completion with `partitions`
    /// partitions and returned `rows` rows, when `held` rows (from every unit,
    /// at most `fetch`) are held after merging them.
    pub(super) fn completed(&mut self, partitions: usize, rows: usize, held: usize) {
        let partitions = partitions.max(1);
        let rows = rows.min(self.fetch);
        // Short: under half the recent per-partition rate, i.e.
        // rows / partitions < rate_rows / rate_partitions / 2.
        let short = self.matched
            && rows.saturating_mul(2).saturating_mul(self.rate_partitions)
                < self.rate_rows.saturating_mul(partitions);
        self.completed += 1;
        self.matched |= rows > 0;
        self.rate_rows = (self.rate_rows - self.rate_rows / RATE_DECAY)
            .saturating_add(rows.saturating_mul(RATE_SCALE));
        self.rate_partitions = (self.rate_partitions - self.rate_partitions / RATE_DECAY)
            .saturating_add(partitions.saturating_mul(RATE_SCALE));
        self.width = if held >= self.fetch {
            // A threshold exists; keep the previous ramp for the remaining
            // units that may still beat it.
            if self.completed < 2 {
                MIN_WIDTH
            } else {
                self.budget
            }
        } else if !self.matched || short {
            // Nothing matched yet, or the recent rate overstates what the
            // remaining units return: no basis to hold cores back.
            self.budget
        } else {
            // Partitions expected to return the missing rows at the recent
            // rate: missing / (rate_rows / rate_partitions), with headroom.
            // `matched` keeps `rate_rows` positive: the decay never takes a
            // positive sum to zero.
            let missing = self.fetch - held;
            let wanted = missing
                .saturating_mul(self.rate_partitions)
                .saturating_mul(HEADROOM_NUM)
                .div_ceil(self.rate_rows.saturating_mul(HEADROOM_DEN).max(1));
            wanted.clamp(MIN_WIDTH, self.budget)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Completes single-partition units returning `per_unit` rows each, while
    /// `width` allows, and returns how many units ran before `fetch` rows were
    /// held (or every unit ran) and the widest launch seen. Units complete one
    /// at a time in launch order, and a new unit starts only after one
    /// completes, the most pessimistic interleaving for over-launching.
    fn simulate(fetch: usize, budget: usize, per_unit: &[usize]) -> (usize, usize) {
        let mut policy = LaunchWidth::new(fetch, budget);
        let (mut launched, mut running, mut held, mut widest) = (0, 0, 0, 1);
        let mut next_done = 0;
        loop {
            while launched < per_unit.len() && (running == 0 || running < policy.width()) {
                launched += 1;
                running += 1;
            }
            widest = widest.max(running);
            if running == 0 {
                return (launched, widest);
            }
            let rows = per_unit[next_done];
            next_done += 1;
            running -= 1;
            held = (held + rows).min(fetch);
            policy.completed(1, rows, held);
            if held >= fetch {
                // Disjoint newest-first units: the threshold prunes every
                // pending unit.
                return (launched, widest);
            }
        }
    }

    #[test]
    fn starts_with_one_unit() {
        assert_eq!(LaunchWidth::new(100, 64).width(), 1);
        assert_eq!(LaunchWidth::new(100, 1).width(), 1);
    }

    #[test]
    fn rare_terms_use_the_whole_budget_after_the_first_unit() {
        let mut policy = LaunchWidth::new(1000, 80);
        policy.completed(1, 0, 0);
        assert_eq!(policy.width(), 80);
        // One match in the first unit: 999 more at 1 per unit, capped.
        let mut policy = LaunchWidth::new(1000, 80);
        policy.completed(1, 1, 1);
        assert_eq!(policy.width(), 80);
    }

    #[test]
    fn absent_terms_run_every_unit_at_full_width() {
        let (launched, widest) = simulate(100, 16, &[0; 40]);
        assert_eq!(launched, 40);
        assert_eq!(widest, 16);
    }

    #[test]
    fn common_terms_launch_only_the_units_they_need() {
        // 120 matches per unit, LIMIT 1000: 9 units hold 1080 rows.
        let mut policy = LaunchWidth::new(1000, 80);
        policy.completed(1, 120, 120);
        // ceil(880 / 120 * 5 / 4) = 10, not the whole budget.
        assert_eq!(policy.width(), 10);
        let (launched, widest) = simulate(1000, 80, &[120; 25]);
        assert!(launched <= 11, "launched {launched} of 25 units");
        assert!(launched >= 9);
        assert_eq!(widest, 10);
        // The old ramp (1, 2, then the budget) launched all 25 units.
    }

    #[test]
    fn a_unit_that_fills_the_limit_keeps_the_old_ramp() {
        let mut policy = LaunchWidth::new(100, 64);
        policy.completed(1, 100, 100);
        assert_eq!(policy.width(), MIN_WIDTH);
        policy.completed(1, 30, 100);
        assert_eq!(policy.width(), 64);
        let (launched, _) = simulate(100, 64, &[500; 30]);
        assert_eq!(launched, 1);
    }

    #[test]
    fn exactly_limit_rows_across_units() {
        // 4 units of 25 rows hold exactly LIMIT 100; nothing more is needed.
        let (launched, widest) = simulate(100, 64, &[25, 25, 25, 25, 0, 0, 0, 0]);
        assert!((4..=5).contains(&launched), "launched {launched}");
        assert!(widest <= 4, "widest {widest}");
        // A unit returning exactly `fetch` rows is a threshold at once.
        let mut policy = LaunchWidth::new(100, 64);
        policy.completed(1, 100, 100);
        assert_eq!(policy.width(), MIN_WIDTH);
    }

    #[test]
    fn many_tiny_units_widen_up_to_the_budget() {
        // 3 rows per unit, LIMIT 1000: hundreds of units needed, capped.
        let mut policy = LaunchWidth::new(1000, 32);
        policy.completed(1, 3, 3);
        assert_eq!(policy.width(), 32);
        let (launched, widest) = simulate(1000, 32, &[3; 2000]);
        assert_eq!(widest, 32);
        // ceil(1000 / 3) = 334 units hold the limit; at most a budget more.
        assert!((334..=334 + 32).contains(&launched), "launched {launched}");
    }

    #[test]
    fn a_single_unit_with_many_row_groups_needs_no_width() {
        // One file with many row groups is one unit; its row groups run in
        // waves inside the unit, so the width never matters.
        let (launched, widest) = simulate(1000, 16, &[400]);
        assert_eq!((launched, widest), (1, 1));
    }

    #[test]
    fn multi_partition_units_scale_the_rate_per_partition() {
        // Two-partition units returning 100 rows each: 50 rows per partition.
        let mut policy = LaunchWidth::new(1000, 64);
        policy.completed(2, 100, 100);
        // ceil(900 / 50 * 5 / 4) = 23 partitions.
        assert_eq!(policy.width(), 23);
    }

    #[test]
    fn the_rate_follows_later_units() {
        let mut policy = LaunchWidth::new(1000, 80);
        policy.completed(1, 400, 400);
        // ceil(600 / 400 * 5 / 4) = 2.
        assert_eq!(policy.width(), 2);
        // A sparse second unit (under half the rate) shows the estimate is
        // stale: the whole budget.
        policy.completed(1, 10, 410);
        assert_eq!(policy.width(), 80);
        // A unit near the recent rate narrows again from the decayed rate.
        let mut policy = LaunchWidth::new(1000, 80);
        policy.completed(1, 100, 100);
        policy.completed(1, 60, 160);
        // rate (100*16*3/4 + 60*16) / (16*3/4 + 16) = 2160 / 28 rows per
        // partition: ceil(840 * 28 * 5 / (2160 * 4)) = 14.
        assert_eq!(policy.width(), 14);
    }

    #[test]
    fn budget_and_arithmetic_edges() {
        // A budget below the floor still allows the floor.
        let mut policy = LaunchWidth::new(10, 1);
        policy.completed(1, 0, 0);
        assert_eq!(policy.width(), MIN_WIDTH);
        // Huge counts saturate instead of overflowing.
        let mut policy = LaunchWidth::new(usize::MAX, usize::MAX);
        policy.completed(usize::MAX, 1, 1);
        assert!(policy.width() >= MIN_WIDTH);
        // Unit rows above `fetch` (never produced) are capped.
        let mut policy = LaunchWidth::new(10, 8);
        policy.completed(1, 1_000, 9);
        assert_eq!(policy.width(), MIN_WIDTH);
    }

    #[test]
    fn launches_scale_with_the_needed_units_not_the_file_count() {
        // The same 120-row density needs the same units over 25 or 1440 files.
        let (small, _) = simulate(1000, 80, &[120; 25]);
        let (large, _) = simulate(1000, 80, &[120; 1440]);
        assert_eq!(small, large);
    }
}
