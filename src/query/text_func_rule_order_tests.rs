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

//! Pins the production optimizer-rule order: `TextFuncRewriteRule` must run
//! before `CompiledILikeRule` and `CompiledRegexRule`, otherwise
//! `CompiledILikeRule` claims `lower(x) LIKE p` as a LIKE over `lower(x)`.

use std::sync::Arc;

use datafusion::arrow::array::{ArrayRef, Int32Array, RecordBatch, StringViewArray};
use datafusion::arrow::datatypes::{DataType, Field, Schema};
use datafusion::arrow::util::pretty::pretty_format_batches;
use datafusion::catalog::{
    CatalogProvider, CatalogProviderList, MemoryCatalogProvider, MemoryCatalogProviderList,
    MemorySchemaProvider,
};
use datafusion::datasource::MemTable;
use datafusion::execution::SessionStateBuilder;
use datafusion::prelude::SessionContext;

use crate::query::QUERY_SESSION;

#[test]
fn production_session_runs_text_func_rewrite_before_the_compiled_matchers() {
    crate::parseable::install_default_test_parseable();
    let state = QUERY_SESSION.get_ctx().state();
    let names: Vec<&str> = state
        .optimizer()
        .rules
        .iter()
        .map(|rule| rule.name())
        .collect();
    let position = |name: &str| {
        names
            .iter()
            .position(|n| *n == name)
            .unwrap_or_else(|| panic!("{name} not registered: {names:?}"))
    };
    let text = position("parseable_text_func_rewrite");
    assert!(text < position("parseable_compiled_ilike"), "{names:?}");
    assert!(text < position("parseable_compiled_regex"), "{names:?}");
    // Before CSE, which would hide a repeated `lower(x)` from the rule.
    assert!(
        text < position("common_sub_expression_eliminate"),
        "{names:?}"
    );
}

/// Every text rule is registered exactly once, in the order the branches
/// require: text-function rewrite (before CSE) -> multi-literal OR (before the
/// compiled matchers, which would rewrite the OR legs one by one) -> compiled
/// LIKE/ILIKE -> compiled regex -> AND fusion (fuses the UDFs those produce).
#[test]
fn production_session_registers_each_text_rule_once_in_order() {
    crate::parseable::install_default_test_parseable();
    let state = QUERY_SESSION.get_ctx().state();
    let names: Vec<&str> = state
        .optimizer()
        .rules
        .iter()
        .map(|rule| rule.name())
        .collect();
    let order = [
        "parseable_text_func_rewrite",
        "common_sub_expression_eliminate",
        "parseable_multi_literal_or",
        "parseable_compiled_ilike",
        "parseable_compiled_regex",
        "parseable_fused_text_and",
    ];
    let positions: Vec<usize> = order
        .iter()
        .map(|name| {
            let hits: Vec<usize> = names
                .iter()
                .enumerate()
                .filter(|(_, n)| *n == name)
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                hits.len(),
                1,
                "{name} registered {} times: {names:?}",
                hits.len()
            );
            hits[0]
        })
        .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{names:?}");
}

#[tokio::test]
async fn production_session_plans_lower_like_onto_the_case_fold_udf() {
    crate::parseable::install_default_test_parseable();
    // The production rules over a private catalog, so the global one is
    // never touched.
    let catalog = Arc::new(MemoryCatalogProvider::new());
    catalog
        .register_schema("s", Arc::new(MemorySchemaProvider::new()))
        .unwrap();
    let catalogs = Arc::new(MemoryCatalogProviderList::new());
    catalogs.register_catalog("tfr".to_owned(), catalog);
    let state = SessionStateBuilder::new_from_existing(QUERY_SESSION.get_ctx().state())
        .with_catalog_list(catalogs)
        .build();
    let ctx = SessionContext::new_with_state(state);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("message", DataType::Utf8View, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])) as ArrayRef,
            Arc::new(StringViewArray::from(vec![Some("A-B"), None])) as ArrayRef,
        ],
    )
    .unwrap();
    ctx.register_table(
        "tfr.s.probe",
        Arc::new(MemTable::try_new(schema, vec![vec![batch]]).unwrap()),
    )
    .unwrap();
    for (predicate, expected) in [
        ("lower(message) LIKE '%a_b%'", "compiled_lower_like"),
        (
            "lower(message) LIKE '%a%' OR lower(message) LIKE '%b%'",
            "compiled_lower_like",
        ),
        ("regexp_count(message, 'a.b') > 0", "compiled_regex_match"),
    ] {
        let batches = ctx
            .sql(&format!(
                "EXPLAIN SELECT id FROM tfr.s.probe WHERE {predicate}"
            ))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let plan = pretty_format_batches(&batches).unwrap().to_string();
        assert!(
            plan.contains(expected) && !plan.contains("__common_expr"),
            "`{predicate}`:\n{plan}"
        );
    }
}
