// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{
    Context, EvalSample, EvalValue, LabelModifier, Labels, PromqlError, Sample,
    VectorMatchCardinality, binary_value, evaluation, grouping_labels, label_bytes, parser,
    unique_eval_points,
};

// Labels are already sorted. Borrow them for the lifetime of the index and
// keep the original series intact, including labels omitted from the key.
type Signature<'a> = Vec<(&'a str, &'a str)>;

impl Context<'_> {
    fn signature<'a>(
        &mut self,
        labels: &'a Labels,
        matching: Option<&LabelModifier>,
    ) -> Result<Signature<'a>, PromqlError> {
        let width = matching.map_or(1, |m| m.labels().labels.len().max(1));
        self.charge(width.saturating_mul(labels.len().max(1)))?;
        self.budget
            .temporary(size_of::<Signature>() + labels.len() * size_of::<(&str, &str)>())?;
        let mut key = Vec::with_capacity(labels.len());
        for (name, value) in labels {
            if value.is_empty() {
                continue;
            }
            let include = match matching {
                Some(LabelModifier::Include(on)) => on.labels.contains(name),
                Some(LabelModifier::Exclude(ignored)) => {
                    name != "__name__" && !ignored.labels.contains(name)
                }
                None => name != "__name__",
            };
            if include {
                key.push((name.as_str(), value.as_str()));
            }
        }
        Ok(key)
    }

    pub(super) fn set_operation(
        &mut self,
        op: &str,
        matching: Option<&LabelModifier>,
        lhs: Vec<EvalSample>,
        rhs: Vec<EvalSample>,
    ) -> Result<EvalValue, PromqlError> {
        // Union keeps every left series and probes *only* the original left
        // keys. Several different right series may share an unmatched key.
        let union = op == "or";
        let (indexed, mut probes) = if union { (lhs, rhs) } else { (rhs, lhs) };
        let mut keys = BTreeSet::new();
        for point in &indexed {
            keys.insert(self.signature(&point.labels, matching)?);
        }
        // Compact in place, preserving input order and the original labels.
        let mut kept = 0;
        for i in 0..probes.len() {
            let present = keys.contains(&self.signature(&probes[i].labels, matching)?);
            if present == (op == "and") {
                probes.swap(kept, i);
                kept += 1;
            }
        }
        probes.truncate(kept);
        let mut result = if union {
            self.budget
                .temporary((indexed.len() + kept) * size_of::<EvalSample>())?;
            let mut result = indexed;
            result.extend(probes);
            result
        } else {
            probes
        };
        for point in &mut result {
            point.sample.timestamp_ms = self.timestamp_ms;
        }
        Ok(EvalValue::Vector(result))
    }

    pub(super) fn join_vectors(
        &mut self,
        expr: &parser::BinaryExpr,
        op: &str,
        comparison: bool,
        lhs: &[EvalSample],
        rhs: &[EvalSample],
    ) -> Result<EvalValue, PromqlError> {
        if lhs.is_empty() || rhs.is_empty() {
            return Ok(EvalValue::Vector(Vec::new()));
        }
        let modifier = expr.modifier.as_ref();
        let matching = modifier.and_then(|m| m.matching.as_ref());
        let card = modifier.map(|m| &m.card);
        let include = card.and_then(VectorMatchCardinality::labels);
        let swapped = matches!(card, Some(VectorMatchCardinality::OneToMany(_)));
        let (many, one) = if swapped { (rhs, lhs) } else { (lhs, rhs) };
        let mut index = BTreeMap::new();
        self.budget
            .temporary(one.len() * size_of::<&EvalSample>())?;
        for point in one {
            let key = self.signature(&point.labels, matching)?;
            if index.insert(key, point).is_some() {
                return Err(evaluation(if swapped {
                    "many-to-many matching: left side has duplicate matching labels"
                } else {
                    "many-to-many matching: right side has duplicate matching labels"
                }));
            }
        }
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        for point in many {
            let key = self.signature(&point.labels, matching)?;
            let Some(other) = index.get(&key) else {
                continue;
            };
            // group_right reverses the index, never the arithmetic or the
            // value returned by a filtering comparison.
            let (left, right) = if swapped {
                (*other, point)
            } else {
                (point, *other)
            };
            if left.histogram.is_some() || right.histogram.is_some() {
                return Err(super::unsupported("binary native histogram joins"));
            }
            let Some(value) = binary_value(
                op,
                left.sample.value,
                right.sample.value,
                expr.return_bool(),
            ) else {
                continue;
            };
            self.budget
                .temporary(label_bytes(&point.labels) + size_of::<EvalSample>())?;
            let mut labels = if let Some(include) = include {
                self.charge(include.labels.len())?;
                let mut labels = (*point.labels).clone();
                for name in &include.labels {
                    if let Some(value) = other.labels.get(name).filter(|v| !v.is_empty()) {
                        self.budget
                            .temporary(size_of::<(String, String)>() + name.len() + value.len())?;
                        labels.insert(name.clone(), value.clone());
                    } else {
                        labels.remove(name);
                    }
                }
                labels
            } else {
                // Only left-side duplicates surviving a comparison conflict.
                if !seen.insert(key) {
                    return Err(evaluation(
                        "many-to-many matching: left side has duplicate matching labels",
                    ));
                }
                grouping_labels(&point.labels, matching, true)
            };
            if !comparison
                || expr.return_bool()
                || (include.is_none() && matching.is_some_and(LabelModifier::is_include))
            {
                labels.remove("__name__");
            }
            result.push(EvalSample {
                histogram: None,
                labels: Arc::new(labels),
                sample: Sample {
                    timestamp_ms: self.timestamp_ms,
                    value,
                },
                series_idx: None,
            });
        }
        unique_eval_points(&result)?;
        Ok(EvalValue::Vector(result))
    }
}
