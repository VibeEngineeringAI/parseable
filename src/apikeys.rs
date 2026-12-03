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

//! API key primitives.
//!
//! API keys are persisted as a third `UserType` variant (`UserType::ApiKey`)
//! inside `parseable.json`, alongside native and OAuth users. The backing
//! user's permissions are resolved from the `roles` assigned to it (same
//! mechanism as native and OAuth users).

use std::collections::HashSet;

use serde::Deserialize;

/// Predefined typed API key modes that bind a server-managed system role.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ApiKeyType {
    Ingestor,
    Query,
}

/// Request body for creating a new API key. `roles` is a set of role names
/// that must already exist in the tenant; permissions for the backing user
/// are derived from these roles (same flow as native/OAuth users).
/// `apiKey` lets a caller register their own RFC 4122 UUID v4 key; omitting it
/// preserves the server-generated key behavior.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateApiKeyRequest {
    pub key_name: String,
    #[serde(default)]
    pub roles: HashSet<String>,
    #[serde(default, deserialize_with = "deserialize_ttl_seconds")]
    pub ttl_seconds: Option<i64>,
    #[serde(default)]
    pub api_key: Option<String>,
    /// Omit for the existing UI/API flow that assigns explicit roles.
    #[serde(default)]
    pub api_key_type: Option<ApiKeyType>,
}

/// Request body for updating an existing API key's name and/or secret value.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchApiKeyRequest {
    #[serde(default)]
    pub key_name: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Require a hyphenated RFC 4122 UUID v4, allowing either letter case.
pub fn validate_api_key(value: &str) -> Result<(), ApiKeyError> {
    let uuid = uuid::Uuid::parse_str(value).map_err(|_| ApiKeyError::InvalidApiKey)?;
    if value.len() != 36
        || uuid.get_version_num() != 4
        || uuid.get_variant() != uuid::Variant::RFC4122
    {
        return Err(ApiKeyError::InvalidApiKey);
    }
    Ok(())
}

/// Validate at JSON extraction so malformed or out-of-range durations return 400.
fn deserialize_ttl_seconds<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let ttl = Option::<i64>::deserialize(deserializer)?;
    if ttl.is_some_and(|seconds| !(1800..=7_776_000).contains(&seconds)) {
        return Err(serde::de::Error::custom(
            "ttlSeconds must be an integer between 1800 and 7776000",
        ));
    }
    Ok(ttl)
}

#[derive(Debug, thiserror::Error)]
pub enum ApiKeyError {
    #[error("API key not found: {0}")]
    KeyNotFound(String),

    #[error("Duplicate key name: {0}")]
    DuplicateKeyName(String),

    #[error("API key value is already registered")]
    DuplicateApiKey,

    #[error("API key update must include keyName or apiKey")]
    EmptyApiKeyUpdate,

    #[error("keyName cannot be empty")]
    InvalidApiKeyName,

    #[error("apiKey must be a UUID v4 in 8-4-4-4-12 format")]
    InvalidApiKey,

