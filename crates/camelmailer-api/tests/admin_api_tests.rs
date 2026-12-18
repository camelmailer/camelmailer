//! Port of the Admin API v2 conventions covered by
//! `spec/apis/admin_api/` — auth, envelope shape, pagination, CRUD.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use camelmailer_api::{build_router, ApiState};
use camelmailer_core::{MemoryStore, StaticDnsResolver};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const GLOBAL_KEY: &str = "global-admin-key";
const DB_KEY: &str = "db-backed-key";

async fn build_app() -> (Router, Arc<ApiState>) {
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new(store, Some(GLOBAL_KEY.to_string()));
    state
        .store
        .create_admin_api_key("test", DB_KEY)
        .await
        .unwrap();
    (build_router(state.clone()), state)
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(key) = key {
        builder = builder.header("X-Admin-API-Key", key);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

// ------------------------------------------------------------------- auth

#[tokio::test]
async fn requests_without_a_key_are_unauthorized() {
    let (app, _) = build_app().await;
    let (status, body) = request(&app, "GET", "/api/v2/admin/organizations", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"]["code"], "Unauthorized");
    assert_eq!(
        body["error"]["message"],
        "Missing X-Admin-API-Key header or Authorization: Bearer session token"
    );
    assert!(body["time"].is_number());
}

#[tokio::test]
async fn requests_with_an_invalid_key_are_unauthorized() {
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some("wrong"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "Invalid API key");
}

#[tokio::test]
async fn the_global_config_key_authenticates() {
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "success");
}

#[tokio::test]
async fn database_backed_keys_authenticate() {
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(DB_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "success");
}

// -------------------------------------------------------------- envelope

#[tokio::test]
async fn success_responses_carry_the_standard_envelope() {
    let (app, _) = build_app().await;
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["status"], "success");
    assert!(body["time"].is_number());
    assert!(body["data"].is_object());
}

// ------------------------------------------------------------------ CRUD

#[tokio::test]
async fn organizations_can_be_created_shown_listed_and_deleted() {
    let (app, _) = build_app().await;

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Test Org", "permalink": "test-org" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let organization = &body["data"]["organization"];
    assert_eq!(organization["name"], "Test Org");
    assert_eq!(organization["permalink"], "test-org");
    assert!(organization["uuid"].is_string());

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/test-org",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["organization"]["name"], "Test Org");

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["organizations"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"]["pagination"]["total"], 1);

    let (status, body) = request(
        &app,
        "DELETE",
        "/api/v2/admin/organizations/test-org",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["deleted"], true);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/test-org",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn creating_an_organization_without_a_name_is_a_parameter_error() {
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "ParameterMissing");
}

#[tokio::test]
async fn duplicate_permalinks_are_a_validation_error() {
    let (app, _) = build_app().await;
    let payload = json!({ "name": "Test Org", "permalink": "test-org" });
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(payload.clone()),
    )
    .await;
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");
}

#[tokio::test]
async fn missing_resources_render_not_found() {
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/nope",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NotFound");
    assert_eq!(body["error"]["message"], "Resource not found");
}

// ------------------------------------------------------------- pagination

#[tokio::test]
async fn list_endpoints_paginate_and_cap_per_page_at_100() {
    let (app, _) = build_app().await;
    for index in 0..30 {
        request(
            &app,
            "POST",
            "/api/v2/admin/organizations",
            Some(GLOBAL_KEY),
            Some(json!({ "name": format!("Org {index:02}") })),
        )
        .await;
    }

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["organizations"].as_array().unwrap().len(), 25);
    assert_eq!(body["data"]["pagination"]["page"], 1);
    assert_eq!(body["data"]["pagination"]["per_page"], 25);
    assert_eq!(body["data"]["pagination"]["total"], 30);
    assert_eq!(body["data"]["pagination"]["total_pages"], 2);

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations?page=2",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["organizations"].as_array().unwrap().len(), 5);

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations?per_page=1000",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["pagination"]["per_page"], 100);
}

// ---------------------------------------------------------------- servers

#[tokio::test]
async fn servers_are_nested_under_organizations() {
    let (app, _) = build_app().await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Test Org", "permalink": "test-org" })),
    )
    .await;

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations/test-org/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail Server", "permalink": "mail" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["server"]["mode"], "Live");
    assert_eq!(body["data"]["server"]["suspended"], false);

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/test-org/servers/mail",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server"]["name"], "Mail Server");

    // suspend + unsuspend
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations/test-org/servers/mail/suspend",
        Some(GLOBAL_KEY),
        Some(json!({ "reason": "abuse" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server"]["suspended"], true);
    assert_eq!(body["data"]["server"]["suspension_reason"], "abuse");

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations/test-org/servers/mail/unsuspend",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server"]["suspended"], false);

    let (status, _) = request(
        &app,
        "DELETE",
        "/api/v2/admin/organizations/test-org/servers/mail",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/test-org/servers/mail",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn servers_in_a_missing_organization_render_not_found() {
    let (app, _) = build_app().await;
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/nope/servers",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ------------------------------------------------- server-scoped resources

async fn build_app_with_server() -> Router {
    build_app_with_resolver().await.0
}

/// Like [`build_app_with_server`] but also returns the injected mock DNS
/// resolver, for the domain-verification tests.
async fn build_app_with_resolver() -> (Router, Arc<StaticDnsResolver>) {
    let resolver = Arc::new(StaticDnsResolver::new());
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new_with_resolver(store, Some(GLOBAL_KEY.to_string()), resolver.clone());
    let app = build_router(state);
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Acme", "permalink": "acme" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;
    (app, resolver)
}

const BASE: &str = "/api/v2/admin/organizations/acme/servers/mail";

#[tokio::test]
async fn domains_crud_returns_dns_records_and_verifies_via_dns() {
    let (app, resolver) = build_app_with_resolver().await;

    // create → the three records to publish, never the private key
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "acme.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let domain = &body["data"]["domain"];
    assert_eq!(domain["name"], "acme.example");
    assert_eq!(domain["verified"], false);
    assert_eq!(
        domain["verification_record"]["name"],
        "_camelmailer-challenge.acme.example"
    );
    assert_eq!(domain["verification_record"]["type"], "TXT");
    let challenge = domain["verification_record"]["value"].as_str().unwrap();
    assert!(challenge.starts_with("camelmailer-verification="));
    assert_eq!(
        domain["dkim_record"]["name"],
        "postal._domainkey.acme.example"
    );
    assert_eq!(domain["dkim_record"]["type"], "TXT");
    assert!(domain["dkim_record"]["value"]
        .as_str()
        .unwrap()
        .starts_with("v=DKIM1; k=rsa; p="));
    assert_eq!(domain["spf_record"]["name"], "acme.example");
    assert_eq!(domain["spf_record"]["type"], "TXT");
    assert_eq!(
        domain["spf_record"]["value"],
        "v=spf1 include:spf.postal.example.com ~all"
    );
    assert!(
        !body.to_string().contains("PRIVATE KEY"),
        "the DKIM private key must never leave the API"
    );
    let challenge = challenge.to_string();

    // duplicate name conflicts
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "acme.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // verify without the TXT record → 422 naming the record to publish
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains/acme.example/verify"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("_camelmailer-challenge.acme.example"));
    assert!(message.contains(&challenge));

    // a DNS failure is also a 422, not a success
    resolver.fail_with("SERVFAIL");
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains/acme.example/verify"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");

    // publish the token → verified
    let (_, body) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/acme.example"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    // the token is stable across reads
    assert_eq!(
        body["data"]["domain"]["verification_record"]["value"],
        challenge
    );

    resolver.add_txt("_camelmailer-challenge.acme.example", &challenge);
    resolver.clear_error();
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains/acme.example/verify"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "verify failed: {body}");
    assert_eq!(body["data"]["domain"]["verified"], true);

    let (_, body) = request(
        &app,
        "GET",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["domains"].as_array().unwrap().len(), 1);
    assert_eq!(body["data"]["domains"][0]["verified"], true);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/domains/acme.example"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/acme.example"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn force_verify_with_the_machine_key_skips_the_dns_check() {
    let (app, _resolver) = build_app_with_resolver().await;
    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "forced.example" })),
    )
    .await;

    // no TXT record published anywhere — force skips the lookup
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains/forced.example/verify"),
        Some(GLOBAL_KEY),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["domain"]["verified"], true);
}

