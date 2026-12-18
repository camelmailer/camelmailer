//! The per-server API (`/api/v2/server/...`), authenticated by a server
//! token (`X-Server-API-Key`) rather than the account admin key. The token
//! resolves to exactly one server (a `credentials` record of type `API`);
//! every request is scoped to that server, and message-data queries enter
//! its RLS tenant context.
//!
//! This is a sibling router to the admin API — it is NOT layered under the
//! admin auth middleware.

use crate::app::{
    find_organization, paginate, permalink_from, render_error, render_not_found,
    render_store_error, render_success, server_json, session_user, timing_middleware,
    two_factor_gate, ApiState, PaginationParams, RequestStart,
};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use camelmailer_core::mime::{self, Address, Attachment, BuildParams};
use camelmailer_core::{
    ActivityEvent, Campaign, CampaignStats, DeliveryRecord, HeldDeletion, HoldCancellation,
    IdempotencyLookup, IdempotencyRequest, MessageFilter, MessageRecord, MessageScope,
    MessageStream, NewCampaign, NewStream, NewTemplate, OutboundRelease, OutboundRetry,
    PendingUnsubscribeToken, QueuedMessage, SendOperationItem, SendOperationResult, SendPlanItem,
    SendPlanMessage, Server, ServerContext, StoreSendOutcome, StoredSendResult, Template,
    RETRYABLE_OUTBOUND_STATUSES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

/// A rendered error: HTTP status, native error code, and message.
type ApiError = (StatusCode, String, String);
/// Rendered (subject, html_body, text_body) fields of a template.
type RenderedFields = (Option<String>, Option<String>, Option<String>);

/// The header that picks the mail server for session access to the server
/// API: `{organization permalink}/{server permalink}`, sent together with
/// `Authorization: Bearer` (the dashboard does this).
pub(crate) const SESSION_SERVER_HEADER: &str = "X-CamelMailer-Server";

/// The role a session needs for a server API request. Reads are open to
/// every member of the organization, viewers included; anything that
/// changes data (sending, retrying, releasing, deleting or cancelling
/// messages, editing templates, streams and campaigns) needs `member`, the
/// same rule the admin API applies to the resources of a server. Rendering
/// a template preview changes nothing and stays open to viewers.
fn session_required_role(method: &axum::http::Method, path: &str) -> camelmailer_core::Role {
    use axum::http::Method;
    use camelmailer_core::Role;
    if *method == Method::GET || *method == Method::HEAD {
        return Role::Viewer;
    }
    let path = path.strip_prefix("/api/v2/server").unwrap_or(path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if *method == Method::POST && matches!(segments.as_slice(), ["templates", _, "render"]) {
        return Role::Viewer;
    }
    Role::Member
}

/// Session access to the server API: resolve the bearer session and the
/// server named in [`SESSION_SERVER_HEADER`], check membership (404 for an
/// unknown server or an organization the user is not in, as the admin API
/// does), the organization's two-factor requirement and the role the
/// request needs.
async fn session_server(
    state: &ApiState,
    headers: &HeaderMap,
    method: &axum::http::Method,
    path: &str,
    selector: &str,
    start: Option<&RequestStart>,
) -> Result<Server, Response> {
    let unauthorized = || {
        render_error(
            start,
            StatusCode::UNAUTHORIZED,
            "Unauthorized",
            "Session access to the server API needs an Authorization: Bearer session token",
        )
        .into_response()
    };
    let Some(auth_store) = state.auth_store.clone() else {
        return Err(unauthorized());
    };
    let Some(user) = session_user(state, &auth_store, headers, start).await? else {
        return Err(unauthorized());
    };
    let not_found = || render_not_found(start).into_response();
    let Some((org_permalink, server_permalink)) = selector.split_once('/') else {
        return Err(not_found());
    };
    let organization = find_organization(state, org_permalink.trim())
        .await
        .map_err(|error| render_store_error(start, error).into_response())?
        .ok_or_else(not_found)?;
    let role = if user.admin {
        None
    } else {
        let membership = auth_store
            .membership(organization.id, user.id)
            .await
            .map_err(|error| render_store_error(start, error).into_response())?
            .ok_or_else(not_found)?;
        Some(membership.role)
    };
    let server = state
        .store
        .server_by_permalink(organization.id, server_permalink.trim())
        .await
        .map_err(|error| render_store_error(start, error).into_response())?
        .ok_or_else(not_found)?;
    two_factor_gate(&auth_store, &organization, &user, start).await?;
    if let Some(role) = role {
        let required = session_required_role(method, path);
        if role < required {
            return Err(render_error(
                start,
                StatusCode::FORBIDDEN,
                "Forbidden",
                &format!(
                    "This action requires the {} role in this organization",
                    required.as_str()
                ),
            )
            .into_response());
        }
    }
    Ok(server)
}

/// Resolve the caller to a server, reject suspended servers, and inject the
/// resolved `Server` (+ `ServerContext`) as request extensions for the
/// handlers.
///
/// Two ways in: an `X-Server-API-Key` (machine access with the full API,
/// as documented), or a user session (`Authorization: Bearer` plus
/// [`SESSION_SERVER_HEADER`]), which is how the dashboard calls this API
/// and which follows the organization roles. A key wins when both are sent.
async fn server_auth_middleware(
    State(state): State<Arc<ApiState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let start = request.extensions().get::<RequestStart>().copied();

    let key = request
        .headers()
        .get("X-Server-API-Key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let selector = request
        .headers()
        .get(SESSION_SERVER_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    if key.is_empty() {
        let Some(selector) = selector else {
            return render_error(
                start.as_ref(),
                StatusCode::UNAUTHORIZED,
                "Unauthorized",
                "Missing X-Server-API-Key header",
            )
            .into_response();
        };
        let headers = request.headers().clone();
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let server =
            match session_server(&state, &headers, &method, &path, &selector, start.as_ref()).await
            {
                Ok(server) => server,
                Err(response) => return response,
            };
        if server.suspended {
            return suspended(start.as_ref());
        }
        request.extensions_mut().insert(ServerContext(server.id));
        request.extensions_mut().insert(server);
        return next.run(request).await;
    }

    let server = match state.store.server_for_api_token(&key).await {
        Ok(Some(server)) => server,
        Ok(None) => {
            return render_error(
                start.as_ref(),
                StatusCode::UNAUTHORIZED,
                "Unauthorized",
                "Invalid server API token",
            )
            .into_response()
        }
        Err(_) => {
            return render_error(
                start.as_ref(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "An internal error occurred",
            )
            .into_response()
        }
    };

    if server.suspended {
        return suspended(start.as_ref());
    }

    request.extensions_mut().insert(ServerContext(server.id));
    request.extensions_mut().insert(server);
    next.run(request).await
}

fn suspended(start: Option<&RequestStart>) -> Response {
    render_error(
        start,
        StatusCode::UNAUTHORIZED,
        "Unauthorized",
        "This server has been suspended",
    )
    .into_response()
}

/// `GET /api/v2/server` — the server the token is scoped to (proves scoping,
/// and doubles as Postmark's "get current server").
async fn server_show(
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({ "server": server_json(&server.0) }),
    )
    .into_response()
}

/// `GET /api/v2/server/ping` — a liveness probe that confirms the token
/// resolved to the expected server.
async fn ping(start: axum::Extension<RequestStart>, server: axum::Extension<Server>) -> Response {
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({ "pong": true, "server_id": server.0.id, "server": server.0.permalink }),
    )
    .into_response()
}

// ----------------------------------------------------------------- send

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct AddressInput {
    pub(crate) email: String,
    pub(crate) name: Option<String>,
}

impl From<AddressInput> for Address {
    fn from(a: AddressInput) -> Self {
        Address {
            name: a.name,
            email: a.email,
        }
    }
}

/// Accept either `"a@b.c"` or `{email, name}` for an address field.
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum AddressOrString {
    String(String),
    Object(AddressInput),
}

impl From<AddressOrString> for Address {
    fn from(value: AddressOrString) -> Self {
        match value {
            AddressOrString::String(email) => Address { name: None, email },
            AddressOrString::Object(a) => a.into(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct AttachmentInput {
    name: String,
    content_type: String,
    data_base64: String,
    /// Makes the part inline: the HTML body shows it as `cid:<content_id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_id: Option<String>,
}

/// A Content-ID is an addr-spec like token: letters, digits and `.-_@+$`,
/// at most 250 characters. Angle brackets around it are accepted and dropped.
fn content_id(raw: Option<String>, name: &str) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else { return Ok(None) };
    let id = raw.trim().trim_start_matches('<').trim_end_matches('>');
    if id.is_empty()
        || id.len() > 250
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_@+$".contains(c))
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError".to_string(),
            format!("attachment {name:?} has an invalid content_id"),
        ));
    }
    Ok(Some(id.to_owned()))
}

#[derive(Debug, Deserialize, Serialize, Default)]
pub(crate) struct SendMessage {
    pub(crate) from: Option<AddressOrString>,
    #[serde(default)]
    pub(crate) to: Vec<AddressOrString>,
    #[serde(default)]
    pub(crate) cc: Vec<AddressOrString>,
    #[serde(default)]
    pub(crate) bcc: Vec<AddressOrString>,
    #[serde(default)]
    pub(crate) reply_to: Vec<AddressOrString>,
    pub(crate) subject: Option<String>,
    pub(crate) html_body: Option<String>,
    pub(crate) text_body: Option<String>,
    #[serde(default)]
    pub(crate) headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub(crate) attachments: Vec<AttachmentInput>,
    pub(crate) tag: Option<String>,
    pub(crate) metadata: Option<Value>,
    /// Message-stream permalink; defaults to the server's default stream.
    pub(crate) stream: Option<String>,
}

const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";
const IDEMPOTENCY_KEY_MAX_CHARS: usize = 256;
const IDEMPOTENCY_RETENTION_HOURS: i64 = 24;

fn idempotency_request<T: Serialize>(
    headers: &HeaderMap,
    operation: &str,
    payload: &T,
) -> Result<Option<IdempotencyRequest>, ApiError> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "InvalidIdempotencyKey".into(),
            "Idempotency-Key must be provided only once".into(),
        ));
    }
    let key = value.as_bytes();
    if !key.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
        return Err((
            StatusCode::BAD_REQUEST,
            "InvalidIdempotencyKey".into(),
            "Idempotency-Key must contain visible ASCII characters".into(),
        ));
    }
    let key_len = key.len();
    if key_len == 0 || key_len > IDEMPOTENCY_KEY_MAX_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            "InvalidIdempotencyKey".into(),
            format!("Idempotency-Key must be between 1 and {IDEMPOTENCY_KEY_MAX_CHARS} characters"),
        ));
    }

    let normalized = serde_json::to_value(payload).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError".into(),
            "An internal error occurred".into(),
        )
    })?;
    let normalized = serde_json::to_string(&normalized).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError".into(),
            "An internal error occurred".into(),
        )
    })?;
    Ok(Some(IdempotencyRequest {
        key_hash: camelmailer_core::hashing::sha256_hex(key),
        request_hash: camelmailer_core::hashing::sha256_hex(normalized.as_bytes()),
        operation: operation.into(),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(IDEMPOTENCY_RETENTION_HOURS),
    }))
}

fn idempotency_conflict() -> ApiError {
    (
        StatusCode::CONFLICT,
        "InvalidIdempotentRequest".into(),
        "The same idempotency key was used with a different request".into(),
    )
}

async fn cached_send_operation(
    state: &ApiState,
    server_id: camelmailer_core::Id,
    request: Option<&IdempotencyRequest>,
) -> Result<Option<SendOperationResult>, ApiError> {
    let Some(request) = request else {
        return Ok(None);
    };
    let store = state.server_store.as_ref().ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError".into(),
        "message storage is not configured".into(),
    ))?;
    let lookup = store.idempotency_lookup(server_id, request).await;
    #[cfg(test)]
    let lookup = idempotency_tests::after_lookup(lookup).await;
    match lookup.map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError".into(),
            "An internal error occurred".into(),
        )
    })? {
        IdempotencyLookup::New => Ok(None),
        IdempotencyLookup::Replay(response) => Ok(Some(response)),
        IdempotencyLookup::Conflict => Err(idempotency_conflict()),
    }
}

/// The From-address' domain, or an error message.
fn domain_of(address: &str) -> Option<&str> {
    address.rsplit_once('@').map(|(_, d)| d)
}

