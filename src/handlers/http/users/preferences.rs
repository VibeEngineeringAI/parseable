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
 */

use actix_web::{
    HttpRequest, HttpResponse, Responder,
    http::{StatusCode, header::ContentType},
    web::{Json, Path},
};

use crate::{
    metastore::MetastoreError,
    rbac::Users,
    users::preferences::{USER_PREFERENCES, UserPreferences},
    utils::{get_hash, get_tenant_id_from_request, header_parsing::ParseHeaderError},
};

pub async fn get(
    req: HttpRequest,
    user_id: Path<String>,
) -> Result<impl Responder, UserPreferencesError> {
    let tenant_id = get_tenant_id_from_request(&req)?;
    let user_id = user_id.into_inner();
    if !Users.contains(&user_id, &tenant_id) {
        return Err(UserPreferencesError::UserDoesNotExist);
    }
    let user_id = get_hash(&user_id);

    let preferences = USER_PREFERENCES.get(&user_id, &tenant_id).await;

    Ok(Json(preferences))
}

pub async fn put(
    req: HttpRequest,
    user_id: Path<String>,
    Json(mut preferences): Json<UserPreferences>,
) -> Result<impl Responder, UserPreferencesError> {
    let tenant_id = get_tenant_id_from_request(&req)?;
    let user_id = user_id.into_inner();
    if !Users.contains(&user_id, &tenant_id) {
        return Err(UserPreferencesError::UserDoesNotExist);
    }
    preferences.set_metadata(get_hash(&user_id), tenant_id.clone());
    USER_PREFERENCES.put(&preferences, &tenant_id).await?;

    Ok(Json(preferences))
}

