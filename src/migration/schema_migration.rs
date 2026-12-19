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
 *
 */

use std::collections::HashMap;

use anyhow::{Context, anyhow};
use arrow_schema::{DataType, Field, Schema};
use serde_json::Value;

pub(super) fn v1_v4(schema: Option<Value>) -> anyhow::Result<Schema> {
    if let Some(schema) = schema {
        value_to_schema(schema)
    } else {
        Ok(Schema::empty())
    }
}

pub(super) fn v2_v4(schemas: HashMap<String, Value>) -> anyhow::Result<Schema> {
    let mut derived_schemas = Vec::new();

    for value in schemas.into_values() {
        let schema = value_to_schema(value)?;
        derived_schemas.push(schema);
    }

    let schema = Schema::try_merge(derived_schemas)?;
    let mut fields: Vec<_> = schema.fields.iter().cloned().collect();
    fields.sort_by(|a, b| a.name().cmp(b.name()));
    Ok(Schema::new(fields))
}

/// Migrates a v1 schema payload to a v4+ Arrow `Schema`.
///
/// Crash-idempotent: if `bytes` is empty, returns `Schema::empty()`; if `bytes`
/// already contains a migrated Arrow `Schema` (e.g. from an earlier run that
/// persisted the schema and crashed before bumping `stream.json` to `v7`),
/// returns that schema directly without erroring or panicking.
pub(super) fn migrate_v1_schema_bytes(bytes: &[u8]) -> anyhow::Result<Schema> {
    if bytes.is_empty() {
        return Ok(Schema::empty());
    }
    if let Ok(existing) = serde_json::from_slice::<Schema>(bytes) {
        return Ok(existing);
    }
    let legacy = serde_json::from_slice::<Value>(bytes).ok();
    v1_v4(legacy)
}

/// Migrates a v2 schema payload to a v4+ Arrow `Schema`.
///
/// Crash-idempotent: if `bytes` is empty, returns `Schema::empty()`; if `bytes`
/// already contains a migrated Arrow `Schema` (from a prior interrupted
/// migration), returns that schema directly instead of treating top-level
/// `"fields"` as a legacy `v2` schema-map entry and panicking.
pub(super) fn migrate_v2_schema_bytes(bytes: &[u8]) -> anyhow::Result<Schema> {
    if bytes.is_empty() {
        return Ok(Schema::empty());
    }
    if let Ok(existing) = serde_json::from_slice::<Schema>(bytes) {
        return Ok(existing);
    }
    let parsed: Value = serde_json::from_slice(bytes).context("invalid v2 schema json")?;
    if parsed
        .as_object()
        .and_then(|obj| obj.get("fields"))
        .is_some_and(Value::is_array)
    {
        return value_to_schema(parsed);
    }
    let schemas: HashMap<String, Value> =
        serde_json::from_value(parsed).context("v2 schema must be a JSON object map")?;
    v2_v4(schemas)
}

fn value_to_schema(schema: Value) -> Result<Schema, anyhow::Error> {
    let fields = schema
        .as_object()
        .ok_or_else(|| anyhow!("legacy schema is not a JSON object"))?
        .get("fields")
        .ok_or_else(|| anyhow!("legacy schema is missing 'fields'"))?
        .as_array()
        .ok_or_else(|| anyhow!("legacy schema 'fields' is not an array"))?;

    let mut new_fields = Vec::with_capacity(fields.len());

    for field in fields {
        let field = field
            .as_object()
            .ok_or_else(|| anyhow!("legacy schema field entry is not a JSON object"))?;
        let field_name: String = serde_json::from_value(
            field
                .get("name")
                .ok_or_else(|| anyhow!("legacy schema field is missing 'name'"))?
                .clone(),
        )
        .context("invalid legacy schema field 'name'")?;
        let field_dt: DataType = serde_json::from_value(
            field
                .get("data_type")
                .ok_or_else(|| anyhow!("legacy schema field is missing 'data_type'"))?
                .clone(),
        )
        .context("invalid legacy schema field 'data_type'")?;
        new_fields.push(Field::new(field_name, field_dt, true));
    }
    new_fields.sort_by(|a, b| a.name().cmp(b.name()));

    Ok(Schema::new(new_fields))
}