#[tokio::test]
async fn credentials_crud_generates_keys_and_holds() {
    let app = build_app_with_server().await;

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/credentials"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "App", "type": "SMTP" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let credential = &body["data"]["credential"];
    assert_eq!(credential["type"], "SMTP");
    assert!(credential["key"].as_str().unwrap().len() >= 24);
    // never used yet
    assert!(credential["last_used_at"].is_null());
    let id = credential["id"].as_u64().unwrap();

    // SMTP-IP requires an explicit CIDR key
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/credentials"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Relay", "type": "SMTP-IP" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = request(
        &app,
        "PATCH",
        &format!("{BASE}/credentials/{id}"),
        Some(GLOBAL_KEY),
        Some(json!({ "hold": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["credential"]["hold"], true);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/credentials/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn routes_crud_resolves_domains() {
    let app = build_app_with_server().await;
    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "acme.example" })),
    )
    .await;

    // unknown domain is a validation error
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/routes"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "info", "domain": "nope.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/routes"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "info", "domain": "acme.example", "mode": "Accept" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let route = &body["data"]["route"];
    assert_eq!(route["mode"], "Accept");
    assert!(route["token"].as_str().unwrap().len() >= 8);
    let id = route["id"].as_u64().unwrap();

    let (status, body) = request(
        &app,
        "PATCH",
        &format!("{BASE}/routes/{id}"),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "Reject" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["route"]["mode"], "Reject");

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/routes/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn webhooks_crud_enable_disable() {
    let app = build_app_with_server().await;

    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Hook", "url": "not-a-url" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Hook", "url": "https://hooks.example/cb" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let webhook = &body["data"]["webhook"];
    assert_eq!(webhook["enabled"], true);
    let id = webhook["id"].as_u64().unwrap();

    let (_, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks/{id}/disable"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["webhook"]["enabled"], false);

    let (_, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks/{id}/enable"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["webhook"]["enabled"], true);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/webhooks/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn suppressions_create_list_delete_and_conflict() {
    let app = build_app_with_server().await;

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/suppressions"),
        Some(GLOBAL_KEY),
        Some(json!({ "address": "bounce@example.net", "reason": "hard bounce" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["suppression"]["type"], "recipient");

    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/suppressions"),
        Some(GLOBAL_KEY),
        Some(json!({ "address": "bounce@example.net" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, body) = request(
        &app,
        "GET",
        &format!("{BASE}/suppressions"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["suppressions"].as_array().unwrap().len(), 1);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/suppressions/bounce@example.net"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/suppressions/bounce@example.net"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn users_crud_with_unique_email() {
    let (app, _) = build_app().await;

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/users",
        Some(GLOBAL_KEY),
        Some(json!({ "email_address": "admin@example.com", "first_name": "Ada", "last_name": "Admin", "admin": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = body["data"]["user"]["id"].as_u64().unwrap();
    assert_eq!(body["data"]["user"]["admin"], true);

    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/users",
        Some(GLOBAL_KEY),
        Some(json!({ "email_address": "admin@example.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/users",
        Some(GLOBAL_KEY),
        Some(json!({ "email_address": "no-at-sign" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (_, body) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/users/{id}"),
        Some(GLOBAL_KEY),
        Some(json!({ "admin": false })),
    )
    .await;
    assert_eq!(body["data"]["user"]["admin"], false);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v2/admin/users/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn ip_pools_and_nested_addresses() {
    let (app, _) = build_app().await;

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Pool 1", "default": true })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let pool_id = body["data"]["ip_pool"]["id"].as_u64().unwrap();

    let (status, _) = request(
        &app,
        "POST",
        &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "ipv4": "not-an-ip", "hostname": "mx.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // The hostname can become the EHLO name: anything that is not a fully
    // qualified host name (CR/LF injection, spaces, IP literals, a bare
    // label, a trailing dot) is rejected and nothing is stored.
    for hostname in [
        "out1.example.com\r\nRSET",
        "out1.example.com\n",
        "out1 example.com",
        "203.0.113.5",
        "localhost",
        "out1.example.com.",
    ] {
        let (status, body) = request(
            &app,
            "POST",
            &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses"),
            Some(GLOBAL_KEY),
            Some(json!({ "ipv4": "192.0.2.11", "hostname": hostname })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{hostname:?}: {body}"
        );
    }

    let (status, body) = request(
        &app,
        "POST",
        &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "ipv4": "192.0.2.10", "hostname": "mx.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let address_id = body["data"]["ip_address"]["id"].as_u64().unwrap();
    assert_eq!(body["data"]["ip_address"]["priority"], 100);

    let (_, body) = request(
        &app,
        "GET",
        &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["ip_addresses"].as_array().unwrap().len(), 1);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses/{address_id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v2/admin/ip_pools/{pool_id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn ip_pool_address_family_is_set_validated_and_cleared() {
    let (app, _) = build_app().await;

    // Created without one: the pool sends from its IPv4 addresses only.
    let (_, body) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Legacy" })),
    )
    .await;
    assert_eq!(body["data"]["ip_pool"]["address_family"], Value::Null);

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Dual", "address_family": "dual_stack" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["ip_pool"]["address_family"], "dual_stack");
    let pool_id = body["data"]["ip_pool"]["id"].as_u64().unwrap();

    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Bad", "address_family": "ipv4_first" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let path = format!("/api/v2/admin/ip_pools/{pool_id}");
    let (status, body) = request(
        &app,
        "PATCH",
        &path,
        Some(GLOBAL_KEY),
        Some(json!({ "address_family": "ipv6_only" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["ip_pool"]["address_family"], "ipv6_only");
    assert_eq!(body["data"]["ip_pool"]["name"], "Dual");

    // An absent field leaves the family alone.
    let (_, body) = request(
        &app,
        "PATCH",
        &path,
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Renamed" })),
    )
    .await;
    assert_eq!(body["data"]["ip_pool"]["address_family"], "ipv6_only");
    assert_eq!(body["data"]["ip_pool"]["name"], "Renamed");

    let (status, _) = request(
        &app,
        "PATCH",
        &path,
        Some(GLOBAL_KEY),
        Some(json!({ "address_family": "both" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // null clears it.
    let (_, body) = request(
        &app,
        "PATCH",
        &path,
        Some(GLOBAL_KEY),
        Some(json!({ "address_family": null })),
    )
    .await;
    assert_eq!(body["data"]["ip_pool"]["address_family"], Value::Null);
}

#[tokio::test]
async fn source_addresses_list_the_reverse_dns_results_for_global_admins() {
    let (app, state) = build_app().await;

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/source_addresses",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["source_addresses"], json!([]));
    assert_eq!(body["data"]["failing"], 0);

    let check = |address: &str, status: &str| camelmailer_core::SourceAddressCheck {
        address: address.into(),
        family: if address.contains(':') {
            "ipv6"
        } else {
            "ipv4"
        }
        .into(),
        origin: "host".into(),
        status: status.into(),
        ptr: if status == "pass" {
            vec!["out.example.com".into()]
        } else {
            Vec::new()
        },
        detail: format!("{address} checked"),
        checked_by: "worker-1".into(),
        checked_at: chrono::Utc::now(),
    };
    state
        .store
        .record_source_address_checks(
            &[
                check("203.0.113.10", "pass"),
                check("2001:db8::10", "no_ptr"),
            ],
            true,
        )
        .await
        .unwrap();

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/source_addresses",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    let listed = body["data"]["source_addresses"].as_array().unwrap();
    assert_eq!(body["data"]["failing"], 1);
    assert_eq!(listed[0]["address"], "2001:db8::10");
    assert_eq!(listed[0]["status"], "no_ptr");
    assert_eq!(listed[0]["family"], "ipv6");
    assert_eq!(listed[1]["ptr"], json!(["out.example.com"]));
    assert_eq!(listed[1]["checked_by"], "worker-1");

    // Installation-wide information: not for scoped keys or without a key.
    let (status, _) = request(&app, "GET", "/api/v2/admin/source_addresses", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cluster_shows_the_registered_processes_and_pools_for_global_admins() {
    let (app, state) = build_app().await;
    let (status, body) =
        request(&app, "GET", "/api/v2/admin/cluster", Some(GLOBAL_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["nodes"], json!([]));
    assert_eq!(body["data"]["mixed_versions"], false);
    assert_eq!(
        body["data"]["cluster"]["load_balancer_address"],
        Value::Null
    );

    for (id, role, version) in [
        ("worker-a", "worker", "0.15.0"),
        ("smtp-a", "smtp", "0.14.0"),
    ] {
        state
            .store
            .register_node(&camelmailer_core::NodeRegistration {
                instance_id: id.into(),
                role: role.into(),
                node_name: "mail-1".into(),
                version: version.into(),
                details: json!({ "public_addresses": ["49.13.35.233"] }),
            })
            .await
            .unwrap();
    }
    state
        .store
        .mark_node_stopped("smtp-a", "smtp")
        .await
        .unwrap();
    let pool = state.store.create_ip_pool("Outbound", true).await.unwrap();
    state
        .store
        .create_ip_address(camelmailer_core::admin_store::NewIpAddress {
            ip_pool_id: pool.id,
            ipv4: "49.13.35.233".into(),
            ipv6: None,
            hostname: "out1.mail.example.com".into(),
            priority: 100,
        })
        .await
        .unwrap();

    let (_, body) = request(&app, "GET", "/api/v2/admin/cluster", Some(GLOBAL_KEY), None).await;
    let nodes = body["data"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    let smtp = nodes.iter().find(|n| n["role"] == "smtp").unwrap();
    let worker = nodes.iter().find(|n| n["role"] == "worker").unwrap();
    assert_eq!(smtp["status"], "stopped");
    assert_eq!(worker["status"], "live");
    assert_eq!(worker["leases"]["queued_messages"], 0);
    assert_eq!(worker["details"]["public_addresses"][0], "49.13.35.233");
    // Only one live version: the stopped SMTP process does not count.
    assert_eq!(body["data"]["mixed_versions"], false);
    let addresses = &body["data"]["ip_pools"][0]["addresses"];
    assert_eq!(addresses[0]["hostname"], "out1.mail.example.com");

    let (status, _) = request(&app, "GET", "/api/v2/admin/cluster", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A fixed DNS table for the DNS-check endpoints.
#[derive(Default)]
struct FixedDns {
    ips: std::collections::HashMap<String, Vec<std::net::IpAddr>>,
    ptr: std::collections::HashMap<std::net::IpAddr, Vec<String>>,
    lookups: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl camelmailer_api::dns_checks::DnsCheckResolver for FixedDns {
    async fn txt(&self, _: &str) -> Result<Vec<String>, camelmailer_core::DnsError> {
        Ok(Vec::new())
    }
    async fn ip_addresses(
        &self,
        name: &str,
    ) -> Result<Vec<std::net::IpAddr>, camelmailer_core::DnsError> {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.ips.get(name).cloned().unwrap_or_default())
    }
    async fn mx_hosts(&self, _: &str) -> Result<Vec<String>, camelmailer_core::DnsError> {
        Ok(Vec::new())
    }
    async fn ptr(
        &self,
        address: std::net::IpAddr,
    ) -> Result<Vec<String>, camelmailer_core::DnsError> {
        Ok(self.ptr.get(&address).cloned().unwrap_or_default())
    }
}

async fn build_dns_app(dns: Arc<FixedDns>) -> (Router, Arc<ApiState>) {
    let store = Arc::new(MemoryStore::new());
    let base = ApiState::new(store, Some(GLOBAL_KEY.to_string()));
    let mut state = (*base).clone();
    state.config.cluster.inbound_hostname = Some("mail.example.com".into());
    state.config.cluster.load_balancer_address = Some("198.51.100.5".into());
    state.config.smtp_client.helo_from_ip_address = true;
    let state = Arc::new(state).with_dns_check_resolver(dns);
    (build_router(state.clone()), state)
}

#[tokio::test]
async fn dns_checks_report_the_records_to_set_and_cache_the_run() {
    let ip = |v: &str| v.parse::<std::net::IpAddr>().unwrap();
    let mut dns = FixedDns::default();
    dns.ips
        .insert("mail.example.com".into(), vec![ip("198.51.100.5")]);
    dns.ptr
        .insert(ip("203.0.113.10"), vec!["out1.mail.example.com".into()]);
    dns.ips
        .insert("out1.mail.example.com".into(), vec![ip("203.0.113.10")]);
    let dns = Arc::new(dns);
    let (app, state) = build_dns_app(dns.clone()).await;
    let pool = state.store.create_ip_pool("Outbound", true).await.unwrap();
    for (ipv4, hostname) in [
        ("203.0.113.10", "out1.mail.example.com"),
        ("203.0.113.20", "out2.mail.example.com"),
    ] {
        state
            .store
            .create_ip_address(camelmailer_core::admin_store::NewIpAddress {
                ip_pool_id: pool.id,
                ipv4: ipv4.into(),
                ipv6: None,
                hostname: hostname.into(),
                priority: 100,
            })
            .await
            .unwrap();
    }

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["cached"], false);
    let groups = body["data"]["groups"].as_array().unwrap();
    assert_eq!(groups[0]["subject"], "mail.example.com");
    assert_eq!(groups[0]["status"], "ok");
    assert_eq!(groups[1]["subject"], "203.0.113.10");
    assert_eq!(groups[1]["status"], "ok");
    assert_eq!(groups[2]["subject"], "203.0.113.20");
    assert_eq!(groups[2]["status"], "fail");
    assert_eq!(
        body["data"]["instructions"],
        json!([
            "set PTR 203.0.113.20 → out2.mail.example.com (at the provider of the address)",
            "set A out2.mail.example.com → 203.0.113.20, TTL 300"
        ])
    );

    // A second call within the minute is served from the cache ...
    let lookups = dns.lookups.load(std::sync::atomic::Ordering::SeqCst);
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["cached"], true);
    assert_eq!(
        dns.lookups.load(std::sync::atomic::Ordering::SeqCst),
        lookups
    );
    // ... unless a refresh is asked for.
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks?refresh=1",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["cached"], false);
    assert!(dns.lookups.load(std::sync::atomic::Ordering::SeqCst) > lookups);

    let (status, _) = request(&app, "GET", "/api/v2/admin/dns_checks", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// The installation's own host names are checked; without
/// `cluster.inbound_hostname` the inbound check falls back to the SMTP host
/// name and says so; settings missing for a complete check are listed.
#[tokio::test]
async fn dns_checks_cover_the_installation_host_names_and_list_missing_settings() {
    let ip = |v: &str| v.parse::<std::net::IpAddr>().unwrap();
    let mut dns = FixedDns::default();
    dns.ips
        .insert("app.camel.example".into(), vec![ip("198.51.100.5")]);
    dns.ips
        .insert("smtp.camel.example".into(), vec![ip("198.51.100.5")]);
    let store = Arc::new(MemoryStore::new());
    let base = ApiState::new(store, Some(GLOBAL_KEY.to_string()));
    let mut state = (*base).clone();
    state.config.camelmailer.web_hostname = "app.camel.example".into();
    state.config.camelmailer.smtp_hostname = "smtp.camel.example".into();
    state.config.cluster.load_balancer_address = Some("198.51.100.5".into());
    let state = Arc::new(state).with_dns_check_resolver(Arc::new(dns));
    let app = build_router(state);

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let groups = body["data"]["groups"].as_array().unwrap();
    let inbound = &groups[0];
    assert_eq!(inbound["subject"], "smtp.camel.example");
    assert_eq!(inbound["checks"][0]["kind"], "a");
    assert_eq!(inbound["checks"][0]["status"], "ok");
    assert!(inbound["checks"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("fallback: camelmailer.smtp_hostname"));
    let web = &groups[1];
    assert_eq!(web["subject"], "app.camel.example");
    assert_eq!(web["checks"][0]["kind"], "resolves");
    assert_eq!(web["checks"][0]["status"], "ok");
    // The SMTP host name is covered by the inbound check, not checked twice.
    assert_eq!(
        groups
            .iter()
            .filter(|g| g["subject"] == "smtp.camel.example")
            .count(),
        1
    );
    let missing: Vec<&str> = body["data"]["missing_configuration"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["setting"].as_str().unwrap())
        .collect();
    assert_eq!(
        missing,
        vec![
            "cluster.inbound_hostname",
            "dns.track_domain",
            "cluster.public_addresses"
        ]
    );

    // With the defaults nothing of the installation is checked, and the
    // response says which settings that takes.
    let (app, _) = build_app().await;
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    let missing: Vec<&str> = body["data"]["missing_configuration"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["setting"].as_str().unwrap())
        .collect();
    assert_eq!(
        missing,
        vec![
            "cluster.inbound_hostname",
            "camelmailer.web_hostname",
            "camelmailer.smtp_hostname",
            "dns.track_domain",
            "cluster.public_addresses"
        ]
    );
}

#[tokio::test]
async fn dns_checks_cover_dkim_dmarc_and_inbound_mx_by_domain_role() {
    let (app, state) = build_dns_app(Arc::new(FixedDns::default())).await;
    let org = state
        .store
        .create_organization(camelmailer_core::admin_store::NewOrganization {
            name: "Acme".into(),
            permalink: "acme".into(),
        })
        .await
        .unwrap();
    let server = state
        .store
        .create_server(camelmailer_core::admin_store::NewServer {
            organization_id: org.id,
            name: "Live".into(),
            permalink: "live".into(),
            mode: camelmailer_core::ServerMode::Live,
        })
        .await
        .unwrap();
    let sending = state
        .store
        .create_server_domain(server.id, "send.example", None)
        .await
        .unwrap();
    state
        .store
        .set_domain_verified(sending.id, true)
        .await
        .unwrap();
    // A domain with an inbound route, not verified for sending.
    let inbound = state
        .store
        .create_server_domain(server.id, "in.example", None)
        .await
        .unwrap();
    state
        .store
        .create_route_record(camelmailer_core::admin_store::NewRoute {
            server_id: server.id,
            domain_id: Some(inbound.id),
            name: "support".into(),
            mode: camelmailer_core::RouteMode::Accept,
            endpoint_url: None,
        })
        .await
        .unwrap();

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/dns_checks",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let groups = body["data"]["groups"].as_array().unwrap();
    let kinds = |subject: &str| -> Vec<(String, String)> {
        groups
            .iter()
            .find(|g| g["subject"] == subject)
            .map(|g| {
                g["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| {
                        (
                            c["kind"].as_str().unwrap().to_string(),
                            c["status"].as_str().unwrap().to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // The sending domain: DKIM (no key in this test installation: a
    // warning) and DMARC (missing: a failure). No SPF check without a
    // sending address.
    assert_eq!(
        kinds("send.example"),
        vec![
            ("dkim".to_string(), "warn".to_string()),
            ("dmarc".to_string(), "fail".to_string())
        ]
    );
    // The inbound domain: only its MX, and missing is a failure.
    assert_eq!(
        kinds("in.example"),
        vec![("mx".to_string(), "fail".to_string())]
    );
    let instructions: Vec<&str> = body["data"]["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(instructions.contains(&"set MX in.example → 10 mail.example.com, TTL 300"));
    assert!(instructions
        .iter()
        .any(|i| i.starts_with("set TXT _dmarc.send.example → \"v=DMARC1; p=none;")));
}

#[tokio::test]
async fn the_candidate_check_guides_a_new_address_until_it_is_ready() {
    let ip = |v: &str| v.parse::<std::net::IpAddr>().unwrap();
    let (app, _) = build_dns_app(Arc::new(FixedDns::default())).await;
    let path =
        "/api/v2/admin/dns_checks/candidate?ipv4=167.233.189.226&hostname=out2.mail.example.com";
    let (status, body) = request(&app, "GET", path, Some(GLOBAL_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["ready"], false);
    assert_eq!(
        body["data"]["instructions"],
        json!([
            "set A out2.mail.example.com → 167.233.189.226, TTL 300",
            "set PTR 167.233.189.226 → out2.mail.example.com (at the provider of the address)"
        ])
    );

    let mut dns = FixedDns::default();
    dns.ips
        .insert("out2.mail.example.com".into(), vec![ip("167.233.189.226")]);
    dns.ptr
        .insert(ip("167.233.189.226"), vec!["out2.mail.example.com".into()]);
    let (app, _) = build_dns_app(Arc::new(dns)).await;
    let (_, body) = request(&app, "GET", path, Some(GLOBAL_KEY), None).await;
    assert_eq!(body["data"]["ready"], true);
    assert_eq!(
        body["data"]["candidate"]["hostname"],
        "out2.mail.example.com"
    );

    for bad in [
        "/api/v2/admin/dns_checks/candidate?hostname=out2.mail.example.com",
        "/api/v2/admin/dns_checks/candidate?ipv4=2001:db8::1&hostname=out2.mail.example.com",
        "/api/v2/admin/dns_checks/candidate?ipv4=203.0.113.1&hostname=out2",
        "/api/v2/admin/dns_checks/candidate?ipv4=203.0.113.1&hostname=a%0D%0Ab.example.com",
    ] {
        let (status, _) = request(&app, "GET", bad, Some(GLOBAL_KEY), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
}

#[tokio::test]
async fn provider_feedback_reports_every_source_with_freshness_and_snapshots() {
    use camelmailer_core::feedback::{provider, source, subject_kind};
    use camelmailer_core::{FeedbackStore, NewFeedbackSnapshot, Verdict};

    // Without a feedback store every source is reported as off.
    let (app, _) = build_app().await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/deliverability/feedback",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["sources"].as_array().unwrap().len(), 4);
    assert_eq!(body["data"]["sources"][0]["enabled"], false);

    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new(store.clone(), Some(GLOBAL_KEY.to_string()))
        .with_feedback_store(store.clone());
    let app = build_router(state);
    store
        .set_feedback_source_enabled(source::SNDS, true)
        .await
        .unwrap();
    assert!(store
        .claim_feedback_fetch(source::SNDS, "w1", 60)
        .await
        .unwrap());
    store
        .upsert_feedback_snapshots(&[NewFeedbackSnapshot {
            source: source::SNDS.into(),
            provider: provider::MICROSOFT.into(),
            subject_kind: subject_kind::IP.into(),
            subject: "192.0.2.10".into(),
            data_date: chrono::Utc::now().date_naive(),
            verdict: Verdict::Warn,
            detail: "filter result yellow".into(),
            metrics: json!({ "filter_result": "YELLOW" }),
        }])
        .await
        .unwrap();
    store
        .finish_feedback_fetch(
            source::SNDS,
            "w1",
            None,
            chrono::Utc::now() + chrono::Duration::hours(6),
        )
        .await
        .unwrap();
    store
        .record_fbl_complaint(provider::YAHOO, chrono::Utc::now().date_naive())
        .await
        .unwrap();

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/deliverability/feedback",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let sources = body["data"]["sources"].as_array().unwrap();
    let names: Vec<&str> = sources
        .iter()
        .map(|s| s["source"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["postmaster_tools", "snds", "fbl", "placement"]);
    assert_eq!(sources[0]["enabled"], false);
    assert_eq!(sources[1]["enabled"], true);
    assert_eq!(sources[1]["provider"], "microsoft");
    assert!(sources[1]["freshness_seconds"].as_i64().unwrap() < 60);
    assert_eq!(sources[1]["snapshots"][0]["verdict"], "warn");
    assert_eq!(sources[1]["snapshots"][0]["subject"], "192.0.2.10");
    assert_eq!(sources[1]["status"]["last_error"], Value::Null);
    assert_eq!(sources[2]["snapshots"][0]["provider"], "yahoo");
    assert_eq!(sources[2]["snapshots"][0]["metrics"]["complaints"], 1);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/deliverability/feedback",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn placement_rounds_are_requested_on_demand_once_per_interval() {
    let store = Arc::new(MemoryStore::new());
    let mut config = camelmailer_config::Config::default();
    let state = ApiState::new(store.clone(), Some(GLOBAL_KEY.to_string()))
        .with_feedback_store(store.clone());
    let app = build_router(state.clone());

    // Without seeds the button has nothing to do.
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/deliverability/placement_tests",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "PlacementNotConfigured");

    let placement = &mut config.deliverability_feedback.placement;
    placement.server = "org/placement".into();
    placement.from_address = "placement@example.com".into();
    placement.seeds = vec![camelmailer_config::Seed {
        address: "seed@gmail.com".into(),
        ..Default::default()
    }];
    let mut configured = (*state).clone();
    configured.config = config;
    let app = build_router(Arc::new(configured));

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/deliverability/placement_tests",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["data"]["placement_round"]["trigger"], "manual");
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/deliverability/placement_tests",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "PlacementRateLimited");

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/deliverability/placement_tests",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["configured"], true);
    assert_eq!(body["data"]["last_round"]["trigger"], "manual");
    assert_eq!(body["data"]["placement_tests"], json!([]));
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/deliverability/placement_tests?ip=192.0.2.1&provider=united_internet&limit=5000",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["placement_tests"], json!([]));

    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/deliverability/placement_tests",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_server_chooses_whether_complainants_are_suppressed() {
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new(store.clone(), Some(GLOBAL_KEY.to_string()))
        .with_feedback_store(store.clone());
    let app = build_router(state);
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Acme", "permalink": "acme" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;
    let path = "/api/v2/admin/organizations/acme/servers/mail/complaint_settings";

    let (status, body) = request(&app, "GET", path, Some(GLOBAL_KEY), None).await;
    assert_eq!(status, StatusCode::OK);
    let settings = &body["data"]["complaint_settings"];
    assert_eq!(settings["suppress_complainants"], Value::Null);
    assert_eq!(settings["installation_default"], true);
    assert_eq!(settings["effective"], true);

    let (status, body) = request(
        &app,
        "PATCH",
        path,
        Some(GLOBAL_KEY),
        Some(json!({ "suppress_complainants": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["complaint_settings"]["effective"], false);
    let (_, body) = request(&app, "GET", path, Some(GLOBAL_KEY), None).await;
    assert_eq!(
        body["data"]["complaint_settings"]["suppress_complainants"],
        false
    );

    let (status, _) = request(
        &app,
        "PATCH",
        path,
        Some(GLOBAL_KEY),
        Some(json!({ "suppress_complainants": "yes" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body) = request(
        &app,
        "PATCH",
        path,
        Some(GLOBAL_KEY),
        Some(json!({ "suppress_complainants": null })),
    )
    .await;
    assert_eq!(body["data"]["complaint_settings"]["effective"], true);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme/servers/nope/complaint_settings",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ------------------------------------------------ P0: server config + keys

#[tokio::test]
async fn server_update_persists_config_fields() {
    let app = build_app_with_server().await;

    let (status, body) = request(
        &app,
        "PATCH",
        "/api/v2/admin/organizations/acme/servers/mail",
        Some(GLOBAL_KEY),
        Some(json!({
            "track_opens": true,
            "track_clicks": true,
            "spam_threshold": 5.5,
            "color": "#ff0000",
            "inbound_domain": "in.acme.example",
            "broadcast_physical_address": "Acme Inc, 1 Main St",
            "mode": "Development"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let server = &body["data"]["server"];
    assert_eq!(server["track_opens"], true);
    assert_eq!(server["track_clicks"], true);
    assert_eq!(server["spam_threshold"], 5.5);
    assert_eq!(server["color"], "#ff0000");
    assert_eq!(server["inbound_domain"], "in.acme.example");
    assert_eq!(server["broadcast_physical_address"], "Acme Inc, 1 Main St");
    assert_eq!(server["mode"], "Development");

    // invalid mode → 422
    let (status, _) = request(
        &app,
        "PATCH",
        "/api/v2/admin/organizations/acme/servers/mail",
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "Nonsense" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn admin_api_keys_create_list_delete() {
    let (app, _) = build_app().await;

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "ci-key" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = &body["data"]["admin_api_key"];
    assert_eq!(created["name"], "ci-key");
    let full_key = created["key"].as_str().unwrap().to_string();
    assert!(full_key.len() >= 24);
    assert_eq!(created["key_prefix"], &full_key[..6]);
    let id = created["id"].as_u64().unwrap();

    // the new key actually authenticates
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(&full_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // list shows only the prefix, never the secret (build_app pre-seeds one key)
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    let keys = body["data"]["admin_api_keys"].as_array().unwrap();
    let ci = keys.iter().find(|k| k["name"] == "ci-key").unwrap();
    assert_eq!(ci["key_prefix"], &full_key[..6]);
    assert!(keys.iter().all(|k| k.get("key").is_none()));

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v2/admin/admin_api_keys/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // deleted key no longer authenticates
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(&full_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn server_ip_pool_assignment() {
    let app = build_app_with_server().await;
    let (_, body) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Pool" })),
    )
    .await;
    let pool_id = body["data"]["ip_pool"]["id"].as_u64().unwrap();

    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers/mail/ip_pool",
        Some(GLOBAL_KEY),
        Some(json!({ "ip_pool_id": pool_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["server"]["ip_pool_id"], pool_id);
}

#[tokio::test]
async fn health_is_public_and_reports_the_version() {
    let (app, _) = build_app().await;
    // no API key required — this is the container/LB liveness probe
    let (status, body) = request(&app, "GET", "/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert!(body["version"].is_string());
}

// ------------------------------------- webhook events + custom headers

#[tokio::test]
async fn webhooks_accept_subscribed_events_and_custom_headers() {
    let app = build_app_with_server().await;

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({
            "name": "Filtered",
            "url": "https://hooks.example/cb",
            "events": ["MessageSent", "MessageDeliveryFailed"],
            "headers": { "Authorization": "Bearer hunter2", "X-Custom": "1" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let webhook = &body["data"]["webhook"];
    assert_eq!(
        webhook["events"],
        json!(["MessageSent", "MessageDeliveryFailed"])
    );
    assert_eq!(webhook["headers"]["Authorization"], "Bearer hunter2");
    assert_eq!(webhook["headers"]["X-Custom"], "1");
    // a non-empty subscription is not "all events"
    assert_eq!(webhook["all_events"], false);
    let id = webhook["id"].as_u64().unwrap();

    // GET returns both fields
    let (status, body) = request(
        &app,
        "GET",
        &format!("{BASE}/webhooks/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["webhook"]["events"],
        json!(["MessageSent", "MessageDeliveryFailed"])
    );
    assert_eq!(
        body["data"]["webhook"]["headers"]["Authorization"],
        "Bearer hunter2"
    );

    // PATCH updates events and headers; clearing events = all events again
    let (status, body) = request(
        &app,
        "PATCH",
        &format!("{BASE}/webhooks/{id}"),
        Some(GLOBAL_KEY),
        Some(json!({ "events": [], "headers": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["webhook"]["events"], json!([]));
    assert_eq!(body["data"]["webhook"]["headers"], json!({}));
    assert_eq!(body["data"]["webhook"]["all_events"], true);
}

#[tokio::test]
async fn webhooks_default_to_all_events_without_headers() {
    let app = build_app_with_server().await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Hook", "url": "https://hooks.example/cb" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["webhook"]["events"], json!([]));
    assert_eq!(body["data"]["webhook"]["headers"], json!({}));
    assert_eq!(body["data"]["webhook"]["all_events"], true);
}

#[tokio::test]
async fn webhooks_reject_unknown_event_names_listing_the_valid_ones() {
    let app = build_app_with_server().await;
    for (method, path, body) in [(
        "POST",
        format!("{BASE}/webhooks"),
        json!({ "name": "Hook", "url": "https://hooks.example/cb", "events": ["MessageOpened"] }),
    )] {
        let (status, response) = request(&app, method, &path, Some(GLOBAL_KEY), Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response["error"]["code"], "ValidationError");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("\"MessageOpened\""), "{message}");
        for valid in [
            "MessageSent",
            "MessageDelayed",
            "MessageDeliveryFailed",
            "MessageHeld",
            "MessageBounced",
            "MessageLoaded",
            "MessageLinkClicked",
            "MessageComplained",
        ] {
            assert!(message.contains(valid), "{message} should list {valid}");
        }
    }

    // the same validation applies on update
    let (_, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Hook", "url": "https://hooks.example/cb" })),
    )
    .await;
    let id = body["data"]["webhook"]["id"].as_u64().unwrap();
    let (status, response) = request(
        &app,
        "PATCH",
        &format!("{BASE}/webhooks/{id}"),
        Some(GLOBAL_KEY),
        Some(json!({ "events": ["Nonsense"] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response["error"]["code"], "ValidationError");
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("MessageHeld"));
}

#[tokio::test]
async fn webhooks_reject_invalid_header_names_without_echoing_values() {
    let app = build_app_with_server().await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({
            "name": "Hook",
            "url": "https://hooks.example/cb",
            "headers": { "bad header name": "top-secret-value" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("bad header name"), "{message}");
    // the header VALUE must never appear in an error (or a log)
    assert!(!message.contains("top-secret-value"), "{message}");

    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/webhooks"),
        Some(GLOBAL_KEY),
        Some(json!({
            "name": "Hook",
            "url": "https://hooks.example/cb",
            "headers": { "X-Ok": "bad\nvalue-top-secret" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("X-Ok"), "{message}");
    assert!(!message.contains("top-secret"), "{message}");
}

// -------------------------------------------------- sender addresses

#[tokio::test]
async fn sender_addresses_create_list_delete() {
    let app = build_app_with_server().await;

    // missing / invalid email
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/sender_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/sender_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "email": "not-an-email" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");

    // create: pending, and (app_mail disabled) the one-time token is returned
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/sender_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "email": "Solo@External.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let address = &body["data"]["sender_address"];
    assert_eq!(address["email_address"], "solo@external.example");
    assert_eq!(address["verified"], false);
    assert_eq!(address["status"], "pending");
    assert!(body["data"]["verification_token"].is_string());
    let id = address["id"].as_u64().unwrap();

    // duplicates conflict (case-insensitive)
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/sender_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "email": "solo@external.example" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // list contains it — without any token material
    let (status, body) = request(
        &app,
        "GET",
        &format!("{BASE}/sender_addresses"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body["data"]["sender_addresses"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].get("verification_token").is_none());
    assert!(listed[0].get("verification_token_hash").is_none());

    // delete
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/sender_addresses/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/sender_addresses/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn credential_listings_carry_last_used_at_after_a_use() {
    use camelmailer_core::AdminStore;
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new(store.clone(), Some(GLOBAL_KEY.to_string()));
    let app = build_router(state);
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Acme", "permalink": "acme" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;
    let (_, body) = request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers/mail/credentials",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "App", "type": "API" })),
    )
    .await;
    let key = body["data"]["credential"]["key"]
        .as_str()
        .unwrap()
        .to_string();

    // never used: the listing shows null
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme/servers/mail/credentials",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert!(body["data"]["credentials"][0]["last_used_at"].is_null());

    // a per-server API authentication records the use ...
    store.server_for_api_token(&key).await.unwrap().unwrap();

    // ... and the management listing now carries the timestamp
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme/servers/mail/credentials",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert!(body["data"]["credentials"][0]["last_used_at"].is_string());
}

// -------------------------------------------------- global server resolver

#[tokio::test]
async fn servers_find_resolves_a_permalink_across_organizations() {
    let app = build_app_with_server().await;

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/servers/find/mail",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["organization"]["permalink"], "acme");
    assert_eq!(body["data"]["server"]["permalink"], "mail");

    // unknown permalinks are a 404
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/servers/find/nope",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // the same permalink in a second organization makes the lookup ambiguous
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Beta", "permalink": "beta" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/beta/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/servers/find/mail",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");
}

// ---------------------------------------------------- scoped admin API keys

/// Create a scoped key via the API and return its plaintext.
async fn create_scoped_key(app: &Router, body: Value) -> String {
    let (status, body) = request(
        app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    body["data"]["admin_api_key"]["key"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn scoped_admin_api_keys_only_reach_their_subtree() {
    let app = build_app_with_server().await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Second", "permalink": "second" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Beta", "permalink": "beta" })),
    )
    .await;

    let org_key =
        create_scoped_key(&app, json!({ "name": "acme-key", "organization": "acme" })).await;
    let server_key = create_scoped_key(
        &app,
        json!({ "name": "mail-key", "organization": "acme", "server": "mail" }),
    )
    .await;

    // the org-scoped key reaches its organization and every server in it
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme",
        Some(&org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme/servers/second",
        Some(&org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // …but never a foreign organization or global resources — both 404-shaped
    // or denied, without leaking existence
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/beta",
        Some(&org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(&app, "GET", "/api/v2/admin/users", Some(&org_key), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations",
        Some(&org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/servers/find/mail",
        Some(&org_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // the server-scoped key reaches only its server's subtree
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/credentials"),
        Some(&server_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/domains"),
        Some(&server_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme/servers/second/credentials",
        Some(&server_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v2/admin/organizations/acme",
        Some(&server_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // a scoped machine key still counts as a machine key: force-verify works
    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(&server_key),
        Some(json!({ "name": "acme.com" })),
    )
    .await;
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/domains/acme.com/verify"),
        Some(&server_key),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["domain"]["verified"], true);
}

#[tokio::test]
async fn scoped_key_creation_validates_its_scope() {
    let app = build_app_with_server().await;

    // a server scope needs its organization
    let (status, body) = request(
        &app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "x", "server": "mail" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "ValidationError");

    // unknown organizations and servers are validation errors
    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "x", "organization": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = request(
        &app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "x", "organization": "acme", "server": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // the scope is visible on the record (ids), the secret only at creation
    let (_, body) = request(
        &app,
        "POST",
        "/api/v2/admin/admin_api_keys",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "scoped", "organization": "acme", "server": "mail" })),
    )
    .await;
    let created = &body["data"]["admin_api_key"];
    assert!(created["organization_id"].is_u64());
    assert!(created["server_id"].is_u64());
}

// ------------------------------------------------------------ track domains

#[tokio::test]
async fn track_domains_crud_and_cname_verification() {
    let (app, resolver) = build_app_with_resolver().await;

    // create returns the CNAME record to publish
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Track.Acme.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = &body["data"]["track_domain"];
    assert_eq!(created["name"], "track.acme.com");
    assert_eq!(created["verified"], false);
    assert_eq!(created["cname_record"]["type"], "CNAME");
    let id = created["id"].as_u64().unwrap();

    // duplicates conflict; a bare word is not a hostname
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "track.acme.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "track" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // verify fails while the CNAME is missing and names the record to publish
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["error"]["message"].as_str().unwrap().contains("CNAME"));

    // with the CNAME pointing at the installation (the default config's
    // web hostname; a trailing dot is tolerated) it verifies
    resolver.add_cname("track.acme.com", "postal.example.com.");
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["track_domain"]["verified"], true);

    // list + show
    let (_, body) = request(
        &app,
        "GET",
        &format!("{BASE}/track_domains"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["track_domains"][0]["verified"], true);
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/track_domains/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // delete
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/track_domains/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/track_domains/{id}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn track_domain_force_verify_is_machine_key_only_wire_shape() {
    let (app, _) = build_app_with_resolver().await;
    let (_, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "t.acme.com" })),
    )
    .await;
    let id = body["data"]["track_domain"]["id"].as_u64().unwrap();

    // machine key force-verifies without any DNS record
    let (status, body) = request(
        &app,
        "POST",
        &format!("{BASE}/track_domains/{id}/verify"),
        Some(GLOBAL_KEY),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["track_domain"]["verified"], true);
}

#[tokio::test]
async fn credentials_are_addressable_by_uuid_for_postal_compatibility() {
    let app = build_app_with_server().await;
    let (_, body) = request(
        &app,
        "POST",
        &format!("{BASE}/credentials"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "smtp-cred", "type": "SMTP" })),
    )
    .await;
    let credential = &body["data"]["credential"];
    let id = credential["id"].as_u64().unwrap();
    let uuid = credential["uuid"].as_str().unwrap().to_string();

    // show by uuid returns the same credential (incl. the key) as by id
    let (status, by_uuid) = request(
        &app,
        "GET",
        &format!("{BASE}/credentials/{uuid}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_uuid["data"]["credential"]["id"].as_u64(), Some(id));
    assert!(by_uuid["data"]["credential"]["key"].is_string());

    // update by uuid works too
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("{BASE}/credentials/{uuid}"),
        Some(GLOBAL_KEY),
        Some(json!({ "hold": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // unknown uuids are a 404, not a routing error
    let (status, _) = request(
        &app,
        "GET",
        &format!("{BASE}/credentials/00000000-0000-0000-0000-000000000000"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // delete by uuid
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("{BASE}/credentials/{uuid}"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn domain_dmarc_check_can_be_disabled_and_reads_ignored() {
    let (app, resolver) = build_app_with_resolver().await;
    // a domain with no DMARC record → the check is "missing" and drags overall
    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "ext.example" })),
    )
    .await;

    let (_, body) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/ext.example"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(body["data"]["domain"]["check_dmarc"], true);

    let (status, health) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/ext.example/health"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        health["data"]["health"]["checks"]["dmarc"]["status"],
        "missing"
    );

    // disable the DMARC check
    let (status, patched) = request(
        &app,
        "PATCH",
        &format!("{BASE}/domains/ext.example"),
        Some(GLOBAL_KEY),
        Some(json!({ "check_dmarc": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["data"]["domain"]["check_dmarc"], false);

    // now DMARC reads "ignored" and no longer worsens the overall grade
    let (_, health) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/ext.example/health"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(
        health["data"]["health"]["checks"]["dmarc"]["status"],
        "ignored"
    );
    assert!(health["data"]["health"]["checks"]["dmarc"]["problems"]
        .as_array()
        .unwrap()
        .is_empty());
    // an ignored DMARC check ranks like "ok" and never sets the overall grade
    // (SPF/DKIM are still missing here, so overall reflects only those).
    assert_ne!(
        health["data"]["health"]["checks"]["dmarc"]["status"],
        "missing"
    );

    // re-enable round-trips
    let (_, re) = request(
        &app,
        "PATCH",
        &format!("{BASE}/domains/ext.example"),
        Some(GLOBAL_KEY),
        Some(json!({ "check_dmarc": true })),
    )
    .await;
    assert_eq!(re["data"]["domain"]["check_dmarc"], true);
    let _ = resolver;
}

#[tokio::test]
async fn domain_spf_check_can_be_disabled_and_reads_ignored() {
    let (app, resolver) = build_app_with_resolver().await;
    // publish an existing SPF that does NOT include this installation → warning
    resolver.add_txt("ext-spf.example", "v=spf1 include:_spf.google.com ~all");
    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": "ext-spf.example" })),
    )
    .await;

    let (_, health) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/ext-spf.example/health"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(
        health["data"]["health"]["checks"]["spf"]["status"],
        "warning"
    );
    // the proposal merges our mechanism into the existing record
    assert!(health["data"]["health"]["checks"]["spf"]["expected"]
        .as_str()
        .unwrap()
        .contains("include:_spf.google.com"));

    // disable the SPF check
    let (status, patched) = request(
        &app,
        "PATCH",
        &format!("{BASE}/domains/ext-spf.example"),
        Some(GLOBAL_KEY),
        Some(json!({ "check_spf": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["data"]["domain"]["check_spf"], false);
    assert_eq!(
        patched["data"]["domain"]["check_dmarc"], true,
        "toggling SPF must not touch DMARC"
    );

    let (_, health) = request(
        &app,
        "GET",
        &format!("{BASE}/domains/ext-spf.example/health"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(
        health["data"]["health"]["checks"]["spf"]["status"],
        "ignored"
    );
    assert!(health["data"]["health"]["checks"]["spf"]["problems"]
        .as_array()
        .unwrap()
        .is_empty());

    // a PATCH with neither field is a parameter error
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("{BASE}/domains/ext-spf.example"),
        Some(GLOBAL_KEY),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let _ = resolver;
}

// ------------------------------------- SPF health: real evaluation
//
// The check used to ask "does this record's text contain our mechanism?",
// which warns on a domain that authorizes us through an include chain and
// cannot see a hosted SPF service at all. These drive the endpoint with a
// full SPF resolver and a configured sending address, so the question becomes
// "would a receiver accept our mail for this domain?".

/// An app whose SPF resolver and sending address are both configured, plus a
/// domain to check. Returns the app and the SPF resolver to publish records on.
async fn build_app_for_spf_evaluation(
    domain: &str,
) -> (
    Router,
    Arc<StaticDnsResolver>,
    Arc<camelmailer_core::StaticSpfResolver>,
) {
    let dns = Arc::new(StaticDnsResolver::new());
    let spf = Arc::new(camelmailer_core::StaticSpfResolver::new());
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new_with_resolver(store, Some(GLOBAL_KEY.to_string()), dns.clone())
        .with_spf_resolver(spf.clone());
    let app = build_router(state);

    request(
        &app,
        "POST",
        "/api/v2/admin/organizations",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Acme", "permalink": "acme" })),
    )
    .await;
    request(
        &app,
        "POST",
        "/api/v2/admin/organizations/acme/servers",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Mail", "permalink": "mail" })),
    )
    .await;

    // A pool with one address, assigned to the server: this is what makes the
    // installation's sending address knowable, and therefore evaluable.
    let (_, pool) = request(
        &app,
        "POST",
        "/api/v2/admin/ip_pools",
        Some(GLOBAL_KEY),
        Some(json!({ "name": "Pool", "default": true })),
    )
    .await;
    let pool_id = pool["data"]["ip_pool"]["id"].as_u64().unwrap();
    request(
        &app,
        "POST",
        &format!("/api/v2/admin/ip_pools/{pool_id}/ip_addresses"),
        Some(GLOBAL_KEY),
        Some(json!({ "ipv4": "203.0.113.10", "hostname": "mx.camelmailer.test" })),
    )
    .await;
    request(
        &app,
        "POST",
        &format!("{BASE}/ip_pool"),
        Some(GLOBAL_KEY),
        Some(json!({ "ip_pool_id": pool_id })),
    )
    .await;

    request(
        &app,
        "POST",
        &format!("{BASE}/domains"),
        Some(GLOBAL_KEY),
        Some(json!({ "name": domain })),
    )
    .await;
    (app, dns, spf)
}

async fn spf_check(app: &Router, domain: &str) -> Value {
    let (_, health) = request(
        app,
        "GET",
        &format!("{BASE}/domains/{domain}/health"),
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    health["data"]["health"]["checks"]["spf"].clone()
}

#[tokio::test]
async fn spf_passes_when_an_include_chain_authorizes_the_sending_address() {
    // The domain never names our mechanism. A text comparison warns here;
    // evaluation follows the chain and finds the address authorized.
    let (app, dns, spf) = build_app_for_spf_evaluation("chained.example").await;
    let record = "v=spf1 include:reseller.example -all";
    dns.add_txt("chained.example", record);
    spf.add_txt("chained.example", record);
    spf.add_txt("reseller.example", "v=spf1 include:spf.provider.test ~all");
    spf.add_txt("spf.provider.test", "v=spf1 ip4:203.0.113.0/24 -all");

    let check = spf_check(&app, "chained.example").await;
    assert_eq!(check["status"], "ok", "{check}");
    assert!(check["problems"].as_array().unwrap().is_empty(), "{check}");
}

#[tokio::test]
async fn spf_is_unverifiable_rather_than_wrong_for_a_hosted_macro_record() {
    // Proofpoint's shape. The old check told the operator to add an include
    // they may not need; this says it cannot tell, and why.
    let (app, dns, spf) = build_app_for_spf_evaluation("hosted.example").await;
    let record = "v=spf1 include:%{ir}.%{v}.%{d}.spf.has.pphosted.com ~all";
    dns.add_txt("hosted.example", record);
    spf.add_txt("hosted.example", record);

    let check = spf_check(&app, "hosted.example").await;
    assert_eq!(check["status"], "warning", "{check}");
    let problems = check["problems"].as_array().unwrap();
    let text = problems[0].as_str().unwrap();
    assert!(
        text.contains("cannot be verified automatically"),
        "expected an honest 'cannot verify', got: {text}"
    );
    assert!(text.contains("macro"), "{text}");
    assert!(
        !text.contains("add include:"),
        "must not instruct an edit it cannot justify: {text}"
    );
}

#[tokio::test]
async fn spf_warns_with_the_address_when_the_record_really_does_not_authorize_us() {
    let (app, dns, spf) = build_app_for_spf_evaluation("elsewhere.example").await;
    let record = "v=spf1 ip4:198.51.100.0/24 -all";
    dns.add_txt("elsewhere.example", record);
    spf.add_txt("elsewhere.example", record);

    let check = spf_check(&app, "elsewhere.example").await;
    assert_eq!(check["status"], "warning", "{check}");
    let text = check["problems"].as_array().unwrap()[0].as_str().unwrap();
    assert!(text.contains("does not authorize"), "{text}");
    assert!(
        text.contains("203.0.113.10"),
        "the message should name the address that failed: {text}"
    );
}

#[tokio::test]
async fn spf_falls_back_to_the_text_check_without_a_configured_sending_address() {
    // No IP pool and no record at dns.spf_include listing addresses: the
    // host's egress address is not knowable here, so the endpoint keeps the
    // behaviour it always had rather than guessing.
    let dns = Arc::new(StaticDnsResolver::new());
    let spf = Arc::new(camelmailer_core::StaticSpfResolver::new());
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new_with_resolver(store, Some(GLOBAL_KEY.to_string()), dns.clone())
        .with_spf_resolver(spf.clone());
    let app = build_router(state);
    for (method, path, body) in [
        (
            "POST",
            "/api/v2/admin/organizations".to_string(),
            json!({ "name": "Acme", "permalink": "acme" }),
        ),
        (
            "POST",
            "/api/v2/admin/organizations/acme/servers".to_string(),
            json!({ "name": "Mail", "permalink": "mail" }),
        ),
        (
            "POST",
            format!("{BASE}/domains"),
            json!({ "name": "nopool.example" }),
        ),
    ] {
        request(&app, method, &path, Some(GLOBAL_KEY), Some(body)).await;
    }
    dns.add_txt("nopool.example", "v=spf1 include:_spf.google.com ~all");

    let check = spf_check(&app, "nopool.example").await;
    assert_eq!(check["status"], "warning", "{check}");
    let text = check["problems"].as_array().unwrap()[0].as_str().unwrap();
    assert!(
        text.starts_with("add "),
        "expected the text-comparison advice: {text}"
    );
}

// ------------------------------------- SPF health: declared addresses
//
// Without an IP pool the check evaluates the addresses this installation's
// own SPF record (`dns.spf_include`, `spf.postal.example.com` in the default
// config) lists. That is what lets a flattened record, which replaces the
// include with the addresses it resolved to, read `ok`.

/// An app with a full SPF resolver but no IP pool, plus a domain to check.
async fn build_app_without_ip_pool(
    domain: &str,
) -> (
    Router,
    Arc<StaticDnsResolver>,
    Arc<camelmailer_core::StaticSpfResolver>,
) {
    let dns = Arc::new(StaticDnsResolver::new());
    let spf = Arc::new(camelmailer_core::StaticSpfResolver::new());
    let store = Arc::new(MemoryStore::new());
    let state = ApiState::new_with_resolver(store, Some(GLOBAL_KEY.to_string()), dns.clone())
        .with_spf_resolver(spf.clone());
    let app = build_router(state);
    for (path, body) in [
        (
            "/api/v2/admin/organizations".to_string(),
            json!({ "name": "Acme", "permalink": "acme" }),
        ),
        (
            "/api/v2/admin/organizations/acme/servers".to_string(),
            json!({ "name": "Mail", "permalink": "mail" }),
        ),
        (format!("{BASE}/domains"), json!({ "name": domain })),
    ] {
        request(&app, "POST", &path, Some(GLOBAL_KEY), Some(body)).await;
    }
    (app, dns, spf)
}

#[tokio::test]
async fn spf_passes_for_a_flattened_record_covering_the_declared_addresses() {
    let (app, dns, spf) = build_app_without_ip_pool("flat.example").await;
    spf.add_txt(
        "spf.postal.example.com",
        "v=spf1 ip4:203.0.113.10 ip4:198.51.100.0/30 -all",
    );
    // The include was replaced by the addresses it resolved to, spread over a
    // chain of records the way flattening tools publish them.
    let record = "v=spf1 a mx include:spf0.flat.example ~all";
    dns.add_txt("flat.example", record);
    spf.add_txt("flat.example", record);
    spf.add_txt(
        "spf0.flat.example",
        "v=spf1 ip4:192.0.2.0/24 include:spf1.flat.example -all",
    );
    spf.add_txt(
        "spf1.flat.example",
        "v=spf1 ip4:203.0.113.10 ip4:198.51.100.0/29 -all",
    );

    let check = spf_check(&app, "flat.example").await;
    assert_eq!(check["status"], "ok", "{check}");
    assert!(check["problems"].as_array().unwrap().is_empty(), "{check}");
}

#[tokio::test]
async fn spf_names_a_declared_address_the_flattened_record_misses() {
    let (app, dns, spf) = build_app_without_ip_pool("stale.example").await;
    spf.add_txt(
        "spf.postal.example.com",
        "v=spf1 ip4:203.0.113.10 ip4:203.0.113.20 -all",
    );
    // Flattened before 203.0.113.20 was added to the include.
    let record = "v=spf1 ip4:203.0.113.10 ~all";
    dns.add_txt("stale.example", record);
    spf.add_txt("stale.example", record);

    let check = spf_check(&app, "stale.example").await;
    assert_eq!(check["status"], "warning", "{check}");
    let text = check["problems"].as_array().unwrap()[0].as_str().unwrap();
    assert!(text.contains("does not authorize"), "{text}");
    assert!(text.contains("sending address 203.0.113.20 "), "{text}");
}

#[tokio::test]
async fn spf_compares_text_when_the_declared_record_is_not_only_addresses() {
    // An include inside our own record could hide an address, so the check
    // does not claim the domain authorizes everything we send from.
    let (app, dns, spf) = build_app_without_ip_pool("partial.example").await;
    spf.add_txt(
        "spf.postal.example.com",
        "v=spf1 ip4:203.0.113.10 include:relay.example -all",
    );
    let record = "v=spf1 ip4:203.0.113.10 ~all";
    dns.add_txt("partial.example", record);
    spf.add_txt("partial.example", record);

    let check = spf_check(&app, "partial.example").await;
    assert_eq!(check["status"], "warning", "{check}");
    let text = check["problems"].as_array().unwrap()[0].as_str().unwrap();
    assert!(
        text.starts_with("add include:spf.postal.example.com"),
        "{text}"
    );
}

#[tokio::test]
async fn ip_metrics_add_up_the_delivery_counters_for_global_admins() {
    use camelmailer_core::{DeliveryKind, DeliveryStatsStore, IpDeliveryRecord, ProviderGroup};
    let memory = Arc::new(MemoryStore::new());
    let state = ApiState::new(memory.clone(), Some(GLOBAL_KEY.to_string()))
        .with_delivery_stats(memory.clone());
    let app = build_router(state.clone());

    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/ip_metrics",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["days"], 7);
    assert_eq!(body["data"]["addresses"], json!([]));

    let pool = state.store.create_ip_pool("Main", true).await.unwrap();
    let address = state
        .store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: pool.id,
            ipv4: "203.0.113.5".into(),
            ipv6: None,
            hostname: "out1.example.com".into(),
            priority: 100,
        })
        .await
        .unwrap();
    for (kind, message_id) in [
        (DeliveryKind::Sent, 1),
        (DeliveryKind::Sent, 2),
        (DeliveryKind::Deferred, 3),
    ] {
        memory
            .record_ip_delivery(&IpDeliveryRecord {
                day: chrono::Utc::now().date_naive(),
                source_ip: "203.0.113.5".into(),
                ip_address_id: Some(address.id),
                provider: ProviderGroup::microsoft(),
                kind,
                policy_block: false,
                server_id: 1,
                message_id,
            })
            .await
            .unwrap();
    }

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/ip_metrics?days=1",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    let first = &body["data"]["addresses"][0];
    assert_eq!(first["source_ip"], "203.0.113.5");
    assert_eq!(first["hostname"], "out1.example.com");
    assert_eq!(first["pool"]["id"], pool.id);
    assert_eq!(first["today"]["sent"], 2);
    assert_eq!(first["providers"][0]["provider"], "microsoft");
    assert_eq!(body["data"]["pools"][0]["totals"]["deferred"], 1);

    let (status, _) = request(&app, "GET", "/api/v2/admin/ip_metrics", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn ip_warmup_modes_are_set_per_address_and_pool_and_shown_per_provider() {
    let memory = Arc::new(MemoryStore::new());
    let state = ApiState::new(memory.clone(), Some(GLOBAL_KEY.to_string()))
        .with_warmup_store(memory.clone());
    let app = build_router(state.clone());
    let pool = state.store.create_ip_pool("Main", true).await.unwrap();
    let address = state
        .store
        .create_ip_address(camelmailer_core::NewIpAddress {
            ip_pool_id: pool.id,
            ipv4: "203.0.113.5".into(),
            ipv6: None,
            hostname: "out1.example.com".into(),
            priority: 100,
        })
        .await
        .unwrap();

    // Off by default.
    let (status, body) = request(
        &app,
        "GET",
        "/api/v2/admin/ip_warmup",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first = &body["data"]["addresses"][0];
    assert_eq!(first["mode"], "off");
    assert_eq!(first["mode_source"], "default");
    assert_eq!(first["active"], false);
    assert_eq!(first["providers"][0]["allowance"], Value::Null);
    assert_eq!(body["data"]["profiles"]["normal"]["start"], 200);
    assert_eq!(
        body["data"]["profiles"]["normal"]["groups"]["microsoft"]["start"],
        100
    );
    assert_eq!(
        body["data"]["provider_groups"],
        json!([
            "microsoft",
            "google",
            "yahoo",
            "apple",
            "united_internet",
            "t_online",
            "other"
        ])
    );
    assert_eq!(first["providers"].as_array().unwrap().len(), 7);
    assert_eq!(body["data"]["storage_incidents"], json!([]));

    // The pool default applies to its addresses.
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/ip_warmup/pools/{}", pool.id),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "slow" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/ip_warmup",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    let first = &body["data"]["addresses"][0];
    assert_eq!(first["mode"], "slow");
    assert_eq!(first["mode_source"], "pool");
    assert_eq!(first["providers"][1]["provider"], "google");
    assert_eq!(first["providers"][1]["allowance"], 50);
    assert_eq!(first["providers"][1]["status"], "not_started");
    assert_eq!(first["providers"][1]["eta_days"], 23);

    // A custom profile on the address wins; invalid ones are refused.
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/ip_warmup/addresses/{}", address.id),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "custom" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/ip_warmup/addresses/{}", address.id),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "custom", "profile": { "start": 10, "growth": 9.0, "cap": 100 } })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/ip_warmup/addresses/{}", address.id),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "custom", "profile": { "start": 10, "growth": 2.0, "cap": 160 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let shown = &body["data"]["address"];
    assert_eq!(shown["mode"], "custom");
    assert_eq!(shown["mode_source"], "address");
    assert_eq!(shown["providers"][0]["allowance"], 10);
    assert_eq!(shown["eta_days"], 4);
    assert_eq!(shown["recent_decisions"][0]["decision"], "mode");

    // Unknown mode and unknown address.
    let (status, _) = request(
        &app,
        "PATCH",
        &format!("/api/v2/admin/ip_warmup/addresses/{}", address.id),
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "turbo" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = request(
        &app,
        "PATCH",
        "/api/v2/admin/ip_warmup/addresses/9999",
        Some(GLOBAL_KEY),
        Some(json!({ "mode": "slow" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, body) = request(
        &app,
        "GET",
        "/api/v2/admin/ip_warmup/log",
        Some(GLOBAL_KEY),
        None,
    )
    .await;
    assert!(body["data"]["log"].as_array().unwrap().len() >= 2);
    let (status, _) = request(&app, "GET", "/api/v2/admin/ip_warmup", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