#[derive(Debug, thiserror::Error)]
pub enum UserPreferencesError {
    #[error("User does not exist")]
    UserDoesNotExist,
    #[error("Header Error: {0}")]
    Header(#[from] ParseHeaderError),
    #[error(transparent)]
    Metastore(#[from] MetastoreError),
}

impl actix_web::ResponseError for UserPreferencesError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::UserDoesNotExist => StatusCode::NOT_FOUND,
            Self::Header(_) => StatusCode::BAD_REQUEST,
            Self::Metastore(error) => error.status_code(),
        }
    }

    fn error_response(&self) -> HttpResponse {
        match self {
            Self::Metastore(error) => HttpResponse::build(self.status_code())
                .insert_header(ContentType::json())
                .json(error.to_detail()),
            _ => HttpResponse::build(self.status_code())
                .insert_header(ContentType::plaintext())
                .body(self.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use actix_web::http::StatusCode;
    use actix_web::test::{
        TestRequest, call_service, init_service, read_body_json, try_call_service,
    };
    use actix_web::{App, web};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicU64, Ordering};
    use ulid::Ulid;

    use crate::handlers::http::modal::server::Server;
    use crate::parseable::DEFAULT_TENANT;
    use crate::rbac::{
        Users,
        map::{SessionKey, mut_roles},
        role::model::{DefaultPrivilege, Role},
        user::User,
    };
    use crate::users::preferences::{USER_PREFERENCES, UserPreferencesStore};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_user(prefix: &str) -> String {
        format!(
            "{prefix}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn register_user_and_session(username: &str, role_name: &str) -> String {
        let (mut user, _) = User::new_basic(username.to_owned(), None, false);
        user.roles.insert(role_name.to_owned());
        Users.put_user(user.clone());
        let session_id = Ulid::new();
        Users.new_session(
            &user,
            SessionKey::SessionId(session_id),
            chrono::TimeDelta::hours(1),
        );
        format!("session={session_id}")
    }

    #[tokio::test]
    async fn user_preferences_crud_rbac_and_reload_persistence() {
        use crate::rbac::map::{self, ROLES, SESSIONS, USER_GROUPS, USERS, UserGroups};
        use parking_lot::RwLock;
        use std::collections::HashMap;

        crate::parseable::install_default_test_parseable();
        let _serial = crate::rbac::map::TEST_SERIAL.lock().await;
        USERS.get_or_init(|| RwLock::new(map::Users::default()));
        SESSIONS.get_or_init(|| RwLock::new(map::Sessions::default()));
        USER_GROUPS.get_or_init(|| RwLock::new(UserGroups::default()));
        ROLES.get_or_init(|| RwLock::new(HashMap::new()));
        let reader_role = unique_user("pref_reader_role");
        let admin_role = unique_user("pref_admin_role");
        {
            let mut roles = mut_roles();
            let tenant_roles = roles.entry(DEFAULT_TENANT.to_owned()).or_default();
            tenant_roles.insert(
                reader_role.clone(),
                Role::create_user_role(vec![DefaultPrivilege::Reader { resource: None }]),
            );
            tenant_roles.insert(
                admin_role.clone(),
                Role::create_user_role(vec![DefaultPrivilege::Admin]),
            );
        }

        let app =
            init_service(App::new().service(
                web::scope("/api/v1/user").service(Server::get_user_preferences_resource()),
            ))
            .await;

        let alice = unique_user("pref_alice");
        let bob = unique_user("pref_bob");
        let admin = unique_user("pref_admin");

        // Regular users have SelfUser via Reader role; admin has Admin role.
        let alice_cookie = register_user_and_session(&alice, &reader_role);
        let bob_cookie = register_user_and_session(&bob, &reader_role);
        let admin_cookie = register_user_and_session(&admin, &admin_role);

        // 1. Unauthenticated request is rejected (401)
        let unauth_status = match try_call_service(
            &app,
            TestRequest::get()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .to_request(),
        )
        .await
        {
            Ok(resp) => resp.status(),
            Err(err) => err.as_response_error().status_code(),
        };
        assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

        // 2. Non-existent user returns 404 even for admin
        let resp = call_service(
            &app,
            TestRequest::get()
                .uri("/api/v1/user/no_such_user_xyz/preferences")
                .insert_header(("Cookie", admin_cookie.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // 3. Alice can read her own empty preferences -> 200 `{}`
        let resp = call_service(
            &app,
            TestRequest::get()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", alice_cookie.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = read_body_json(resp).await;
        assert_eq!(body, json!({}));

        // 4. Alice can PUT her own preferences -> 200 and persisted
        let payload = json!({"timezone": "Asia/Kolkata", "theme": "dark"});
        let resp = call_service(
            &app,
            TestRequest::put()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", alice_cookie.as_str()))
                .set_json(&payload)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let saved: Value = read_body_json(resp).await;
        assert_eq!(saved, payload);

        // 5. Alice reads back her saved preferences
        let resp = call_service(
            &app,
            TestRequest::get()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", alice_cookie.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_body_json::<Value, _>(resp).await, payload);

        // 6. Bob CANNOT read or overwrite Alice's preferences (401/403)
        let bob_get_status = match try_call_service(
            &app,
            TestRequest::get()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", bob_cookie.as_str()))
                .to_request(),
        )
        .await
        {
            Ok(resp) => resp.status(),
            Err(err) => err.as_response_error().status_code(),
        };
        assert!(
            matches!(
                bob_get_status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "expected unauthorized/forbidden, got {bob_get_status}"
        );
        let bob_put_status = match try_call_service(
            &app,
            TestRequest::put()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", bob_cookie.as_str()))
                .set_json(json!({"timezone": "UTC"}))
                .to_request(),
        )
        .await
        {
            Ok(resp) => resp.status(),
            Err(err) => err.as_response_error().status_code(),
        };
        assert!(
            matches!(
                bob_put_status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "expected unauthorized/forbidden, got {bob_put_status}"
        );

        // 7. Admin CAN read and update Alice's preferences
        let admin_update = json!({"timezone": "America/Chicago", "density": "compact"});
        let resp = call_service(
            &app,
            TestRequest::put()
                .uri(&format!("/api/v1/user/{alice}/preferences"))
                .insert_header(("Cookie", admin_cookie.as_str()))
                .set_json(&admin_update)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_body_json::<Value, _>(resp).await, admin_update);

        // 8. Fresh UserPreferencesStore reloads persisted preferences from metastore
        let fresh_store = UserPreferencesStore::default();
        fresh_store.load().await.unwrap();
        let reloaded = fresh_store
            .get(&crate::utils::get_hash(&alice), &None)
            .await;
        assert_eq!(serde_json::to_value(reloaded).unwrap(), admin_update);

        // Also check global store reflects the update
        let cached = USER_PREFERENCES
            .get(&crate::utils::get_hash(&alice), &None)
            .await;
        assert_eq!(serde_json::to_value(cached).unwrap(), admin_update);
    }
}
