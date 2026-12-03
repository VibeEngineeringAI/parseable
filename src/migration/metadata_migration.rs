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

use rand::distributions::DistString;
use serde_json::{Map, Value as JsonValue, json};

use crate::{
    parseable::PARSEABLE,
    rbac::role::model::{DefaultPrivilege, Role},
};

/*
v1
{
    "version": "v1",
    "mode": "drive"
    "user": string,
    "staging": "string",
    "storage": "string",
    "deployment_id": "string"
    "stream": string,
    "default_role": null
}
*/
pub fn v1_v3(mut storage_metadata: JsonValue) -> JsonValue {
    let Some(metadata) = storage_metadata.as_object_mut() else {
        return storage_metadata;
    };
    metadata.insert("version".to_string(), JsonValue::String("v3".to_string()));
    metadata.remove("user");
    metadata.remove("stream");
    metadata.insert("users".to_string(), JsonValue::Array(vec![]));
    metadata.insert("streams".to_string(), JsonValue::Array(vec![]));
    metadata.insert("roles".to_string(), JsonValue::Object(Map::new()));
    metadata.insert("server_mode".to_string(), json!(PARSEABLE.options.mode));
    storage_metadata
}

/*
v2
{
    "version": "v2",
    "users": [
        {
            "role": ["privilege1", "privilege2", ...]
        },
    ...
    ]
    ...
}
*/
pub fn v2_v3(mut storage_metadata: JsonValue) -> JsonValue {
    let Some(metadata) = storage_metadata.as_object_mut() else {
        return storage_metadata;
    };
    metadata.insert("version".to_string(), JsonValue::String("v3".to_string()));
    if !matches!(metadata.get("users"), Some(JsonValue::Array(_))) {
        metadata.insert("users".to_string(), JsonValue::Array(vec![]));
    }
    let users = metadata
        .get_mut("users")
        .and_then(JsonValue::as_array_mut)
        .expect("users normalized to array");

    // role names - role value
    let mut privileges_map = Vec::new();

    for user in users {
        let Some(user) = user.as_object_mut() else {
            continue;
        };
        let mut roles = Vec::new();
        if let Some(JsonValue::Array(mut privileges)) = user.remove("role") {
            if !privileges.is_empty() {
                for privilege in privileges.iter_mut() {
                    let privilege_value = privilege.get_mut("privilege");
                    if let Some(value) = privilege_value
                        && matches!(value.as_str(), Some("ingester"))
                    {
                        *value = JsonValue::String("ingestor".to_string());
                    }
                }
                let role_name =
                    rand::distributions::Alphanumeric.sample_string(&mut rand::thread_rng(), 8);
                privileges_map.push((role_name.clone(), JsonValue::Array(privileges)));
                roles.push(JsonValue::from(role_name));
            }
            user.insert("roles".to_string(), roles.into());
        } else if !user.contains_key("roles") {
            user.insert("roles".to_string(), JsonValue::Array(vec![]));
        }
    }

    metadata.insert(
        "roles".to_string(),
        JsonValue::Object(Map::from_iter(privileges_map)),
    );
    metadata.insert("server_mode".to_string(), json!(PARSEABLE.options.mode));
    storage_metadata
}

// maybe rename
pub fn v3_v4(mut storage_metadata: JsonValue) -> JsonValue {
    let Some(metadata) = storage_metadata.as_object_mut() else {
        return storage_metadata;
    };
    metadata.insert("version".to_string(), JsonValue::String("v4".to_string()));
    let sm = metadata.get("server_mode");

    if sm.is_none() || sm.and_then(JsonValue::as_str) == Some("All") {
        metadata.insert("server_mode".to_string(), json!(PARSEABLE.options.mode));
    }

    // Normalize missing or legacy array `roles` (e.g. from older v1->v3 bugs) to an empty map
    // so downstream steps never panic on `.as_object_mut()`.
    if !matches!(metadata.get("roles"), Some(JsonValue::Object(_))) {
        metadata.insert("roles".to_string(), JsonValue::Object(Map::new()));
    }
    if let Some(JsonValue::Object(roles)) = metadata.get_mut("roles") {
        for (_, privileges) in roles.iter_mut() {
            if let JsonValue::Array(privileges) = privileges {
                for privilege in privileges.iter_mut() {
                    let privilege_value = privilege.get_mut("privilege");
                    if let Some(value) = privilege_value
                        && matches!(value.as_str(), Some("ingester"))
                    {
                        *value = JsonValue::String("ingestor".to_string());
                    }
                }
            }
        }
    }
    storage_metadata
}

