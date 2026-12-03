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

pub mod metadata_migration;
mod schema_migration;
mod stream_metadata_migration;

use std::{collections::HashMap, fs::OpenOptions};

use arrow_schema::Schema;
use bytes::Bytes;
use relative_path::RelativePathBuf;
use serde::Serialize;
use serde_json::Value;
use tracing::warn;

use crate::{
    metadata::{LogStreamMetadata, load_daily_metrics, update_data_type_time_partition},
    metrics::fetch_stats_from_storage,
    option::Mode,
    parseable::{DEFAULT_TENANT, PARSEABLE, Parseable},
    storage::{ObjectStorage, ObjectStoreFormat, PARSEABLE_METADATA_FILE_NAME, StorageMetadata},
};

fn get_version(metadata: &serde_json::Value) -> Option<&str> {
    metadata
        .as_object()
        .and_then(|meta| meta.get("version"))
        .and_then(|version| version.as_str())
}

fn get_version_number(metadata: &serde_json::Value) -> Option<u8> {
    get_version(metadata).and_then(|version| version.strip_prefix('v')?.parse().ok())
}

fn apply_metadata_migrations(
    mut metadata: Value,
    migrations: &[fn(Value) -> Value],
    start_idx: usize,
) -> Value {
    for migration in migrations.iter().skip(start_idx) {
        metadata = migration(metadata);
    }
    metadata
}

fn migrate_storage_metadata(storage_metadata: Value) -> (Value, bool) {
    let Some(version) = get_version_number(&storage_metadata) else {
        return (
            metadata_migration::remove_querier_metadata(storage_metadata),
            false,
        );
    };

    if !(1..=7).contains(&version) {
        return (
            metadata_migration::remove_querier_metadata(storage_metadata),
            false,
        );
    }

    let mut metadata = storage_metadata;
    let migration_start_idx = match version {
        1 => {
            metadata = metadata_migration::v1_v3(metadata);
            0
        }
        2 => {
            metadata = metadata_migration::v2_v3(metadata);
            0
        }
        3 => 0,
        4 => 1,
        5 => 2,
        6 => 3,
        7 => 4,
        _ => unreachable!(),
    };

    metadata = apply_metadata_migrations(
        metadata,
        &[
            metadata_migration::v3_v4,
            metadata_migration::v4_v5,
            metadata_migration::v5_v6,
            metadata_migration::v6_v7,
            metadata_migration::v7_v8,
        ],
        migration_start_idx,
    );

    if version <= 4 {
        metadata = metadata_migration::remove_querier_metadata(metadata);
    }

    (metadata, true)
}

/// Migrate the metdata from v1 or v2 to v3
/// This is a one time migration
pub async fn run_metadata_migration(
    config: &Parseable,
    parseable_json: &mut Option<Bytes>,
    tenant_id: &Option<String>,
) -> anyhow::Result<()> {
    let storage_metadata: Option<Value> = parseable_json
        .as_ref()
        .map(|value| serde_json::from_slice(value).expect("parseable config is valid json"));
    let staging_metadata = get_staging_metadata(config)?;

    // if storage metadata is none do nothing
    if let Some(storage_metadata) = storage_metadata {
        let (metadata, should_update_parseable_json) = migrate_storage_metadata(storage_metadata);
        if should_update_parseable_json {
            let metadata_bytes: Bytes = serde_json::to_vec(&metadata)?.into();
            *parseable_json = Some(metadata_bytes);
        }
        put_remote_metadata(metadata, tenant_id).await?;
    }

    // if staging metadata is none do nothing
    if let Some(staging_metadata) = staging_metadata {
        migrate_staging(config, staging_metadata, tenant_id)?;
    }

    Ok(())
}

