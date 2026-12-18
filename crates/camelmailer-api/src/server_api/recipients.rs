//! `GET /api/v2/server/recipients` and `GET /api/v2/server/recipients/{address}`:
//! the distinct outgoing recipients of a server over a time window, grouped
//! by lower-cased address and aggregated in the store (one query inside the
//! tenant's RLS transaction in Postgres).

use super::{internal_error, server_store, storage_unconfigured};
use crate::app::{render_error, render_success, ApiState, RequestStart};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use camelmailer_core::{
    RecipientFilter, RecipientSort, RecipientSummary, Server, DELIVERY_STATUSES,
    RECIPIENTS_MAX_WINDOW_DAYS,
};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

/// The window used when the caller names neither end.
const DEFAULT_WINDOW_DAYS: i64 = 30;

/// Query params for `GET /recipients`.
#[derive(Debug, Deserialize, Default)]
pub(super) struct RecipientListParams {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    query: Option<String>,
    status: Option<String>,
    sort: Option<String>,
    page: Option<u64>,
    per_page: Option<u64>,
}

/// Query params for `GET /recipients/{address}`: the window only.
#[derive(Debug, Deserialize, Default)]
pub(super) struct RecipientWindowParams {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

fn validation_error(start: &RequestStart, message: &str) -> Response {
    render_error(
        Some(start),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ValidationError",
        message,
    )
    .into_response()
}

/// Resolve the window: `to` defaults to now, `from` to 30 days before
/// `to`. A window that ends before it starts, or spans more than
/// [`RECIPIENTS_MAX_WINDOW_DAYS`], is refused.
fn resolve_window(
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let to = to.unwrap_or(now);
    let from = from.unwrap_or(to - Duration::days(DEFAULT_WINDOW_DAYS));
    if from > to {
        return Err("from must not be after to".into());
    }
    if to - from > Duration::days(RECIPIENTS_MAX_WINDOW_DAYS) {
        return Err(format!(
            "the time window may span at most {RECIPIENTS_MAX_WINDOW_DAYS} days"
        ));
    }
    Ok((from, to))
}

/// The statuses a message can have, for validating `status`. Delivery
/// statuses plus `Pending` (a message nobody has tried to deliver yet).
fn is_message_status(status: &str) -> bool {
    status == "Pending" || DELIVERY_STATUSES.contains(&status)
}

fn recipient_json(recipient: &RecipientSummary) -> Value {
    json!({
        "address": recipient.address,
        "messages": recipient.messages,
        "sent": recipient.sent,
        "pending": recipient.pending,
        "held": recipient.held,
        "soft_fail": recipient.soft_fail,
        "hard_fail": recipient.hard_fail,
        "bounced": recipient.bounced,
        "opens": recipient.opens,
        "clicks": recipient.clicks,
        "first_message_at": recipient.first_message_at.to_rfc3339(),
        "last_message_at": recipient.last_message_at.to_rfc3339(),
        "latest_status": recipient.latest_status,
        "latest_message_id": recipient.latest_message_id,
    })
}

fn window_json(from: DateTime<Utc>, to: DateTime<Utc>) -> Value {
    json!({ "from": from.to_rfc3339(), "to": to.to_rfc3339() })
}

/// `GET /api/v2/server/recipients` — distinct outgoing recipients over a
/// window, filtered, sorted and paged by the store.
pub(super) async fn recipients_index(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Query(params): Query<RecipientListParams>,
) -> Response {
    let Some(store) = server_store(&state) else {
        return storage_unconfigured(&start.0);
    };
    let (from, to) = match resolve_window(params.from, params.to, Utc::now()) {
        Ok(window) => window,
        Err(message) => return validation_error(&start.0, &message),
    };
    let sort = match params.sort.as_deref().filter(|s| !s.is_empty()) {
        None => RecipientSort::default(),
        Some(value) => match RecipientSort::parse(value) {
            Some(sort) => sort,
            None => {
                return validation_error(&start.0, "sort must be last_activity or messages");
            }
        },
    };
    let status = params.status.filter(|s| !s.is_empty());
    if let Some(status) = &status {
        if !is_message_status(status) {
            return validation_error(&start.0, &format!("unknown status {status:?}"));
        }
    }
    let page = params.page.unwrap_or(1).max(1);
    let per_page = params.per_page.unwrap_or(25).clamp(1, 100);
    let filter = RecipientFilter {
        from,
        to,
        query: params
            .query
            .map(|q| q.trim().to_string())
            .filter(|q| !q.is_empty()),
        address: None,
        status,
        sort,
        offset: (page - 1).saturating_mul(per_page),
        limit: per_page,
    };
    let result = match store.recipients(server.0.id, &filter).await {
        Ok(result) => result,
        Err(error) => return internal_error(&start.0, &error.to_string()),
    };
    let total = result.total.max(0) as u64;
    render_success(
        Some(&start.0),
        StatusCode::OK,
        json!({
            "recipients": result.recipients.iter().map(recipient_json).collect::<Vec<_>>(),
            "window": window_json(from, to),
            "totals": {
                "recipients": result.total,
                "messages": result.total_messages,
            },
            "pagination": {
                "page": page,
                "per_page": per_page,
                "total": total,
                "total_pages": total.div_ceil(per_page),
            },
        }),
    )
    .into_response()
}

/// `GET /api/v2/server/recipients/{address}` — one address over a window.
/// An address with no outgoing message in the window answers 404.
pub(super) async fn recipient_show(
    State(state): State<Arc<ApiState>>,
    start: axum::Extension<RequestStart>,
    server: axum::Extension<Server>,
    Path(address): Path<String>,
    Query(params): Query<RecipientWindowParams>,
) -> Response {
    let Some(store) = server_store(&state) else {
        return storage_unconfigured(&start.0);
    };
    let (from, to) = match resolve_window(params.from, params.to, Utc::now()) {
        Ok(window) => window,
        Err(message) => return validation_error(&start.0, &message),
    };
    let address = address.trim().to_string();
    if address.is_empty() {
        return validation_error(&start.0, "address must not be empty");
    }
    let filter = RecipientFilter {
        from,
        to,
        query: None,
        address: Some(address),
        status: None,
        sort: RecipientSort::default(),
        offset: 0,
        limit: 1,
    };
    match store.recipients(server.0.id, &filter).await {
        Ok(result) => match result.recipients.first() {
            Some(recipient) => render_success(
                Some(&start.0),
                StatusCode::OK,
                json!({
                    "recipient": recipient_json(recipient),
                    "window": window_json(from, to),
                }),
            )
            .into_response(),
            None => render_error(
                Some(&start.0),
                StatusCode::NOT_FOUND,
                "NotFound",
                "No outgoing message to this address in the time window",
            )
            .into_response(),
        },
        Err(error) => internal_error(&start.0, &error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn window_defaults_to_the_last_thirty_days() {
        let now = at("2026-12-18T12:00:00Z");
        let (from, to) = resolve_window(None, None, now).unwrap();
        assert_eq!(to, now);
        assert_eq!(from, at("2026-11-18T12:00:00Z"));
    }

    #[test]
    fn window_from_defaults_relative_to_to() {
        let now = at("2026-12-18T12:00:00Z");
        let to = at("2026-06-01T00:00:00Z");
        let (from, end) = resolve_window(None, Some(to), now).unwrap();
        assert_eq!(end, to);
        assert_eq!(from, at("2026-05-02T00:00:00Z"));
    }

    #[test]
    fn window_rejects_reversed_and_oversized_ranges() {
        let now = at("2026-12-18T12:00:00Z");
        assert!(resolve_window(Some(now), Some(now - Duration::days(1)), now).is_err());
        assert!(resolve_window(Some(now - Duration::days(366)), Some(now), now).is_err());
        assert!(resolve_window(Some(now - Duration::days(365)), Some(now), now).is_ok());
    }

    #[test]
    fn status_validation_accepts_the_six_message_statuses() {
        for status in ["Pending", "Sent", "SoftFail", "HardFail", "Held", "Bounced"] {
            assert!(is_message_status(status), "{status}");
        }
        assert!(!is_message_status("sent"));
        assert!(!is_message_status("Delivered"));
    }
}
