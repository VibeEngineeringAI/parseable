// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;

use super::{
    Context, EvalValue, Expr, Labels, PromqlError, escape_literal_braces, evaluation, label_bytes,
    label_regex, parser, unique_eval_points, validate_regex_subset,
};

#[derive(Debug)]
pub(super) struct LabelOp {
    destination: String,
    action: Action,
}

#[derive(Debug)]
enum Action {
    Join {
        separator: String,
        sources: Vec<String>,
    },
    Replace {
        source: String,
        replacement: String,
        references: usize,
        regex: regex::Regex,
    },
}

fn literal(mut expr: &Expr) -> Result<&str, PromqlError> {
    while let Expr::Paren(p) = expr {
        expr = &p.expr;
    }
    match expr {
        Expr::StringLiteral(s) => Ok(&s.val),
        _ => Err(PromqlError::Invalid("expected a label string".into())),
    }
}

fn label_name(expr: &Expr) -> Result<String, PromqlError> {
    let name = literal(expr)?;
    if name.is_empty() {
        return Err(PromqlError::Invalid("label name must not be empty".into()));
    }
    Ok(name.to_owned())
}

impl LabelOp {
    pub(super) fn compile(call: &parser::Call) -> Result<Self, PromqlError> {
        let [_, destination, text, rest @ ..] = call.args.args.as_slice() else {
            return Err(PromqlError::Invalid("missing label arguments".into()));
        };
        let destination = label_name(destination)?;
        let text = literal(text)?.to_owned();
        let action = match (call.func.name, rest) {
            ("label_join", sources) => Action::Join {
                separator: text,
                sources: sources
                    .iter()
                    .map(|s| label_name(s))
                    .collect::<Result<_, _>>()?,
            },
            ("label_replace", [source, pattern]) => {
                let pattern = literal(pattern)?;
                validate_regex_subset(pattern)?;
                let build = |pattern: &str| {
                    label_regex(pattern)
                        .size_limit(1 << 20)
                        .dfa_size_limit(256 << 10)
                        .build()
                };
                let regex = build(pattern)
                    .or_else(|_| build(&escape_literal_braces(pattern)))
                    .map_err(|e| PromqlError::Invalid(format!("label_replace regex: {e}")))?;
                Action::Replace {
                    source: label_name(source)?,
                    references: text.matches('$').count(),
                    replacement: text,
                    regex,
                }
            }
            _ => return Err(PromqlError::Invalid("incorrect label arguments".into())),
        };
        Ok(Self {
            destination,
            action,
        })
    }

    fn value(&self, ctx: &mut Context<'_>, labels: &Labels) -> Result<Option<String>, PromqlError> {
        let get = |key: &str| labels.get(key).map_or("", String::as_str);
        match &self.action {
            Action::Join { separator, sources } => {
                ctx.charge(sources.len())?;
                let bytes = sources.iter().fold(
                    separator
                        .len()
                        .saturating_mul(sources.len().saturating_sub(1)),
                    |n, source| n.saturating_add(get(source).len()),
                );
                ctx.charge(bytes)?;
                ctx.budget.temporary(bytes)?;
                let mut value = String::with_capacity(bytes);
                for (i, source) in sources.iter().enumerate() {
                    if i != 0 {
                        value.push_str(separator);
                    }
                    value.push_str(get(source));
                }
                Ok(Some(value))
            }
            Action::Replace {
                source,
                replacement,
                references,
                regex,
            } => {
                let input = get(source);
                ctx.charge(regex.as_str().len().saturating_mul(input.len().max(1)))?;
                let Some(captures) = regex.captures(input) else {
                    return Ok(None);
                };
                // A replacement may repeat a large captured value many times.
                // Bound its worst-case expansion before allocating the output.
                let bytes = replacement
                    .len()
                    .saturating_add(references.saturating_mul(input.len()));
                ctx.charge(bytes)?;
                ctx.budget.temporary(bytes)?;
                let mut value = String::new();
                captures.expand(replacement, &mut value);
                Ok(Some(value))
            }
        }
    }
}

impl Context<'_> {
    pub(super) fn label_function(&mut self, call: &parser::Call) -> Result<EvalValue, PromqlError> {
        let operation = self
            .label_ops
            .get(&std::ptr::from_ref(call).addr())
            .ok_or_else(|| evaluation("missing label operation"))?;
        let EvalValue::Vector(mut points) = self.eval(&call.args.args[0])? else {
            return Err(evaluation("expected instant vector"));
        };
        self.charge(points.len())?;
        for point in &mut points {
            point.sample.timestamp_ms = self.timestamp_ms;
            let Some(value) = operation.value(self, &point.labels)? else {
                continue;
            };
            let name = &operation.destination;
            self.charge(label_bytes(&point.labels))?;
            self.budget.temporary(
                label_bytes(&point.labels) + size_of::<(String, String)>() + name.len(),
            )?;
            let labels = Arc::make_mut(&mut point.labels);
            if value.is_empty() {
                labels.remove(name);
            } else {
                labels.insert(name.clone(), value);
            }
            point.series_idx = None;
        }
        unique_eval_points(&points)?;
        Ok(EvalValue::Vector(points))
    }
}