/// Validate and build one stored message per recipient. Persistence is kept
/// separate so the full recipient set and its idempotency response can commit
/// atomically.
async fn prepare_send(
    state: &ApiState,
    server: &Server,
    body: SendMessage,
    pending_recipients: i64,
) -> Result<Vec<SendPlanMessage>, ApiError> {
    let server_store = state.server_store.as_ref().ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError".into(),
        "message storage is not configured".into(),
    ))?;

    let from: Address = body
        .from
        .map(Address::from)
        .filter(|a| !a.email.is_empty())
        .ok_or((
            StatusCode::BAD_REQUEST,
            "ParameterMissing".into(),
            "param is missing or the value is empty: from".into(),
        ))?;

    let to: Vec<Address> = body.to.into_iter().map(Address::from).collect();
    let cc: Vec<Address> = body.cc.into_iter().map(Address::from).collect();
    let bcc: Vec<Address> = body.bcc.into_iter().map(Address::from).collect();
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "ParameterMissing".into(),
            "param is missing or the value is empty: to".into(),
        ));
    }

    let internal_error = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError".to_string(),
            "An internal error occurred".to_string(),
        )
    };

    // Include accepted recipients awaiting storage in this batch. Failed
    // entries never reserve quota. Every API send funnels through here,
    // including broadcasts, campaigns and platform mail, so this one check
    // covers the whole HTTP surface. It runs before anything is stored, and
    // it counts the whole request: a request for more recipients than the
    // remainder is refused outright rather than half-stored, which would
    // leave the caller unable to tell which recipients were accepted.
    let recipients = (to.len() + cc.len() + bcc.len()) as i64;
    // The organization gate: a suspended organization sends nothing, and
    // its monthly limit applies next to the server's own; the stricter of
    // the two decides (and names itself in the error).
    let (org_policy, org_allowance) =
        crate::quota::organization_allowance(state, server.organization_id)
            .await
            .map_err(|_| internal_error())?;
    if org_policy.suspended {
        return Err((
            StatusCode::FORBIDDEN,
            "OrganizationSuspended".into(),
            match &org_policy.suspension_reason {
                Some(reason) => format!("This organization has been suspended: {reason}"),
                None => "This organization has been suspended".into(),
            },
        ));
    }
    let server_allowance = match server.send_limit {
        Some(limit) => camelmailer_core::SendAllowance::server(
            Some(limit),
            server_store
                .send_usage(server.id)
                .await
                .map_err(|_| internal_error())?
                .saturating_add(pending_recipients),
        ),
        None => camelmailer_core::SendAllowance::unlimited(),
    };
    let org_allowance = camelmailer_core::SendAllowance::organization(
        org_allowance.limit,
        org_allowance.used.saturating_add(pending_recipients),
    );
    let allowance = server_allowance.stricter(org_allowance);
    if !allowance.allows(recipients) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            allowance.error_code().into(),
            allowance.rejection_message(),
        ));
    }

    // From authorization: the server (or its org) must own a verified
    // domain matching the From address, OR the exact From address must be
    // a confirmed sender address of the server. SMTP submission applies
    // the same two-step rule in the session state machine.
    let from_domain = domain_of(&from.email).ok_or((
        StatusCode::UNPROCESSABLE_ENTITY,
        "ValidationError".into(),
        "From address is not a valid email".into(),
    ))?;
    let domain_id = match state
        .store
        .authenticated_domain(server.id, from_domain)
        .await
        .map_err(|_| internal_error())?
    {
        Some(domain_id) => Some(domain_id),
        None => {
            let confirmed = state
                .store
                .confirmed_sender_address(server.id, &from.email)
                .await
                .map_err(|_| internal_error())?;
            if !confirmed {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError".into(),
                    format!("From domain {from_domain:?} is not a verified sender for this server"),
                ));
            }
            // authorized by the exact address; no DKIM domain to attach
            None
        }
    };

    // Resolve the target stream: an explicit permalink (must exist and not be
    // archived) or the server's default stream. Broadcast streams also carry
    // per-recipient one-click unsubscribe (see below); transactional and
    // inbound streams are unaffected.
    let (stream_id, is_broadcast, stream_label) = match &body.stream {
        Some(permalink) => match server_store.stream_by_permalink(server.id, permalink).await {
            Ok(Some(stream)) if !stream.archived => (
                Some(stream.id),
                stream.stream_type == "broadcast",
                stream.permalink,
            ),
            Ok(Some(_)) => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError".into(),
                    format!("Message stream {permalink:?} is archived"),
                ))
            }
            Ok(None) => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError".into(),
                    format!("Message stream {permalink:?} does not exist"),
                ))
            }
            Err(_) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalServerError".into(),
                    "An internal error occurred".into(),
                ))
            }
        },
        None => {
            let stream_id = server.default_stream_id;
            let (is_broadcast, stream_label) = match stream_id {
                Some(id) => server_store
                    .list_streams(server.id)
                    .await
                    .map_err(|_| internal_error())?
                    .into_iter()
                    .find(|s| s.id == id)
                    .map(|s| (s.stream_type == "broadcast", s.permalink))
                    .unwrap_or((false, String::new())),
                None => (false, String::new()),
            };
            (stream_id, is_broadcast, stream_label)
        }
    };

    let attachments: Vec<Attachment> = body
        .attachments
        .into_iter()
        .map(|a| {
            let data = base64::engine::general_purpose::STANDARD
                .decode(a.data_base64.as_bytes())
                .map_err(|_| {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "ValidationError".to_string(),
                        format!("attachment {:?} has invalid base64 data", a.name),
                    )
                })?;
            let content_id = content_id(a.content_id, &a.name)?;
            Ok(Attachment {
                filename: a.name,
                content_type: a.content_type,
                data,
                content_id,
            })
        })
        .collect::<Result<_, _>>()?;

    let params = BuildParams {
        from: from.clone(),
        to: to.clone(),
        cc: cc.clone(),
        bcc: bcc.clone(),
        reply_to: body.reply_to.into_iter().map(Address::from).collect(),
        subject: body.subject.unwrap_or_default(),
        html_body: body.html_body,
        text_body: body.text_body,
        headers: body.headers.into_iter().collect(),
        attachments,
        message_id: None,
    };
    // Non-broadcast sends share one raw message (unchanged behaviour). Broadcast
    // sends get a per-recipient raw carrying that recipient's List-Unsubscribe
    // header, so each opt-out link is unique — built inside the loop below.
    let raw = if is_broadcast {
        None
    } else {
        Some(mime::build_message(&params))
    };
    // Per-server track domains take precedence over the installation-wide
    // `dns.track_domain` (a verified one must CNAME here, so the /track/*
    // endpoints still receive the hits).
    let track_host = state
        .store
        .effective_track_domain(server.id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| state.config.dns.track_domain.clone());
    let track_base = format!("{}://{}", state.config.camelmailer.web_protocol, track_host);

    // one stored message per recipient (matches SMTP intake semantics)
    let recipients: Vec<Address> = to.into_iter().chain(cc).chain(bcc).collect();

    // Opt-in gate: a broadcast stream may only send to addresses that have
    // consented. Reject the whole request naming the first offender.
    // Transactional/inbound sends are unaffected.
    if is_broadcast {
        if let Some(stream_id) = stream_id {
            for recipient in &recipients {
                let subscribed = server_store
                    .is_subscribed(server.id, stream_id, &recipient.email)
                    .await
                    .map_err(|_| internal_error())?;
                if !subscribed {
                    return Err((
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "ValidationError".into(),
                        format!(
                            "{} has not opted in to the {stream_label} stream",
                            recipient.email
                        ),
                    ));
                }
            }
        }
    }

    let mut messages = Vec::with_capacity(recipients.len());
    for recipient in &recipients {
        let mut unsubscribe_token = None;
        let raw_message = if is_broadcast {
            // Register a one-click unsubscribe token for this recipient/stream
            // and bake the RFC 8058 headers into the stored raw.
            let token = camelmailer_core::token::generate_token(32);
            unsubscribe_token = Some(PendingUnsubscribeToken {
                token: token.clone(),
                stream_id,
                address: recipient.email.clone(),
            });
            let mut params = params.clone();
            params.headers.push((
                "List-Unsubscribe".into(),
                format!("<{track_base}/track/u/{token}>, <mailto:unsubscribe@{track_host}>",),
            ));
            params.headers.push((
                "List-Unsubscribe-Post".into(),
                "List-Unsubscribe=One-Click".into(),
            ));
            // CAN-SPAM compliance footer: a visible unsubscribe link (reusing
            // this recipient's one-click token) and, when configured, the
            // sender's physical postal address. Baked into the stored raw so it
            // travels with the message like the List-Unsubscribe header above.
            let unsubscribe_url = format!("{track_base}/track/u/{token}");
            let address = server.broadcast_physical_address.as_deref();
            let mut html_footer = format!(
                "<div style=\"margin-top:24px;padding-top:16px;\
                 border-top:1px solid #e5e5e5;font-family:Arial,sans-serif;\
                 font-size:12px;color:#8a8a8a;\">You are receiving this because \
                 you subscribed. <a href=\"{unsubscribe_url}\" \
                 style=\"color:#8a8a8a;\">Unsubscribe</a>."
            );
            if let Some(addr) = address {
                html_footer.push_str("<br>");
                html_footer.push_str(&html_escape(addr));
            }
            html_footer.push_str("</div>");
            params.html_body = Some(match params.html_body.take() {
                Some(body) => format!("{body}{html_footer}"),
                None => html_footer,
            });
            let mut text_footer = format!("\n\n--\nUnsubscribe: {unsubscribe_url}");
            if let Some(addr) = address {
                text_footer.push('\n');
                text_footer.push_str(addr);
            }
            params.text_body = Some(match params.text_body.take() {
                Some(body) => format!("{body}{text_footer}"),
                None => text_footer.trim_start().to_string(),
            });
            mime::build_message(&params)
        } else {
            raw.clone().expect("non-broadcast raw is built once")
        };
        messages.push(SendPlanMessage {
            message: QueuedMessage {
                server_id: server.id,
                rcpt_to: recipient.email.clone(),
                mail_from: from.email.clone(),
                raw_message,
                received_with_ssl: false,
                scope: MessageScope::Outgoing,
                bounce: false,
                domain_id,
                credential_id: None,
                route_id: None,
                tag: body.tag.clone(),
                metadata: body.metadata.clone(),
                stream_id,
            },
            unsubscribe_token,
        });
    }

    Ok(messages)
}

async fn store_send_plan(
    state: &ApiState,
    server_id: camelmailer_core::Id,
    plan: Vec<SendPlanItem>,
    idempotency: Option<IdempotencyRequest>,
) -> Result<SendOperationResult, ApiError> {
    let store = state.server_store.as_ref().ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError".into(),
        "message storage is not configured".into(),
    ))?;
    match store
        .store_send_operation(server_id, plan, idempotency)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError".into(),
                error.to_string(),
            )
        })? {
        StoreSendOutcome::Stored(response) | StoreSendOutcome::Replayed(response) => Ok(response),
        StoreSendOutcome::Conflict => Err(idempotency_conflict()),
    }
}

fn stored_send_json(send: &StoredSendResult) -> Value {
    json!({
        "message_id": send.message_id,
        "recipients": send.recipients.iter().map(|sent| json!({
            "rcpt_to": sent.rcpt_to,
            "message_id": sent.id,
            "token": sent.token,
            "status": "queued",
        })).collect::<Vec<_>>(),
    })
}

fn single_send_json(response: &SendOperationResult) -> Result<Value, ApiError> {
    match response.items.as_slice() {
        [SendOperationItem::Success(send)] => Ok(stored_send_json(send)),
        _ => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError".into(),
            "invalid stored send response".into(),
        )),
    }
}

fn render_single_send(start: &RequestStart, outcome: Result<Value, ApiError>) -> Response {
    match outcome {
        Ok(data) => render_success(Some(start), StatusCode::CREATED, data).into_response(),
        Err((status, code, message)) => {
            render_error(Some(start), status, &code, &message).into_response()
        }
    }
}

// Another request may have completed after the first lookup but before
// preparation observed exhausted quota or a changed template.
async fn reconcile_single_send_error(
    state: &ApiState,
    server_id: camelmailer_core::Id,
    idempotency: Option<&IdempotencyRequest>,
    error: ApiError,
) -> Result<Value, ApiError> {
    match cached_send_operation(state, server_id, idempotency).await? {
        Some(response) => single_send_json(&response),
        None => Err(error),
    }
}

fn batch_send_json(response: &SendOperationResult) -> Value {
    let messages = response
        .items
        .iter()
        .map(|item| match item {
            SendOperationItem::Success(send) => {
                json!({ "status": "success", "data": stored_send_json(send) })
            }
            SendOperationItem::Error { code, message } => {
                json!({ "status": "error", "error": { "code": code, "message": message } })
            }
        })
        .collect::<Vec<_>>();
    json!({ "messages": messages })
}

/// Internal one-off send entry point used by platform mail and campaign
/// expansion. Public HTTP handlers add optional idempotency around the same
/// preparation and storage path.
pub(crate) async fn enqueue_send(
    state: &ApiState,
    server: &Server,
    body: SendMessage,
) -> Result<Value, ApiError> {
    let messages = prepare_send(state, server, body, 0).await?;
    let response = store_send_plan(
        state,
        server.id,
        vec![SendPlanItem::Messages(messages)],
        None,
    )
    .await?;
    single_send_json(&response)
}

async fn messages_send(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    headers: HeaderMap,
    Json(body): Json<SendMessage>,
) -> Response {
    let idempotency = match idempotency_request(&headers, "messages.send", &body) {
        Ok(request) => request,
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    };
    match cached_send_operation(&state, server.0.id, idempotency.as_ref()).await {
        Ok(Some(response)) => return render_single_send(&start.0, single_send_json(&response)),
        Ok(None) => {}
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }
    let outcome = match prepare_send(&state, &server.0, body, 0).await {
        Ok(messages) => store_send_plan(
            &state,
            server.0.id,
            vec![SendPlanItem::Messages(messages)],
            idempotency,
        )
        .await
        .and_then(|response| single_send_json(&response)),
        Err(error) => {
            reconcile_single_send_error(&state, server.0.id, idempotency.as_ref(), error).await
        }
    };
    render_single_send(&start.0, outcome)
}

async fn messages_send_batch(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    headers: HeaderMap,
    Json(messages): Json<Vec<SendMessage>>,
) -> Response {
    let idempotency = match idempotency_request(&headers, "messages.send_batch", &messages) {
        Ok(request) => request,
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    };
    match cached_send_operation(&state, server.0.id, idempotency.as_ref()).await {
        Ok(Some(response)) => {
            return render_success(Some(&start.0), StatusCode::OK, batch_send_json(&response))
                .into_response()
        }
        Ok(None) => {}
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }

    let mut plan = Vec::new();
    let mut pending_recipients = 0;
    for message in messages {
        match prepare_send(&state, &server.0, message, pending_recipients).await {
            Ok(messages) => {
                pending_recipients += messages.len() as i64;
                plan.push(SendPlanItem::Messages(messages));
            }
            Err((_, code, message)) => plan.push(SendPlanItem::Error { code, message }),
        }
    }
    match store_send_plan(&state, server.0.id, plan, idempotency).await {
        Ok(response) => render_success(Some(&start.0), StatusCode::OK, batch_send_json(&response))
            .into_response(),
        Err((status, code, message)) => {
            render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }
}

// -------------------------------------------------------------- read APIs

pub(crate) fn message_json(message: &MessageRecord) -> Value {
    json!({
        "id": message.id,
        "token": message.token,
        "scope": message.scope,
        "rcpt_to": message.rcpt_to,
        "mail_from": message.mail_from,
        "subject": message.subject,
        "message_id": message.message_id_header,
        "tag": message.tag,
        "status": message.status,
        "bounce": message.bounce,
        "bounce_for_id": message.bounce_for_id,
        "bounce_correlated_at": message.bounce_correlated_at.map(|t| t.to_rfc3339()),
        "bounce_category": message.bounce_category,
        "spam_status": message.spam_status,
        "spam_score": message.spam_score,
        "held": message.held,
        "threat": message.threat,
        "size": message.size,
        "metadata": message.metadata,
        "stream_id": message.stream_id,
        "campaign_id": message.campaign_id,
        "bypassed": message.bypassed,
        "created_at": message.created_at.to_rfc3339(),
    })
}

pub(crate) fn delivery_json(delivery: &DeliveryRecord) -> Value {
    json!({
        "id": delivery.id,
        "status": delivery.status,
        "details": delivery.details,
        "output": delivery.output,
        "sent_with_ssl": delivery.sent_with_ssl,
        "created_at": delivery.created_at.to_rfc3339(),
    })
}

pub(crate) fn activity_json(event: &ActivityEvent) -> Value {
    json!({
        "ip_address": event.ip_address,
        "user_agent": event.user_agent,
        "url": event.url,
        "created_at": event.created_at.to_rfc3339(),
    })
}

/// Query params for `GET /messages`: pagination plus filters.
#[derive(Debug, Deserialize, Default)]
struct MessageListParams {
    page: Option<u64>,
    per_page: Option<u64>,
    scope: Option<String>,
    status: Option<String>,
    tag: Option<String>,
    query: Option<String>,
    /// Exactly this recipient address (case-insensitive).
    rcpt_to: Option<String>,
    /// Restrict to one message stream (by permalink).
    stream: Option<String>,
    /// Restrict to messages produced by one broadcast campaign (by id).
    campaign_id: Option<i64>,
    /// Only messages created at or after this RFC 3339 instant.
    from: Option<String>,
    /// Only messages created at or before this RFC 3339 instant.
    to: Option<String>,
}

type Instant = chrono::DateTime<chrono::Utc>;

/// Parse the optional `from`/`to` bounds of a message list. Each accepts
/// what `/stats` and `/recipients` accept (an RFC 3339 timestamp); an empty
/// value means no bound. A value that does not parse, or a `from` after
/// `to`, is a 422 `ValidationError`.
fn message_window(
    params: &MessageListParams,
    start: &RequestStart,
) -> Result<(Option<Instant>, Option<Instant>), Response> {
    let parse = |name: &str, value: &Option<String>| -> Result<Option<Instant>, Response> {
        match value.as_deref().filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some(raw) => raw.parse::<Instant>().map(Some).map_err(|_| {
                message_window_error(start, &format!("{name} must be an RFC 3339 timestamp"))
            }),
        }
    };
    let from = parse("from", &params.from)?;
    let to = parse("to", &params.to)?;
    if let (Some(from), Some(to)) = (from, to) {
        if from > to {
            return Err(message_window_error(start, "from must not be after to"));
        }
    }
    Ok((from, to))
}

