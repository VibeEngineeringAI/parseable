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

//! The columns a query can read, for asking other nodes for no more than that.

use rustc_hash::FxHashSet;

use arrow_schema::Schema;
use datafusion::{
    common::tree_node::{TreeNode, TreeNodeRecursion},
    logical_expr::{Distinct, Expr, LogicalPlan},
};

use crate::event::DEFAULT_TIMESTAMP_KEY;

/// Names of the fields of `schema` that `plan` may read, in schema order, or
/// `None` if that is all of them or cannot be told.
///
/// Too many columns only cost bytes, whereas a missing one would read as nulls.
/// So this goes by name alone, whichever table or alias a reference belongs
/// to, keeps what the scan needs besides the plan, and gives up on every kind
/// of node it does not know to name all the columns it uses.
pub(crate) fn referenced_columns(
    plan: &LogicalPlan,
    schema: &Schema,
    time_partition: Option<&str>,
) -> Option<Vec<String>> {
    let mut names = FxHashSet::default();
    let mut known = true;
    let add_output = |names: &mut FxHashSet<String>, plan: &LogicalPlan| {
        names.extend(plan.schema().fields().iter().map(|f| f.name().clone()));
    };
    add_output(&mut names, plan);
    plan.apply_with_subqueries(|node| {
        match node {
            LogicalPlan::Projection(_)
            | LogicalPlan::Filter(_)
            | LogicalPlan::Window(_)
            | LogicalPlan::Aggregate(_)
            | LogicalPlan::Sort(_)
            | LogicalPlan::Join(_)
            | LogicalPlan::TableScan(_)
            | LogicalPlan::EmptyRelation(_)
            | LogicalPlan::Subquery(_)
            | LogicalPlan::SubqueryAlias(_)
            | LogicalPlan::Limit(_)
            | LogicalPlan::Values(_) => {}
            // These compare or pass on whole rows without naming the columns.
            LogicalPlan::Union(_) | LogicalPlan::Distinct(Distinct::All(_)) => {
                add_output(&mut names, node);
            }
            LogicalPlan::Distinct(Distinct::On(_)) => {}
            _ => known = false,
        }
        node.apply_expressions(|expr| {
            expr.apply(|expr| {
                match expr {
                    Expr::Column(column) | Expr::OuterReferenceColumn(_, column) => {
                        names.insert(column.name.clone());
                    }
                    #[allow(deprecated)]
                    Expr::Wildcard { .. } => known = false,
                    _ => {}
                }
                Ok(TreeNodeRecursion::Continue)
            })
        })?;
        Ok(if known {
            TreeNodeRecursion::Continue
        } else {
            TreeNodeRecursion::Stop
        })
    })
    .ok()?;
    if !known {
        return None;
    }
    let columns = schema
        .fields()
        .iter()
        .filter(|field| {
            let name = field.name().as_str();
            names.contains(name)
                // The time range is filtered on one of these.
                || name == DEFAULT_TIMESTAMP_KEY
                || Some(name) == time_partition
                // Cannot be filled with nulls when it is missing.
                || !field.is_nullable()
        })
        .map(|field| field.name().clone())
        .collect::<Vec<_>>();
    (!columns.is_empty() && columns.len() < schema.fields().len()).then_some(columns)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_schema::{DataType, Field};
    use datafusion::{datasource::empty::EmptyTable, prelude::SessionContext};

    use super::*;

    async fn columns(sql: &str) -> Option<String> {
        let schema = Arc::new(Schema::new(
            [DEFAULT_TIMESTAMP_KEY, "event_time", "a", "b", "C d", "e"]
                .map(|name| Field::new(name, DataType::Utf8, true))
                .to_vec(),
        ));
        let ctx = SessionContext::new();
        for table in ["logs", "other"] {
            ctx.register_table(table, Arc::new(EmptyTable::new(schema.clone())))
                .unwrap();
        }
        let plan = ctx.state().create_logical_plan(sql).await.unwrap();
        referenced_columns(&plan, &schema, Some("event_time")).map(|names| names[2..].join(","))
    }

    #[tokio::test]
    async fn every_column_a_query_uses_is_named() {
        for (sql, expected) in [
            ("select count(*) from logs", ""),
            ("select max(a) from logs", "a"),
            (
                "select a as x from logs where b = '1' order by \"C d\"",
                "a,b,C d",
            ),
            ("select a from logs group by a having min(b) > '1'", "a,b"),
            (
                "select sum(length(a)) over (partition by b order by e) from logs",
                "a,b,e",
            ),
            (
                "select x from (select a as x, b from logs) t limit 1",
                "a,b",
            ),
            ("with t as (select a from logs) select * from t", "a"),
            (
                "select a from logs where b in (select e from other)",
                "a,b,e",
            ),
            (
                "select a from logs l where exists (select 1 from other o where o.b = l.e)",
                "a,b,e",
            ),
            ("select a, (select max(b) from other) from logs", "a,b"),
            ("select l.a from logs l join other o on l.b = o.e", "a,b,e"),
            ("select l.a from logs l join other o using (b)", "a,b"),
            ("select a from logs union select b from logs", "a,b"),
            ("select distinct on (b) a from logs order by b, e", "a,b,e"),
            ("select a, case when b = '1' then e end from logs", "a,b,e"),
        ] {
            assert_eq!(columns(sql).await.as_deref(), Some(expected), "{sql}");
        }
    }

    #[tokio::test]
    async fn whole_rows_and_unknown_plans_ask_for_everything() {
        for sql in [
            "select * from logs",
            "select count(*) from (select distinct * from logs)",
            "select * from logs except select * from other",
            "select l.* from logs l natural join other o",
            "explain select a from logs",
            "with recursive t as (select a from logs union all select a from t) select a from t",
        ] {
            assert_eq!(columns(sql).await, None, "{sql}");
        }
    }

    #[test]
    fn required_fields_are_always_asked_for() {
        let schema = Schema::new(vec![
            Field::new(DEFAULT_TIMESTAMP_KEY, DataType::Utf8, true),
            Field::new("optional", DataType::Utf8, true),
            Field::new("required", DataType::Utf8, false),
        ]);
        let plan = datafusion::logical_expr::LogicalPlanBuilder::empty(false)
            .build()
            .unwrap();
        assert_eq!(
            referenced_columns(&plan, &schema, None).unwrap(),
            [DEFAULT_TIMESTAMP_KEY, "required"]
        );
    }
}