fn migrate_staging(
    config: &Parseable,
    staging_metadata: Value,
    tenant_id: &Option<String>,
) -> anyhow::Result<()> {
    match get_version(&staging_metadata) {
        Some("v1") => {
            let mut metadata = metadata_migration::v1_v3(staging_metadata);
            metadata = metadata_migration::v3_v4(metadata);
            metadata = metadata_migration::v4_v5(metadata);
            metadata = metadata_migration::v5_v6(metadata);
            metadata = metadata_migration::v6_v7(metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v2") => {
            let mut metadata = metadata_migration::v2_v3(staging_metadata);
            metadata = metadata_migration::v3_v4(metadata);
            metadata = metadata_migration::v4_v5(metadata);
            metadata = metadata_migration::v5_v6(metadata);
            metadata = metadata_migration::v6_v7(metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v3") => {
            let mut metadata = metadata_migration::v3_v4(staging_metadata);
            metadata = metadata_migration::v4_v5(metadata);
            metadata = metadata_migration::v5_v6(metadata);
            metadata = metadata_migration::v6_v7(metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v4") => {
            let mut metadata = metadata_migration::v4_v5(staging_metadata);
            metadata = metadata_migration::v5_v6(metadata);
            metadata = metadata_migration::v6_v7(metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v5") => {
            let mut metadata = metadata_migration::v5_v6(staging_metadata);
            metadata = metadata_migration::v6_v7(metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v6") => {
            let mut metadata = metadata_migration::v6_v7(staging_metadata);
            metadata = metadata_migration::v7_v8(metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        Some("v7") => {
            let metadata = metadata_migration::v7_v8(staging_metadata);
            put_staging_metadata(config, &metadata, tenant_id)?;
        }
        _ => (),
    }
    Ok(())
}

/// run the migration for all streams concurrently
pub async fn run_migration(config: &Parseable) -> anyhow::Result<()> {
    let storage = config.storage.get_object_store();

    let tenants = if let Some(tenants) = PARSEABLE.list_tenants() {
        tenants.into_iter().map(Some).collect()
    } else {
        vec![None]
    };
    let mut futures = Vec::new();

    for tenant_id in tenants {
        // Discover tombstoned streams first: skip migrating them and resume
        // background deletion on deletion-owner nodes.
        let tombstoned: std::collections::HashSet<String> =
            match crate::storage::object_storage::list_tombstoned_streams(&*storage, &tenant_id)
                .await
            {
                Ok(list) => list.into_iter().collect(),
                Err(err) => {
                    warn!(
                        "Failed to list tombstoned streams at startup for tenant {:?}: {err}",
                        tenant_id
                    );
                    std::collections::HashSet::new()
                }
            };
        if matches!(config.options.mode, Mode::All | Mode::Query | Mode::Prism) {
            for stream_name in &tombstoned {
                crate::storage::object_storage::spawn_stream_deletion(
                    stream_name.clone(),
                    tenant_id.clone(),
                );
            }
        }

        // Get all stream names
        let stream_names = PARSEABLE.metastore.list_streams(&tenant_id).await?;

        // Create futures for each stream migration
        let f = stream_names
            .into_iter()
            .filter(|name| !tombstoned.contains(name))
            .map(|stream_name| {
                let storage = storage.clone();
                let id = tenant_id.clone();
                async move {
                    match migration_stream(&stream_name, &*storage, &id).await {
                        Ok(Some(metadata)) => {
                            // Apply the metadata update
                            config
                                .get_or_create_stream(&stream_name, &id)
                                .set_metadata(metadata)
                                .await;
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(e) => {
                            // Optionally log error but continue with other streams
                            warn!(
                                "Error migrating stream {}: tenant: {:?} {:?}",
                                stream_name, id, e
                            );
                            Err(e)
                        }
                    }
                }
            });
        futures.extend(f);
    }

    // Execute all migrations concurrently
    let results = futures::future::join_all(futures).await;

    // Check for errors
    let errors: Vec<_> = results.into_iter().filter_map(|r| r.err()).collect();

    if errors.is_empty() {
        Ok(())
    } else {
        // Return the first error, or aggregate them if needed
        Err(anyhow::anyhow!(
            "Migration errors occurred: {} failures",
            errors.len()
        ))
    }
}

async fn migration_stream(
    stream: &str,
    storage: &dyn ObjectStorage,
    tenant_id: &Option<String>,
) -> anyhow::Result<Option<LogStreamMetadata>> {
    let mut arrow_schema: Schema = Schema::empty();

    let schema = storage
        .create_schema_from_metastore(stream, tenant_id)
        .await?;

    if PARSEABLE.options.mode == Mode::Prism {
        // read stream jsons once
        PARSEABLE
            .metastore
            .get_all_stream_jsons(stream, None, tenant_id, true)
            .await?;
    }
    let stream_metadata = fetch_or_create_stream_metadata(stream, storage, tenant_id).await?;

    let mut stream_meta_found = true;
    if stream_metadata.is_empty() {
        if PARSEABLE.options.mode != Mode::Ingest {
            return Ok(None);
        }
        stream_meta_found = false;
    }

    let mut stream_metadata_value = Value::Null;
    let mut schema_migrated = false;
    if stream_meta_found {
        stream_metadata_value =
            serde_json::from_slice(&stream_metadata).expect("stream.json is valid json");
        let (migrated_value, migrated_schema) =
            migrate_stream_metadata_with_schema(stream_metadata_value, stream, &schema, tenant_id)
                .await?;
        stream_metadata_value = migrated_value;
        if let Some(migrated_schema) = migrated_schema {
            arrow_schema = migrated_schema;
            schema_migrated = true;
        }
    }

    if !schema_migrated && arrow_schema.fields().is_empty() && !schema.is_empty() {
        arrow_schema = serde_json::from_slice(&schema)?;
    }

    let metadata =
        setup_logstream_metadata(stream, &mut arrow_schema, stream_metadata_value, tenant_id)
            .await?;
    Ok(Some(metadata))
}

async fn fetch_or_create_stream_metadata(
    stream: &str,
    storage: &dyn ObjectStorage,
    tenant_id: &Option<String>,
) -> anyhow::Result<Bytes> {
    if let Ok(stream_metadata) = PARSEABLE
        .metastore
        .get_stream_json(stream, false, tenant_id, true)
        .await
    {
        Ok(stream_metadata)
    } else {
        let querier_stream = storage
            .create_stream_from_querier(stream, tenant_id)
            .await
            .unwrap_or_default();
        if !querier_stream.is_empty() {
            Ok(querier_stream)
        } else {
            Ok(storage
                .create_stream_from_ingestor(stream, tenant_id)
                .await
                .unwrap_or_default())
        }
    }
}

pub async fn migrate_stream_metadata(
    stream_metadata_value: Value,
    stream: &str,
    schema: &Bytes,
    tenant_id: &Option<String>,
) -> anyhow::Result<Value> {
    let (migrated, _) =
        migrate_stream_metadata_with_schema(stream_metadata_value, stream, schema, tenant_id)
            .await?;
    Ok(migrated)
}

async fn migrate_stream_metadata_with_schema(
    stream_metadata_value: Value,
    stream: &str,
    schema: &Bytes,
    tenant_id: &Option<String>,
) -> anyhow::Result<(Value, Option<Schema>)> {
    migrate_stream_metadata_inner(
        stream_metadata_value,
        stream,
        schema,
        |arrow_schema| async move {
            PARSEABLE
                .metastore
                .put_schema(arrow_schema, stream, tenant_id)
                .await
                .map_err(anyhow::Error::from)
        },
        |stream_json| async move {
            PARSEABLE
                .metastore
                .put_stream_json(&stream_json, stream, tenant_id)
                .await
                .map_err(anyhow::Error::from)
        },
    )
    .await
}

/// Performs stream metadata and schema migration, guaranteeing that any schema
/// rewrite (`v1`/`v2`) is persisted BEFORE `stream.json` is bumped to `"v7"`.
/// If a crash happens between the two writes, re-running migration on restart
/// sees the old `stream.json` version and idempotently handles the already-migrated
/// Arrow schema before committing `"v7"`.
async fn migrate_stream_metadata_inner<FSchema, FutSchema, FMeta, FutMeta>(
    mut stream_metadata_value: Value,
    stream: &str,
    schema: &Bytes,
    put_schema: FSchema,
    put_stream_json: FMeta,
) -> anyhow::Result<(Value, Option<Schema>)>
where
    FSchema: FnOnce(Schema) -> FutSchema,
    FutSchema: std::future::Future<Output = anyhow::Result<()>>,
    FMeta: FnOnce(ObjectStoreFormat) -> FutMeta,
    FutMeta: std::future::Future<Output = anyhow::Result<()>>,
{
    let version = stream_metadata_value
        .as_object()
        .and_then(|meta| meta.get("version"))
        .and_then(|version| version.as_str());

    match version {
        Some("v1") => {
            stream_metadata_value = stream_metadata_migration::v1_v4(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v4_v5(stream_metadata_value, stream);
            stream_metadata_value = stream_metadata_migration::v5_v6(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);

            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            let arrow_schema = schema_migration::migrate_v1_schema_bytes(schema)?;
            // Persist migrated schema BEFORE bumping stream.json to "version": "v7".
            put_schema(arrow_schema.clone()).await?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, Some(arrow_schema)))
        }
        Some("v2") => {
            stream_metadata_value = stream_metadata_migration::v2_v4(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v4_v5(stream_metadata_value, stream);
            stream_metadata_value = stream_metadata_migration::v5_v6(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);

            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            let arrow_schema = schema_migration::migrate_v2_schema_bytes(schema)?;
            // Persist migrated schema BEFORE bumping stream.json to "version": "v7".
            put_schema(arrow_schema.clone()).await?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, Some(arrow_schema)))
        }
        Some("v3") => {
            stream_metadata_value = stream_metadata_migration::v3_v4(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v4_v5(stream_metadata_value, stream);
            stream_metadata_value = stream_metadata_migration::v5_v6(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);

            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, None))
        }
        Some("v4") => {
            stream_metadata_value = stream_metadata_migration::v4_v5(stream_metadata_value, stream);
            stream_metadata_value = stream_metadata_migration::v5_v6(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);

            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, None))
        }
        Some("v5") => {
            stream_metadata_value = stream_metadata_migration::v5_v6(stream_metadata_value);
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);
            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, None))
        }
        Some("v6") => {
            stream_metadata_value = stream_metadata_migration::v6_v7(stream_metadata_value);
            let stream_json: ObjectStoreFormat =
                serde_json::from_value(stream_metadata_value.clone())?;
            put_stream_json(stream_json).await?;
            Ok((stream_metadata_value, None))
        }
        _ => {
            // If the version is not recognized, we assume it's already in the latest format
            Ok((stream_metadata_value, None))
        }
    }
}