fn message_window_error(start: &RequestStart, message: &str) -> Response {
    render_error(
        Some(start),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ValidationError",
        message,
    )
    .into_response()
}

/// Resolve an optional `?stream=` permalink to a stream id. `Ok(None)` means
/// "no stream filter"; `Err` is a rendered 404 for an unknown stream.
async fn resolve_stream_filter(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    permalink: &Option<String>,
    start: &RequestStart,
) -> Result<Option<camelmailer_core::Id>, Response> {
    match permalink.as_deref().filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(permalink) => match store.stream_by_permalink(server_id, permalink).await {
            Ok(Some(stream)) => Ok(Some(stream.id)),
            Ok(None) => Err(not_found(start)),
            Err(error) => Err(internal_error(start, &error.to_string())),
        },
    }
}

/// The configured tenant-scoped store, if the API was built with one.
fn server_store(state: &ApiState) -> Option<&Arc<dyn camelmailer_core::ServerStore>> {
    state.server_store.as_ref()
}

/// Minimal HTML escaping for values interpolated into the compliance footer.
fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn storage_unconfigured(start: &RequestStart) -> Response {
    render_error(
        Some(start),
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        "message storage is not configured",
    )
    .into_response()
}

/// `GET /api/v2/server/messages` — the server's messages, filtered + paged.
async fn messages_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<MessageListParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream_id = match resolve_stream_filter(store, server.0.id, &params.stream, &start.0).await
    {
        Ok(stream_id) => stream_id,
        Err(response) => return response,
    };
    let (from, to) = match message_window(&params, &start.0) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let filter = MessageFilter {
        scope: params.scope.filter(|s| !s.is_empty()),
        status: params.status.filter(|s| !s.is_empty()),
        tag: params.tag.filter(|s| !s.is_empty()),
        query: params.query.filter(|s| !s.is_empty()),
        rcpt_to: params.rcpt_to.filter(|s| !s.is_empty()),
        stream_id,
        campaign_id: params.campaign_id.map(|id| id as camelmailer_core::Id),
        from,
        to,
    };
    let messages = match store.messages(server.0.id, &filter).await {
        Ok(messages) => messages,
        Err(error) => {
            return render_error(
                Some(&start.0),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                &error.to_string(),
            )
            .into_response()
        }
    };
    let pagination = PaginationParams {
        page: params.page,
        per_page: params.per_page,
    };
    let result = paginate(&messages, &pagination);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "messages": result.items.iter().map(message_json).collect::<Vec<_>>(),
            "pagination": result.pagination,
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/messages/{id}` — one message plus its deliveries.
async fn message_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let message = match store.message(server.0.id, id).await {
        Ok(Some(message)) => message,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let deliveries = store.deliveries(server.0.id, id).await.unwrap_or_default();
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "message": message_json(&message),
            "deliveries": deliveries.iter().map(delivery_json).collect::<Vec<_>>(),
        }),
    )
    .into_response()
}

/// `POST /api/v2/server/messages/{id}/retry` — send an outgoing message
/// again now. A message waiting for its next attempt is due at once; one that
/// was given up on goes back into the queue. Delivered, bounced and held
/// messages answer 409 `MessageNotRetryable`, a message whose content
/// retention removed 409 `MessageContentPurged`.
async fn message_retry(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.retry_outbound_message(server.0.id, id).await {
        Ok(OutboundRetry::Requeued(message)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "message": message_json(&message), "requeued": true }),
        )
        .into_response(),
        Ok(OutboundRetry::NotFound) => not_found(&start.0),
        Ok(OutboundRetry::NotRetryable { status }) => render_error(
            Some(&start.0),
            StatusCode::CONFLICT,
            "MessageNotRetryable",
            &format!(
                "a message with status {status} is not sent again; only {} messages are",
                RETRYABLE_OUTBOUND_STATUSES.join(", ")
            ),
        )
        .into_response(),
        Ok(OutboundRetry::ContentPurged) => render_error(
            Some(&start.0),
            StatusCode::CONFLICT,
            "MessageContentPurged",
            "the message content was removed by data retention, so it cannot be sent again",
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/messages/{id}/release`: send a held outgoing
/// message after all. It goes back into the queue as a manual release, so
/// the check that held it (the suppression list) does not hold it again.
/// A message that is not held answers 409 `MessageNotHeld`, an incoming one
/// 409 `MessageNotOutgoing`, one whose content retention removed 409
/// `MessageContentPurged`.
async fn message_release(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.release_held_message(server.0.id, id).await {
        Ok(OutboundRelease::Released(message)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "message": message_json(&message), "released": true }),
        )
        .into_response(),
        Ok(OutboundRelease::NotFound) => not_found(&start.0),
        Ok(other) => refused(&start.0, bulk_outcome_release(other)),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `DELETE /api/v2/server/messages/{id}`: delete a held outgoing message
