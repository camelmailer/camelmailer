//! The tenant-scoped storage interface behind the per-server API
//! (`/api/v2/server/...`). Mirrors the `AdminStore`/`TrackingStore` split:
//! implemented by [`crate::MemoryStore`] for tests and by the Postgres store
//! in `camelmailer-db` for production (which enters the server's RLS tenant
//! context for every message-data query).
//!
//! The trait grows one bundle at a time as the Server API phases land; this
//! module starts with the request-scope newtype and the trait shell.

use crate::admin_store::{AdminStore, NewSuppression, StoreError};
use crate::dmarc::{DmarcFilter, DmarcRecordRow, DmarcReport, NewDmarcReport};
use crate::message::{MessageRecord, QueuedMessage, SentMessage};
use crate::model::{
    Campaign, Id, IpAddress, MessageStream, NewCampaign, Server, Subscription, Template,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// The server a per-server API request is scoped to, injected as a request
/// extension by the server-token auth middleware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerContext(pub Id);

/// The statuses of an outgoing message a person may send again: still queued
/// (`Pending`), waiting for its next attempt (`SoftFail`), or given up on
/// (`HardFail`). A delivered, bounced or held message is not retried.
pub const RETRYABLE_OUTBOUND_STATUSES: [&str; 3] = ["Pending", "SoftFail", "HardFail"];

/// What asking to send an outgoing message again did.
#[derive(Debug, Clone, PartialEq)]
pub enum OutboundRetry {
    /// Back in the queue for an attempt now; the record shows it `Pending`.
    Requeued(Box<MessageRecord>),
    /// Not the server's outgoing message.
    NotFound,
    /// Its status does not allow a retry (delivered, bounced, held).
    NotRetryable { status: String },
    /// Retention already removed its content, so there is nothing to send.
    ContentPurged,
}

/// What asking to release a held outgoing message did.
#[derive(Debug, Clone, PartialEq)]
pub enum OutboundRelease {
    /// Back in the queue as a manual release; the record shows it `Pending`.
    /// The worker skips the checks that held it.
    Released(Box<MessageRecord>),
    /// No message of the server with that id.
    NotFound,
    /// An incoming message: those are released with the inbound retry or
    /// bypass instead.
    Incoming,
    /// The message is not held.
    NotHeld { status: String },
    /// Retention already removed its content, so there is nothing to send.
    ContentPurged,
}

/// What asking to delete a held outgoing message did.
#[derive(Debug, Clone, PartialEq)]
pub enum HeldDeletion {
    /// The message and everything recorded for it are gone.
    Deleted,
    /// No message of the server with that id.
    NotFound,
    /// An incoming message; only held outgoing mail is deleted this way.
    Incoming,
    /// The message is not held.
    NotHeld { status: String },
}

/// What asking to cancel the hold on an outgoing message did.
#[derive(Debug, Clone, PartialEq)]
pub enum HoldCancellation {
    /// The message is now `HoldCancelled`: it stays in the history with a
    /// `HoldCancelled` delivery entry and is never sent.
    Cancelled(Box<MessageRecord>),
    /// No message of the server with that id.
    NotFound,
    /// An incoming message; only held outgoing mail is cancelled this way.
    Incoming,
    /// The message is not held.
    NotHeld { status: String },
}

/// The status of an outgoing message whose hold was cancelled, and of the
/// delivery entry recorded for it. Final: it is not delivered, not failed
/// and not pending, and it cannot be released, deleted or retried.
pub const HOLD_CANCELLED_STATUS: &str = "HoldCancelled";

/// The details of the delivery entry a cancelled hold records (Postal's
/// wording).
pub const HOLD_CANCELLED_DETAILS: &str =
    "The hold on this message has been removed without action.";

/// Filter for listing messages (all fields optional). Pagination is applied
/// by the handler; this only narrows the result set.
#[derive(Debug, Clone, Default)]
pub struct MessageFilter {
    /// "incoming" or "outgoing".
    pub scope: Option<String>,
    pub status: Option<String>,
    pub tag: Option<String>,
    /// Case-insensitive substring match against subject or recipient.
    pub query: Option<String>,
    /// Exactly this recipient address, compared case-insensitively.
    pub rcpt_to: Option<String>,
    /// Restrict to one message stream (resolved id).
    pub stream_id: Option<Id>,
    /// Restrict to messages produced by one broadcast campaign.
    pub campaign_id: Option<Id>,
    /// Only messages created at or after this instant.
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    /// Only messages created at or before this instant.
    pub to: Option<chrono::DateTime<chrono::Utc>>,
}

/// Fields for creating a message stream.
#[derive(Debug, Clone)]
pub struct NewStream {
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub stream_type: String,
    /// IP pool the stream sources outbound mail from (`None` = the server's
    /// pool).
    pub ip_pool_id: Option<Id>,
}

/// Fields for creating a message template.
#[derive(Debug, Clone)]
pub struct NewTemplate {
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub subject: Option<String>,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    /// Layout to wrap the rendered bodies in (None = no layout).
    pub layout_id: Option<Id>,
}

/// Fields for creating a layout (see [`crate::model::Layout`]).
#[derive(Debug, Clone)]
pub struct NewLayout {
    pub server_id: Id,
    pub name: String,
    pub permalink: String,
    pub html_wrapper: String,
    pub text_wrapper: Option<String>,
}

/// A recorded open (pixel load) or click.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityEvent {
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    /// The clicked URL (clicks only).
    pub url: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A delivery attempt (read model).
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryRecord {
    pub id: i64,
    pub status: String,
    pub details: Option<String>,
    pub output: Option<String>,
    pub sent_with_ssl: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// The delivery-attempt statuses the `deliveries.status` CHECK constraint
/// permits. Shared by both store impls so an imported delivery is validated
/// identically before it ever reaches the database.
pub const DELIVERY_STATUSES: [&str; 6] = [
    "Sent",
    "SoftFail",
    "HardFail",
    "Held",
    "Bounced",
    "HoldCancelled",
];

/// Is `status` one of the [`DELIVERY_STATUSES`] the `deliveries.status`
/// CHECK allows?
pub fn is_valid_delivery_status(status: &str) -> bool {
    DELIVERY_STATUSES.contains(&status)
}

/// One delivery attempt of a historically imported message.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportDelivery {
    /// One of [`DELIVERY_STATUSES`]; validated by [`ServerStore::import_message`].
    pub status: String,
    pub details: Option<String>,
    pub output: Option<String>,
    pub sent_with_ssl: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// One open (pixel load) of a historically imported message.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportEvent {
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

/// One link click of a historically imported message.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportClick {
    pub url: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// A past message to write into the store as a completed record, WITHOUT
/// ever queuing it for delivery. The migration path (camelmailer-migrate)
/// hands one of these per historical Postal message; the store inserts the
/// message, its delivery attempts, opens and clicks with their original
/// timestamps and never touches the outbound queue.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportMessage {
    pub server_id: Id,
    pub scope: crate::message::MessageScope,
    pub mail_from: String,
    pub rcpt_to: String,
    /// The raw RFC822 message (the caller always supplies at least the
    /// synthesized headers). Subject and Message-ID are indexed from it.
    pub raw_message: Vec<u8>,
    pub received_with_ssl: bool,
    pub bounce: bool,
    pub tag: Option<String>,
    pub domain_id: Option<Id>,
    pub credential_id: Option<Id>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub deliveries: Vec<ImportDelivery>,
    pub opens: Vec<ImportEvent>,
    pub clicks: Vec<ImportClick>,
}

impl ImportMessage {
    /// The message status implied by the imported delivery attempts: the last
    /// attempt's status, or `Pending` when no delivery is imported. Shared by
    /// both store impls so a read-back reports the same status.
    pub fn resulting_status(&self) -> &str {
        self.deliveries
            .last()
            .map(|d| d.status.as_str())
            .unwrap_or("Pending")
    }
}

/// Optional time window for statistics (`created_at` bounds, inclusive),
/// plus an optional tag to scope every counter to.
#[derive(Debug, Clone, Default)]
pub struct StatsFilter {
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    /// Restrict all counters to messages carrying exactly this tag.
    pub tag: Option<String>,
}

/// The longest time window one recipients query may cover. The aggregate
/// reads every outgoing message inside the window, so the window is what
/// bounds its cost.
pub const RECIPIENTS_MAX_WINDOW_DAYS: i64 = 365;

/// How a recipients listing is ordered. Both orders are descending, with
/// the lower-cased address as the final tie-breaker so paging is stable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RecipientSort {
    /// Most recent message first.
    #[default]
    LastActivity,
    /// Most messages first.
    Messages,
}

impl RecipientSort {
    /// Parse the API's `sort` value (`last_activity` or `messages`).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "last_activity" => Some(Self::LastActivity),
            "messages" => Some(Self::Messages),
            _ => None,
        }
    }
}

/// Filter for the distinct outgoing recipients of a server.
///
/// Recipients are grouped by their lower-cased address. The time window
/// (`from` and `to`, inclusive, on `created_at`) is required: the handler
/// fills in a default and caps it at [`RECIPIENTS_MAX_WINDOW_DAYS`].
#[derive(Debug, Clone)]
pub struct RecipientFilter {
    pub from: chrono::DateTime<chrono::Utc>,
    pub to: chrono::DateTime<chrono::Utc>,
    /// Case-insensitive substring of the address.
    pub query: Option<String>,
    /// Exactly this address (compared case-insensitively). Used for the
    /// summary of one recipient.
    pub address: Option<String>,
    /// Only recipients whose latest message in the window has this status.
    pub status: Option<String>,
    pub sort: RecipientSort,
    /// Rows to skip and the most rows to return, after filtering + sorting.
    pub offset: u64,
    pub limit: u64,
}

/// One outgoing recipient over a time window.
#[derive(Debug, Clone, PartialEq)]
pub struct RecipientSummary {
    /// The address as written on the recipient's most recent message.
    pub address: String,
    pub messages: i64,
    pub sent: i64,
    pub pending: i64,
    pub held: i64,
    pub soft_fail: i64,
    pub hard_fail: i64,
    pub bounced: i64,
    /// Open-tracking pixel loads and link clicks on these messages.
    pub opens: i64,
    pub clicks: i64,
    pub first_message_at: chrono::DateTime<chrono::Utc>,
    pub last_message_at: chrono::DateTime<chrono::Utc>,
    /// The status of the most recent message (by `created_at`, then id).
    pub latest_status: String,
    /// The id of that most recent message.
    pub latest_message_id: i64,
}

/// One page of recipients plus the totals of the whole filtered set.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecipientPage {
    pub recipients: Vec<RecipientSummary>,
    /// Distinct recipients matching the filter (all pages).
    pub total: i64,
    /// Messages to those recipients inside the window (all pages).
    pub total_messages: i64,
}

/// The start instants of three nested windows, narrowest first. What they
/// stand for is the caller's choice (the admin overview uses 24 hours,
/// 7 days and 30 days); the store only requires `day >= week >= month`, and
/// aggregates all three in one pass over the widest.
#[derive(Debug, Clone, Copy)]
pub struct VolumeWindows {
    pub day: chrono::DateTime<chrono::Utc>,
    pub week: chrono::DateTime<chrono::Utc>,
    pub month: chrono::DateTime<chrono::Utc>,
}

/// Message counters for one window. A deliberately small set: enough to
/// see how much a tenant sends and whether that traffic is healthy, which
/// is what an instance operator watches. Per-message detail stays behind
/// [`MessageStats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VolumeCounters {
    pub total: i64,
    pub outgoing: i64,
    pub incoming: i64,
    pub sent: i64,
    pub held: i64,
    /// `HardFail` + `SoftFail`.
    pub failed: i64,
    pub bounced: i64,
}

/// One tenant's traffic across three windows plus the edges of its
/// activity, gathered in a single query for the instance-wide admin
/// overview (which reads every server on the installation).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageVolume {
    pub day: VolumeCounters,
    pub week: VolumeCounters,
    pub month: VolumeCounters,
    /// Oldest and newest message inside the widest window, so a brand-new
    /// sender and a dormant one are both recognizable. `None` when the
    /// window holds no messages.
    pub first_message_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_message_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Aggregate message/engagement counters for a server (a time window).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageStats {
    pub total: i64,
    pub incoming: i64,
    pub outgoing: i64,
    pub sent: i64,
    pub held: i64,
    pub soft_fail: i64,
    pub hard_fail: i64,
    pub bounced: i64,
    pub pending: i64,
    /// Total open (pixel-load) events.
    pub opens: i64,
    /// Messages with at least one open.
    pub unique_opens: i64,
    /// Total click events.
    pub clicks: i64,
    /// Messages with at least one click.
    pub unique_clicks: i64,
    /// Bounce breakdown: messages classified as hard bounces.
    pub bounces_hard: i64,
    /// Bounce breakdown: messages classified as soft bounces.
    pub bounces_soft: i64,
    /// Bounce breakdown: unclassified bounces (category `undetermined`,
    /// plus bounce-flagged / `Bounced` messages without a category).
    pub bounces_undetermined: i64,
}