pub async fn setup_logstream_metadata(
    stream: &str,
    arrow_schema: &mut Schema,
    stream_metadata_value: Value,
    tenant_id: &Option<String>,
) -> anyhow::Result<LogStreamMetadata> {
    let ObjectStoreFormat {
        schema_version,
        created_at,
        first_event_at,
        retention,
        snapshot,
        stats,
        time_partition,
        time_partition_limit,
        custom_partition,
        static_schema_flag,
        hot_tier_enabled,
        hot_tier,
        stream_type,
        log_source,
        telemetry_type,
        dataset_tags,
        dataset_labels,
        infer_timestamp,
        ..
    } = serde_json::from_value(stream_metadata_value).unwrap_or_default();

    update_data_type_time_partition(arrow_schema, time_partition.as_ref()).await?;
    PARSEABLE
        .metastore
        .put_schema(arrow_schema.clone(), stream, tenant_id)
        .await?;
    fetch_stats_from_storage(
        stream,
        stats,
        tenant_id.as_deref().unwrap_or(DEFAULT_TENANT),
    )
    .await;
    load_daily_metrics(
        &snapshot.manifest_list,
        stream,
        tenant_id.as_deref().unwrap_or(DEFAULT_TENANT),
    );

    let schema = PARSEABLE
        .get_or_create_stream(stream, tenant_id)
        .updated_schema(arrow_schema.clone());
    let schema = HashMap::from_iter(
        schema
            .fields
            .iter()
            .map(|v| (v.name().to_owned(), v.clone())),
    );

    let metadata = LogStreamMetadata {
        schema_version,
        schema,
        retention,
        created_at,
        first_event_at,
        time_partition,
        time_partition_limit: time_partition_limit.and_then(|limit| limit.parse().ok()),
        custom_partition,
        static_schema_flag,
        hot_tier_enabled,
        hot_tier,
        stream_type,
        log_source,
        telemetry_type,
        dataset_tags,
        dataset_labels,
        infer_timestamp,
        schema_revision: 0,
        deleting: false,
    };

    Ok(metadata)
}