    #[error("apiKeyType cannot be combined with roles")]
    ApiKeyTypeWithRoles,

    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("API key revocation could not be synced to all live nodes: {0}")]
    RevocationSyncFailed(String),

    #[error("API key update could not be synced to all live nodes: {0}")]
    UpdateSyncFailed(String),

    #[error("{0}")]
    Storage(#[from] crate::storage::ObjectStorageError),

    #[error("{0}")]
    Rbac(#[from] crate::handlers::http::rbac::RBACError),

    #[error("{0}")]
    Anyhow(#[from] anyhow::Error),
}

impl actix_web::ResponseError for ApiKeyError {
    fn status_code(&self) -> actix_web::http::StatusCode {
        match self {
            ApiKeyError::KeyNotFound(_) => actix_web::http::StatusCode::NOT_FOUND,
            ApiKeyError::DuplicateKeyName(_) | ApiKeyError::DuplicateApiKey => {
                actix_web::http::StatusCode::CONFLICT
            }
            ApiKeyError::InvalidApiKey
            | ApiKeyError::ApiKeyTypeWithRoles
            | ApiKeyError::EmptyApiKeyUpdate
            | ApiKeyError::InvalidApiKeyName => actix_web::http::StatusCode::BAD_REQUEST,
            ApiKeyError::Unauthorized(_) => actix_web::http::StatusCode::FORBIDDEN,
            ApiKeyError::RevocationSyncFailed(_) | ApiKeyError::UpdateSyncFailed(_) => {
                actix_web::http::StatusCode::SERVICE_UNAVAILABLE
            }
            ApiKeyError::Rbac(err) => actix_web::ResponseError::status_code(err),
            ApiKeyError::Storage(_) | ApiKeyError::Anyhow(_) => {
                actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handlers::http::rbac::RBACError,
        utils::header_parsing::{HeaderBuildError, ParseHeaderError},
    };
    use actix_web::{ResponseError, http::StatusCode};
    use serde_json::json;

    #[test]
    fn sync_header_errors_preserve_status_without_revocation_wrapping() {
        let error = ApiKeyError::from(RBACError::HeaderBuild(HeaderBuildError::Internal(
            "configured username",
        )));
        assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error.to_string(),
            "Failed to build internal request headers"
        );

        let error = ApiKeyError::from(RBACError::HeaderBuild(HeaderBuildError::Input(
            ParseHeaderError::InvalidTenantId,
        )));
        assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);

        let network_failure = ApiKeyError::RevocationSyncFailed("network failure".into());
        assert_eq!(
            network_failure.status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn ttl_accepts_inclusive_boundaries_and_no_expiration() {
        for ttl in [json!(null), json!(1800), json!(7_776_000)] {
            let request: CreateApiKeyRequest = serde_json::from_value(json!({
                "keyName": "test", "ttlSeconds": ttl
            }))
            .unwrap();
            assert_eq!(request.ttl_seconds, ttl.as_i64());
        }
        let request: CreateApiKeyRequest =
            serde_json::from_value(json!({"keyName": "legacy"})).unwrap();
        assert_eq!(request.ttl_seconds, None);
    }

    #[test]
    fn ttl_rejects_out_of_range_and_non_integer_input() {
        for ttl in [
            json!(1799),
            json!(7_776_001),
            json!(-1),
            json!(0),
            json!(1800.5),
            json!("1800"),
            json!(true),
            json!([]),
            json!({}),
            json!(u64::MAX),
        ] {
            assert!(
                serde_json::from_value::<CreateApiKeyRequest>(json!({
                    "keyName": "test", "ttlSeconds": ttl
                }))
                .is_err(),
                "accepted {ttl}"
            );
        }
    }

    #[actix_web::test]
    async fn invalid_ttl_json_extraction_returns_bad_request() {
        use actix_web::{App, HttpResponse, test, web};
        let app = test::init_service(
            App::new().route(
                "/",
                web::post()
                    .to(|_: web::Json<CreateApiKeyRequest>| async { HttpResponse::Ok().finish() }),
            ),
        )
        .await;
        for ttl in [json!(1799), json!(7_776_001), json!(1800.5), json!("1800")] {
            let req = test::TestRequest::post()
                .uri("/")
                .set_json(json!({
                    "keyName": "test", "ttlSeconds": ttl
                }))
                .to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                actix_web::http::StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn create_and_patch_requests_reject_unknown_fields_and_validate_uuid_v4() {
        // Unknown fields must not be silently dropped.
        assert!(
            serde_json::from_value::<CreateApiKeyRequest>(json!({
                "keyName": "k1",
                "unexpectedField": true
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<PatchApiKeyRequest>(json!({
                "keyName": "k2",
                "extra": 123
            }))
            .is_err()
        );

        // Valid CreateApiKeyRequest with apiKeyType and apiKey
        let valid_v4 = "550e8400-e29b-41d4-a716-446655440000";
        let req: CreateApiKeyRequest = serde_json::from_value(json!({
            "keyName": "ingestor-key",
            "apiKey": valid_v4,
            "apiKeyType": "ingestor"
        }))
        .unwrap();
        assert_eq!(req.api_key.as_deref(), Some(valid_v4));
        assert_eq!(req.api_key_type, Some(ApiKeyType::Ingestor));

        // UUID v4 validation (case-insensitive hyphenated RFC4122 v4 only)
        assert!(validate_api_key(valid_v4).is_ok());
        assert!(validate_api_key(&valid_v4.to_uppercase()).is_ok());
        // Non-v4 (v1), non-RFC4122 variant, non-hyphenated, and garbage are rejected
        for bad in [
            "not-a-uuid",
            "550e8400e29b41d4a716446655440000", // missing hyphens
            "550e8400-e29b-11d4-a716-446655440000", // version 1
            "550e8400-e29b-41d4-0716-446655440000", // non-RFC4122 variant
        ] {
            assert!(
                matches!(validate_api_key(bad), Err(ApiKeyError::InvalidApiKey)),
                "expected InvalidApiKey for {bad}"
            );
        }
    }
}