/// with everything recorded for it (deliveries, opens, clicks, tracking
/// tokens, share links). Only held messages are deleted this way: any other
/// message answers 409 `MessageNotHeld` (or `MessageNotOutgoing`), and data
/// retention stays the way to remove the rest.
async fn message_delete(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.delete_held_message(server.0.id, id).await {
        Ok(HeldDeletion::Deleted) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "id": id, "deleted": true }),
        )
        .into_response(),
        Ok(HeldDeletion::NotFound) => not_found(&start.0),
        Ok(other) => refused(&start.0, bulk_outcome_delete(other)),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/messages/{id}/cancel`: cancel the hold on a held
/// outgoing message, as Postal's `cancel_hold` does. The message becomes
/// `HoldCancelled`: it stays in the history with a `HoldCancelled` delivery
/// entry, webhooks get `MessageHoldCancelled`, and it is never sent. That
/// is final; release, delete and retry refuse it afterwards. A message that
/// is not held answers 409 `MessageNotHeld`, an incoming one 409
/// `MessageNotOutgoing`.
async fn message_cancel(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.cancel_held_message(server.0.id, id).await {
        Ok(HoldCancellation::Cancelled(message)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "message": message_json(&message), "hold_cancelled": true }),
        )
        .into_response(),
        Ok(HoldCancellation::NotFound) => not_found(&start.0),
        Ok(other) => refused(&start.0, bulk_outcome_cancel(other)),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// The most messages one bulk request acts on, by id list or by filter.
pub(crate) const BULK_MESSAGE_LIMIT: usize = 500;

/// What a bulk request does to each message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkAction {
    Retry,
    Release,
    Delete,
    Cancel,
}

impl BulkAction {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "retry" => Some(Self::Retry),
            "release" => Some(Self::Release),
            "delete" => Some(Self::Delete),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Release => "release",
            Self::Delete => "delete",
            Self::Cancel => "cancel",
        }
    }

    /// The statuses the action applies to; a status filter must name one.
    fn statuses(self) -> &'static [&'static str] {
        match self {
            Self::Retry => &RETRYABLE_OUTBOUND_STATUSES,
            Self::Release | Self::Delete | Self::Cancel => &["Held"],
        }
    }
}

#[derive(Debug, Deserialize)]
struct BulkMessagesRequest {
    action: Option<String>,
    ids: Option<Vec<i64>>,
    filter: Option<BulkMessagesFilter>,
    /// How many matching messages a filter request acts on (1 to 500).
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct BulkMessagesFilter {
    status: Option<String>,
    /// Continue after this id: the `next_after_id` of the previous request.
    after_id: Option<i64>,
}

/// The result of a bulk action for one message.
#[derive(Debug, PartialEq)]
enum BulkItemOutcome {
    Done,
    Skipped {
        reason: &'static str,
        message: String,
    },
}

fn skipped(reason: &'static str, message: impl Into<String>) -> BulkItemOutcome {
    BulkItemOutcome::Skipped {
        reason,
        message: message.into(),
    }
}

const NOT_OUTGOING_MESSAGE: &str =
    "an incoming message is handled under /inbound/{id}/retry and /inbound/{id}/bypass";
const CONTENT_PURGED_MESSAGE: &str =
    "the message content was removed by data retention, so it cannot be sent again";

fn not_held_message(status: &str) -> String {
    format!("a message with status {status} is not held")
}

fn bulk_outcome_retry(outcome: OutboundRetry) -> BulkItemOutcome {
    match outcome {
        OutboundRetry::Requeued(_) => BulkItemOutcome::Done,
        OutboundRetry::NotFound => skipped("NotFound", "no outgoing message with this id"),
        OutboundRetry::NotRetryable { status } => skipped(
            "MessageNotRetryable",
            format!(
                "a message with status {status} is not sent again; only {} messages are",
                RETRYABLE_OUTBOUND_STATUSES.join(", ")
            ),
        ),
        OutboundRetry::ContentPurged => skipped("MessageContentPurged", CONTENT_PURGED_MESSAGE),
    }
}

fn bulk_outcome_release(outcome: OutboundRelease) -> BulkItemOutcome {
    match outcome {
        OutboundRelease::Released(_) => BulkItemOutcome::Done,
        OutboundRelease::NotFound => skipped("NotFound", "no message with this id"),
        OutboundRelease::Incoming => skipped("MessageNotOutgoing", NOT_OUTGOING_MESSAGE),
        OutboundRelease::NotHeld { status } => skipped("MessageNotHeld", not_held_message(&status)),
        OutboundRelease::ContentPurged => skipped("MessageContentPurged", CONTENT_PURGED_MESSAGE),
    }
}

fn bulk_outcome_delete(outcome: HeldDeletion) -> BulkItemOutcome {
    match outcome {
        HeldDeletion::Deleted => BulkItemOutcome::Done,
        HeldDeletion::NotFound => skipped("NotFound", "no message with this id"),
        HeldDeletion::Incoming => skipped("MessageNotOutgoing", NOT_OUTGOING_MESSAGE),
        HeldDeletion::NotHeld { status } => skipped("MessageNotHeld", not_held_message(&status)),
    }
}

fn bulk_outcome_cancel(outcome: HoldCancellation) -> BulkItemOutcome {
    match outcome {
        HoldCancellation::Cancelled(_) => BulkItemOutcome::Done,
        HoldCancellation::NotFound => skipped("NotFound", "no message with this id"),
        HoldCancellation::Incoming => skipped("MessageNotOutgoing", NOT_OUTGOING_MESSAGE),
        HoldCancellation::NotHeld { status } => {
            skipped("MessageNotHeld", not_held_message(&status))
        }
    }
}

/// Apply `action` to one message. Every message is its own transaction, so
/// one that fails does not undo the others.
async fn apply_bulk_action(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    action: BulkAction,
    id: i64,
) -> BulkItemOutcome {
    let outcome = match action {
        BulkAction::Retry => store
            .retry_outbound_message(server_id, id)
            .await
            .map(bulk_outcome_retry),
        BulkAction::Release => store
            .release_held_message(server_id, id)
            .await
            .map(bulk_outcome_release),
        BulkAction::Delete => store
            .delete_held_message(server_id, id)
            .await
            .map(bulk_outcome_delete),
        BulkAction::Cancel => store
            .cancel_held_message(server_id, id)
            .await
            .map(bulk_outcome_cancel),
    };
    outcome.unwrap_or_else(|error| skipped("InternalServerError", error.to_string()))
}

/// The 409 a single-message endpoint answers for a message it refused.
fn refused(start: &RequestStart, outcome: BulkItemOutcome) -> Response {
    match outcome {
        BulkItemOutcome::Skipped { reason, message } => {
            render_error(Some(start), StatusCode::CONFLICT, reason, &message).into_response()
        }
        BulkItemOutcome::Done => internal_error(start, "unexpected outcome"),
    }
}

fn bulk_validation_error(start: &RequestStart, message: &str) -> Response {
    render_error(
        Some(start),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ValidationError",
        message,
    )
    .into_response()
}

/// `POST /api/v2/server/messages/bulk`: retry, release, delete or cancel many
/// outgoing messages at once. The body names an `action` and either `ids`
/// (at most 500) or a `filter` with a `status` the action applies to; a
/// filter request acts on at most `limit` (default and cap 500) matching
/// messages in id order and answers `more` and `next_after_id` to continue
/// with. Each message is handled on its own and reported as `done` or
/// `skipped` with the reason the single-message endpoint would give.
async fn messages_bulk(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Json(body): Json<BulkMessagesRequest>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(action) = body.action.as_deref().and_then(BulkAction::parse) else {
        return bulk_validation_error(
            &start.0,
            "action must be one of retry, release, delete, cancel",
        );
    };

    let (ids, more) = match (body.ids, body.filter) {
        (Some(_), Some(_)) => {
            return bulk_validation_error(&start.0, "give either ids or filter, not both");
        }
        (None, None) => {
            return bulk_validation_error(&start.0, "give ids or a filter");
        }
        (Some(ids), None) => {
            if ids.is_empty() {
                return bulk_validation_error(&start.0, "ids must not be empty");
            }
            if ids.len() > BULK_MESSAGE_LIMIT {
                return bulk_validation_error(
                    &start.0,
                    &format!("at most {BULK_MESSAGE_LIMIT} ids per request"),
                );
            }
            let mut seen = std::collections::HashSet::new();
            let ids: Vec<i64> = ids.into_iter().filter(|id| seen.insert(*id)).collect();
            (ids, false)
        }
        (None, Some(filter)) => {
            let allowed = action.statuses();
            let Some(status) = filter
                .status
                .filter(|status| allowed.contains(&status.as_str()))
            else {
                return bulk_validation_error(
                    &start.0,
                    &format!(
                        "filter.status must be one of {} for {}",
                        allowed.join(", "),
                        action.name()
                    ),
                );
            };
            let limit = match body.limit {
                None => BULK_MESSAGE_LIMIT as i64,
                Some(limit) if (1..=BULK_MESSAGE_LIMIT as i64).contains(&limit) => limit,
                Some(_) => {
                    return bulk_validation_error(
                        &start.0,
                        &format!("limit must be between 1 and {BULK_MESSAGE_LIMIT}"),
                    );
                }
            };
            // One more than the limit tells whether anything is left after
            // this request.
            let mut ids = match store
                .outgoing_message_ids(
                    server.0.id,
                    &status,
                    filter.after_id.unwrap_or(0),
                    limit + 1,
                )
                .await
            {
                Ok(ids) => ids,
                Err(error) => return internal_error(&start.0, &error.to_string()),
            };
            let more = ids.len() as i64 > limit;
            ids.truncate(limit as usize);
            (ids, more)
        }
    };

    let mut results = Vec::with_capacity(ids.len());
    let (mut done, mut skipped_count) = (0, 0);
    for id in &ids {
        match apply_bulk_action(store, server.0.id, action, *id).await {
            BulkItemOutcome::Done => {
                done += 1;
                results.push(json!({ "id": id, "result": "done" }));
            }
            BulkItemOutcome::Skipped { reason, message } => {
                skipped_count += 1;
                results.push(json!({
                    "id": id,
                    "result": "skipped",
                    "reason": reason,
                    "message": message,
                }));
            }
        }
    }
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "action": action.name(),
            "results": results,
            "done": done,
            "skipped": skipped_count,
            "more": more,
            "next_after_id": if more { ids.last().copied() } else { None },
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/messages/{id}/deliveries`.
async fn message_deliveries(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    if !message_exists(store, server.0.id, id).await {
        return not_found(&start.0);
    }
    match store.deliveries(server.0.id, id).await {
        Ok(deliveries) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "deliveries": deliveries.iter().map(delivery_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/messages/{id}/opens`.
async fn message_opens(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    if !message_exists(store, server.0.id, id).await {
        return not_found(&start.0);
    }
    match store.opens(server.0.id, id).await {
        Ok(opens) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "opens": opens.iter().map(activity_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/messages/{id}/clicks`.
async fn message_clicks(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    if !message_exists(store, server.0.id, id).await {
        return not_found(&start.0);
    }
    match store.clicks(server.0.id, id).await {
        Ok(clicks) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "clicks": clicks.iter().map(activity_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/messages/{id}/raw` — the raw MIME, base64-encoded.
/// Returns 404 when the server is in privacy mode (raw content withheld).
async fn message_raw(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let message = match store.message(server.0.id, id).await {
        Ok(Some(message)) => message,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if server.0.privacy_mode {
        return render_error(
            Some(&start.0),
            StatusCode::NOT_FOUND,
            "NotAvailable",
            "Raw message content is not retained in privacy mode",
        )
        .into_response();
    }
    let raw = base64::engine::general_purpose::STANDARD.encode(&message.raw_message);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({ "raw_message": raw }),
    )
    .into_response()
}

async fn message_exists(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    id: i64,
) -> bool {
    matches!(store.message(server_id, id).await, Ok(Some(_)))
}

// --------------------------------------------------------- share links

#[derive(Debug, Deserialize, Default)]
struct CreateShare {
    expires_in_hours: Option<i64>,
}

/// `POST /api/v2/server/messages/{id}/share` — create a public share link
/// for one message (Resend-style). The token is random, returned exactly
/// once inside the URL, and stored only as a SHA-256 hash; the public
/// lookup goes through the hash. Default expiry 48 h, maximum 168 h.
async fn message_share_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
    body: Option<Json<CreateShare>>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let expires_in_hours = body
        .and_then(|Json(b)| b.expires_in_hours)
        .unwrap_or(crate::share::DEFAULT_SHARE_EXPIRY_HOURS);
    if !(1..=crate::share::MAX_SHARE_EXPIRY_HOURS).contains(&expires_in_hours) {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!(
                "expires_in_hours must be between 1 and {}",
                crate::share::MAX_SHARE_EXPIRY_HOURS
            ),
        )
        .into_response();
    }
    // server-scoped: only a message of THIS server can be shared
    if !message_exists(store, server.0.id, id).await {
        return not_found(&start.0);
    }

    let token = camelmailer_core::auth::generate_auth_token();
    let expires_at = chrono::Utc::now() + chrono::Duration::hours(expires_in_hours);
    let share = match store
        .create_message_share(camelmailer_core::NewMessageShare {
            server_id: server.0.id,
            message_id: id,
            token_hash: camelmailer_core::auth::hash_token(&token),
            expires_at,
        })
        .await
    {
        Ok(share) => share,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };

    let base = state
        .config
        .auth
        .frontend_url
        .as_deref()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    render_success(
        Some(&start.0),
        StatusCode::CREATED,
        json!({
            "url": format!("{base}/share/m/{token}"),
            "expires_at": share.expires_at.to_rfc3339(),
        }),
    )
    .into_response()
}

// ------------------------------------------------------------- insights

/// `GET /api/v2/server/messages/{id}/insights` — the deliverability rule
/// catalog evaluated for one message (see [`crate::insights`]).
async fn message_insights(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let message = match store.message(server.0.id, id).await {
        Ok(Some(message)) => message,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let checks = crate::insights::evaluate(&state, &server.0, &message).await;
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "generated_at": chrono::Utc::now().to_rfc3339(),
            "checks": checks.iter().map(|check| check.json()).collect::<Vec<_>>(),
        }),
    )
    .into_response()
}

// -------------------------------------------------------- stats + bounces

/// Query params for `GET /stats`: an optional `created_at` time window
/// plus an optional tag to scope every counter to.
#[derive(Debug, Deserialize, Default)]
pub(crate) struct StatsParams {
    pub(crate) from: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) to: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) tag: Option<String>,
}

pub(crate) fn stats_json(stats: &camelmailer_core::MessageStats) -> Value {
    json!({
        "total": stats.total,
        "incoming": stats.incoming,
        "outgoing": stats.outgoing,
        "sent": stats.sent,
        "held": stats.held,
        "soft_fail": stats.soft_fail,
        "hard_fail": stats.hard_fail,
        "bounced": stats.bounced,
        "pending": stats.pending,
        "opens": stats.opens,
        "unique_opens": stats.unique_opens,
        "clicks": stats.clicks,
        "unique_clicks": stats.unique_clicks,
        "bounces": {
            "hard": stats.bounces_hard,
            "soft": stats.bounces_soft,
            "undetermined": stats.bounces_undetermined,
        },
    })
}

/// `GET /api/v2/server/stats` — aggregate message + engagement counters.
async fn stats_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<StatsParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let filter = camelmailer_core::StatsFilter {
        from: params.from,
        to: params.to,
        tag: params.tag.filter(|t| !t.is_empty()),
    };
    match store.message_stats(server.0.id, &filter).await {
        Ok(stats) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "stats": stats_json(&stats) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/stats/deliveries` — pending outbound queue depth.
async fn delivery_stats_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.delivery_stats(server.0.id).await {
        Ok(stats) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({
                "queued": stats.queued,
                "domains": stats.domains.iter().map(|d| json!({
                    "domain": d.domain,
                    "queued": d.count,
                })).collect::<Vec<_>>(),
            }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/bounces` — bounced messages, filtered + paged.
async fn bounces_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<MessageListParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let (from, to) = match message_window(&params, &start.0) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let filter = MessageFilter {
        scope: params.scope.filter(|s| !s.is_empty()),
        status: params.status.filter(|s| !s.is_empty()),
        tag: params.tag.filter(|s| !s.is_empty()),
        query: params.query.filter(|s| !s.is_empty()),
        rcpt_to: params.rcpt_to.filter(|s| !s.is_empty()),
        stream_id: None,
        campaign_id: None,
        from,
        to,
    };
    let bounces = match store.bounces(server.0.id, &filter).await {
        Ok(bounces) => bounces,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let pagination = PaginationParams {
        page: params.page,
        per_page: params.per_page,
    };
    let result = paginate(&bounces, &pagination);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "bounces": result.items.iter().map(message_json).collect::<Vec<_>>(),
            "pagination": result.pagination,
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/bounces/{id}` — one bounced message.
async fn bounce_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.bounce(server.0.id, id).await {
        Ok(Some(bounce)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "bounce": message_json(&bounce) }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

// ------------------------------------------------------------------ tags

/// How far back `GET /tags` looks, in days.
const TAG_WINDOW_DAYS: i64 = 30;

/// `GET /api/v2/server/tags` — the tags used by the server's messages in
/// the last 30 days, with counts, most used first. Tenant-scoped (RLS).
async fn tags_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let since = chrono::Utc::now() - chrono::Duration::days(TAG_WINDOW_DAYS);
    match store.tags(server.0.id, since).await {
        Ok(tags) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({
                "tags": tags.iter().map(|t| json!({
                    "tag": t.tag,
                    "count": t.count,
                })).collect::<Vec<_>>(),
            }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

// ------------------------------------------------------- API request log

/// Log one authenticated request to the API request log (the Resend
/// `/logs` pattern): method, path without the query string, status code,
/// duration and a truncated user agent — never bodies, keys or query
/// strings. The write happens fire-and-forget on a background task, so it
/// can neither slow down nor fail the request.
async fn request_log_middleware(
    State(state): State<Arc<ApiState>>,
    request: Request,
    next: Next,
) -> Response {
    let start = request.extensions().get::<RequestStart>().copied();
    let context = request
        .extensions()
        .get::<camelmailer_core::ServerContext>()
        .copied();
    let method = request.method().to_string();
    // inside the nested router the URI is stripped of `/api/v2/server`;
    // OriginalUri restores the full request path
    let path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|uri| uri.path().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let user_agent = request
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(|ua| ua.chars().take(255).collect::<String>())
        .filter(|ua| !ua.is_empty());

    let response = next.run(request).await;

    if let (Some(camelmailer_core::ServerContext(server_id)), Some(store)) =
        (context, state.server_store.clone())
    {
        let entry = camelmailer_core::NewApiRequest {
            server_id,
            method,
            path,
            status_code: response.status().as_u16() as i32,
            duration_ms: start
                .map(|start| start.0.elapsed().as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0),
            user_agent,
        };
        tokio::spawn(async move {
            if let Err(error) = store.record_api_request(entry).await {
                tracing::warn!(%error, "failed to write the API request log");
            }
        });
    }
    response
}

/// Query params for `GET /logs`: pagination plus status-class, method and
/// time-window filters.
#[derive(Debug, Deserialize, Default)]
struct LogsParams {
    page: Option<u64>,
    per_page: Option<u64>,
    /// Status-code class: `2xx`, `3xx`, `4xx` or `5xx`.
    status: Option<String>,
    method: Option<String>,
    from: Option<chrono::DateTime<chrono::Utc>>,
    to: Option<chrono::DateTime<chrono::Utc>>,
}

/// Parse a `status=` class filter (`"2xx"`, `"4xx"`, …; the bare digit is
/// accepted too). `None` = invalid.
fn parse_status_class(value: &str) -> Option<i32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1xx" | "1" => Some(1),
        "2xx" | "2" => Some(2),
        "3xx" | "3" => Some(3),
        "4xx" | "4" => Some(4),
        "5xx" | "5" => Some(5),
        _ => None,
    }
}

fn api_request_json(request: &camelmailer_core::ApiRequestRecord) -> Value {
    json!({
        "id": request.id,
        "method": request.method,
        "path": request.path,
        "status_code": request.status_code,
        "duration_ms": request.duration_ms,
        "user_agent": request.user_agent,
        "created_at": request.created_at.to_rfc3339(),
    })
}

/// `GET /api/v2/server/logs` — the server's request log, filtered + paged,
/// newest first.
async fn logs_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<LogsParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let status_class = match params.status.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(value) => match parse_status_class(value) {
            Some(class) => Some(class),
            None => {
                return render_error(
                    Some(&start.0),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError",
                    &format!("Status class {value:?} is not valid (use 2xx, 3xx, 4xx or 5xx)"),
                )
                .into_response()
            }
        },
    };
    let filter = camelmailer_core::ApiRequestFilter {
        status_class,
        method: params.method.filter(|m| !m.is_empty()),
        from: params.from,
        to: params.to,
    };
    let requests = match store.api_requests(server.0.id, &filter).await {
        Ok(requests) => requests,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let pagination = PaginationParams {
        page: params.page,
        per_page: params.per_page,
    };
    let result = paginate(&requests, &pagination);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "requests": result.items.iter().map(api_request_json).collect::<Vec<_>>(),
            "pagination": result.pagination,
        }),
    )
    .into_response()
}

fn not_found(start: &RequestStart) -> Response {
    render_error(
        Some(start),
        StatusCode::NOT_FOUND,
        "NotFound",
        "Resource not found",
    )
    .into_response()
}

fn internal_error(start: &RequestStart, message: &str) -> Response {
    render_error(
        Some(start),
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        message,
    )
    .into_response()
}

// ---------------------------------------------------- inbound management

/// `GET /api/v2/server/inbound` — incoming messages, filtered + paged.
async fn inbound_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<MessageListParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream_id = match resolve_stream_filter(store, server.0.id, &params.stream, &start.0).await
    {
        Ok(stream_id) => stream_id,
        Err(response) => return response,
    };
    let (from, to) = match message_window(&params, &start.0) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let filter = MessageFilter {
        scope: None, // forced to incoming by the store
        status: params.status.filter(|s| !s.is_empty()),
        tag: params.tag.filter(|s| !s.is_empty()),
        query: params.query.filter(|s| !s.is_empty()),
        rcpt_to: params.rcpt_to.filter(|s| !s.is_empty()),
        stream_id,
        campaign_id: None,
        from,
        to,
    };
    let messages = match store.inbound_messages(server.0.id, &filter).await {
        Ok(messages) => messages,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let pagination = PaginationParams {
        page: params.page,
        per_page: params.per_page,
    };
    let result = paginate(&messages, &pagination);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "inbound": result.items.iter().map(message_json).collect::<Vec<_>>(),
            "pagination": result.pagination,
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/inbound/{id}` — one incoming message.
async fn inbound_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.inbound_message(server.0.id, id).await {
        Ok(Some(message)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "message": message_json(&message) }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/inbound/{id}/bypass` — re-queue, bypassing rules.
async fn inbound_bypass(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    requeue(&state, &start.0, server.0.id, id, true).await
}

/// `POST /api/v2/server/inbound/{id}/retry` — re-queue for processing.
async fn inbound_retry(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    requeue(&state, &start.0, server.0.id, id, false).await
}

async fn requeue(
    state: &ApiState,
    start: &RequestStart,
    server_id: camelmailer_core::Id,
    id: i64,
    bypass: bool,
) -> Response {
    let store = match server_store(state) {
        Some(store) => store,
        None => return storage_unconfigured(start),
    };
    let result = if bypass {
        store.bypass_message(server_id, id).await
    } else {
        store.retry_message(server_id, id).await
    };
    match result {
        Ok(Some(message)) => render_success(
            Some(start),
            StatusCode::OK,
            json!({ "message": message_json(&message), "requeued": true }),
        )
        .into_response(),
        Ok(None) => not_found(start),
        Err(error) => internal_error(start, &error.to_string()),
    }
}

// ------------------------------------------------------- message streams

fn stream_json(stream: &MessageStream) -> Value {
    json!({
        "id": stream.id,
        "uuid": stream.uuid,
        "name": stream.name,
        "permalink": stream.permalink,
        "stream_type": stream.stream_type,
        "archived": stream.archived,
        "ip_pool_id": stream.ip_pool_id,
    })
}

fn valid_stream_type(stream_type: &str) -> bool {
    matches!(stream_type, "transactional" | "broadcast" | "inbound")
}

/// `GET /api/v2/server/streams`.
async fn streams_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.list_streams(server.0.id).await {
        Ok(streams) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "streams": streams.iter().map(stream_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct CreateStream {
    name: Option<String>,
    permalink: Option<String>,
    stream_type: Option<String>,
    /// IP pool the stream sources outbound mail from (`None` = the server's
    /// pool). Accepted as-is; the FK enforces it references a real pool.
    ip_pool_id: Option<camelmailer_core::Id>,
}

/// `POST /api/v2/server/streams`.
async fn streams_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Json(body): Json<CreateStream>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(name) = body.name.filter(|n| !n.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: name",
        )
        .into_response();
    };
    let stream_type = body.stream_type.unwrap_or_else(|| "transactional".into());
    if !valid_stream_type(&stream_type) {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!("Stream type {stream_type:?} is not valid"),
        )
        .into_response();
    }
    let permalink = body
        .permalink
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| permalink_from(&name));

    match store
        .create_stream(NewStream {
            server_id: server.0.id,
            name,
            permalink,
            stream_type,
            ip_pool_id: body.ip_pool_id,
        })
        .await
    {
        Ok(stream) => render_success(
            Some(&start.0),
            StatusCode::CREATED,
            json!({ "stream": stream_json(&stream) }),
        )
        .into_response(),
        Err(camelmailer_core::StoreError::Conflict(message)) => render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &message,
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/streams/{permalink}`.
async fn stream_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.stream_by_permalink(server.0.id, &permalink).await {
        Ok(Some(stream)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "stream": stream_json(&stream) }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// Distinguish an omitted key from an explicit `null` for a nullable update
/// field: absent → `None` (leave unchanged), `null` → `Some(None)` (clear),
/// value → `Some(Some(v))` (set). Serde otherwise collapses `null` to the
/// outer `None`, making "clear" impossible.
fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

#[derive(Debug, Deserialize, Default)]
struct UpdateStream {
    name: Option<String>,
    stream_type: Option<String>,
    archived: Option<bool>,
    /// Present (value or `null`) sets/clears the stream's IP pool; omitted
    /// leaves it unchanged.
    #[serde(default, deserialize_with = "double_option")]
    ip_pool_id: Option<Option<camelmailer_core::Id>>,
}

/// `PATCH /api/v2/server/streams/{permalink}`.
async fn stream_update(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<UpdateStream>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let mut stream = match store.stream_by_permalink(server.0.id, &permalink).await {
        Ok(Some(stream)) => stream,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if let Some(name) = body.name.filter(|n| !n.is_empty()) {
        stream.name = name;
    }
    if let Some(stream_type) = body.stream_type {
        if !valid_stream_type(&stream_type) {
            return render_error(
                Some(&start.0),
                StatusCode::UNPROCESSABLE_ENTITY,
                "ValidationError",
                &format!("Stream type {stream_type:?} is not valid"),
            )
            .into_response();
        }
        stream.stream_type = stream_type;
    }
    if let Some(archived) = body.archived {
        stream.archived = archived;
    }
    if let Some(ip_pool_id) = body.ip_pool_id {
        stream.ip_pool_id = ip_pool_id;
    }
    match store.update_stream(stream).await {
        Ok(stream) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "stream": stream_json(&stream) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/streams/{permalink}/archive`.
async fn stream_archive(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let mut stream = match store.stream_by_permalink(server.0.id, &permalink).await {
        Ok(Some(stream)) => stream,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    stream.archived = true;
    match store.update_stream(stream).await {
        Ok(stream) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "stream": stream_json(&stream) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

// ----------------------------------------------------------- subscribers

fn subscription_json(subscription: &camelmailer_core::Subscription) -> Value {
    json!({
        "id": subscription.id,
        "address": subscription.address,
        "status": subscription.status,
        "created_at": subscription.created_at,
    })
}

/// Resolve a stream by permalink or render a 404. Shared by the subscriber
/// endpoints, which are all scoped to one stream.
async fn resolve_stream(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    permalink: &str,
    start: &RequestStart,
) -> Result<MessageStream, Response> {
    match store.stream_by_permalink(server_id, permalink).await {
        Ok(Some(stream)) => Ok(stream),
        Ok(None) => Err(not_found(start)),
        Err(error) => Err(internal_error(start, &error.to_string())),
    }
}

/// `GET /api/v2/server/streams/{permalink}/subscribers`.
async fn subscribers_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    match store.list_subscriptions(server.0.id, stream.id).await {
        Ok(subscriptions) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({
                "subscribers": subscriptions.iter().map(subscription_json).collect::<Vec<_>>()
            }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct CreateSubscriber {
    address: Option<String>,
    status: Option<String>,
}

/// `POST /api/v2/server/streams/{permalink}/subscribers`.
async fn subscribers_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<CreateSubscriber>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(address) = body.address.filter(|a| !a.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: address",
        )
        .into_response();
    };
    let status = body.status.unwrap_or_else(|| "subscribed".into());
    if !matches!(status.as_str(), "subscribed" | "unsubscribed") {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!("Subscription status {status:?} is not valid"),
        )
        .into_response();
    }
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    match store
        .upsert_subscription(server.0.id, stream.id, &address, &status)
        .await
    {
        Ok(subscription) => render_success(
            Some(&start.0),
            StatusCode::CREATED,
            json!({ "subscriber": subscription_json(&subscription) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `DELETE /api/v2/server/streams/{permalink}/subscribers/{address}`.
async fn subscribers_delete(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path((permalink, address)): Path<(String, String)>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    match store
        .remove_subscription(server.0.id, stream.id, &address)
        .await
    {
        Ok(removed) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "deleted": removed }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// Cap on recipients processed by one campaign-send request; subscribers
/// beyond this are reported as `skipped` (not queued).
const CAMPAIGN_RECIPIENT_CAP: usize = 1000;

#[derive(Debug, Deserialize)]
struct CampaignSend {
    /// Same shape as a normal send minus `to`; `from` is a bare address.
    from: Option<String>,
    subject: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    /// Optional template to render for every recipient (like a templated send).
    template: Option<String>,
    template_model: Option<Value>,
}

/// `POST /api/v2/server/streams/{permalink}/send` — send the same content to
/// every currently-subscribed address of a broadcast stream. Each recipient
/// goes through the identical broadcast send path as a one-off send (opt-in
/// gate, per-recipient unsubscribe token + `List-Unsubscribe`, CAN-SPAM
/// footer) by reusing [`enqueue_send`] once per address. Synchronous; capped
/// at [`CAMPAIGN_RECIPIENT_CAP`] recipients per request.
async fn campaign_send(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<CampaignSend>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    if stream.stream_type != "broadcast" {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "campaigns can only be sent on a broadcast stream",
        )
        .into_response();
    }

    // Resolve the content once: an inline body, or a rendered template folded
    // over any inline fallbacks (same precedence as a templated send).
    let (subject, html_body, text_body) = match body.template.filter(|t| !t.is_empty()) {
        Some(permalink) => {
            let template = match store.template_by_permalink(server.0.id, &permalink).await {
                Ok(Some(template)) => template,
                Ok(None) => {
                    return render_error(
                        Some(&start.0),
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "ValidationError",
                        &format!("Message template {permalink:?} does not exist"),
                    )
                    .into_response()
                }
                Err(error) => return internal_error(&start.0, &error.to_string()),
            };
            let model = body.template_model.unwrap_or_else(|| json!({}));
            match render_templated(store, server.0.id, &template, &model).await {
                Ok((subject, html_body, text_body)) => (
                    subject.or(body.subject),
                    html_body.or(body.html_body),
                    text_body.or(body.text_body),
                ),
                Err((status, code, message)) => {
                    return render_error(Some(&start.0), status, &code, &message).into_response()
                }
            }
        }
        None => (body.subject, body.html_body, body.text_body),
    };

    let subscribed: Vec<String> = match store.list_subscriptions(server.0.id, stream.id).await {
        Ok(subscriptions) => subscriptions
            .into_iter()
            .filter(|s| s.status == "subscribed")
            .map(|s| s.address)
            .collect(),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let skipped = subscribed.len().saturating_sub(CAMPAIGN_RECIPIENT_CAP);

    let mut queued = 0u64;
    for address in subscribed.into_iter().take(CAMPAIGN_RECIPIENT_CAP) {
        // Build a fresh per-recipient send that reuses the broadcast path.
        let message = SendMessage {
            from: body.from.clone().map(AddressOrString::String),
            to: vec![AddressOrString::String(address)],
            subject: subject.clone(),
            html_body: html_body.clone(),
            text_body: text_body.clone(),
            stream: Some(permalink.clone()),
            ..Default::default()
        };
        match enqueue_send(&state, &server.0, message).await {
            Ok(_) => queued += 1,
            Err((status, code, message)) => {
                return render_error(Some(&start.0), status, &code, &message).into_response()
            }
        }
    }

    render_success(
        Some(&start.0),
        StatusCode::CREATED,
        json!({ "queued": queued, "skipped": skipped }),
    )
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ImportSubscribers {
    #[serde(default)]
    addresses: Vec<String>,
}

/// `POST /api/v2/server/streams/{permalink}/subscribers/import` — bulk-upsert
/// addresses as `subscribed`, skipping blanks and duplicates within the
/// request. Returns how many were upserted and the subscriber count after.
async fn subscribers_import(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<ImportSubscribers>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    let mut seen = std::collections::HashSet::new();
    let mut added = 0u64;
    for address in &body.addresses {
        let address = address.trim();
        if address.is_empty() || !seen.insert(address.to_string()) {
            continue;
        }
        match store
            .upsert_subscription(server.0.id, stream.id, address, "subscribed")
            .await
        {
            Ok(_) => added += 1,
            Err(error) => return internal_error(&start.0, &error.to_string()),
        }
    }
    let total = match store.list_subscriptions(server.0.id, stream.id).await {
        Ok(subscriptions) => subscriptions.len(),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({ "added": added, "total": total }),
    )
    .into_response()
}

/// `POST /api/v2/server/streams/{permalink}/subscribers/{address}/complaint` —
/// record a manual spam complaint: stream-scoped `complaint` suppression plus
/// flipping the subscription to `unsubscribed`. Idempotent.
async fn subscriber_complaint(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path((permalink, address)): Path<(String, String)>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    match store
        .record_complaint(server.0.id, stream.id, &address)
        .await
    {
        Ok(subscription) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "subscriber": subscription_json(&subscription) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

// ------------------------------------------------------------ campaigns

/// How many recipients the async expansion processes between progress writes.
const CAMPAIGN_BATCH_SIZE: usize = 200;

fn campaign_json(campaign: &Campaign) -> Value {
    json!({
        "id": campaign.id,
        "stream_id": campaign.stream_id,
        "name": campaign.name,
        "subject": campaign.subject,
        "from": campaign.from_address,
        "html_body": campaign.html_body,
        "text_body": campaign.text_body,
        "status": campaign.status,
        "total": campaign.total,
        "sent": campaign.sent,
        "scheduled_at": campaign.scheduled_at,
        "created_at": campaign.created_at,
        "completed_at": campaign.completed_at,
    })
}

/// [`campaign_json`] enriched with the audience stream's `permalink`/`name` so
/// the server-level campaign endpoints can show the target without a second
/// lookup. `stream` is the campaign's resolved stream (may be absent if it was
/// archived away).
fn campaign_json_with_stream(campaign: &Campaign, stream: Option<&MessageStream>) -> Value {
    let mut value = campaign_json(campaign);
    let object = value.as_object_mut().expect("campaign_json is an object");
    object.insert(
        "stream".into(),
        json!({
            "permalink": stream.map(|s| s.permalink.clone()),
            "name": stream.map(|s| s.name.clone()),
        }),
    );
    value
}

fn campaign_stats_json(stats: &CampaignStats) -> Value {
    json!({
        "total": stats.total,
        "sent": stats.sent,
        "delivered": stats.delivered,
        "failed": stats.failed,
        "opened": stats.opened,
        "clicked": stats.clicked,
        "unsubscribed": stats.unsubscribed,
    })
}

#[derive(Debug, Deserialize)]
struct CreateCampaign {
    name: Option<String>,
    /// Bare From address (the broadcast path authorizes its domain/sender).
    from: Option<String>,
    subject: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
}

/// Expand a broadcast campaign into one message per subscriber. Factored out
/// of [`campaigns_create`] so the handler can `tokio::spawn` it (production)
/// while a test can await it directly: it iterates the stream's currently
/// `subscribed` addresses in batches, sends each through the shared broadcast
/// path ([`enqueue_send`]) with the campaign's content, attributes the stored
/// message to the campaign, advances `sent` per batch, and finally marks the
/// campaign `sent` + `completed_at`.
///
/// Resilient by design: a single recipient whose send fails is logged and
/// skipped; only a fatal error (subscriber lookup) marks the campaign
/// `failed`. Owns its arguments so it is `'static` for the spawn.
pub(crate) async fn expand_campaign(
    state: Arc<ApiState>,
    server: Server,
    campaign: Campaign,
    permalink: String,
) {
    let Some(store) = state.server_store.clone() else {
        return;
    };
    let subscribed: Vec<String> = match store
        .list_subscriptions(server.id, campaign.stream_id)
        .await
    {
        Ok(subscriptions) => subscriptions
            .into_iter()
            .filter(|s| s.status == "subscribed")
            .map(|s| s.address)
            .collect(),
        Err(error) => {
            tracing::error!(%error, campaign_id = campaign.id, "campaign expansion could not list subscribers");
            let _ = store
                .set_campaign_progress(
                    server.id,
                    campaign.id,
                    0,
                    "failed",
                    Some(chrono::Utc::now()),
                )
                .await;
            return;
        }
    };

    let mut sent = 0i64;
    for batch in subscribed.chunks(CAMPAIGN_BATCH_SIZE) {
        for address in batch {
            let message = SendMessage {
                from: campaign.from_address.clone().map(AddressOrString::String),
                to: vec![AddressOrString::String(address.clone())],
                subject: campaign.subject.clone(),
                html_body: campaign.html_body.clone(),
                text_body: campaign.text_body.clone(),
                stream: Some(permalink.clone()),
                ..Default::default()
            };
            match enqueue_send(&state, &server, message).await {
                Ok(data) => {
                    if let Some(id) = data.get("message_id").and_then(Value::as_i64) {
                        if let Err(error) =
                            store.set_message_campaign(server.id, id, campaign.id).await
                        {
                            tracing::warn!(%error, campaign_id = campaign.id, message_id = id, "could not attribute message to campaign");
                        }
                    }
                    sent += 1;
                }
                Err((_, code, message)) => {
                    tracing::warn!(%code, %message, %address, campaign_id = campaign.id, "campaign recipient send failed; skipping");
                }
            }
        }
        // Advance progress after each batch so a poller sees the campaign move.
        let _ = store
            .set_campaign_progress(server.id, campaign.id, sent, "sending", None)
            .await;
    }

    if let Err(error) = store
        .set_campaign_progress(
            server.id,
            campaign.id,
            sent,
            "sent",
            Some(chrono::Utc::now()),
        )
        .await
    {
        tracing::error!(%error, campaign_id = campaign.id, "could not finalize campaign");
    }
}

/// `POST /api/v2/server/streams/{permalink}/campaigns` — create a campaign on
/// a broadcast stream and expand it asynchronously. The request records the
/// campaign (status `sending`, `total` = current subscriber count), spawns the
/// batch expansion, and returns the campaign immediately (201) without
/// blocking on the recipient list.
async fn campaigns_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<CreateCampaign>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    if stream.stream_type != "broadcast" {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "campaigns can only be created on a broadcast stream",
        )
        .into_response();
    }
    let Some(from) = body.from.filter(|f| !f.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: from",
        )
        .into_response();
    };

    // Snapshot the subscriber count for the campaign total. The expansion
    // re-reads the list itself (it must not block this request).
    let total = match store.list_subscriptions(server.0.id, stream.id).await {
        Ok(subscriptions) => subscriptions
            .iter()
            .filter(|s| s.status == "subscribed")
            .count() as i64,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };

    let campaign = match store
        .create_campaign(NewCampaign {
            server_id: server.0.id,
            stream_id: stream.id,
            name: body.name.filter(|n| !n.is_empty()),
            subject: body.subject.clone(),
            from_address: Some(from),
            html_body: body.html_body.clone(),
            text_body: body.text_body.clone(),
            total,
            // The legacy stream-scoped route keeps its send-immediately
            // behaviour; the server-level route is the planning surface.
            status: "sending".into(),
            scheduled_at: None,
        })
        .await
    {
        Ok(campaign) => campaign,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };

    // Fire-and-forget expansion; the request returns right away.
    tokio::spawn(expand_campaign(
        state.clone(),
        server.0.clone(),
        campaign.clone(),
        permalink,
    ));

    render_success(
        Some(&start.0),
        StatusCode::CREATED,
        json!({ "campaign": campaign_json(&campaign) }),
    )
    .into_response()
}

/// `GET /api/v2/server/streams/{permalink}/campaigns` — the stream's
/// campaigns, newest first.
async fn campaigns_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let stream = match resolve_stream(store, server.0.id, &permalink, &start.0).await {
        Ok(stream) => stream,
        Err(response) => return response,
    };
    match store.list_campaigns(server.0.id, stream.id).await {
        Ok(campaigns) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "campaigns": campaigns.iter().map(campaign_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/streams/{permalink}/campaigns/{id}` — one campaign plus
/// its aggregated analytics.
async fn campaign_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path((permalink, id)): Path<(String, camelmailer_core::Id)>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    // Resolve the stream so an unknown permalink is a 404 like its siblings.
    if let Err(response) = resolve_stream(store, server.0.id, &permalink, &start.0).await {
        return response;
    }
    let campaign = match store.get_campaign(server.0.id, id).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let stats = match store.campaign_stats(server.0.id, id).await {
        Ok(stats) => stats,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "campaign": campaign_json(&campaign),
            "stats": campaign_stats_json(&stats),
        }),
    )
    .into_response()
}

// -------------------------------------------- server-level campaigns (planning)

/// Statuses in which a campaign may still be edited, sent-now or canceled.
fn campaign_is_planned(status: &str) -> bool {
    matches!(status, "draft" | "scheduled")
}

/// Resolve the audience stream of a campaign by id (across the server's
/// streams), for enriching the JSON with the target's permalink/name.
async fn campaign_stream(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    stream_id: camelmailer_core::Id,
) -> Option<MessageStream> {
    store
        .list_streams(server_id)
        .await
        .ok()
        .and_then(|streams| streams.into_iter().find(|s| s.id == stream_id))
}

/// Current opted-in subscriber count of a stream (the campaign audience size).
async fn subscribed_count(
    store: &Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    stream_id: camelmailer_core::Id,
) -> Result<i64, StoreErrorResponse> {
    store
        .list_subscriptions(server_id, stream_id)
        .await
        .map(|subs| subs.iter().filter(|s| s.status == "subscribed").count() as i64)
        .map_err(StoreErrorResponse)
}

/// Wrapper so `?` can bubble a store error out of the small helpers above into
/// the handler's rendered 500.
struct StoreErrorResponse(camelmailer_core::StoreError);

#[derive(Debug, Deserialize)]
struct CreateServerCampaign {
    /// The audience: a broadcast stream permalink.
    stream: Option<String>,
    name: Option<String>,
    /// Bare From address (the broadcast path authorizes its domain/sender).
    from: Option<String>,
    subject: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    /// RFC 3339 send time; when present (and not `send_now`) the campaign is
    /// scheduled and the in-process scheduler sends it when due.
    scheduled_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Send immediately on create (overrides `scheduled_at`).
    #[serde(default)]
    send_now: bool,
}

/// `GET /api/v2/server/campaigns` — every campaign of the server (across
/// streams), newest first, each carrying its audience stream's permalink/name.
async fn server_campaigns_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let campaigns = match store.list_server_campaigns(server.0.id).await {
        Ok(campaigns) => campaigns,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    // Resolve stream metadata once and index it by id.
    let streams = store.list_streams(server.0.id).await.unwrap_or_default();
    let by_id: std::collections::HashMap<_, _> = streams.iter().map(|s| (s.id, s)).collect();
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "campaigns": campaigns
                .iter()
                .map(|c| campaign_json_with_stream(c, by_id.get(&c.stream_id).copied()))
                .collect::<Vec<_>>(),
        }),
    )
    .into_response()
}

/// `POST /api/v2/server/campaigns` — create a server-level campaign targeting a
/// broadcast stream. `send_now` sends immediately (status `sending`), a
/// `scheduled_at` schedules it (status `scheduled`), otherwise it is a `draft`.
async fn server_campaigns_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Json(body): Json<CreateServerCampaign>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(permalink) = body.stream.filter(|s| !s.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: stream",
        )
        .into_response();
    };
    // The stream must exist and be broadcast (422 otherwise).
    let stream = match store.stream_by_permalink(server.0.id, &permalink).await {
        Ok(Some(stream)) => stream,
        Ok(None) => {
            return render_error(
                Some(&start.0),
                StatusCode::UNPROCESSABLE_ENTITY,
                "ValidationError",
                &format!("Message stream {permalink:?} does not exist"),
            )
            .into_response()
        }
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if stream.stream_type != "broadcast" {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "campaigns can only target a broadcast stream",
        )
        .into_response();
    }
    let Some(from) = body.from.filter(|f| !f.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: from",
        )
        .into_response();
    };

    // Audience snapshot; also the `total` for a send-now campaign.
    let total = match subscribed_count(store, server.0.id, stream.id).await {
        Ok(total) => total,
        Err(StoreErrorResponse(error)) => return internal_error(&start.0, &error.to_string()),
    };

    // Pick the initial lifecycle state: send-now wins, then a schedule, else a
    // draft. Only send-now expands right away.
    let (status, scheduled_at) = if body.send_now {
        ("sending", None)
    } else if let Some(at) = body.scheduled_at {
        ("scheduled", Some(at))
    } else {
        ("draft", None)
    };

    let campaign = match store
        .create_campaign(NewCampaign {
            server_id: server.0.id,
            stream_id: stream.id,
            name: body.name.filter(|n| !n.is_empty()),
            subject: body.subject.clone(),
            from_address: Some(from),
            html_body: body.html_body.clone(),
            text_body: body.text_body.clone(),
            total,
            status: status.into(),
            scheduled_at,
        })
        .await
    {
        Ok(campaign) => campaign,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };

    // Only a send-now campaign expands on create; drafts/scheduled wait.
    if body.send_now {
        tokio::spawn(expand_campaign(
            state.clone(),
            server.0.clone(),
            campaign.clone(),
            permalink,
        ));
    }

    render_success(
        Some(&start.0),
        StatusCode::CREATED,
        json!({ "campaign": campaign_json_with_stream(&campaign, Some(&stream)) }),
    )
    .into_response()
}

/// `GET /api/v2/server/campaigns/{id}` — one campaign (+ audience stream) plus
/// its aggregated analytics.
async fn server_campaign_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<camelmailer_core::Id>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let campaign = match store.get_campaign(server.0.id, id).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let stream = campaign_stream(store, server.0.id, campaign.stream_id).await;
    let stats = match store.campaign_stats(server.0.id, id).await {
        Ok(stats) => stats,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "campaign": campaign_json_with_stream(&campaign, stream.as_ref()),
            "stats": campaign_stats_json(&stats),
        }),
    )
    .into_response()
}

#[derive(Debug, Deserialize, Default)]
struct UpdateCampaign {
    #[serde(default, deserialize_with = "double_option")]
    name: Option<Option<String>>,
    from: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    subject: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    html_body: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    text_body: Option<Option<String>>,
    /// Present (value or `null`) sets/clears the schedule; omitted leaves it.
    /// Setting a time moves a draft to `scheduled`; clearing it drops back to
    /// `draft`.
    #[serde(default, deserialize_with = "double_option")]
    scheduled_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
}

/// `PATCH /api/v2/server/campaigns/{id}` — edit a `draft`/`scheduled` campaign.
/// 422 once it is sending/sent/failed/canceled.
async fn server_campaign_update(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<camelmailer_core::Id>,
    Json(body): Json<UpdateCampaign>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let campaign = match store.get_campaign(server.0.id, id).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if !campaign_is_planned(&campaign.status) {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!("a {} campaign can no longer be edited", campaign.status),
        )
        .into_response();
    }

    // A schedule change also moves the status between draft and scheduled.
    let status = match &body.scheduled_at {
        Some(Some(_)) => Some("scheduled".to_string()),
        Some(None) => Some("draft".to_string()),
        None => None,
    };
    let update = camelmailer_core::CampaignUpdate {
        name: body.name,
        subject: body.subject,
        from_address: body.from.filter(|f| !f.is_empty()).map(Some),
        html_body: body.html_body,
        text_body: body.text_body,
        scheduled_at: body.scheduled_at,
        status,
        total: None,
    };
    match store.update_campaign(server.0.id, id, update).await {
        Ok(Some(campaign)) => {
            let stream = campaign_stream(store, server.0.id, campaign.stream_id).await;
            render_success(
                Some(&start.0),
                StatusCode::OK,
                json!({ "campaign": campaign_json_with_stream(&campaign, stream.as_ref()) }),
            )
            .into_response()
        }
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/campaigns/{id}/send` — send a `draft`/`scheduled`
/// campaign now: re-snapshot `total`, flip to `sending`, spawn the expansion.
/// 422 otherwise.
async fn server_campaign_send(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<camelmailer_core::Id>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let campaign = match store.get_campaign(server.0.id, id).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if !campaign_is_planned(&campaign.status) {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!("a {} campaign cannot be sent", campaign.status),
        )
        .into_response();
    }
    let stream = match campaign_stream(store, server.0.id, campaign.stream_id).await {
        Some(stream) => stream,
        None => return internal_error(&start.0, "the campaign's audience stream is missing"),
    };
    // Re-snapshot the audience and flip to `sending` before expanding.
    let total = match subscribed_count(store, server.0.id, stream.id).await {
        Ok(total) => total,
        Err(StoreErrorResponse(error)) => return internal_error(&start.0, &error.to_string()),
    };
    let update = camelmailer_core::CampaignUpdate {
        status: Some("sending".into()),
        total: Some(total),
        ..Default::default()
    };
    let campaign = match store.update_campaign(server.0.id, id, update).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    tokio::spawn(expand_campaign(
        state.clone(),
        server.0.clone(),
        campaign.clone(),
        stream.permalink.clone(),
    ));
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({ "campaign": campaign_json_with_stream(&campaign, Some(&stream)) }),
    )
    .into_response()
}

/// `POST /api/v2/server/campaigns/{id}/cancel` — cancel a `draft`/`scheduled`
/// campaign (status `canceled`). 422 otherwise.
async fn server_campaign_cancel(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<camelmailer_core::Id>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let campaign = match store.get_campaign(server.0.id, id).await {
        Ok(Some(campaign)) => campaign,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if !campaign_is_planned(&campaign.status) {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &format!("a {} campaign cannot be canceled", campaign.status),
        )
        .into_response();
    }
    let update = camelmailer_core::CampaignUpdate {
        status: Some("canceled".into()),
        ..Default::default()
    };
    match store.update_campaign(server.0.id, id, update).await {
        Ok(Some(campaign)) => {
            let stream = campaign_stream(store, server.0.id, campaign.stream_id).await;
            render_success(
                Some(&start.0),
                StatusCode::OK,
                json!({ "campaign": campaign_json_with_stream(&campaign, stream.as_ref()) }),
            )
            .into_response()
        }
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// How often the scheduler wakes to look for due campaigns.
const SCHEDULER_TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// One scheduler pass: list every server (the `servers` table is plain config,
/// so this is a cross-tenant read), and for each atomically claim its due
/// `scheduled` campaigns (`claim_due_campaigns` flips them to `sending` inside
/// the server's tenant context, so two passes never double-send) and await the
/// shared [`expand_campaign`] for each. Resilient by design: a per-server or
/// per-campaign error is logged and the pass moves on; it never panics. Public
/// so the loop and the tests can drive a single deterministic pass.
pub async fn run_scheduler_tick(state: &Arc<ApiState>) {
    let Some(store) = state.server_store.clone() else {
        return;
    };
    let servers = match store.list_all_servers().await {
        Ok(servers) => servers,
        Err(error) => {
            tracing::warn!(%error, "campaign scheduler could not list servers");
            return;
        }
    };
    let now = chrono::Utc::now();
    for server in servers {
        let due = match store.claim_due_campaigns(server.id, now).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, server_id = server.id, "could not claim due campaigns");
                continue;
            }
        };
        for campaign in due {
            // Resolve the audience stream permalink; skip (and mark failed) if
            // it has gone missing.
            let Some(stream) = campaign_stream(&store, server.id, campaign.stream_id).await else {
                tracing::warn!(
                    campaign_id = campaign.id,
                    "scheduled campaign has no stream; marking failed"
                );
                let _ = store
                    .set_campaign_progress(
                        server.id,
                        campaign.id,
                        0,
                        "failed",
                        Some(chrono::Utc::now()),
                    )
                    .await;
                continue;
            };
            expand_campaign(state.clone(), server.clone(), campaign, stream.permalink).await;
        }
    }
}

/// The in-process campaign scheduler. Runs inside the `web-server` process so a
/// local install auto-sends scheduled campaigns without a separate worker: it
/// drives [`run_scheduler_tick`] every [`SCHEDULER_TICK`].
pub async fn run_campaign_scheduler(state: Arc<ApiState>) {
    if state.server_store.is_none() {
        tracing::info!("campaign scheduler disabled: no tenant-scoped store");
        return;
    }
    tracing::info!("campaign scheduler started");
    loop {
        tokio::time::sleep(SCHEDULER_TICK).await;
        run_scheduler_tick(&state).await;
    }
}

// ------------------------------------------------------------ templates

fn template_json(template: &Template) -> Value {
    json!({
        "id": template.id,
        "uuid": template.uuid,
        "name": template.name,
        "permalink": template.permalink,
        "subject": template.subject,
        "html_body": template.html_body,
        "text_body": template.text_body,
        "archived": template.archived,
        "layout_id": template.layout_id,
    })
}

fn layout_json(layout: &camelmailer_core::Layout) -> Value {
    json!({
        "id": layout.id,
        "uuid": layout.uuid,
        "name": layout.name,
        "permalink": layout.permalink,
        "html_wrapper": layout.html_wrapper,
        "text_wrapper": layout.text_wrapper,
    })
}

// ------------------------------------------------------------- layouts

#[derive(Debug, Deserialize)]
struct CreateLayout {
    name: Option<String>,
    permalink: Option<String>,
    html_wrapper: Option<String>,
    text_wrapper: Option<String>,
}

/// The HTML wrapper must embed the body raw — `{{{ content }}}` or
/// `{{& content }}` — or every mail would show its own markup as text.
fn wrapper_error(start: &RequestStart) -> Response {
    render_error(
        Some(start),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ValidationError",
        "html_wrapper must embed the body with {{{ content }}} (raw interpolation)",
    )
    .into_response()
}

/// `GET /api/v2/server/layouts`.
async fn layouts_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.list_layouts(server.0.id).await {
        Ok(layouts) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "layouts": layouts.iter().map(layout_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/layouts`.
async fn layouts_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Json(body): Json<CreateLayout>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(name) = body.name.filter(|n| !n.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: name",
        )
        .into_response();
    };
    let Some(html_wrapper) = body.html_wrapper.filter(|w| !w.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: html_wrapper",
        )
        .into_response();
    };
    if !camelmailer_core::wrapper_has_raw_content(&html_wrapper) {
        return wrapper_error(&start.0);
    }
    let permalink = body
        .permalink
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| permalink_from(&name));

    match store
        .create_layout(camelmailer_core::NewLayout {
            server_id: server.0.id,
            name,
            permalink,
            html_wrapper,
            text_wrapper: body.text_wrapper.filter(|w| !w.is_empty()),
        })
        .await
    {
        Ok(layout) => render_success(
            Some(&start.0),
            StatusCode::CREATED,
            json!({ "layout": layout_json(&layout) }),
        )
        .into_response(),
        Err(camelmailer_core::StoreError::Conflict(message)) => render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &message,
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct LogoUpload {
    /// A base64 `data:` URL: `data:image/png;base64,…`.
    data_url: Option<String>,
}

/// `POST /api/v2/server/layouts/{permalink}/logo` — store a logo image in
/// Postgres and return the public URL that mails embed. Kept as a served
/// asset (not an inline data: URI) so the image survives in real clients.
async fn layout_logo_upload(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<LogoUpload>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(data_url) = body.data_url.filter(|d| !d.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: data_url",
        )
        .into_response();
    };
    let Some((content_type, b64)) = data_url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
    else {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "data_url must be a base64 data: URL (data:<type>;base64,…)",
        )
        .into_response();
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) else {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "data_url payload is not valid base64",
        )
        .into_response();
    };
    if bytes.len() > 1_048_576 {
        return render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            "logo image exceeds the 1 MB limit",
        )
        .into_response();
    }
    let layout = match store.layout_by_permalink(server.0.id, &permalink).await {
        Ok(Some(layout)) => layout,
        Ok(None) => {
            return render_error(
                Some(&start.0),
                StatusCode::NOT_FOUND,
                "NotFound",
                &format!("Layout {permalink:?} does not exist"),
            )
            .into_response()
        }
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if let Err(error) = store
        .set_layout_logo(server.0.id, layout.id, bytes, content_type.to_string())
        .await
    {
        return internal_error(&start.0, &error.to_string());
    }
    let url = format!(
        "{}://{}/assets/layouts/{}/logo",
        state.config.camelmailer.web_protocol, state.config.camelmailer.web_hostname, layout.uuid
    );
    render_success(Some(&start.0), StatusCode::OK, json!({ "url": url })).into_response()
}

/// `GET /api/v2/server/layouts/{permalink}`.
async fn layout_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.layout_by_permalink(server.0.id, &permalink).await {
        Ok(Some(layout)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "layout": layout_json(&layout) }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize, Default)]
struct UpdateLayout {
    name: Option<String>,
    html_wrapper: Option<String>,
    text_wrapper: Option<String>,
}

/// `PATCH /api/v2/server/layouts/{permalink}`.
async fn layout_update(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<UpdateLayout>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let mut layout = match store.layout_by_permalink(server.0.id, &permalink).await {
        Ok(Some(layout)) => layout,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if let Some(name) = body.name.filter(|n| !n.is_empty()) {
        layout.name = name;
    }
    if let Some(html_wrapper) = body.html_wrapper.filter(|w| !w.is_empty()) {
        if !camelmailer_core::wrapper_has_raw_content(&html_wrapper) {
            return wrapper_error(&start.0);
        }
        layout.html_wrapper = html_wrapper;
    }
    if body.text_wrapper.is_some() {
        layout.text_wrapper = body.text_wrapper.filter(|w| !w.is_empty());
    }
    match store.update_layout(layout).await {
        Ok(layout) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "layout": layout_json(&layout) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `DELETE /api/v2/server/layouts/{permalink}` — templates keep working
/// and simply lose the layout reference.
async fn layout_destroy(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let layout = match store.layout_by_permalink(server.0.id, &permalink).await {
        Ok(Some(layout)) => layout,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    match store.delete_layout(server.0.id, layout.id).await {
        Ok(_) => render_success(Some(&start.0), StatusCode::OK, json!({ "deleted": true }))
            .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/templates`.
async fn templates_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.list_templates(server.0.id).await {
        Ok(templates) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "templates": templates.iter().map(template_json).collect::<Vec<_>>() }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct CreateTemplate {
    name: Option<String>,
    permalink: Option<String>,
    subject: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    /// Permalink of the layout to wrap this template in (optional).
    layout: Option<String>,
}

/// Resolve a layout permalink to its id, `Ok(None)` for an empty value.
async fn resolve_layout(
    store: &std::sync::Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    permalink: &str,
) -> Result<Option<camelmailer_core::Id>, String> {
    if permalink.is_empty() {
        return Ok(None);
    }
    match store.layout_by_permalink(server_id, permalink).await {
        Ok(Some(layout)) => Ok(Some(layout.id)),
        Ok(None) => Err(format!("Layout {permalink:?} does not exist")),
        Err(error) => Err(error.to_string()),
    }
}

/// `POST /api/v2/server/templates`.
async fn templates_create(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Json(body): Json<CreateTemplate>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let Some(name) = body.name.filter(|n| !n.is_empty()) else {
        return render_error(
            Some(&start.0),
            StatusCode::BAD_REQUEST,
            "ParameterMissing",
            "param is missing or the value is empty: name",
        )
        .into_response();
    };
    let permalink = body
        .permalink
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| permalink_from(&name));
    let layout_id =
        match resolve_layout(store, server.0.id, body.layout.as_deref().unwrap_or("")).await {
            Ok(layout_id) => layout_id,
            Err(message) => {
                return render_error(
                    Some(&start.0),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError",
                    &message,
                )
                .into_response()
            }
        };

    match store
        .create_template(NewTemplate {
            server_id: server.0.id,
            name,
            permalink,
            subject: body.subject,
            html_body: body.html_body,
            text_body: body.text_body,
            layout_id,
        })
        .await
    {
        Ok(template) => render_success(
            Some(&start.0),
            StatusCode::CREATED,
            json!({ "template": template_json(&template) }),
        )
        .into_response(),
        Err(camelmailer_core::StoreError::Conflict(message)) => render_error(
            Some(&start.0),
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError",
            &message,
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `GET /api/v2/server/templates/{permalink}`.
async fn template_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.template_by_permalink(server.0.id, &permalink).await {
        Ok(Some(template)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "template": template_json(&template) }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize, Default)]
struct UpdateTemplate {
    name: Option<String>,
    subject: Option<String>,
    html_body: Option<String>,
    text_body: Option<String>,
    archived: Option<bool>,
    /// Layout permalink; an empty string detaches the layout, absent
    /// leaves it unchanged.
    layout: Option<String>,
}

/// `PATCH /api/v2/server/templates/{permalink}`.
async fn template_update(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<UpdateTemplate>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let mut template = match store.template_by_permalink(server.0.id, &permalink).await {
        Ok(Some(template)) => template,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    if let Some(name) = body.name.filter(|n| !n.is_empty()) {
        template.name = name;
    }
    if body.subject.is_some() {
        template.subject = body.subject;
    }
    if body.html_body.is_some() {
        template.html_body = body.html_body;
    }
    if body.text_body.is_some() {
        template.text_body = body.text_body;
    }
    if let Some(archived) = body.archived {
        template.archived = archived;
    }
    if let Some(layout) = body.layout {
        template.layout_id = match resolve_layout(store, server.0.id, &layout).await {
            Ok(layout_id) => layout_id,
            Err(message) => {
                return render_error(
                    Some(&start.0),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ValidationError",
                    &message,
                )
                .into_response()
            }
        };
    }
    match store.update_template(template).await {
        Ok(template) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "template": template_json(&template) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// `POST /api/v2/server/templates/{permalink}/archive`.
async fn template_archive(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let mut template = match store.template_by_permalink(server.0.id, &permalink).await {
        Ok(Some(template)) => template,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    template.archived = true;
    match store.update_template(template).await {
        Ok(template) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({ "template": template_json(&template) }),
        )
        .into_response(),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[derive(Debug, Deserialize, Default)]
struct RenderBody {
    template_model: Option<Value>,
}

/// Render a template's subject/html/text against a model, or a rendered
/// error tuple (native shape).
fn render_template_fields(template: &Template, model: &Value) -> Result<RenderedFields, ApiError> {
    let render_field = |field: &Option<String>| -> Result<Option<String>, ApiError> {
        match field {
            Some(source) => camelmailer_core::render_template(source, model)
                .map(Some)
                .map_err(|error| {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "ValidationError".to_string(),
                        format!("template render failed: {error}"),
                    )
                }),
            None => Ok(None),
        }
    };
    Ok((
        render_field(&template.subject)?,
        render_field(&template.html_body)?,
        render_field(&template.text_body)?,
    ))
}

/// Render a template and, when it references a layout, wrap the rendered
/// bodies in the layout's wrappers (the wrapper sees the same model plus
/// `content`). Used by the preview endpoint and templated sends alike, so
/// both always agree.
async fn render_templated(
    store: &std::sync::Arc<dyn camelmailer_core::ServerStore>,
    server_id: camelmailer_core::Id,
    template: &Template,
    model: &Value,
) -> Result<RenderedFields, ApiError> {
    let (subject, mut html_body, mut text_body) = render_template_fields(template, model)?;
    if let Some(layout_id) = template.layout_id {
        let layout = store
            .layout_by_id(server_id, layout_id)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalServerError".to_string(),
                    error.to_string(),
                )
            })?;
        // A dangling reference (layout deleted concurrently) renders the
        // template bare rather than failing the send.
        if let Some(layout) = layout {
            let wrap = |wrapper: &str, content: &str| -> Result<String, ApiError> {
                camelmailer_core::render_in_layout(wrapper, model, content).map_err(|error| {
                    (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "ValidationError".to_string(),
                        format!("layout render failed: {error}"),
                    )
                })
            };
            if let Some(content) = html_body.as_deref() {
                html_body = Some(wrap(&layout.html_wrapper, content)?);
            }
            if let (Some(content), Some(wrapper)) =
                (text_body.as_deref(), layout.text_wrapper.as_deref())
            {
                text_body = Some(wrap(wrapper, content)?);
            }
        }
    }
    Ok((subject, html_body, text_body))
}

/// `POST /api/v2/server/templates/{permalink}/render` — dry-run preview.
async fn template_render(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(permalink): Path<String>,
    Json(body): Json<RenderBody>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let template = match store.template_by_permalink(server.0.id, &permalink).await {
        Ok(Some(template)) => template,
        Ok(None) => return not_found(&start.0),
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let model = body.template_model.unwrap_or_else(|| json!({}));
    match render_templated(store, server.0.id, &template, &model).await {
        Ok((subject, html_body, text_body)) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({
                "rendered": {
                    "subject": subject,
                    "html_body": html_body,
                    "text_body": text_body,
                }
            }),
        )
        .into_response(),
        Err((status, code, message)) => {
            render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct SendWithTemplate {
    #[serde(flatten)]
    message: SendMessage,
    template: Option<String>,
    template_model: Option<Value>,
}

/// Load the named template, render it against the model, and fold the result
/// into a [`SendMessage`] ready for [`enqueue_send`].
async fn build_templated_message(
    state: &ApiState,
    server: &Server,
    body: SendWithTemplate,
) -> Result<SendMessage, (StatusCode, String, String)> {
    let store = server_store(state).ok_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError".into(),
        "message storage is not configured".into(),
    ))?;
    let permalink = body.template.filter(|t| !t.is_empty()).ok_or((
        StatusCode::BAD_REQUEST,
        "ParameterMissing".into(),
        "param is missing or the value is empty: template".into(),
    ))?;
    let template = store
        .template_by_permalink(server.id, &permalink)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError".into(),
                error.to_string(),
            )
        })?
        .ok_or((
            StatusCode::UNPROCESSABLE_ENTITY,
            "ValidationError".into(),
            format!("Message template {permalink:?} does not exist"),
        ))?;
    let model = body.template_model.unwrap_or_else(|| json!({}));
    let (subject, html_body, text_body) =
        render_templated(store, server.id, &template, &model).await?;
    let mut message = body.message;
    message.subject = subject.or(message.subject);
    message.html_body = html_body.or(message.html_body);
    message.text_body = text_body.or(message.text_body);
    Ok(message)
}

/// `POST /api/v2/server/messages/with_template`.
async fn messages_send_with_template(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    headers: HeaderMap,
    Json(body): Json<SendWithTemplate>,
) -> Response {
    let idempotency = match idempotency_request(&headers, "messages.send_with_template", &body) {
        Ok(request) => request,
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    };
    match cached_send_operation(&state, server.0.id, idempotency.as_ref()).await {
        Ok(Some(response)) => return render_single_send(&start.0, single_send_json(&response)),
        Ok(None) => {}
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }
    let prepared = async {
        let message = build_templated_message(&state, &server.0, body).await?;
        prepare_send(&state, &server.0, message, 0).await
    }
    .await;
    let outcome = match prepared {
        Ok(messages) => store_send_plan(
            &state,
            server.0.id,
            vec![SendPlanItem::Messages(messages)],
            idempotency,
        )
        .await
        .and_then(|response| single_send_json(&response)),
        Err(error) => {
            reconcile_single_send_error(&state, server.0.id, idempotency.as_ref(), error).await
        }
    };
    render_single_send(&start.0, outcome)
}

/// `POST /api/v2/server/messages/with_template/batch`.
async fn messages_send_with_template_batch(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    headers: HeaderMap,
    Json(messages): Json<Vec<SendWithTemplate>>,
) -> Response {
    let idempotency =
        match idempotency_request(&headers, "messages.send_with_template_batch", &messages) {
            Ok(request) => request,
            Err((status, code, message)) => {
                return render_error(Some(&start.0), status, &code, &message).into_response()
            }
        };
    match cached_send_operation(&state, server.0.id, idempotency.as_ref()).await {
        Ok(Some(response)) => {
            return render_success(Some(&start.0), StatusCode::OK, batch_send_json(&response))
                .into_response()
        }
        Ok(None) => {}
        Err((status, code, message)) => {
            return render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }

    let mut plan = Vec::new();
    let mut pending_recipients = 0;
    for body in messages {
        let outcome = match build_templated_message(&state, &server.0, body).await {
            Ok(message) => prepare_send(&state, &server.0, message, pending_recipients).await,
            Err(error) => Err(error),
        };
        match outcome {
            Ok(messages) => {
                pending_recipients += messages.len() as i64;
                plan.push(SendPlanItem::Messages(messages));
            }
            Err((_, code, message)) => plan.push(SendPlanItem::Error { code, message }),
        }
    }
    match store_send_plan(&state, server.0.id, plan, idempotency).await {
        Ok(response) => render_success(Some(&start.0), StatusCode::OK, batch_send_json(&response))
            .into_response(),
        Err((status, code, message)) => {
            render_error(Some(&start.0), status, &code, &message).into_response()
        }
    }
}

// ------------------------------------------------------- DMARC monitoring

/// Query params shared by the DMARC endpoints: an optional domain and
/// report date-range window, plus pagination for the report list.
#[derive(Debug, Deserialize, Default)]
struct DmarcParams {
    domain: Option<String>,
    from: Option<chrono::DateTime<chrono::Utc>>,
    to: Option<chrono::DateTime<chrono::Utc>>,
    page: Option<u64>,
    per_page: Option<u64>,
}

impl DmarcParams {
    fn filter(&self) -> camelmailer_core::DmarcFilter {
        camelmailer_core::DmarcFilter {
            domain: self.domain.clone().filter(|d| !d.is_empty()),
            from: self.from,
            to: self.to,
        }
    }
}

fn dmarc_report_json(report: &camelmailer_core::DmarcReport) -> Value {
    json!({
        "id": report.id,
        "domain": report.domain,
        "org_name": report.org_name,
        "org_email": report.org_email,
        "report_id": report.report_id,
        "date_range_begin": report.date_range_begin.to_rfc3339(),
        "date_range_end": report.date_range_end.to_rfc3339(),
        "received_at": report.received_at.to_rfc3339(),
        "record_count": report.record_count,
    })
}

fn dmarc_record_json(record: &camelmailer_core::DmarcRecordRow) -> Value {
    json!({
        "id": record.id,
        "source_ip": record.source_ip,
        "count": record.count,
        "disposition": record.disposition,
        "dkim_result": record.dkim_result,
        "spf_result": record.spf_result,
        "dkim_aligned": record.dkim_aligned,
        "spf_aligned": record.spf_aligned,
        "header_from": record.header_from,
        "envelope_from": record.envelope_from,
    })
}

/// `GET /api/v2/server/dmarc/summary?domain=&from=&to=` — the compliance
/// summary over the stored aggregate-report rows (top 20 sources).
async fn dmarc_summary(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<DmarcParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let records = match store.dmarc_records(server.0.id, &params.filter()).await {
        Ok(records) => records,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let summary = camelmailer_core::dmarc::summarize(&records);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "summary": {
                "total": summary.total,
                "pass": summary.pass,
                "fail": summary.fail,
                "pass_rate": summary.pass_rate,
                "by_source": summary.by_source.iter().map(|source| json!({
                    "source_ip": source.source_ip,
                    "count": source.count,
                    "spf_aligned_pct": source.spf_aligned_pct,
                    "dkim_aligned_pct": source.dkim_aligned_pct,
                    "disposition_counts": source.disposition_counts,
                })).collect::<Vec<_>>(),
                "by_disposition": summary.by_disposition,
            }
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/dmarc/reports` — stored aggregate reports,
/// filtered + paged, newest report range first.
async fn dmarc_reports_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<DmarcParams>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    let reports = match store.dmarc_reports(server.0.id, &params.filter()).await {
        Ok(reports) => reports,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let pagination = PaginationParams {
        page: params.page,
        per_page: params.per_page,
    };
    let result = paginate(&reports, &pagination);
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "reports": result.items.iter().map(dmarc_report_json).collect::<Vec<_>>(),
            "pagination": result.pagination,
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/dmarc/reports/{id}` — one report with its rows.
async fn dmarc_report_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(id): Path<i64>,
) -> Response {
    let store = match server_store(&state) {
        Some(store) => store,
        None => return storage_unconfigured(&start.0),
    };
    match store.dmarc_report(server.0.id, id).await {
        Ok(Some((report, records))) => render_success(
            Some(&start.0),
            StatusCode::OK,
            json!({
                "report": dmarc_report_json(&report),
                "records": records.iter().map(dmarc_record_json).collect::<Vec<_>>(),
            }),
        )
        .into_response(),
        Ok(None) => not_found(&start.0),
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

/// Build the `/api/v2/server` router (server-token authenticated).
/// Maximum request-body size (bytes) accepted on the message-send routes.
/// Derived from `smtp_server.max_message_size` (MB): a message may itself be
/// that large, and it arrives base64-encoded (~4/3 inflation) inside a JSON
/// envelope, so allow a generous 2× plus 1 MiB of slack for the other fields.
/// Guards the send handlers against an oversized body exhausting memory.
fn send_body_limit(config: &camelmailer_config::Config) -> usize {
    let message_bytes = (config.smtp_server.max_message_size.max(1) as usize) * 1024 * 1024;
    message_bytes * 2 + 1024 * 1024
}

pub fn build_server_router(state: Arc<ApiState>) -> Router {
    // Cap the send routes' request body so an oversized base64/raw message
    // cannot exhaust memory (a 413 is returned when exceeded).
    let body_limit = DefaultBodyLimit::max(send_body_limit(&state.config));
    let server = Router::new()
        .route("/", get(server_show))
        .route("/ping", get(ping))
        .route(
            "/messages",
            get(messages_index).post(messages_send).layer(body_limit),
        )
        .route(
            "/messages/batch",
            post(messages_send_batch).layer(body_limit),
        )
        .route(
            "/messages/with_template",
            post(messages_send_with_template).layer(body_limit),
        )
        .route(
            "/messages/with_template/batch",
            post(messages_send_with_template_batch).layer(body_limit),
        )
        .route("/messages/bulk", post(messages_bulk))
        .route("/messages/{id}", get(message_show).delete(message_delete))
        .route("/messages/{id}/deliveries", get(message_deliveries))
        .route("/messages/{id}/retry", post(message_retry))
        .route("/messages/{id}/release", post(message_release))
        .route("/messages/{id}/cancel", post(message_cancel))
        .route("/messages/{id}/opens", get(message_opens))
        .route("/messages/{id}/clicks", get(message_clicks))
        .route("/messages/{id}/raw", get(message_raw))
        .route("/messages/{id}/share", post(message_share_create))
        .route("/messages/{id}/insights", get(message_insights))
        .route("/recipients", get(recipients::recipients_index))
        .route("/recipients/{address}", get(recipients::recipient_show))
        .route("/stats", get(stats_show))
        .route("/stats/deliveries", get(delivery_stats_show))
        .route("/tags", get(tags_index))
        .route("/logs", get(logs_index))
        .route("/bounces", get(bounces_index))
        .route("/bounces/{id}", get(bounce_show))
        .route("/streams", get(streams_index).post(streams_create))
        .route(
            "/streams/{permalink}",
            get(stream_show).patch(stream_update),
        )
        .route("/streams/{permalink}/archive", post(stream_archive))
        .route("/streams/{permalink}/send", post(campaign_send))
        .route(
            "/streams/{permalink}/campaigns",
            get(campaigns_index).post(campaigns_create),
        )
        .route("/streams/{permalink}/campaigns/{id}", get(campaign_show))
        // Server-level campaigns (the first-class planning surface). The
        // stream-scoped routes above are kept for back-compat.
        .route(
            "/campaigns",
            get(server_campaigns_index).post(server_campaigns_create),
        )
        .route(
            "/campaigns/{id}",
            get(server_campaign_show).patch(server_campaign_update),
        )
        .route("/campaigns/{id}/send", post(server_campaign_send))
        .route("/campaigns/{id}/cancel", post(server_campaign_cancel))
        .route(
            "/streams/{permalink}/subscribers",
            get(subscribers_index).post(subscribers_create),
        )
        .route(
            "/streams/{permalink}/subscribers/import",
            post(subscribers_import),
        )
        .route(
            "/streams/{permalink}/subscribers/{address}",
            axum::routing::delete(subscribers_delete),
        )
        .route(
            "/streams/{permalink}/subscribers/{address}/complaint",
            post(subscriber_complaint),
        )
        .route("/inbound", get(inbound_index))
        .route("/inbound/{id}", get(inbound_show))
        .route("/inbound/{id}/bypass", post(inbound_bypass))
        .route("/inbound/{id}/retry", post(inbound_retry))
        .route("/templates", get(templates_index).post(templates_create))
        .route("/layouts", get(layouts_index).post(layouts_create))
        .route(
            "/layouts/{permalink}/logo",
            axum::routing::post(layout_logo_upload),
        )
        .route(
            "/layouts/{permalink}",
            get(layout_show).patch(layout_update).delete(layout_destroy),
        )
        .route(
            "/templates/{permalink}",
            get(template_show).patch(template_update),
        )
        .route("/templates/{permalink}/archive", post(template_archive))
        .route("/templates/{permalink}/render", post(template_render))
        .route("/dmarc/summary", get(dmarc_summary))
        .route("/dmarc/reports", get(dmarc_reports_index))
        .route("/dmarc/reports/{id}", get(dmarc_report_show))
        // innermost first: the request log runs inside auth, so only
        // authenticated requests (with a resolved ServerContext) are logged
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_log_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            server_auth_middleware,
        ))
        .layer(middleware::from_fn(timing_middleware))
        .with_state(state);

    Router::new().nest("/api/v2/server", server)
}

mod recipients;

#[cfg(test)]
mod idempotency_tests;