#[inline(always)]
pub fn to_bytes(any: &(impl ?Sized + Serialize)) -> Bytes {
    serde_json::to_vec(any)
        .map(|any| any.into())
        .expect("serialize cannot fail")
}

pub fn get_staging_metadata(config: &Parseable) -> anyhow::Result<Option<serde_json::Value>> {
    let path =
        RelativePathBuf::from(PARSEABLE_METADATA_FILE_NAME).to_path(config.options.staging_dir());
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => match err.kind() {
            std::io::ErrorKind::NotFound => return Ok(None),
            _ => return Err(err.into()),
        },
    };
    let meta: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    Ok(Some(meta))
}

pub async fn put_remote_metadata(
    metadata: serde_json::Value,
    tenant_id: &Option<String>,
) -> anyhow::Result<()> {
    let metadata: StorageMetadata = serde_json::from_value(metadata)?;
    PARSEABLE
        .metastore
        .put_parseable_metadata(&metadata, tenant_id)
        .await?;
    Ok(())
}

pub fn put_staging_metadata(
    config: &Parseable,
    metadata: &serde_json::Value,
    tenant_id: &Option<String>,
) -> anyhow::Result<()> {
    let path = if let Some(tenant) = tenant_id.as_ref() {
        config
            .options
            .staging_dir()
            .join(tenant)
            .join(".parseable.json")
    } else {
        config.options.staging_dir().join(".parseable.json")
    };
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    serde_json::to_writer(&mut file, metadata)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arrow_schema::DataType;
    use bytes::Bytes;
    use serde_json::{Value, json};

    use super::{
        metadata_migration, migrate_storage_metadata, migrate_stream_metadata_inner,
        schema_migration,
    };
    use crate::storage::{ObjectStoreFormat, StorageMetadata};

    fn v1_stream_fixture() -> Value {
        json!({
            "version": "v1",
            "objectstore-format": "v1",
            "created-at": "2024-01-01T00:00:00Z",
            "owner": {"id": "admin", "group": "admin"},
            "permissions": [{"id": "admin", "group": "admin", "access": ["all"]}],
            "stats": {"events": 12, "ingestion": 1024, "storage": 256}
        })
    }

    fn v2_stream_fixture() -> Value {
        json!({
            "version": "v2",
            "objectstore-format": "v2",
            "created-at": "2024-01-01T00:00:00Z",
            "owner": {"id": "admin", "group": "admin"},
            "permissions": [{"id": "admin", "group": "admin", "access": ["all"]}],
            "stats": {"events": 42, "ingestion": 2048, "storage": 512}
        })
    }

    fn v1_schema_bytes() -> Bytes {
        Bytes::from(
            serde_json::to_vec(&json!({
                "fields": [
                    {"name": "message", "data_type": "Utf8"},
                    {"name": "code", "data_type": "Int64"}
                ]
            }))
            .unwrap(),
        )
    }

    fn v2_schema_bytes() -> Bytes {
        Bytes::from(
            serde_json::to_vec(&json!({
                "0": {
                    "fields": [
                        {"name": "message", "data_type": "Utf8"}
                    ]
                },
                "1": {
                    "fields": [
                        {"name": "message", "data_type": "Utf8"},
                        {"name": "latency", "data_type": "Float64"}
                    ]
                }
            }))
            .unwrap(),
        )
    }

    #[test]
    fn v1_storage_metadata_migrates_to_v8_without_panicking() {
        crate::parseable::install_default_test_parseable();
        let v1 = json!({
            "version": "v1",
            "mode": "drive",
            "user": "admin",
            "staging": "/tmp/staging",
            "storage": "/tmp/storage",
            "deployment_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "stream": "legacy",
            "default_role": null
        });

        let (migrated, changed) = migrate_storage_metadata(v1);
        assert!(changed);
        assert_eq!(migrated["version"], "v8");
        assert!(migrated["roles"].is_object());
        let parsed: StorageMetadata = serde_json::from_value(migrated)
            .expect("migrated v1 storage metadata must deserialize as StorageMetadata");
        assert_eq!(parsed.version, "v8");
        assert!(parsed.roles.is_empty());
        assert!(parsed.users.is_empty());
        assert!(parsed.user_groups.is_empty());
    }

    #[test]
    fn v2_storage_metadata_and_legacy_array_roles_migrate_without_panicking() {
        crate::parseable::install_default_test_parseable();
        let v2 = json!({
            "version": "v2",
            "mode": "drive",
            "staging": "/tmp/staging",
            "storage": "/tmp/storage",
            "deployment_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "streams": ["s1"],
            "users": [
                {
                    "username": "alice",
                    "password_hash": "hash",
                    "email": null,
                    "role": [
                        {"privilege": "ingester", "resource": {"stream": "s1"}}
                    ]
                },
                {
                    "username": "bob",
                    "password_hash": "hash",
                    "email": null,
                    "role": []
                }
            ],
            "default_role": null
        });

        let (migrated, changed) = migrate_storage_metadata(v2);
        assert!(changed);
        assert_eq!(migrated["version"], "v8");
        let parsed: StorageMetadata = serde_json::from_value(migrated)
            .expect("migrated v2 storage metadata must deserialize as StorageMetadata");
        assert_eq!(parsed.users.len(), 2);
        assert_eq!(parsed.roles.len(), 1);

        // v3_v4 encountering a legacy `"roles": []` array normalizes to `{}` instead of panicking.
        let corrupt_v3 = json!({
            "version": "v3",
            "roles": [],
            "server_mode": "All"
        });
        let v4 = metadata_migration::v3_v4(corrupt_v3);
        assert_eq!(v4["version"], "v4");
        assert!(v4["roles"].is_object());
    }

    #[tokio::test]
    async fn v1_stream_migration_writes_schema_before_v7_and_is_crash_idempotent() {
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let persisted_schema = Arc::new(Mutex::new(None::<arrow_schema::Schema>));
        let persisted_meta = Arc::new(Mutex::new(None::<ObjectStoreFormat>));

        // 1. Simulate failure while writing schema -> stream.json must NOT be bumped to v7
        let err = migrate_stream_metadata_inner(
            v1_stream_fixture(),
            "s1",
            &v1_schema_bytes(),
            |_| async { Err(anyhow::anyhow!("transient schema write error")) },
            |_| async {
                panic!("put_stream_json must not run if put_schema fails");
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("transient schema write error"));

        // 2. Simulate crash AFTER put_schema succeeds and BEFORE put_stream_json commits v7
        let schema_slot = persisted_schema.clone();
        let crash_err = migrate_stream_metadata_inner(
            v1_stream_fixture(),
            "s1",
            &v1_schema_bytes(),
            move |s| async move {
                *schema_slot.lock().unwrap() = Some(s);
                Ok(())
            },
            |_| async { Err(anyhow::anyhow!("simulated crash before v7 bump")) },
        )
        .await
        .unwrap_err();
        assert!(crash_err.to_string().contains("simulated crash"));
        let already_migrated_schema_bytes = Bytes::from(
            serde_json::to_vec(persisted_schema.lock().unwrap().as_ref().unwrap()).unwrap(),
        );

        // 3. Restart retry: stream.json is still "v1", stored schema is ALREADY migrated Arrow Schema
        let ev1 = events.clone();
        let ev2 = events.clone();
        let schema_slot = persisted_schema.clone();
        let meta_slot = persisted_meta.clone();
        let (migrated_val, migrated_schema) = migrate_stream_metadata_inner(
            v1_stream_fixture(),
            "s1",
            &already_migrated_schema_bytes,
            move |s| async move {
                ev1.lock().unwrap().push("put_schema");
                *schema_slot.lock().unwrap() = Some(s);
                Ok(())
            },
            move |m| async move {
                ev2.lock().unwrap().push("put_stream_json");
                *meta_slot.lock().unwrap() = Some(m);
                Ok(())
            },
        )
        .await
        .expect("v1 retry after partial crash must succeed");

        assert_eq!(
            *events.lock().unwrap(),
            vec!["put_schema", "put_stream_json"]
        );
        assert_eq!(migrated_val["version"], "v7");
        let final_schema = migrated_schema.expect("v1 migration returns migrated schema");
        assert_eq!(final_schema.fields().len(), 2);
        assert_eq!(
            final_schema.field_with_name("code").unwrap().data_type(),
            &DataType::Int64
        );
        assert_eq!(
            final_schema.field_with_name("message").unwrap().data_type(),
            &DataType::Utf8
        );
        assert_eq!(
            persisted_meta.lock().unwrap().as_ref().unwrap().version,
            "v7"
        );
    }

    #[tokio::test]
    async fn v2_stream_migration_writes_schema_before_v7_and_is_crash_idempotent() {
        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let persisted_schema = Arc::new(Mutex::new(None::<arrow_schema::Schema>));
        let persisted_meta = Arc::new(Mutex::new(None::<ObjectStoreFormat>));

        // 1. Crash after put_schema succeeds, before put_stream_json commits v7
        let schema_slot = persisted_schema.clone();
        let _ = migrate_stream_metadata_inner(
            v2_stream_fixture(),
            "s2",
            &v2_schema_bytes(),
            move |s| async move {
                *schema_slot.lock().unwrap() = Some(s);
                Ok(())
            },
            |_| async { Err(anyhow::anyhow!("crash before v7 commit")) },
        )
        .await
        .unwrap_err();
        let already_migrated_schema_bytes = Bytes::from(
            serde_json::to_vec(persisted_schema.lock().unwrap().as_ref().unwrap()).unwrap(),
        );

        // 2. Retry with stream.json still "v2" and already-migrated Arrow schema in metastore.
        // Previously this panicked inside schema_migration::value_to_schema("schema is an object")!
        let ev1 = events.clone();
        let ev2 = events.clone();
        let schema_slot = persisted_schema.clone();
        let meta_slot = persisted_meta.clone();
        let (migrated_val, migrated_schema) = migrate_stream_metadata_inner(
            v2_stream_fixture(),
            "s2",
            &already_migrated_schema_bytes,
            move |s| async move {
                ev1.lock().unwrap().push("put_schema");
                *schema_slot.lock().unwrap() = Some(s);
                Ok(())
            },
            move |m| async move {
                ev2.lock().unwrap().push("put_stream_json");
                *meta_slot.lock().unwrap() = Some(m);
                Ok(())
            },
        )
        .await
        .expect("v2 retry after partial crash must be idempotent");

        assert_eq!(
            *events.lock().unwrap(),
            vec!["put_schema", "put_stream_json"]
        );
        assert_eq!(migrated_val["version"], "v7");
        let final_schema = migrated_schema.expect("v2 migration returns migrated schema");
        assert_eq!(final_schema.fields().len(), 2);
        assert_eq!(
            final_schema.field_with_name("latency").unwrap().data_type(),
            &DataType::Float64
        );
        assert_eq!(
            final_schema.field_with_name("message").unwrap().data_type(),
            &DataType::Utf8
        );
        assert_eq!(
            persisted_meta.lock().unwrap().as_ref().unwrap().version,
            "v7"
        );

        // 3. Empty v2 schema and missing stats also migrate cleanly without panicking
        let mut v2_no_stats = v2_stream_fixture();
        v2_no_stats.as_object_mut().unwrap().remove("stats");
        let (val, empty_schema) = migrate_stream_metadata_inner(
            v2_no_stats,
            "s2_empty",
            &Bytes::new(),
            |_| async { Ok(()) },
            |_| async { Ok(()) },
        )
        .await
        .expect("v2 stream with empty schema and missing stats must migrate");
        assert_eq!(val["version"], "v7");
        assert!(empty_schema.unwrap().fields().is_empty());

        // 4. Malformed legacy schema returns Err instead of panicking
        assert!(schema_migration::migrate_v2_schema_bytes(br#"{"0": 123}"#).is_err());
    }
}
