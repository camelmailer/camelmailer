//! Session access to the server API (`Authorization: Bearer` plus
//! `X-CamelMailer-Server`), the way the dashboard calls it: organization
//! roles apply, so a viewer reads messages but does not change them. A
//! server API key keeps full access. Viewers also do not see credential
//! secrets, so the key path is closed to them.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use camelmailer_api::{build_auth_router, build_router, build_server_router, ApiState};
use camelmailer_core::{
    auth, AdminStore, AuthStore, CredentialType, MemoryStore, MessageScope, NewCredential,
    NewOrganization, NewServer, NewUser, QueuedMessage, Role, ServerMode,
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const PASSWORD: &str = "correct-horse-battery";
const API_KEY: &str = "tok-alpha-000000000000";

fn password_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| auth::hash_password(PASSWORD).unwrap())
}

struct Harness {
    app: Router,
    store: Arc<MemoryStore>,
    server_id: camelmailer_core::Id,
    org: camelmailer_core::Organization,
}

async fn harness() -> Harness {
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::full(
        store.clone(),
        Some(store.clone()),
        Some(store.clone()),
        None,
        camelmailer_config::Config::default(),
    );
    let app = build_router(state.clone())
        .merge(build_auth_router(state.clone()))
        .merge(build_server_router(state));
    let org = store
        .create_organization(NewOrganization {
            name: "Acme".into(),
            permalink: "acme".into(),
        })
        .await
        .unwrap();
    let server = store
        .create_server(NewServer {
            organization_id: org.id,
            name: "Alpha".into(),
            permalink: "alpha".into(),
            mode: ServerMode::Live,
        })
        .await
        .unwrap();
    store
        .create_credential_record(NewCredential {
            server_id: server.id,
            credential_type: CredentialType::Api,
            name: "api".into(),
            key: Some(API_KEY.into()),
        })
        .await
        .unwrap();
    Harness {
        app,
        store,
        server_id: server.id,
        org,
    }
}