/// Per-campaign analytics, aggregated over the messages a campaign produced
/// (attributed via `messages.campaign_id`) plus their loads/link_clicks and
/// the stream's suppressions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CampaignStats {
    /// Recipient count captured at creation (from the campaign row).
    pub total: i64,
    /// Recipients expanded into messages so far (from the campaign row).
    pub sent: i64,
    /// Attributed messages with status `Sent` and not held.
    pub delivered: i64,
    /// Attributed messages that failed (`Bounced`/`HardFail`, or bounce flag).
    pub failed: i64,
    /// Distinct attributed messages with at least one open (load).
    pub opened: i64,
    /// Distinct attributed messages with at least one click.
    pub clicked: i64,
    /// Stream-scoped suppressions (`unsubscribe`/`complaint`) of the campaign's
    /// stream created at or after the campaign's `created_at`.
    pub unsubscribed: i64,
}

/// Editable fields of a planned (`draft`/`scheduled`) campaign. Every field is
/// optional: `None` leaves the column unchanged. `scheduled_at` is a nested
/// option so an explicit `Some(None)` clears the schedule (dropping the
/// campaign back to a draft) while `None` leaves it untouched.
#[derive(Debug, Clone, Default)]
pub struct CampaignUpdate {
    pub name: Option<Option<String>>,
    pub subject: Option<Option<String>>,
    pub from_address: Option<Option<String>>,
    pub html_body: Option<Option<String>>,
    pub text_body: Option<Option<String>>,
    pub scheduled_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
    /// New lifecycle status (`draft`/`scheduled`/`sending`/`canceled`); `None`
    /// leaves it unchanged.
    pub status: Option<String>,
    /// New recipient snapshot (re-captured when a send begins); `None` leaves
    /// it unchanged.
    pub total: Option<i64>,
}

/// One tag used by a server's messages, with its message count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagCount {
    pub tag: String,
    pub count: i64,
}

/// One logged API request (the read model of the `api_requests` table).
/// Deliberately metadata-only: no bodies, no keys, no query strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiRequestRecord {
    pub id: i64,
    pub server_id: Id,
    pub method: String,
    /// Request path without the query string.
    pub path: String,
    pub status_code: i32,
    pub duration_ms: i64,
    /// Truncated to 255 characters at write time.
    pub user_agent: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Fields for logging one API request.
#[derive(Debug, Clone)]
pub struct NewApiRequest {
    pub server_id: Id,
    pub method: String,
    pub path: String,
    pub status_code: i32,
    pub duration_ms: i64,
    pub user_agent: Option<String>,
}

/// Filter for listing logged API requests (all fields optional).
#[derive(Debug, Clone, Default)]
pub struct ApiRequestFilter {
    /// Status-code class: 2 matches 200–299, 4 matches 400–499, …
    pub status_class: Option<i32>,
    /// Exact HTTP method (case-insensitive at the API edge, stored upper).
    pub method: Option<String>,
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
}

impl ApiRequestFilter {
    /// Does a logged request match this filter? Shared by the in-memory
    /// store; the Postgres store expresses the same predicate in SQL.
    pub fn matches(&self, record: &ApiRequestRecord) -> bool {
        self.status_class
            .is_none_or(|class| record.status_code / 100 == class)
            && self
                .method
                .as_deref()
                .is_none_or(|m| record.method.eq_ignore_ascii_case(m))
            && self.from.is_none_or(|from| record.created_at >= from)
            && self.to.is_none_or(|to| record.created_at <= to)
    }
}

/// A public share link for one message. Only the SHA-256 hash of the share
/// token is ever stored; the unauthenticated share endpoint resolves the
/// presented token by hash (a cross-tenant lookup like tracking tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageShare {
    pub id: i64,
    pub server_id: Id,
    pub message_id: i64,
    /// SHA-256 hex of the share token (never the token itself).
    pub token_hash: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Fields for creating a message share link.
#[derive(Debug, Clone)]
pub struct NewMessageShare {
    pub server_id: Id,
    pub message_id: i64,
    pub token_hash: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Outbound queue depth per destination domain.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedDomain {
    pub domain: String,
    pub count: i64,
}

/// Snapshot of the server's pending outbound delivery queue.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeliveryStats {
    pub queued: i64,
    pub domains: Vec<QueuedDomain>,
}

/// One optional idempotency claim attached to a send operation. The caller
/// hashes both values before they cross the storage boundary, so the database
/// never stores the client key or request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRequest {
    pub key_hash: String,
    pub request_hash: String,
    pub operation: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUnsubscribeToken {
    pub token: String,
    pub stream_id: Option<Id>,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SendPlanMessage {
    pub message: QueuedMessage,
    pub unsubscribe_token: Option<PendingUnsubscribeToken>,
}

impl From<QueuedMessage> for SendPlanMessage {
    fn from(message: QueuedMessage) -> Self {
        Self {
            message,
            unsubscribe_token: None,
        }
    }
}

/// One item in a prepared send operation. A normal send has one `Messages`
/// item. Batch sends have one item per submitted entry and retain validation
/// errors alongside the entries that are ready to queue.
#[derive(Debug, Clone, PartialEq)]
pub enum SendPlanItem {
    Messages(Vec<SendPlanMessage>),
    Error { code: String, message: String },
}

/// The stable response for one accepted send entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSendResult {
    pub message_id: Option<i64>,
    pub recipients: Vec<SentMessage>,
}

/// One stable result in a single or batch send response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendOperationItem {
    Success(StoredSendResult),
    Error { code: String, message: String },
}