pub fn v4_v5(mut storage_metadata: JsonValue) -> JsonValue {
    let metadata = storage_metadata.as_object_mut().unwrap();
    metadata.remove_entry("version");
    metadata.insert("version".to_string(), JsonValue::String("v5".to_string()));

    match metadata.get("server_mode") {
        None => {
            metadata.insert("server_mode".to_string(), json!(PARSEABLE.options.mode));
        }
        Some(JsonValue::String(mode)) => match mode.as_str() {
            "Query" => {
                metadata.insert(
                    "querier_endpoint".to_string(),
                    JsonValue::String(PARSEABLE.options.address.clone()),
                );
            }
            "All" => {
                metadata.insert("server_mode".to_string(), json!(PARSEABLE.options.mode));
            }
            _ => (),
        },
        _ => (),
    }

    storage_metadata
}

pub fn v5_v6(mut storage_metadata: JsonValue) -> JsonValue {
    let metadata = storage_metadata.as_object_mut().unwrap();
    metadata.remove_entry("version");
    metadata.insert("version".to_string(), JsonValue::String("v6".to_string()));

    // If user_groups is missing, add an empty array or your default structure
    if !metadata.contains_key("user_groups") {
        metadata.insert("user_groups".to_string(), JsonValue::Array(vec![]));
    }

    // introduce user groups entry for all users
    if !matches!(metadata.get("users"), Some(JsonValue::Array(_))) {
        metadata.insert("users".to_string(), JsonValue::Array(vec![]));
    }
    if let Some(JsonValue::Array(users)) = metadata.get_mut("users") {
        for user in users.iter_mut() {
            if let Some(user_obj) = user.as_object_mut()
                && !user_obj.contains_key("user_groups")
            {
                user_obj.insert("user_groups".to_string(), JsonValue::Array(vec![]));
            }
        }
    }

    if let Some(JsonValue::Object(roles)) = metadata.get_mut("roles") {
        for (_, role_permissions) in roles.iter_mut() {
            if let JsonValue::Array(permissions) = role_permissions {
                for permission in permissions.iter_mut() {
                    if let JsonValue::Object(perm_obj) = permission
                        && let Some(JsonValue::Object(resource)) = perm_obj.get_mut("resource")
                    {
                        resource.remove("tag");
                    }
                }
            }
        }
    }

    storage_metadata
}

// add `protected` key for users if not present
pub fn v6_v7(mut storage_metadata: JsonValue) -> JsonValue {
    let Some(metadata) = storage_metadata.as_object_mut() else {
        return storage_metadata;
    };
    metadata.remove_entry("version");
    metadata.insert("version".to_string(), JsonValue::String("v7".to_string()));

    // add `protected` key for users if not present
    if let Some(JsonValue::Array(users)) = metadata.get_mut("users") {
        for user in users.iter_mut() {
            if let Some(user_obj) = user.as_object_mut() {
                user_obj
                    .entry("protected")
                    .or_insert(JsonValue::Bool(false));
            }
        }
    }

    storage_metadata
}

// migrate roles
pub fn v7_v8(mut storage_metadata: JsonValue) -> JsonValue {
    let Some(metadata) = storage_metadata.as_object_mut() else {
        return storage_metadata;
    };
    metadata.remove_entry("version");
    metadata.insert("version".to_string(), JsonValue::String("v8".to_string()));

    if !matches!(metadata.get("roles"), Some(JsonValue::Object(_))) {
        metadata.insert("roles".to_string(), JsonValue::Object(Map::new()));
    }
    if let Some(JsonValue::Object(roles)) = metadata.get_mut("roles") {
        for (_, role) in roles.iter_mut() {
            if role.is_array()
                && let Ok(privileges) =
                    serde_json::from_value::<Vec<DefaultPrivilege>>(role.clone())
                && let Ok(migrated) = serde_json::to_value(Role::create_user_role(privileges))
            {
                *role = migrated;
            }
        }
    }

    storage_metadata
}

/// Remove the querier endpoint and auth token from the storage metadata
pub fn remove_querier_metadata(mut storage_metadata: JsonValue) -> JsonValue {
    if let Some(metadata) = storage_metadata.as_object_mut() {
        metadata.remove("querier_endpoint");
        metadata.remove("querier_auth_token");
    }
    storage_metadata
}