/// How a request authenticates against the server API.
enum Auth<'a> {
    Session(&'a str),
    Key,
    KeyAndSession(&'a str),
}

impl Harness {
    async fn user(&self, email: &str, role: Option<Role>, admin: bool) -> String {
        let user = self
            .store
            .create_user(NewUser {
                email_address: email.into(),
                first_name: "Test".into(),
                last_name: "User".into(),
                admin,
            })
            .await
            .unwrap();
        self.store
            .set_password_digest(user.id, password_digest())
            .await
            .unwrap();
        if let Some(role) = role {
            self.store
                .upsert_membership(self.org.id, user.id, role)
                .await
                .unwrap();
        }
        let (status, body) = self
            .send(
                "POST",
                "/api/v2/auth/login",
                None,
                Some(json!({ "email_address": email, "password": PASSWORD })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "login failed: {body}");
        body["data"]["session_token"].as_str().unwrap().to_string()
    }

    fn held(&self) -> i64 {
        let id = self
            .store
            .insert_message_record(QueuedMessage {
                server_id: self.server_id,
                rcpt_to: "rcpt@dest.example".into(),
                mail_from: "sender@alpha.example".into(),
                raw_message: b"Subject: hi\r\n\r\nbody".to_vec(),
                received_with_ssl: false,
                scope: MessageScope::Outgoing,
                bounce: false,
                domain_id: None,
                credential_id: None,
                route_id: None,
                tag: None,
                metadata: None,
                stream_id: None,
            })
            .id;
        self.store.set_message_status(id, "Held");
        id
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        self.finish(builder, body).await
    }

    async fn server_api(
        &self,
        method: &str,
        path: &str,
        auth: Auth<'_>,
        selector: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("/api/v2/server{path}"));
        match auth {
            Auth::Session(token) => {
                builder = builder
                    .header("authorization", format!("Bearer {token}"))
                    .header("X-CamelMailer-Server", selector);
            }
            Auth::Key => builder = builder.header("X-Server-API-Key", API_KEY),
            Auth::KeyAndSession(token) => {
                builder = builder
                    .header("X-Server-API-Key", API_KEY)
                    .header("authorization", format!("Bearer {token}"))
                    .header("X-CamelMailer-Server", selector);
            }
        }
        self.finish(builder, body).await
    }

    async fn finish(
        &self,
        mut builder: axum::http::request::Builder,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn status_of(&self, id: i64) -> String {
        let (code, body) = self
            .server_api("GET", &format!("/messages/{id}"), Auth::Key, "", None)
            .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        body["data"]["message"]["status"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

/// Every action that changes a message: (method, path, body).
fn changes(id: i64) -> Vec<(&'static str, String, Option<Value>)> {
    vec![
        ("POST", format!("/messages/{id}/retry"), Some(json!({}))),
        ("POST", format!("/messages/{id}/release"), Some(json!({}))),
        ("POST", format!("/messages/{id}/cancel"), Some(json!({}))),
        ("DELETE", format!("/messages/{id}"), None),
        (
            "POST",
            "/messages/bulk".into(),
            Some(json!({ "action": "release", "ids": [id] })),
        ),
        (
            "POST",
            "/messages/bulk".into(),
            Some(json!({ "action": "cancel", "filter": { "status": "Held" } })),
        ),
    ]
}

#[tokio::test]
async fn a_viewer_reads_messages_but_cannot_change_them() {
    let h = harness().await;
    let viewer = h.user("viewer@acme.test", Some(Role::Viewer), false).await;
    let held = h.held();

    let (code, body) = h
        .server_api(
            "GET",
            "/messages",
            Auth::Session(&viewer),
            "acme/alpha",
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["messages"][0]["id"], held);
    let (code, _) = h
        .server_api(
            "GET",
            &format!("/messages/{held}/deliveries"),
            Auth::Session(&viewer),
            "acme/alpha",
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK);

    for (method, path, body) in changes(held) {
        let (code, response) = h
            .server_api(method, &path, Auth::Session(&viewer), "acme/alpha", body)
            .await;
        assert_eq!(code, StatusCode::FORBIDDEN, "{method} {path}: {response}");
        assert_eq!(response["error"]["code"], "Forbidden");
    }
    // sending is a change too
    let (code, _) = h
        .server_api(
            "POST",
            "/messages",
            Auth::Session(&viewer),
            "acme/alpha",
            Some(json!({ "from": "a@alpha.example", "to": ["b@dest.example"] })),
        )
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    // a template preview changes nothing and is not refused for the role
    let (code, _) = h
        .server_api(
            "POST",
            "/templates/welcome/render",
            Auth::Session(&viewer),
            "acme/alpha",
            Some(json!({})),
        )
        .await;
    assert_ne!(code, StatusCode::FORBIDDEN);

    assert_eq!(h.status_of(held).await, "Held");
}

#[tokio::test]
async fn a_member_releases_cancels_and_deletes_held_mail() {
    let h = harness().await;
    let member = h.user("member@acme.test", Some(Role::Member), false).await;
    let session = Auth::Session;

    let released = h.held();
    let (code, body) = h
        .server_api(
            "POST",
            &format!("/messages/{released}/release"),
            session(&member),
            "acme/alpha",
            Some(json!({})),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(h.status_of(released).await, "Pending");

    let cancelled = h.held();
    let (code, body) = h
        .server_api(
            "POST",
            &format!("/messages/{cancelled}/cancel"),
            session(&member),
            "acme/alpha",
            Some(json!({})),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(h.status_of(cancelled).await, "HoldCancelled");

    let deleted = h.held();
    let (code, body) = h
        .server_api(
            "DELETE",
            &format!("/messages/{deleted}"),
            session(&member),
            "acme/alpha",
            None,
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    let bulk = h.held();
    let (code, body) = h
        .server_api(
            "POST",
            "/messages/bulk",
            session(&member),
            "acme/alpha",
            Some(json!({ "action": "cancel", "ids": [bulk] })),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["done"], 1);
}

#[tokio::test]
async fn admins_owners_and_global_admins_change_messages_too() {
    let h = harness().await;
    for (email, role, admin) in [
        ("admin@acme.test", Some(Role::Admin), false),
        ("owner@acme.test", Some(Role::Owner), false),
        ("root@example.test", None, true),
    ] {
        let token = h.user(email, role, admin).await;
        let held = h.held();
        let (code, body) = h
            .server_api(
                "POST",
                &format!("/messages/{held}/cancel"),
                Auth::Session(&token),
                "acme/alpha",
                Some(json!({})),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "{email}: {body}");
    }
}

#[tokio::test]
async fn a_server_api_key_keeps_full_access() {
    let h = harness().await;
    let viewer = h.user("viewer@acme.test", Some(Role::Viewer), false).await;
    let held = h.held();
    let (code, body) = h
        .server_api(
            "POST",
            &format!("/messages/{held}/cancel"),
            Auth::Key,
            "",
            Some(json!({})),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");

    // a key wins over a session sent with it
    let held = h.held();
    let (code, body) = h
        .server_api(
            "POST",
            &format!("/messages/{held}/release"),
            Auth::KeyAndSession(&viewer),
            "acme/alpha",
            Some(json!({})),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn session_access_is_limited_to_the_users_organizations() {
    let h = harness().await;
    let outsider = h.user("outsider@other.test", None, false).await;
    let viewer = h.user("viewer@acme.test", Some(Role::Viewer), false).await;

    // not a member: answered like an unknown server
    let (code, _) = h
        .server_api(
            "GET",
            "/messages",
            Auth::Session(&outsider),
            "acme/alpha",
            None,
        )
        .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    for selector in ["acme/missing", "missing/alpha", "acme"] {
        let (code, _) = h
            .server_api("GET", "/messages", Auth::Session(&viewer), selector, None)
            .await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{selector}");
    }

    // a selector without a valid session is refused
    let (code, _) = h
        .server_api(
            "GET",
            "/messages",
            Auth::Session("not-a-session"),
            "acme/alpha",
            None,
        )
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    let (code, body) = h
        .finish(
            Request::builder()
                .method("GET")
                .uri("/api/v2/server/messages")
                .header("X-CamelMailer-Server", "acme/alpha"),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "{body}");
    // a session without a selector is not enough either
    let (code, _) = h
        .finish(
            Request::builder()
                .method("GET")
                .uri("/api/v2/server/messages")
                .header("authorization", format!("Bearer {viewer}")),
            None,
        )
        .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn viewers_do_not_see_credential_secrets() {
    let h = harness().await;
    let viewer = h.user("viewer@acme.test", Some(Role::Viewer), false).await;
    let member = h.user("member@acme.test", Some(Role::Member), false).await;
    h.store
        .create_credential_record(NewCredential {
            server_id: h.server_id,
            credential_type: CredentialType::SmtpIp,
            name: "office".into(),
            key: Some("192.0.2.0/24".into()),
        })
        .await
        .unwrap();
    let path = "/api/v2/admin/organizations/acme/servers/alpha/credentials";

    let (code, body) = h.send("GET", path, Some(&viewer), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let credentials = body["data"]["credentials"].as_array().unwrap();
    let api = credentials.iter().find(|c| c["type"] == "API").unwrap();
    assert!(api["key"].is_null(), "{api}");
    // an address range is no secret
    let ip = credentials.iter().find(|c| c["type"] == "SMTP-IP").unwrap();
    assert_eq!(ip["key"], "192.0.2.0/24");
    let (code, body) = h
        .send("GET", &format!("{path}/{}", api["id"]), Some(&viewer), None)
        .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(body["data"]["credential"]["key"].is_null());

    let (code, body) = h.send("GET", path, Some(&member), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let api = body["data"]["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "API")
        .unwrap()
        .clone();
    assert_eq!(api["key"], API_KEY);
}