/// The data cached for an idempotent send. It contains generated message ids
/// and tokens, allowing a retry to return the original response verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOperationResult {
    pub items: Vec<SendOperationItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyLookup {
    New,
    Replay(SendOperationResult),
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreSendOutcome {
    Stored(SendOperationResult),
    Replayed(SendOperationResult),
    Conflict,
}

/// Storage for the per-server API. Kept separate from [`crate::AdminStore`]
/// because these endpoints are authenticated by a server token and operate
/// only within one tenant.
///
/// Methods are added per phase (send, read, stats, streams, templates).
#[async_trait]
pub trait ServerStore: Send + Sync {
    /// Persist an accepted outbound message and enqueue it for delivery
    /// (the worker applies DKIM + tracking at delivery time). Returns the
    /// message's public identity.
    async fn store_outgoing(&self, message: QueuedMessage) -> Result<SentMessage, StoreError>;

    /// Outgoing messages counted against the server's send limit in the
    /// current 30-day window. Paired with `Server::send_limit` this makes a
    /// [`crate::SendAllowance`]. The synchronous [`crate::Store`] trait
    /// carries the same method for the SMTP session.
    async fn send_usage(&self, server_id: Id) -> Result<i64, StoreError>;

    /// Check for a completed, unexpired send before doing template rendering,
    /// MIME construction, or other preparation. The store method below
    /// repeats this check atomically to close the concurrency race.
    async fn idempotency_lookup(
        &self,
        server_id: Id,
        request: &IdempotencyRequest,
    ) -> Result<IdempotencyLookup, StoreError>;

    /// Store every accepted recipient in one transaction and cache the
    /// resulting response under the optional idempotency claim. Concurrent
    /// callers using the same claim either replay the winner or get a payload
    /// conflict; their speculative message rows are rolled back.
    async fn store_send_operation(
        &self,
        server_id: Id,
        plan: Vec<SendPlanItem>,
        idempotency: Option<IdempotencyRequest>,
    ) -> Result<StoreSendOutcome, StoreError>;

    /// Import ONE historical message as a completed record WITHOUT queuing it
    /// for delivery: insert the message (with its original `created_at`, an
    /// indexed subject/message_id, and a status derived from the imported
    /// deliveries), then its delivery attempts, opens (loads) and clicks
    /// (links + link_clicks), each with its own timestamp. Nothing is ever
    /// written to the outbound queue, so no import is ever sent. Returns the
    /// new message id. Every `deliveries[..].status` must be one of
    /// [`DELIVERY_STATUSES`]; an invalid status is a [`StoreError`] and no
    /// rows are written.
    async fn import_message(&self, message: ImportMessage) -> Result<i64, StoreError>;

    /// The server's messages matching `filter`, newest first. Tenant-scoped
    /// (RLS in Postgres; explicit `server_id` filter in memory).
    async fn messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError>;

    /// One message by id, or `None` if it does not belong to `server_id`.
    async fn message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError>;

    /// Delivery attempts for the message (empty if it isn't the server's).
    async fn deliveries(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<DeliveryRecord>, StoreError>;

    /// Recorded opens (pixel loads) for the message.
    async fn opens(&self, server_id: Id, message_id: i64)
        -> Result<Vec<ActivityEvent>, StoreError>;

    /// Recorded link clicks for the message.
    async fn clicks(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError>;

    /// Aggregate message + engagement counters over an optional time window.
    async fn message_stats(
        &self,
        server_id: Id,
        filter: &StatsFilter,
    ) -> Result<MessageStats, StoreError>;

    /// Traffic counters for three nested windows at once, for the
    /// instance-wide admin overview. One query per tenant: the overview
    /// reads every server on the installation, so three calls to
    /// [`ServerStore::message_stats`] per server would multiply by nine.
    async fn message_volume(
        &self,
        server_id: Id,
        windows: VolumeWindows,
    ) -> Result<MessageVolume, StoreError>;

    /// Pending outbound queue depth (total + per destination domain).
    async fn delivery_stats(&self, server_id: Id) -> Result<DeliveryStats, StoreError>;

    /// Bounced messages (bounce flag or `Bounced` status), newest first.
    /// Reuses [`MessageFilter`] for the optional substring/tag narrowing.
    async fn bounces(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError>;

    /// One bounced message by id, or `None` if it isn't the server's or
    /// isn't a bounce.
    async fn bounce(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError>;

    /// The distinct outgoing recipients of the server over the filter's
    /// window, one page of them plus totals. Tenant-scoped (RLS in Postgres):
    /// another server's messages never count.
    async fn recipients(
        &self,
        server_id: Id,
        filter: &RecipientFilter,
    ) -> Result<RecipientPage, StoreError>;

    /// The tags used by the server's messages since `since`, with counts,
    /// most used first (ties by tag name). Tenant-scoped (RLS in Postgres).
    async fn tags(
        &self,
        server_id: Id,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<TagCount>, StoreError>;

    // API request log (tenant-scoped by the server_id column; queries
    // always filter on it)
    /// Persist one request-log entry. Called fire-and-forget by the
    /// middleware — failures must never surface to the request.
    async fn record_api_request(&self, new: NewApiRequest) -> Result<(), StoreError>;

    /// The server's logged requests matching `filter`, newest first.
    async fn api_requests(
        &self,
        server_id: Id,
        filter: &ApiRequestFilter,
    ) -> Result<Vec<ApiRequestRecord>, StoreError>;

    /// Delete request-log entries (of every server) created before
    /// `older_than`; returns how many were removed. Worker housekeeping.
    async fn prune_api_requests(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError>;

    /// Delete expired send-idempotency responses across all servers.
    async fn prune_idempotency_requests(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError>;

    /// Delete stored messages (of every server) created before `older_than`,
    /// together with their dependent rows (deliveries, opens/loads, links +
    /// link_clicks, tracking tokens and any pending queue entries), in
    /// FK-safe order. Cross-tenant like [`Self::prune_api_requests`], but the
    /// `messages` table is RLS-protected so each server is pruned inside its
    /// own tenant context. Returns how many messages were removed. Worker
    /// housekeeping — gated on `camelmailer.message_retention_days > 0`.
    async fn prune_messages(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError>;

    // message streams (config; server-scoped)
    async fn list_streams(&self, server_id: Id) -> Result<Vec<MessageStream>, StoreError>;
    async fn stream_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<MessageStream>, StoreError>;
    async fn create_stream(&self, new: NewStream) -> Result<MessageStream, StoreError>;
    async fn update_stream(&self, stream: MessageStream) -> Result<MessageStream, StoreError>;

    /// The address family of the pool a message on `stream_id` sends from
    /// (resolved like [`ServerStore::source_ip_for`]) and the IPv6 value of
    /// that pool's address `ipv4`. `None` when the message has no pool, or
    /// the pool has no such address.
    ///
    /// With `ipv4 = None` it only says whether the message has a pool:
    /// `Some` (with the pool's family and no `ipv6`) when it does, so a
    /// worker that found no usable pool address can tell a pool server
    /// from one without a pool.
    async fn pool_source_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        ipv4: Option<&str>,
    ) -> Result<Option<crate::model::PoolSource>, StoreError>;

    /// The source address for a message on `stream_id`: the highest-priority
    /// IPv4 (as a string) of the stream's IP pool when the stream sets one,
    /// else of the server's pool, else `None`. With `stream_id = None` (or a
    /// stream without a pool) this resolves EXACTLY to the server-pool address
    /// the worker used before per-stream pools existed — no regression for
    /// transactional streams. Server-scoped (RLS-free config lookup).
    async fn source_ip_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Option<String>, StoreError>;

    /// Every address of the pool a message on `stream_id` sends from (the
    /// stream's pool when it sets one, else the server's), lowest priority
    /// number first, ties by id. Empty when neither has a pool. The same
    /// resolution as [`ServerStore::source_ip_for`] without its `LIMIT 1`,
    /// for workers that choose among the addresses their host holds.
    async fn source_addresses_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Vec<IpAddress>, StoreError>;

    // inbound message management (scope = incoming)
    /// Incoming messages matching `filter` (scope is always forced to
    /// incoming), newest first.
    async fn inbound_messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError>;

    /// One incoming message by id, or `None` if it isn't the server's or
    /// isn't incoming.
    async fn inbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError>;

    /// Re-queue an incoming message for processing with block rules bypassed
    /// (sets `bypassed`, resets status to Pending, enqueues). `None` if the
    /// message isn't the server's incoming message.
    async fn bypass_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError>;

    /// Re-queue an incoming message for processing (resets status to Pending,
    /// enqueues) without bypassing rules.
    async fn retry_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError>;

    /// Send an outgoing message again now: a message waiting for its next
    /// attempt is due at once (its attempt count stays), one that was given
    /// up on goes back into the queue with a fresh count. See
    /// [`RETRYABLE_OUTBOUND_STATUSES`].
    async fn retry_outbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRetry, StoreError>;

    /// Release a held outgoing message: it goes back into the queue marked
    /// as a manual release, so the worker sends it without the checks that
    /// held it (the suppression list). Only `Held` outgoing messages.
    async fn release_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRelease, StoreError>;

    /// Delete a held outgoing message with everything recorded for it
    /// (deliveries, opens, links, clicks, tracking tokens, queue rows, share
    /// links), as data retention does. Only `Held` outgoing messages.
    async fn delete_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HeldDeletion, StoreError>;

    /// Cancel the hold on a held outgoing message, as Postal's
    /// `cancel_hold` does: the message becomes `HoldCancelled`, a
    /// `HoldCancelled` delivery entry records it, and subscribed webhooks
    /// get `MessageHoldCancelled`. The message stays in the history and is
    /// never sent. Only `Held` outgoing messages.
    async fn cancel_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HoldCancellation, StoreError>;

    /// Ids of the server's outgoing messages with `status`, above
    /// `after_id`, ascending, at most `limit`. Feeds the bulk actions that
    /// work on everything matching a status.
    async fn outgoing_message_ids(
        &self,
        server_id: Id,
        status: &str,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<i64>, StoreError>;

    // templates (config; server-scoped)
    async fn list_templates(&self, server_id: Id) -> Result<Vec<Template>, StoreError>;
    async fn template_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<Template>, StoreError>;
    async fn create_template(&self, new: NewTemplate) -> Result<Template, StoreError>;
    async fn update_template(&self, template: Template) -> Result<Template, StoreError>;

    // layouts (config; server-scoped)
    async fn list_layouts(&self, server_id: Id) -> Result<Vec<crate::model::Layout>, StoreError>;
    async fn layout_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<crate::model::Layout>, StoreError>;
    async fn layout_by_id(
        &self,
        server_id: Id,
        layout_id: Id,
    ) -> Result<Option<crate::model::Layout>, StoreError>;
    async fn create_layout(&self, new: NewLayout) -> Result<crate::model::Layout, StoreError>;
    async fn update_layout(
        &self,
        layout: crate::model::Layout,
    ) -> Result<crate::model::Layout, StoreError>;
    async fn delete_layout(&self, server_id: Id, layout_id: Id) -> Result<bool, StoreError>;
    /// Store (or replace) a layout's logo image (bytes + content type),
    /// persisted directly in Postgres.
    async fn set_layout_logo(
        &self,
        server_id: Id,
        layout_id: Id,
        data: Vec<u8>,
        content_type: String,
    ) -> Result<(), StoreError>;
    /// Fetch a layout's logo by the layout's public `uuid`, for the
    /// unauthenticated serve endpoint (layouts are not under RLS).
    async fn layout_logo(&self, layout_uuid: &str)
        -> Result<Option<(Vec<u8>, String)>, StoreError>;

    // DMARC aggregate reports (tenant-scoped: RLS in Postgres)
    /// Persist one parsed aggregate report with all its rows.
    async fn store_dmarc_report(&self, new: NewDmarcReport) -> Result<DmarcReport, StoreError>;

    /// The server's reports matching `filter`, newest range first.
    async fn dmarc_reports(
        &self,
        server_id: Id,
        filter: &DmarcFilter,
    ) -> Result<Vec<DmarcReport>, StoreError>;

    /// One report with its rows, or `None` if it isn't the server's.
    async fn dmarc_report(
        &self,
        server_id: Id,
        report_id: i64,
    ) -> Result<Option<(DmarcReport, Vec<DmarcRecordRow>)>, StoreError>;

    /// All rows of the server's reports matching `filter` — the input of
    /// [`crate::dmarc::summarize`].
    async fn dmarc_records(
        &self,
        server_id: Id,
        filter: &DmarcFilter,
    ) -> Result<Vec<DmarcRecordRow>, StoreError>;

    // message share links (cross-tenant lookup by token hash)
    /// Persist a share link (`new.token_hash` is the SHA-256 of the token;
    /// the token itself is never stored). Creation is server-scoped: the
    /// caller must have resolved the message within its own server first.
    async fn create_message_share(&self, new: NewMessageShare) -> Result<MessageShare, StoreError>;

    /// Resolve a presented share token (by hash) to its share record —
    /// deliberately NOT server-scoped: the public share endpoint has no
    /// tenant context until this lookup provides one. Expiry is enforced
    /// by the caller.
    async fn message_share_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<MessageShare>, StoreError>;

    // suppression gate + one-click unsubscribe (broadcast streams)
    /// Is `address` suppressed for a message on `stream_id`? True when a
    /// suppression row exists for the address that is either server-wide
    /// (`stream_id IS NULL`) or scoped to this exact stream. Tenant-scoped
    /// (RLS in Postgres; explicit `server_id` filter in memory).
    async fn address_suppressed(
        &self,
        server_id: Id,
        address: &str,
        stream_id: Option<Id>,
    ) -> Result<bool, StoreError>;

    /// Register a one-click unsubscribe token for `address` on `stream_id`
    /// and return the opaque token. Cross-tenant lookup table (resolved by
    /// token alone by the unauthenticated unsubscribe endpoint).
    async fn create_unsubscribe_token(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        address: &str,
    ) -> Result<String, StoreError>;

    /// Resolve an unsubscribe token to `(server_id, stream_id, address)`, or
    /// `None` when the token is unknown.
    async fn resolve_unsubscribe_token(
        &self,
        token: &str,
    ) -> Result<Option<(Id, Option<Id>, String)>, StoreError>;

    /// Act on a presented unsubscribe token: resolve it, then create a
    /// stream-scoped `unsubscribe` suppression AND flip the matching
    /// subscription to `unsubscribed` (idempotent — an existing suppression is
    /// not an error). Returns whether a token matched.
    async fn record_unsubscribe(&self, token: &str) -> Result<bool, StoreError>;

    /// Act on an unsubscribe token presented by an automatic spam complaint
    /// (ARF feedback loop): resolve it like [`Self::record_unsubscribe`], then
    /// create a stream-scoped `complaint` suppression AND flip the matching
    /// subscription to `unsubscribed` (idempotent — an existing suppression is
    /// not an error). The token-keyed sibling of [`Self::record_complaint`],
    /// used when the affected recipient is recovered from a report's embedded
    /// `List-Unsubscribe` header rather than named directly. Returns whether a
    /// token matched.
    async fn record_complaint_by_token(&self, token: &str) -> Result<bool, StoreError>;

    // opt-in / consent (broadcast streams; tenant-scoped)
    /// The stream's subscription rows (opt-ins and opt-outs), ordered by id.
    async fn list_subscriptions(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Subscription>, StoreError>;

    /// Insert a subscription for `(server, stream, address)`, or update its
    /// status when one already exists. Returns the resulting row.
    async fn upsert_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
        status: &str,
    ) -> Result<Subscription, StoreError>;

    /// Remove the subscription for `(server, stream, address)`. Returns whether
    /// a row was deleted.
    async fn remove_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError>;

    /// Has `address` opted in to `stream_id`? True iff a row exists with status
    /// `subscribed`. The broadcast opt-in send gate.
    async fn is_subscribed(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError>;

    /// Record a spam complaint for `(server, stream, address)`: create a
    /// stream-scoped `complaint` suppression AND flip the matching
    /// subscription to `unsubscribed` (idempotent — an existing suppression is
    /// not an error). The manual FBL/spam-complaint mechanism; mirrors
    /// [`Self::record_unsubscribe`] but keyed directly on the address rather
    /// than a one-click token. Returns the resulting subscription row.
    async fn record_complaint(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<Subscription, StoreError>;

    // broadcast campaigns (tenant-scoped: RLS in Postgres)
    /// Record a campaign in the status `new.status` selects (`draft`,
    /// `scheduled` or `sending`), with `sent = 0`, and return it. The
    /// background expansion attributes messages and advances progress.
    async fn create_campaign(&self, new: NewCampaign) -> Result<Campaign, StoreError>;

    /// One campaign by id, or `None` if it isn't the server's.
    async fn get_campaign(&self, server_id: Id, id: Id) -> Result<Option<Campaign>, StoreError>;

    /// The stream's campaigns, newest first.
    async fn list_campaigns(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Campaign>, StoreError>;

    /// All of the server's campaigns (across every stream), newest first. The
    /// server-level campaign index.
    async fn list_server_campaigns(&self, server_id: Id) -> Result<Vec<Campaign>, StoreError>;

    /// Apply `update` to a planned campaign's editable fields (subject, from,
    /// bodies, name, scheduled_at, status). Returns the updated campaign, or
    /// `None` if it isn't the server's. Callers gate this to `draft`/`scheduled`
    /// campaigns; the store does not re-check the current status.
    async fn update_campaign(
        &self,
        server_id: Id,
        id: Id,
        update: CampaignUpdate,
    ) -> Result<Option<Campaign>, StoreError>;

    /// Atomically claim the server's `scheduled` campaigns whose `scheduled_at`
    /// is at or before `now`: flip each to `sending` and return the claimed
    /// rows. A concurrent scheduler tick sees them already `sending`, so a
    /// campaign is never double-claimed. Tenant-scoped (RLS in Postgres).
    async fn claim_due_campaigns(
        &self,
        server_id: Id,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Campaign>, StoreError>;

    /// Update a campaign's progress: set `sent`, `status`, and (when finished)
    /// `completed_at`. Called by the background expansion per batch and at the
    /// end. No-op when the campaign isn't the server's.
    async fn set_campaign_progress(
        &self,
        server_id: Id,
        id: Id,
        sent: i64,
        status: &str,
        completed: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), StoreError>;

    /// Attribute a stored message to a campaign (`messages.campaign_id`). Used
    /// by the expansion after each per-recipient send. No-op when the message
    /// isn't the server's.
    async fn set_message_campaign(
        &self,
        server_id: Id,
        message_id: i64,
        campaign_id: Id,
    ) -> Result<(), StoreError>;

    /// Aggregate analytics for one campaign over its attributed messages plus
    /// their loads/link_clicks and the stream's suppressions. Returns a zeroed
    /// [`CampaignStats`] when the campaign isn't the server's.
    async fn campaign_stats(
        &self,
        server_id: Id,
        campaign_id: Id,
    ) -> Result<CampaignStats, StoreError>;

    /// Every mail server across all tenants, ordered by id. The `servers` table
    /// is plain config (not RLS), so this is a cross-tenant read — used by the
    /// in-process scheduler to fan out over servers before entering each one's
    /// tenant context.
    async fn list_all_servers(&self) -> Result<Vec<Server>, StoreError>;
}

#[async_trait]
impl ServerStore for crate::store::MemoryStore {
    async fn store_outgoing(&self, message: QueuedMessage) -> Result<SentMessage, StoreError> {
        Ok(self.insert_message_record(message))
    }

    async fn send_usage(&self, server_id: Id) -> Result<i64, StoreError> {
        Ok(crate::Store::send_usage(self, server_id))
    }

    async fn idempotency_lookup(
        &self,
        server_id: Id,
        request: &IdempotencyRequest,
    ) -> Result<IdempotencyLookup, StoreError> {
        Ok(self.idempotency_result(server_id, request))
    }

    async fn store_send_operation(
        &self,
        server_id: Id,
        plan: Vec<SendPlanItem>,
        idempotency: Option<IdempotencyRequest>,
    ) -> Result<StoreSendOutcome, StoreError> {
        Ok(self.insert_send_operation(server_id, plan, idempotency))
    }

    async fn import_message(&self, message: ImportMessage) -> Result<i64, StoreError> {
        self.import_message_record(message)
    }

    async fn messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        Ok(self.messages_filtered(server_id, filter))
    }

    async fn message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(self.message_for(server_id, message_id))
    }

    async fn deliveries(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<DeliveryRecord>, StoreError> {
        Ok(self.deliveries_for(server_id, message_id))
    }

    async fn opens(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError> {
        Ok(self.opens_for(server_id, message_id))
    }

    async fn clicks(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Vec<ActivityEvent>, StoreError> {
        Ok(self.clicks_for(server_id, message_id))
    }

    async fn message_stats(
        &self,
        server_id: Id,
        filter: &StatsFilter,
    ) -> Result<MessageStats, StoreError> {
        Ok(self.message_stats_for(server_id, filter))
    }

    async fn message_volume(
        &self,
        server_id: Id,
        windows: VolumeWindows,
    ) -> Result<MessageVolume, StoreError> {
        Ok(self.message_volume_for(server_id, windows))
    }

    async fn delivery_stats(&self, server_id: Id) -> Result<DeliveryStats, StoreError> {
        Ok(self.delivery_stats_for(server_id))
    }

    async fn bounces(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        Ok(self
            .messages_filtered(server_id, filter)
            .into_iter()
            .filter(|m| m.bounce || m.status == "Bounced")
            .collect())
    }

    async fn bounce(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(self
            .message_for(server_id, message_id)
            .filter(|m| m.bounce || m.status == "Bounced"))
    }

    async fn recipients(
        &self,
        server_id: Id,
        filter: &RecipientFilter,
    ) -> Result<RecipientPage, StoreError> {
        Ok(self.recipients_for(server_id, filter))
    }

    async fn tags(
        &self,
        server_id: Id,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<TagCount>, StoreError> {
        Ok(self.tags_for(server_id, since))
    }

    async fn record_api_request(&self, new: NewApiRequest) -> Result<(), StoreError> {
        self.insert_api_request(new);
        Ok(())
    }

    async fn api_requests(
        &self,
        server_id: Id,
        filter: &ApiRequestFilter,
    ) -> Result<Vec<ApiRequestRecord>, StoreError> {
        Ok(self.api_requests_for(server_id, filter))
    }

    async fn prune_api_requests(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        Ok(self.prune_api_requests_before(older_than))
    }

    async fn prune_idempotency_requests(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        Ok(self.prune_idempotency_requests_at(now))
    }

    async fn prune_messages(
        &self,
        older_than: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        Ok(self.prune_messages_before(older_than))
    }

    async fn list_streams(&self, server_id: Id) -> Result<Vec<MessageStream>, StoreError> {
        Ok(self.streams_for(server_id))
    }

    async fn stream_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<MessageStream>, StoreError> {
        Ok(self.find_stream(server_id, permalink))
    }

    async fn create_stream(&self, new: NewStream) -> Result<MessageStream, StoreError> {
        if self.find_stream(new.server_id, &new.permalink).is_some() {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        Ok(self.insert_stream(MessageStream {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            stream_type: new.stream_type,
            archived: false,
            ip_pool_id: new.ip_pool_id,
        }))
    }

    async fn update_stream(&self, stream: MessageStream) -> Result<MessageStream, StoreError> {
        Ok(self.insert_stream(stream))
    }

    async fn pool_source_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        ipv4: Option<&str>,
    ) -> Result<Option<crate::model::PoolSource>, StoreError> {
        let inner = self.inner.read().unwrap();
        let pool_id = stream_id
            .and_then(|id| inner.message_streams.get(&id))
            .filter(|s| s.server_id == server_id)
            .and_then(|s| s.ip_pool_id)
            .or_else(|| inner.servers.get(&server_id).and_then(|s| s.ip_pool_id));
        let Some(pool) = pool_id.and_then(|id| inner.ip_pools.get(&id)) else {
            return Ok(None);
        };
        let Some(ipv4) = ipv4 else {
            return Ok(Some(crate::model::PoolSource {
                address_family: pool.address_family.clone(),
                ipv6: None,
            }));
        };
        Ok(inner
            .ip_addresses
            .values()
            .filter(|a| a.ip_pool_id == pool.id && a.ipv4 == ipv4)
            .min_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)))
            .map(|a| crate::model::PoolSource {
                address_family: pool.address_family.clone(),
                ipv6: a.ipv6.clone(),
            }))
    }

    async fn source_ip_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Option<String>, StoreError> {
        let inner = self.inner.read().unwrap();
        // Resolve the stream's pool first (if the stream is set and carries
        // one), else the server's pool — the exact fallback the worker relied
        // on before per-stream pools existed.
        let pool_id = stream_id
            .and_then(|id| inner.message_streams.get(&id))
            .filter(|s| s.server_id == server_id)
            .and_then(|s| s.ip_pool_id)
            .or_else(|| inner.servers.get(&server_id).and_then(|s| s.ip_pool_id));
        let Some(pool_id) = pool_id else {
            return Ok(None);
        };
        // Highest-priority (lowest priority number, tie by id) address in the
        // pool — the same ordering the Postgres store applies.
        Ok(inner
            .ip_addresses
            .values()
            .filter(|a| a.ip_pool_id == pool_id)
            .min_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)))
            .map(|a| a.ipv4.clone()))
    }

    async fn source_addresses_for(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
    ) -> Result<Vec<IpAddress>, StoreError> {
        let inner = self.inner.read().unwrap();
        let pool_id = stream_id
            .and_then(|id| inner.message_streams.get(&id))
            .filter(|s| s.server_id == server_id)
            .and_then(|s| s.ip_pool_id)
            .or_else(|| inner.servers.get(&server_id).and_then(|s| s.ip_pool_id));
        let Some(pool_id) = pool_id else {
            return Ok(Vec::new());
        };
        let mut addresses: Vec<IpAddress> = inner
            .ip_addresses
            .values()
            .filter(|a| a.ip_pool_id == pool_id)
            .cloned()
            .collect();
        addresses.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
        Ok(addresses)
    }

    async fn inbound_messages(
        &self,
        server_id: Id,
        filter: &MessageFilter,
    ) -> Result<Vec<MessageRecord>, StoreError> {
        let filter = MessageFilter {
            scope: Some("incoming".into()),
            ..filter.clone()
        };
        Ok(self.messages_filtered(server_id, &filter))
    }

    async fn inbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(self
            .message_for(server_id, message_id)
            .filter(|m| m.scope == "incoming"))
    }

    async fn bypass_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(self.requeue_inbound(server_id, message_id, true))
    }

    async fn retry_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<Option<MessageRecord>, StoreError> {
        Ok(self.requeue_inbound(server_id, message_id, false))
    }

    async fn retry_outbound_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRetry, StoreError> {
        Ok(self.requeue_outbound(server_id, message_id))
    }

    async fn release_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<OutboundRelease, StoreError> {
        Ok(self.release_held(server_id, message_id))
    }

    async fn delete_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HeldDeletion, StoreError> {
        Ok(self.delete_held(server_id, message_id))
    }

    async fn cancel_held_message(
        &self,
        server_id: Id,
        message_id: i64,
    ) -> Result<HoldCancellation, StoreError> {
        Ok(self.cancel_hold(server_id, message_id))
    }

    async fn outgoing_message_ids(
        &self,
        server_id: Id,
        status: &str,
        after_id: i64,
        limit: i64,
    ) -> Result<Vec<i64>, StoreError> {
        Ok(self.outgoing_ids_with_status(server_id, status, after_id, limit))
    }

    async fn list_templates(&self, server_id: Id) -> Result<Vec<Template>, StoreError> {
        Ok(self.templates_for(server_id))
    }

    async fn template_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<Template>, StoreError> {
        Ok(self.find_template(server_id, permalink))
    }

    async fn create_template(&self, new: NewTemplate) -> Result<Template, StoreError> {
        if self.find_template(new.server_id, &new.permalink).is_some() {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        Ok(self.insert_template(Template {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            subject: new.subject,
            html_body: new.html_body,
            text_body: new.text_body,
            archived: false,
            layout_id: new.layout_id,
        }))
    }

    async fn update_template(&self, template: Template) -> Result<Template, StoreError> {
        Ok(self.insert_template(template))
    }

    async fn list_layouts(&self, server_id: Id) -> Result<Vec<crate::model::Layout>, StoreError> {
        Ok(self.layouts_for(server_id))
    }

    async fn layout_by_permalink(
        &self,
        server_id: Id,
        permalink: &str,
    ) -> Result<Option<crate::model::Layout>, StoreError> {
        Ok(self.find_layout(server_id, permalink))
    }

    async fn layout_by_id(
        &self,
        server_id: Id,
        layout_id: Id,
    ) -> Result<Option<crate::model::Layout>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .layouts
            .get(&layout_id)
            .filter(|l| l.server_id == server_id)
            .cloned())
    }

    async fn create_layout(&self, new: NewLayout) -> Result<crate::model::Layout, StoreError> {
        if self.find_layout(new.server_id, &new.permalink).is_some() {
            return Err(StoreError::Conflict(
                "Permalink has already been taken".into(),
            ));
        }
        Ok(self.insert_layout(crate::model::Layout {
            id: self.next_id(),
            uuid: crate::token::generate_uuid(),
            server_id: new.server_id,
            name: new.name,
            permalink: new.permalink,
            html_wrapper: new.html_wrapper,
            text_wrapper: new.text_wrapper,
        }))
    }

    async fn update_layout(
        &self,
        layout: crate::model::Layout,
    ) -> Result<crate::model::Layout, StoreError> {
        Ok(self.insert_layout(layout))
    }

    async fn delete_layout(&self, server_id: Id, layout_id: Id) -> Result<bool, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let existed = inner
            .layouts
            .get(&layout_id)
            .is_some_and(|l| l.server_id == server_id);
        if existed {
            inner.layouts.remove(&layout_id);
            // Mirror the Postgres FK: templates lose the reference, they
            // are not deleted.
            for template in inner.templates.values_mut() {
                if template.layout_id == Some(layout_id) {
                    template.layout_id = None;
                }
            }
        }
        Ok(existed)
    }

    async fn set_layout_logo(
        &self,
        server_id: Id,
        layout_id: Id,
        data: Vec<u8>,
        content_type: String,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if inner
            .layouts
            .get(&layout_id)
            .is_some_and(|l| l.server_id == server_id)
        {
            inner.layout_logos.insert(layout_id, (data, content_type));
        }
        Ok(())
    }

    async fn layout_logo(
        &self,
        layout_uuid: &str,
    ) -> Result<Option<(Vec<u8>, String)>, StoreError> {
        let inner = self.inner.read().unwrap();
        let Some(layout) = inner.layouts.values().find(|l| l.uuid == layout_uuid) else {
            return Ok(None);
        };
        Ok(inner.layout_logos.get(&layout.id).cloned())
    }

    async fn store_dmarc_report(&self, new: NewDmarcReport) -> Result<DmarcReport, StoreError> {
        Ok(self.insert_dmarc_report(new))
    }

    async fn dmarc_reports(
        &self,
        server_id: Id,
        filter: &DmarcFilter,
    ) -> Result<Vec<DmarcReport>, StoreError> {
        Ok(self.dmarc_reports_for(server_id, filter))
    }

    async fn dmarc_report(
        &self,
        server_id: Id,
        report_id: i64,
    ) -> Result<Option<(DmarcReport, Vec<DmarcRecordRow>)>, StoreError> {
        Ok(self.dmarc_report_for(server_id, report_id))
    }

    async fn dmarc_records(
        &self,
        server_id: Id,
        filter: &DmarcFilter,
    ) -> Result<Vec<DmarcRecordRow>, StoreError> {
        Ok(self.dmarc_records_for(server_id, filter))
    }

    async fn create_message_share(&self, new: NewMessageShare) -> Result<MessageShare, StoreError> {
        Ok(self.insert_message_share(new))
    }

    async fn message_share_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<MessageShare>, StoreError> {
        Ok(self.find_message_share(token_hash))
    }

    async fn address_suppressed(
        &self,
        server_id: Id,
        address: &str,
        stream_id: Option<Id>,
    ) -> Result<bool, StoreError> {
        Ok(self.inner.read().unwrap().suppressions.values().any(|s| {
            s.server_id == server_id
                && s.address == address
                && (s.stream_id.is_none() || s.stream_id == stream_id)
        }))
    }

    async fn create_unsubscribe_token(
        &self,
        server_id: Id,
        stream_id: Option<Id>,
        address: &str,
    ) -> Result<String, StoreError> {
        let token = crate::token::generate_token(32);
        self.inner.write().unwrap().unsubscribe_tokens.push((
            token.clone(),
            server_id,
            stream_id,
            address.to_string(),
        ));
        Ok(token)
    }

    async fn resolve_unsubscribe_token(
        &self,
        token: &str,
    ) -> Result<Option<(Id, Option<Id>, String)>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .unsubscribe_tokens
            .iter()
            .find(|(t, ..)| t == token)
            .map(|(_, server_id, stream_id, address)| (*server_id, *stream_id, address.clone())))
    }

    async fn record_unsubscribe(&self, token: &str) -> Result<bool, StoreError> {
        let Some((server_id, stream_id, address)) = self.resolve_unsubscribe_token(token).await?
        else {
            return Ok(false);
        };
        // Idempotent: a duplicate stream-scoped suppression is not an error.
        match self
            .create_suppression(NewSuppression {
                server_id,
                suppression_type: "unsubscribe".into(),
                address: address.clone(),
                reason: Some("Unsubscribed via List-Unsubscribe".into()),
                stream_id,
            })
            .await
        {
            Ok(_) | Err(StoreError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
        // Flip the opt-in to `unsubscribed` for the stream this token targets
        // (subscriptions always belong to a concrete stream).
        if let Some(stream_id) = stream_id {
            self.upsert_subscription(server_id, stream_id, &address, "unsubscribed")
                .await?;
        }
        Ok(true)
    }

    async fn record_complaint_by_token(&self, token: &str) -> Result<bool, StoreError> {
        let Some((server_id, stream_id, address)) = self.resolve_unsubscribe_token(token).await?
        else {
            return Ok(false);
        };
        // Idempotent: a duplicate stream-scoped suppression is not an error.
        match self
            .create_suppression(NewSuppression {
                server_id,
                suppression_type: "complaint".into(),
                address: address.clone(),
                reason: Some("Spam complaint (feedback loop)".into()),
                stream_id,
            })
            .await
        {
            Ok(_) | Err(StoreError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
        // Flip the opt-in closed for the stream this token targets (a
        // subscription always belongs to a concrete stream).
        if let Some(stream_id) = stream_id {
            self.upsert_subscription(server_id, stream_id, &address, "unsubscribed")
                .await?;
        }
        Ok(true)
    }

    async fn list_subscriptions(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Subscription>, StoreError> {
        let mut subscriptions: Vec<Subscription> = self
            .inner
            .read()
            .unwrap()
            .subscriptions
            .values()
            .filter(|s| s.server_id == server_id && s.stream_id == stream_id)
            .cloned()
            .collect();
        subscriptions.sort_by_key(|s| s.id);
        Ok(subscriptions)
    }

    async fn upsert_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
        status: &str,
    ) -> Result<Subscription, StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(existing) = inner
            .subscriptions
            .values_mut()
            .find(|s| s.server_id == server_id && s.stream_id == stream_id && s.address == address)
        {
            existing.status = status.to_string();
            return Ok(existing.clone());
        }
        drop(inner);
        let id = self.next_id();
        let subscription = Subscription {
            id,
            server_id,
            stream_id,
            address: address.to_string(),
            status: status.to_string(),
            created_at: Some(chrono::Utc::now()),
        };
        self.inner
            .write()
            .unwrap()
            .subscriptions
            .insert(id, subscription.clone());
        Ok(subscription)
    }

    async fn remove_subscription(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let id = inner
            .subscriptions
            .values()
            .find(|s| s.server_id == server_id && s.stream_id == stream_id && s.address == address)
            .map(|s| s.id);
        Ok(id.map(|id| inner.subscriptions.remove(&id)).is_some())
    }

    async fn is_subscribed(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<bool, StoreError> {
        Ok(self.inner.read().unwrap().subscriptions.values().any(|s| {
            s.server_id == server_id
                && s.stream_id == stream_id
                && s.address == address
                && s.status == "subscribed"
        }))
    }

    async fn record_complaint(
        &self,
        server_id: Id,
        stream_id: Id,
        address: &str,
    ) -> Result<Subscription, StoreError> {
        // Idempotent: a duplicate stream-scoped suppression is not an error
        // (mirrors record_unsubscribe).
        match self
            .create_suppression(NewSuppression {
                server_id,
                suppression_type: "complaint".into(),
                address: address.to_string(),
                reason: Some("Marked as spam".into()),
                stream_id: Some(stream_id),
            })
            .await
        {
            Ok(_) | Err(StoreError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
        // Flip the opt-in closed so the send gate rejects future broadcasts.
        self.upsert_subscription(server_id, stream_id, address, "unsubscribed")
            .await
    }

    async fn create_campaign(&self, new: NewCampaign) -> Result<Campaign, StoreError> {
        Ok(self.insert_campaign(new))
    }

    async fn get_campaign(&self, server_id: Id, id: Id) -> Result<Option<Campaign>, StoreError> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .campaigns
            .get(&id)
            .filter(|c| c.server_id == server_id)
            .cloned())
    }

    async fn list_campaigns(
        &self,
        server_id: Id,
        stream_id: Id,
    ) -> Result<Vec<Campaign>, StoreError> {
        let mut campaigns: Vec<Campaign> = self
            .inner
            .read()
            .unwrap()
            .campaigns
            .values()
            .filter(|c| c.server_id == server_id && c.stream_id == stream_id)
            .cloned()
            .collect();
        campaigns.sort_by_key(|c| std::cmp::Reverse(c.id));
        Ok(campaigns)
    }

    async fn list_server_campaigns(&self, server_id: Id) -> Result<Vec<Campaign>, StoreError> {
        let mut campaigns: Vec<Campaign> = self
            .inner
            .read()
            .unwrap()
            .campaigns
            .values()
            .filter(|c| c.server_id == server_id)
            .cloned()
            .collect();
        campaigns.sort_by_key(|c| std::cmp::Reverse(c.id));
        Ok(campaigns)
    }

    async fn update_campaign(
        &self,
        server_id: Id,
        id: Id,
        update: CampaignUpdate,
    ) -> Result<Option<Campaign>, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let Some(campaign) = inner
            .campaigns
            .get_mut(&id)
            .filter(|c| c.server_id == server_id)
        else {
            return Ok(None);
        };
        if let Some(name) = update.name {
            campaign.name = name;
        }
        if let Some(subject) = update.subject {
            campaign.subject = subject;
        }
        if let Some(from_address) = update.from_address {
            campaign.from_address = from_address;
        }
        if let Some(html_body) = update.html_body {
            campaign.html_body = html_body;
        }
        if let Some(text_body) = update.text_body {
            campaign.text_body = text_body;
        }
        if let Some(scheduled_at) = update.scheduled_at {
            campaign.scheduled_at = scheduled_at;
        }
        if let Some(status) = update.status {
            campaign.status = status;
        }
        if let Some(total) = update.total {
            campaign.total = total;
        }
        Ok(Some(campaign.clone()))
    }

    async fn claim_due_campaigns(
        &self,
        server_id: Id,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Campaign>, StoreError> {
        let mut inner = self.inner.write().unwrap();
        let mut claimed = Vec::new();
        for campaign in inner.campaigns.values_mut() {
            if campaign.server_id == server_id
                && campaign.status == "scheduled"
                && campaign.scheduled_at.is_some_and(|at| at <= now)
            {
                campaign.status = "sending".into();
                claimed.push(campaign.clone());
            }
        }
        claimed.sort_by_key(|c| c.id);
        Ok(claimed)
    }

    async fn set_campaign_progress(
        &self,
        server_id: Id,
        id: Id,
        sent: i64,
        status: &str,
        completed: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if let Some(campaign) = inner.campaigns.get_mut(&id) {
            if campaign.server_id == server_id {
                campaign.sent = sent;
                campaign.status = status.to_string();
                campaign.completed_at = completed;
            }
        }
        Ok(())
    }

    async fn set_message_campaign(
        &self,
        server_id: Id,
        message_id: i64,
        campaign_id: Id,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap();
        if inner
            .messages
            .iter()
            .any(|m| m.id == message_id && m.server_id == server_id)
        {
            inner.message_campaigns.insert(message_id, campaign_id);
            // Keep the record's own field in lockstep with the Postgres column,
            // so reads (message_json / campaign filter) reflect the attribution.
            if let Some(record) = inner.messages.iter_mut().find(|m| m.id == message_id) {
                record.campaign_id = Some(campaign_id);
            }
        }
        Ok(())
    }

    async fn campaign_stats(
        &self,
        server_id: Id,
        campaign_id: Id,
    ) -> Result<CampaignStats, StoreError> {
        use std::collections::HashSet;
        let inner = self.inner.read().unwrap();
        let Some(campaign) = inner
            .campaigns
            .get(&campaign_id)
            .filter(|c| c.server_id == server_id)
        else {
            return Ok(CampaignStats::default());
        };

        // Messages attributed to this campaign (tenant-scoped).
        let ids: HashSet<i64> = inner
            .message_campaigns
            .iter()
            .filter(|(_, cid)| **cid == campaign_id)
            .map(|(mid, _)| *mid)
            .collect();

        let mut delivered = 0i64;
        let mut failed = 0i64;
        for message in inner
            .messages
            .iter()
            .filter(|m| m.server_id == server_id && ids.contains(&m.id))
        {
            if message.status == "Sent" && !message.held {
                delivered += 1;
            }
            if message.status == "Bounced" || message.status == "HardFail" || message.bounce {
                failed += 1;
            }
        }

        let opened = inner
            .message_opens
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, _)| *id)
            .collect::<HashSet<i64>>()
            .len() as i64;
        let clicked = inner
            .message_clicks
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, _)| *id)
            .collect::<HashSet<i64>>()
            .len() as i64;

        // Stream-scoped unsubscribe/complaint suppressions of the campaign's
        // stream. (In-memory suppressions carry no timestamp, so the
        // created-at cut-off the Postgres store applies is not modelled here.)
        let unsubscribed = inner
            .suppressions
            .values()
            .filter(|s| {
                s.server_id == server_id
                    && s.stream_id == Some(campaign.stream_id)
                    && matches!(s.suppression_type.as_str(), "unsubscribe" | "complaint")
            })
            .count() as i64;

        Ok(CampaignStats {
            total: campaign.total,
            sent: campaign.sent,
            delivered,
            failed,
            opened,
            clicked,
            unsubscribed,
        })
    }

    async fn list_all_servers(&self) -> Result<Vec<Server>, StoreError> {
        Ok(self.servers())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bounce::BounceCategory;
    use crate::message::{MessageScope, QueuedMessage};
    use crate::store::MemoryStore;
    use chrono::{Duration, Utc};

    fn queued(server_id: Id, tag: Option<&str>) -> QueuedMessage {
        QueuedMessage {
            server_id,
            rcpt_to: "to@example.com".into(),
            mail_from: "from@example.com".into(),
            raw_message: b"Subject: T\r\n\r\nx\r\n".to_vec(),
            received_with_ssl: false,
            scope: MessageScope::Outgoing,
            bounce: false,
            domain_id: None,
            credential_id: None,
            route_id: None,
            tag: tag.map(str::to_string),
            metadata: None,
            stream_id: None,
        }
    }

    #[tokio::test]
    async fn tags_are_counted_windowed_and_tenant_scoped() {
        let store = MemoryStore::new();
        store.insert_message_record(queued(1, Some("welcome")));
        store.insert_message_record(queued(1, Some("welcome")));
        store.insert_message_record(queued(1, Some("promo")));
        store.insert_message_record(queued(1, None));
        store.insert_message_record(queued(2, Some("other")));
        // a stale tag outside the window is not listed
        let stale = store.insert_message_record(queued(1, Some("stale"))).id;
        store.set_message_created_at(stale, Utc::now() - Duration::days(40));

        let since = Utc::now() - Duration::days(30);
        let tags = ServerStore::tags(&store, 1, since).await.unwrap();
        assert_eq!(
            tags,
            vec![
                TagCount {
                    tag: "welcome".into(),
                    count: 2
                },
                TagCount {
                    tag: "promo".into(),
                    count: 1
                },
            ]
        );

        // tenant scoping: server 2 sees only its own tag
        let other = ServerStore::tags(&store, 2, since).await.unwrap();
        assert_eq!(
            other,
            vec![TagCount {
                tag: "other".into(),
                count: 1
            }]
        );
    }

    fn to(server_id: Id, rcpt_to: &str) -> QueuedMessage {
        QueuedMessage {
            rcpt_to: rcpt_to.into(),
            ..queued(server_id, None)
        }
    }

    fn window(days: i64) -> RecipientFilter {
        RecipientFilter {
            from: Utc::now() - Duration::days(days),
            to: Utc::now(),
            query: None,
            address: None,
            status: None,
            sort: RecipientSort::LastActivity,
            offset: 0,
            limit: 100,
        }
    }

    #[tokio::test]
    async fn messages_filter_by_recipient_and_time_window() {
        let store = MemoryStore::new();
        let now = Utc::now();
        let recent = store.insert_message_record(to(1, "Jane@x.example")).id;
        let older = store.insert_message_record(to(1, "jane@x.example")).id;
        let theirs = store.insert_message_record(to(2, "jane@x.example")).id;
        store.set_message_created_at(recent, now - Duration::hours(1));
        store.set_message_created_at(older, now - Duration::days(10));
        store.set_message_created_at(theirs, now - Duration::hours(1));

        let ids = |records: Vec<crate::message::MessageRecord>| {
            records.into_iter().map(|m| m.id).collect::<Vec<_>>()
        };
        let filter = |from: Option<i64>, to: Option<i64>| MessageFilter {
            rcpt_to: Some("JANE@x.example".into()),
            from: from.map(|h| now - Duration::hours(h)),
            to: to.map(|h| now - Duration::hours(h)),
            ..Default::default()
        };
        let all = ServerStore::messages(&store, 1, &filter(None, None))
            .await
            .unwrap();
        assert_eq!(ids(all), vec![older, recent]);
        let list = |f: MessageFilter| store.messages_filtered(1, &f);
        assert_eq!(ids(list(filter(Some(24), None))), vec![recent]);
        assert_eq!(ids(list(filter(None, Some(24)))), vec![older]);
        assert_eq!(ids(list(filter(Some(24), Some(2)))), Vec::<i64>::new());
        // both bounds are inclusive
        let exact = MessageFilter {
            from: Some(now - Duration::hours(1)),
            to: Some(now - Duration::hours(1)),
            ..Default::default()
        };
        assert_eq!(ids(list(exact)), vec![recent]);
        // tenant scoping
        let other = ServerStore::messages(&store, 2, &filter(Some(24), None))
            .await
            .unwrap();
        assert_eq!(ids(other), vec![theirs]);
    }

    #[tokio::test]
    async fn recipients_group_count_page_and_stay_tenant_scoped() {
        let store = MemoryStore::new();
        let now = Utc::now();
        let a1 = store.insert_message_record(to(1, "A@x.example")).id;
        let a2 = store.insert_message_record(to(1, "a@x.example")).id;
        let b = store.insert_message_record(to(1, "b@x.example")).id;
        let old = store.insert_message_record(to(1, "old@x.example")).id;
        let mut incoming = to(1, "in@x.example");
        incoming.scope = MessageScope::Incoming;
        store.insert_message_record(incoming);
        // another server's mail to the same address never counts
        store.insert_message_record(to(2, "a@x.example"));
        store.set_message_created_at(a1, now - Duration::hours(5));
        store.set_message_created_at(a2, now - Duration::hours(4));
        store.set_message_created_at(b, now - Duration::hours(1));
        store.set_message_created_at(old, now - Duration::days(40));
        store.set_message_status(a1, "Sent");
        store.set_message_status(a2, "HardFail");
        store.set_message_status(b, "Held");
        store.insert_open_record(
            a1,
            ActivityEvent {
                ip_address: None,
                user_agent: None,
                url: None,
                created_at: now,
            },
        );

        let page = ServerStore::recipients(&store, 1, &window(30))
            .await
            .unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.total_messages, 3);
        assert_eq!(page.recipients[0].address, "b@x.example");
        let a = &page.recipients[1];
        assert_eq!(a.address, "a@x.example");
        assert_eq!((a.messages, a.sent, a.hard_fail, a.opens), (2, 1, 1, 1));
        assert_eq!(a.latest_status, "HardFail");
        assert_eq!(a.latest_message_id, a2);
        assert_eq!(a.first_message_at, now - Duration::hours(5));

        // sort by messages, latest-status filter, exact address, paging
        let by_count = RecipientFilter {
            sort: RecipientSort::Messages,
            ..window(30)
        };
        let page = ServerStore::recipients(&store, 1, &by_count).await.unwrap();
        assert_eq!(page.recipients[0].address, "a@x.example");
        let held = RecipientFilter {
            status: Some("Held".into()),
            ..window(30)
        };
        let page = ServerStore::recipients(&store, 1, &held).await.unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.recipients[0].address, "b@x.example");
        let exact = RecipientFilter {
            address: Some("A@X.EXAMPLE".into()),
            ..window(30)
        };
        let page = ServerStore::recipients(&store, 1, &exact).await.unwrap();
        assert_eq!(page.total, 1);
        let paged = RecipientFilter {
            offset: 1,
            limit: 1,
            ..window(30)
        };
        let page = ServerStore::recipients(&store, 1, &paged).await.unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.recipients.len(), 1);
        assert_eq!(page.recipients[0].address, "a@x.example");

        // a wider window reaches the old message
        let page = ServerStore::recipients(&store, 1, &window(90))
            .await
            .unwrap();
        assert_eq!(page.total, 3);
        // server 2 sees only its own recipient
        let page = ServerStore::recipients(&store, 2, &window(30))
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.recipients[0].messages, 1);
    }

    #[tokio::test]
    async fn stats_scope_to_a_tag_and_break_bounces_down_by_category() {
        let store = MemoryStore::new();
        let sent = store.insert_message_record(queued(1, Some("t1"))).id;
        store.set_message_status(sent, "Sent");
        // terminal 5xx failure classified hard
        let hard = store.insert_message_record(queued(1, Some("t1"))).id;
        store.set_message_status(hard, "HardFail");
        store.set_bounce_category(hard, BounceCategory::Hard);
        // exhausted 4xx failure classified soft
        let soft = store.insert_message_record(queued(1, Some("t2"))).id;
        store.set_message_status(soft, "HardFail");
        store.set_bounce_category(soft, BounceCategory::Soft);
        // an unclassified bounce counts as undetermined
        let dsn = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(dsn, "Bounced");
        // a correlated inbound DSN is excluded because its original owns the
        // bounce count
        let mut correlated = queued(1, None);
        correlated.scope = MessageScope::Incoming;
        correlated.bounce = true;
        let correlated = store.insert_message_record(correlated).id;
        store.set_bounce_category(correlated, BounceCategory::Hard);
        store.set_bounce_for_id(correlated, hard);
        store.set_message_status(correlated, "Processed");
        // A processed return-path message that was not correlated still owns
        // its category and must remain visible in the breakdown.
        let mut uncorrelated = queued(1, None);
        uncorrelated.scope = MessageScope::Incoming;
        uncorrelated.bounce = true;
        let uncorrelated = store.insert_message_record(uncorrelated).id;
        store.set_bounce_category(uncorrelated, BounceCategory::Hard);
        store.set_message_status(uncorrelated, "Processed");

        let all = ServerStore::message_stats(&store, 1, &StatsFilter::default())
            .await
            .unwrap();
        assert_eq!(all.total, 6);
        assert_eq!(all.bounces_hard, 2);
        assert_eq!(all.bounces_soft, 1);
        assert_eq!(all.bounces_undetermined, 1);

        let t1 = ServerStore::message_stats(
            &store,
            1,
            &StatsFilter {
                tag: Some("t1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(t1.total, 2);
        assert_eq!(t1.sent, 1);
        assert_eq!(t1.hard_fail, 1);
        assert_eq!(t1.bounces_hard, 1);
        assert_eq!(t1.bounces_soft, 0);
        assert_eq!(t1.bounces_undetermined, 0);

        let missing = ServerStore::message_stats(
            &store,
            1,
            &StatsFilter {
                tag: Some("missing".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(missing.total, 0);
    }

    #[tokio::test]
    async fn api_request_log_records_filters_scopes_and_prunes() {
        let store = MemoryStore::new();
        let entry = |server_id: Id, method: &str, status: i32| NewApiRequest {
            server_id,
            method: method.into(),
            path: "/api/v2/server/messages".into(),
            status_code: status,
            duration_ms: 12,
            user_agent: Some("test-agent".into()),
        };
        ServerStore::record_api_request(&store, entry(1, "GET", 200))
            .await
            .unwrap();
        ServerStore::record_api_request(&store, entry(1, "POST", 404))
            .await
            .unwrap();
        ServerStore::record_api_request(&store, entry(2, "GET", 200))
            .await
            .unwrap();

        // newest first, scoped to the server
        let all = ServerStore::api_requests(&store, 1, &ApiRequestFilter::default())
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].method, "POST");
        assert_eq!(all[0].path, "/api/v2/server/messages");

        // status-class filter (4 = 4xx)
        let four = ServerStore::api_requests(
            &store,
            1,
            &ApiRequestFilter {
                status_class: Some(4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(four.len(), 1);
        assert_eq!(four[0].status_code, 404);

        // method filter is case-insensitive
        let gets = ServerStore::api_requests(
            &store,
            1,
            &ApiRequestFilter {
                method: Some("get".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(gets.len(), 1);

        // the foreign server sees only its own entry
        let other = ServerStore::api_requests(&store, 2, &ApiRequestFilter::default())
            .await
            .unwrap();
        assert_eq!(other.len(), 1);

        // retention: entries older than the cutoff are pruned
        let old_id = all[1].id;
        store.set_api_request_created_at(old_id, Utc::now() - Duration::days(31));
        let removed = ServerStore::prune_api_requests(&store, Utc::now() - Duration::days(30))
            .await
            .unwrap();
        assert_eq!(removed, 1);
        let remaining = ServerStore::api_requests(&store, 1, &ApiRequestFilter::default())
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, all[0].id);
    }

    /// Build an imported (completed) message carrying one delivery, one open
    /// and one click, timestamped `at`.
    fn imported(server_id: Id, at: chrono::DateTime<Utc>) -> ImportMessage {
        ImportMessage {
            server_id,
            scope: MessageScope::Outgoing,
            mail_from: "from@example.com".into(),
            rcpt_to: "to@example.com".into(),
            raw_message: b"Subject: T\r\n\r\nx\r\n".to_vec(),
            received_with_ssl: false,
            bounce: false,
            tag: None,
            domain_id: None,
            credential_id: None,
            created_at: at,
            deliveries: vec![ImportDelivery {
                status: "Sent".into(),
                details: None,
                output: Some("250 OK".into()),
                sent_with_ssl: true,
                created_at: at,
            }],
            opens: vec![ImportEvent {
                created_at: at,
                ip: Some("1.2.3.4".into()),
                user_agent: Some("agent".into()),
            }],
            clicks: vec![ImportClick {
                url: "https://example.com".into(),
                created_at: at,
            }],
        }
    }

    #[tokio::test]
    async fn prune_messages_removes_expired_with_dependents_and_keeps_recent() {
        let store = MemoryStore::new();
        let old_id =
            ServerStore::import_message(&store, imported(1, Utc::now() - Duration::days(90)))
                .await
                .unwrap();
        let recent_id =
            ServerStore::import_message(&store, imported(1, Utc::now() - Duration::days(1)))
                .await
                .unwrap();

        // A far-past cutoff prunes nothing.
        let none = ServerStore::prune_messages(&store, Utc::now() - Duration::days(365))
            .await
            .unwrap();
        assert_eq!(none, 0);
        assert_eq!(
            ServerStore::messages(&store, 1, &MessageFilter::default())
                .await
                .unwrap()
                .len(),
            2
        );

        // A 30-day cutoff prunes the old message and its dependents only.
        let removed = ServerStore::prune_messages(&store, Utc::now() - Duration::days(30))
            .await
            .unwrap();
        assert_eq!(removed, 1);

        assert!(ServerStore::message(&store, 1, old_id)
            .await
            .unwrap()
            .is_none());
        assert!(ServerStore::deliveries(&store, 1, old_id)
            .await
            .unwrap()
            .is_empty());
        assert!(ServerStore::opens(&store, 1, old_id)
            .await
            .unwrap()
            .is_empty());
        assert!(ServerStore::clicks(&store, 1, old_id)
            .await
            .unwrap()
            .is_empty());

        // The recent message and its activity survive intact.
        assert!(ServerStore::message(&store, 1, recent_id)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            ServerStore::deliveries(&store, 1, recent_id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ServerStore::opens(&store, 1, recent_id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ServerStore::clicks(&store, 1, recent_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn pruning_an_original_clears_the_link_without_recounting_its_dsn() {
        let store = MemoryStore::new();
        let now = Utc::now();
        let original_id =
            ServerStore::import_message(&store, imported(1, now - Duration::days(90)))
                .await
                .unwrap();
        let mut dsn = queued(1, None);
        dsn.scope = MessageScope::Incoming;
        dsn.bounce = true;
        let dsn_id = store.insert_message_record(dsn).id;
        store.set_message_created_at(dsn_id, now - Duration::days(1));
        store.set_bounce_category(dsn_id, BounceCategory::Hard);
        store.set_bounce_for_id(dsn_id, original_id);
        store.set_message_status(dsn_id, "Processed");

        let recent = StatsFilter {
            from: Some(now - Duration::days(30)),
            ..Default::default()
        };
        assert_eq!(
            ServerStore::message_stats(&store, 1, &recent)
                .await
                .unwrap()
                .bounces_hard,
            0
        );

        assert_eq!(
            ServerStore::prune_messages(&store, now - Duration::days(30))
                .await
                .unwrap(),
            1
        );
        let retained_dsn = ServerStore::message(&store, 1, dsn_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retained_dsn.bounce_for_id, None);
        assert!(retained_dsn.bounce_correlated_at.is_some());
        assert_eq!(
            ServerStore::message_stats(&store, 1, &recent)
                .await
                .unwrap()
                .bounces_hard,
            0
        );
    }

    #[tokio::test]
    async fn stream_scoped_suppression_blocks_only_its_stream() {
        let store = MemoryStore::new();
        // Suppress addr on stream 10 only.
        store
            .create_suppression(NewSuppression {
                server_id: 1,
                suppression_type: "unsubscribe".into(),
                address: "a@dest.example".into(),
                reason: None,
                stream_id: Some(10),
            })
            .await
            .unwrap();

        // Blocked on the matching stream, not on another stream, not server-wide.
        assert!(
            ServerStore::address_suppressed(&store, 1, "a@dest.example", Some(10))
                .await
                .unwrap()
        );
        assert!(
            !ServerStore::address_suppressed(&store, 1, "a@dest.example", Some(20))
                .await
                .unwrap()
        );
        assert!(
            !ServerStore::address_suppressed(&store, 1, "a@dest.example", None)
                .await
                .unwrap()
        );
        // Not another tenant's problem.
        assert!(
            !ServerStore::address_suppressed(&store, 2, "a@dest.example", Some(10))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn server_wide_suppression_blocks_every_stream() {
        let store = MemoryStore::new();
        store
            .create_suppression(NewSuppression {
                server_id: 1,
                suppression_type: "recipient".into(),
                address: "b@dest.example".into(),
                reason: Some("hard bounce".into()),
                stream_id: None,
            })
            .await
            .unwrap();

        assert!(
            ServerStore::address_suppressed(&store, 1, "b@dest.example", None)
                .await
                .unwrap()
        );
        assert!(
            ServerStore::address_suppressed(&store, 1, "b@dest.example", Some(10))
                .await
                .unwrap()
        );
        assert!(
            ServerStore::address_suppressed(&store, 1, "b@dest.example", Some(99))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn unsubscribe_token_roundtrips_and_record_is_idempotent() {
        let store = MemoryStore::new();
        let token = ServerStore::create_unsubscribe_token(&store, 1, Some(7), "c@dest.example")
            .await
            .unwrap();

        let resolved = ServerStore::resolve_unsubscribe_token(&store, &token)
            .await
            .unwrap();
        assert_eq!(resolved, Some((1, Some(7), "c@dest.example".to_string())));
        assert_eq!(
            ServerStore::resolve_unsubscribe_token(&store, "nope")
                .await
                .unwrap(),
            None
        );

        // Recording creates the stream-scoped suppression; unknown token → false.
        assert!(ServerStore::record_unsubscribe(&store, &token)
            .await
            .unwrap());
        assert!(!ServerStore::record_unsubscribe(&store, "nope")
            .await
            .unwrap());
        // Idempotent: recording the same token again is still Ok(true), no dup.
        assert!(ServerStore::record_unsubscribe(&store, &token)
            .await
            .unwrap());

        assert!(
            ServerStore::address_suppressed(&store, 1, "c@dest.example", Some(7))
                .await
                .unwrap()
        );
        // Only scoped to stream 7 — a transactional stream is unaffected.
        assert!(
            !ServerStore::address_suppressed(&store, 1, "c@dest.example", Some(1))
                .await
                .unwrap()
        );
        let suppressions = store.list_suppressions(1).await.unwrap();
        assert_eq!(suppressions.len(), 1);
        assert_eq!(suppressions[0].suppression_type, "unsubscribe");
        assert_eq!(suppressions[0].stream_id, Some(7));
    }

    #[tokio::test]
    async fn subscriptions_upsert_list_remove_and_gate_sends() {
        let store = MemoryStore::new();

        // Opt in, and idempotently upsert to the same status.
        let created =
            ServerStore::upsert_subscription(&store, 1, 7, "a@dest.example", "subscribed")
                .await
                .unwrap();
        assert_eq!(created.status, "subscribed");
        assert_eq!(created.stream_id, 7);
        assert!(ServerStore::is_subscribed(&store, 1, 7, "a@dest.example")
            .await
            .unwrap());
        // Not opted in to another stream, not another tenant.
        assert!(!ServerStore::is_subscribed(&store, 1, 8, "a@dest.example")
            .await
            .unwrap());
        assert!(!ServerStore::is_subscribed(&store, 2, 7, "a@dest.example")
            .await
            .unwrap());

        // Upsert flips status in place (no duplicate row).
        let flipped =
            ServerStore::upsert_subscription(&store, 1, 7, "a@dest.example", "unsubscribed")
                .await
                .unwrap();
        assert_eq!(flipped.id, created.id);
        assert_eq!(flipped.status, "unsubscribed");
        assert!(!ServerStore::is_subscribed(&store, 1, 7, "a@dest.example")
            .await
            .unwrap());

        // A second address, then list is stream-scoped and ordered by id.
        ServerStore::upsert_subscription(&store, 1, 7, "b@dest.example", "subscribed")
            .await
            .unwrap();
        let list = ServerStore::list_subscriptions(&store, 1, 7).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].address, "a@dest.example");
        assert_eq!(list[1].address, "b@dest.example");

        // Remove is a boolean; a second remove is a no-op.
        assert!(
            ServerStore::remove_subscription(&store, 1, 7, "a@dest.example")
                .await
                .unwrap()
        );
        assert!(
            !ServerStore::remove_subscription(&store, 1, 7, "a@dest.example")
                .await
                .unwrap()
        );
        assert_eq!(
            ServerStore::list_subscriptions(&store, 1, 7)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn record_unsubscribe_flips_the_subscription_to_unsubscribed() {
        let store = MemoryStore::new();
        // Opt in on stream 7, then unsubscribe via a one-click token.
        ServerStore::upsert_subscription(&store, 1, 7, "c@dest.example", "subscribed")
            .await
            .unwrap();
        assert!(ServerStore::is_subscribed(&store, 1, 7, "c@dest.example")
            .await
            .unwrap());

        let token = ServerStore::create_unsubscribe_token(&store, 1, Some(7), "c@dest.example")
            .await
            .unwrap();
        assert!(ServerStore::record_unsubscribe(&store, &token)
            .await
            .unwrap());

        // The subscription is now unsubscribed (the send gate closes) AND a
        // stream-scoped suppression exists.
        assert!(!ServerStore::is_subscribed(&store, 1, 7, "c@dest.example")
            .await
            .unwrap());
        let subscriptions = ServerStore::list_subscriptions(&store, 1, 7).await.unwrap();
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].status, "unsubscribed");
        assert!(
            ServerStore::address_suppressed(&store, 1, "c@dest.example", Some(7))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn record_complaint_by_token_suppresses_and_opts_out() {
        let store = MemoryStore::new();
        // Opt in on the broadcast stream, then a feedback-loop complaint
        // arrives carrying the recipient's unsubscribe token.
        ServerStore::upsert_subscription(&store, 1, 7, "c@dest.example", "subscribed")
            .await
            .unwrap();
        let token = ServerStore::create_unsubscribe_token(&store, 1, Some(7), "c@dest.example")
            .await
            .unwrap();

        // A known token matches; an unknown token is a no-op returning false.
        assert!(ServerStore::record_complaint_by_token(&store, &token)
            .await
            .unwrap());
        assert!(!ServerStore::record_complaint_by_token(&store, "nope")
            .await
            .unwrap());
        // Idempotent: recording the same token again is still Ok(true), no dup.
        assert!(ServerStore::record_complaint_by_token(&store, &token)
            .await
            .unwrap());

        // The recipient is now stream-suppressed as `complaint` and the opt-in
        // is closed (is_subscribed reads false).
        assert!(!ServerStore::is_subscribed(&store, 1, 7, "c@dest.example")
            .await
            .unwrap());
        assert!(
            ServerStore::address_suppressed(&store, 1, "c@dest.example", Some(7))
                .await
                .unwrap()
        );
        let suppressions = store.list_suppressions(1).await.unwrap();
        assert_eq!(suppressions.len(), 1);
        assert_eq!(suppressions[0].suppression_type, "complaint");
        assert_eq!(suppressions[0].stream_id, Some(7));
        assert_eq!(
            suppressions[0].reason.as_deref(),
            Some("Spam complaint (feedback loop)")
        );
    }

    #[tokio::test]
    async fn pool_source_carries_the_pool_family_and_the_address_ipv6() {
        use crate::admin_store::{AdminStore, NewIpAddress};

        let fixtures = crate::testing::Fixtures::new();
        let store = fixtures.store();
        let server_id = fixtures.server_id();

        // No pool: nothing to look up.
        assert_eq!(
            ServerStore::pool_source_for(&*store, server_id, None, Some("198.51.100.1"))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            ServerStore::pool_source_for(&*store, server_id, None, None)
                .await
                .unwrap(),
            None
        );

        let pool = store.create_ip_pool("dual", false).await.unwrap();
        store
            .create_ip_address(NewIpAddress {
                ip_pool_id: pool.id,
                ipv4: "198.51.100.1".into(),
                ipv6: Some("2001:db8::1".into()),
                hostname: "out1.example".into(),
                priority: 10,
            })
            .await
            .unwrap();
        store
            .set_server_ip_pool(server_id, Some(pool.id))
            .await
            .unwrap();

        // A pool without a family of its own reports none.
        let source = ServerStore::pool_source_for(&*store, server_id, None, Some("198.51.100.1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.address_family, None);
        assert_eq!(source.ipv6.as_deref(), Some("2001:db8::1"));

        store
            .update_ip_pool(crate::model::IpPool {
                address_family: Some("prefer_ipv4".into()),
                ..pool.clone()
            })
            .await
            .unwrap();
        let source = ServerStore::pool_source_for(&*store, server_id, None, Some("198.51.100.1"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.address_family.as_deref(), Some("prefer_ipv4"));

        // An address that is not in the message's pool is not found.
        assert_eq!(
            ServerStore::pool_source_for(&*store, server_id, None, Some("203.0.113.9"))
                .await
                .unwrap(),
            None
        );
        // Without an address: the message has a pool, and its family.
        assert_eq!(
            ServerStore::pool_source_for(&*store, server_id, None, None)
                .await
                .unwrap(),
            Some(crate::model::PoolSource {
                address_family: Some("prefer_ipv4".into()),
                ipv6: None,
            })
        );
    }

    #[tokio::test]
    async fn source_address_checks_replace_and_prune() {
        use crate::admin_store::AdminStore;
        use crate::model::SourceAddressCheck;

        let store = crate::store::MemoryStore::new();
        let check = |address: &str, origin: &str, status: &str| SourceAddressCheck {
            address: address.into(),
            family: if address.contains(':') {
                "ipv6"
            } else {
                "ipv4"
            }
            .into(),
            origin: origin.into(),
            status: status.into(),
            ptr: Vec::new(),
            detail: String::new(),
            checked_by: "worker-host".into(),
            checked_at: chrono::Utc::now(),
        };
        store
            .record_source_address_checks(
                &[
                    check("198.51.100.1", "pool", "pass"),
                    check("198.51.100.2", "pool", "pass"),
                    check("2001:db8::9", "host", "no_ptr"),
                ],
                true,
            )
            .await
            .unwrap();
        let listed = store.list_source_address_checks().await.unwrap();
        // failures first
        assert_eq!(listed[0].address, "2001:db8::9");
        assert_eq!(listed.len(), 3);

        // The next run no longer sees 198.51.100.2 in a pool, and fixes the PTR.
        // A run that could not read every pool does not prune pool results.
        store
            .record_source_address_checks(&[check("2001:db8::9", "host", "no_ptr")], false)
            .await
            .unwrap();
        assert_eq!(store.list_source_address_checks().await.unwrap().len(), 3);

        let mut old_host = check("192.0.2.50", "host", "pass");
        old_host.checked_at = chrono::Utc::now() - chrono::Duration::days(8);
        store
            .record_source_address_checks(
                &[
                    check("198.51.100.1", "pool", "mismatch"),
                    check("2001:db8::9", "host", "pass"),
                    old_host,
                ],
                true,
            )
            .await
            .unwrap();
        let listed = store.list_source_address_checks().await.unwrap();
        let addresses: Vec<&str> = listed.iter().map(|c| c.address.as_str()).collect();
        assert_eq!(addresses, vec!["198.51.100.1", "2001:db8::9"]);
        assert_eq!(listed[0].status, "mismatch");
    }

    #[tokio::test]
    async fn stream_ip_pool_round_trips_and_resolves_source_ip() {
        use crate::admin_store::{AdminStore, NewIpAddress};

        let fixtures = crate::testing::Fixtures::new();
        let store = fixtures.store();
        let server_id = fixtures.server_id();

        // The server's own pool (today's behaviour): two addresses, so the
        // lowest priority number must win.
        let server_pool = store.create_ip_pool("server", false).await.unwrap();
        store
            .create_ip_address(NewIpAddress {
                ip_pool_id: server_pool.id,
                ipv4: "10.0.0.9".into(),
                ipv6: None,
                hostname: "b.example".into(),
                priority: 5,
            })
            .await
            .unwrap();
        store
            .create_ip_address(NewIpAddress {
                ip_pool_id: server_pool.id,
                ipv4: "10.0.0.1".into(),
                ipv6: None,
                hostname: "a.example".into(),
                priority: 0,
            })
            .await
            .unwrap();
        store
            .set_server_ip_pool(server_id, Some(server_pool.id))
            .await
            .unwrap();

        // A separate broadcast pool for the stream to source from.
        let stream_pool = store.create_ip_pool("stream", false).await.unwrap();
        store
            .create_ip_address(NewIpAddress {
                ip_pool_id: stream_pool.id,
                ipv4: "10.0.0.2".into(),
                ipv6: None,
                hostname: "c.example".into(),
                priority: 0,
            })
            .await
            .unwrap();

        // create_stream with an ip_pool_id round-trips (and persists).
        let with_pool = store
            .create_stream(NewStream {
                server_id,
                name: "Broadcast".into(),
                permalink: "broadcast".into(),
                stream_type: "broadcast".into(),
                ip_pool_id: Some(stream_pool.id),
            })
            .await
            .unwrap();
        assert_eq!(with_pool.ip_pool_id, Some(stream_pool.id));
        assert_eq!(
            store
                .stream_by_permalink(server_id, "broadcast")
                .await
                .unwrap()
                .unwrap()
                .ip_pool_id,
            Some(stream_pool.id)
        );

        let without_pool = store
            .create_stream(NewStream {
                server_id,
                name: "Transactional".into(),
                permalink: "outbound".into(),
                stream_type: "transactional".into(),
                ip_pool_id: None,
            })
            .await
            .unwrap();
        assert_eq!(without_pool.ip_pool_id, None);

        // The stream's own pool wins when set.
        assert_eq!(
            ServerStore::source_ip_for(&*store, server_id, Some(with_pool.id))
                .await
                .unwrap(),
            Some("10.0.0.2".to_string())
        );
        // A stream without a pool falls back to the server pool (highest
        // priority = lowest priority number).
        assert_eq!(
            ServerStore::source_ip_for(&*store, server_id, Some(without_pool.id))
                .await
                .unwrap(),
            Some("10.0.0.1".to_string())
        );
        // No stream at all resolves to the server pool exactly as before.
        assert_eq!(
            ServerStore::source_ip_for(&*store, server_id, None)
                .await
                .unwrap(),
            Some("10.0.0.1".to_string())
        );
        // A server with no pool resolves to None.
        assert_eq!(
            ServerStore::source_ip_for(&*store, 999_999, None)
                .await
                .unwrap(),
            None
        );

        // All of a pool's addresses, lowest priority number first: the stream
        // pool when set, else the server pool, else none.
        let ips = |addresses: Vec<IpAddress>| -> Vec<String> {
            addresses.into_iter().map(|a| a.ipv4).collect()
        };
        assert_eq!(
            ips(ServerStore::source_addresses_for(&*store, server_id, None)
                .await
                .unwrap()),
            vec!["10.0.0.1".to_string(), "10.0.0.9".to_string()]
        );
        assert_eq!(
            ips(
                ServerStore::source_addresses_for(&*store, server_id, Some(with_pool.id))
                    .await
                    .unwrap()
            ),
            vec!["10.0.0.2".to_string()]
        );
        assert!(ServerStore::source_addresses_for(&*store, 999_999, None)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn import_message_writes_a_completed_record_without_queuing() {
        let store = MemoryStore::new();
        let at = Utc::now() - Duration::days(5);
        let id = ServerStore::import_message(
            &store,
            ImportMessage {
                server_id: 1,
                scope: MessageScope::Outgoing,
                mail_from: "from@example.com".into(),
                rcpt_to: "to@example.net".into(),
                raw_message: b"Subject: Historical\r\nMessage-ID: <h1@x>\r\n\r\nBody\r\n".to_vec(),
                received_with_ssl: true,
                bounce: false,
                tag: Some("migrated".into()),
                domain_id: None,
                credential_id: None,
                created_at: at,
                deliveries: vec![ImportDelivery {
                    status: "Sent".into(),
                    details: Some("accepted".into()),
                    output: Some("250 OK".into()),
                    sent_with_ssl: true,
                    created_at: at,
                }],
                opens: vec![ImportEvent {
                    created_at: at,
                    ip: Some("1.2.3.4".into()),
                    user_agent: Some("UA/1.0".into()),
                }],
                clicks: vec![ImportClick {
                    url: "https://example.com/a".into(),
                    created_at: at,
                }],
            },
        )
        .await
        .unwrap();

        // The message shows up with the delivery-derived status, its original
        // timestamp, subject and tag.
        let record = ServerStore::message(&store, 1, id).await.unwrap().unwrap();
        assert_eq!(record.status, "Sent");
        assert_eq!(record.subject.as_deref(), Some("Historical"));
        assert_eq!(record.tag.as_deref(), Some("migrated"));
        assert_eq!(record.created_at, at);

        // Its deliveries, opens and clicks read back.
        assert_eq!(
            ServerStore::deliveries(&store, 1, id).await.unwrap().len(),
            1
        );
        let opens = ServerStore::opens(&store, 1, id).await.unwrap();
        assert_eq!(opens.len(), 1);
        assert_eq!(opens[0].ip_address.as_deref(), Some("1.2.3.4"));
        let clicks = ServerStore::clicks(&store, 1, id).await.unwrap();
        assert_eq!(clicks.len(), 1);
        assert_eq!(clicks[0].url.as_deref(), Some("https://example.com/a"));

        // Nothing was enqueued: the delivery-queue view stays empty (the
        // in-memory queue proxy only counts Pending outgoing messages).
        let queue = ServerStore::delivery_stats(&store, 1).await.unwrap();
        assert_eq!(queue.queued, 0);
    }

    #[tokio::test]
    async fn import_message_rejects_an_invalid_delivery_status() {
        let store = MemoryStore::new();
        let at = Utc::now();
        let result = ServerStore::import_message(
            &store,
            ImportMessage {
                server_id: 1,
                scope: MessageScope::Outgoing,
                mail_from: "from@example.com".into(),
                rcpt_to: "to@example.net".into(),
                raw_message: b"Subject: X\r\n\r\nBody\r\n".to_vec(),
                received_with_ssl: false,
                bounce: false,
                tag: None,
                domain_id: None,
                credential_id: None,
                created_at: at,
                deliveries: vec![ImportDelivery {
                    status: "Delivered".into(), // not one of the 5 allowed
                    details: None,
                    output: None,
                    sent_with_ssl: false,
                    created_at: at,
                }],
                opens: vec![],
                clicks: vec![],
            },
        )
        .await;
        assert!(result.is_err());
        // And nothing was written.
        assert!(ServerStore::messages(&store, 1, &MessageFilter::default())
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_held_outgoing_message_is_released_once() {
        let store = MemoryStore::new();
        let held = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(held, "Held");

        // another server does not reach it
        assert_eq!(
            store.release_held_message(2, held).await.unwrap(),
            OutboundRelease::NotFound
        );
        let OutboundRelease::Released(record) = store.release_held_message(1, held).await.unwrap()
        else {
            panic!("a held message is released");
        };
        assert_eq!(record.status, "Pending");
        assert!(!record.held);
        // released, it is no longer held
        assert_eq!(
            store.release_held_message(1, held).await.unwrap(),
            OutboundRelease::NotHeld {
                status: "Pending".into()
            }
        );

        let purged = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(purged, "Held");
        store.purge_message_content(purged);
        assert_eq!(
            store.release_held_message(1, purged).await.unwrap(),
            OutboundRelease::ContentPurged
        );

        let mut incoming = queued(1, None);
        incoming.scope = MessageScope::Incoming;
        let incoming = store.insert_message_record(incoming).id;
        store.set_message_status(incoming, "Held");
        assert_eq!(
            store.release_held_message(1, incoming).await.unwrap(),
            OutboundRelease::Incoming
        );
    }

    #[tokio::test]
    async fn deleting_a_held_message_removes_it_and_its_records() {
        let store = MemoryStore::new();
        let held = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(held, "Held");
        store.insert_delivery_record(
            held,
            DeliveryRecord {
                id: 1,
                status: "Held".into(),
                details: Some("recipient is on the suppression list".into()),
                output: None,
                sent_with_ssl: false,
                created_at: Utc::now(),
            },
        );
        let sent = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(sent, "Sent");

        assert_eq!(
            store.delete_held_message(2, held).await.unwrap(),
            HeldDeletion::NotFound
        );
        assert_eq!(
            store.delete_held_message(1, sent).await.unwrap(),
            HeldDeletion::NotHeld {
                status: "Sent".into()
            }
        );
        assert_eq!(
            store.delete_held_message(1, held).await.unwrap(),
            HeldDeletion::Deleted
        );
        assert!(store.message(1, held).await.unwrap().is_none());
        assert!(store.deliveries(1, held).await.unwrap().is_empty());
        assert!(store.message(1, sent).await.unwrap().is_some());
        assert_eq!(
            store.delete_held_message(1, held).await.unwrap(),
            HeldDeletion::NotFound
        );
    }

    #[tokio::test]
    async fn outgoing_ids_by_status_page_by_id_and_stay_in_the_tenant() {
        let store = MemoryStore::new();
        let mut held = Vec::new();
        for _ in 0..3 {
            let id = store.insert_message_record(queued(1, None)).id;
            store.set_message_status(id, "Held");
            held.push(id);
        }
        let other = store.insert_message_record(queued(2, None)).id;
        store.set_message_status(other, "Held");
        let soft = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(soft, "SoftFail");

        let first = store.outgoing_message_ids(1, "Held", 0, 2).await.unwrap();
        assert_eq!(first, held[..2]);
        let rest = store
            .outgoing_message_ids(1, "Held", first[1], 2)
            .await
            .unwrap();
        assert_eq!(rest, held[2..]);
        assert_eq!(
            store
                .outgoing_message_ids(1, "SoftFail", 0, 10)
                .await
                .unwrap(),
            vec![soft]
        );
    }

    #[tokio::test]
    async fn cancelling_a_hold_keeps_the_message_and_records_it() {
        let store = MemoryStore::new();
        let held = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(held, "Held");
        let sent = store.insert_message_record(queued(1, None)).id;
        store.set_message_status(sent, "Sent");

        // another server does not reach it
        assert_eq!(
            store.cancel_held_message(2, held).await.unwrap(),
            HoldCancellation::NotFound
        );
        assert_eq!(
            store.cancel_held_message(1, sent).await.unwrap(),
            HoldCancellation::NotHeld {
                status: "Sent".into()
            }
        );
        let HoldCancellation::Cancelled(record) = store.cancel_held_message(1, held).await.unwrap()
        else {
            panic!("a held message is cancelled");
        };
        assert_eq!(record.status, HOLD_CANCELLED_STATUS);
        assert!(!record.held);
        let deliveries = store.deliveries(1, held).await.unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].status, HOLD_CANCELLED_STATUS);
        assert_eq!(
            deliveries[0].details.as_deref(),
            Some(HOLD_CANCELLED_DETAILS)
        );

        // final: not held any more, so it is neither cancelled again,
        // released, deleted nor retried
        let not_held = || HoldCancellation::NotHeld {
            status: HOLD_CANCELLED_STATUS.into(),
        };
        assert_eq!(
            store.cancel_held_message(1, held).await.unwrap(),
            not_held()
        );
        assert_eq!(
            store.release_held_message(1, held).await.unwrap(),
            OutboundRelease::NotHeld {
                status: HOLD_CANCELLED_STATUS.into()
            }
        );
        assert_eq!(
            store.delete_held_message(1, held).await.unwrap(),
            HeldDeletion::NotHeld {
                status: HOLD_CANCELLED_STATUS.into()
            }
        );
        assert!(matches!(
            store.retry_outbound_message(1, held).await.unwrap(),
            OutboundRetry::NotRetryable { .. }
        ));
        assert!(store.message(1, held).await.unwrap().is_some());

        let mut incoming = queued(1, None);
        incoming.scope = MessageScope::Incoming;
        let incoming = store.insert_message_record(incoming).id;
        store.set_message_status(incoming, "Held");
        assert_eq!(
            store.cancel_held_message(1, incoming).await.unwrap(),
            HoldCancellation::Incoming
        );
    }
}
