//! Camelmailer core domain model and storage abstractions.
//!
//! This crate is the Rust counterpart of the ActiveRecord models plus the
//! shared helpers (`app/models`, `app/lib/received_header.rb`,
//! `Postal::Helpers`).

pub mod admin_store;
pub mod auth;
pub mod auth_store;
pub mod bounce;
pub mod delivery_stats;
pub mod dmarc;
pub mod dns;
pub mod feedback;
pub mod hashing;
pub mod lifecycle;
pub mod message;
pub mod mime;
pub mod model;
pub mod net;
pub mod org_sso;
pub mod quota;
pub mod received_header;
pub mod retention;
pub mod send_limit;
pub mod server_store;
pub mod spf;
pub mod store;
pub mod template;
pub mod testing;
pub mod token;
pub mod track_proof;
pub mod warmup;

pub use admin_store::{
    AdminStore, NewCredential, NewIpAddress, NewOrganization, NewRoute, NewSenderAddress,
    NewServer, NewSuppression, NewUser, NewWebhook, StoreError, TrackingStore, TrackingTarget,
};
pub use auth::{
    AuthEvent, AuthSession, Invitation, NewAuthEvent, NewAuthSession, NewInvitation,
    NewWebAuthnCredential, OrganizationMembership, Role, UserAuth, WebAuthnCredential,
};
pub use auth_store::AuthStore;
pub use bounce::BounceCategory;
pub use delivery_stats::{
    is_policy_block, DeliveryKind, DeliveryStatsStore, IpComplaint, IpDeliveryRecord,
    IpDeliveryStat, ProviderGroup, ProviderGroupRule, ProviderGroups, DEFAULT_SOURCE,
};
pub use dmarc::{
    DmarcFilter, DmarcRecordRow, DmarcReport, DmarcSourceStat, DmarcSummary, NewDmarcRecord,
    NewDmarcReport, DMARC_REPORTS_ENDPOINT,
};
pub use dns::{is_valid_helo_hostname, ptr_name_problem, DnsError, DnsResolver, StaticDnsResolver};
pub use feedback::{
    FeedbackSnapshot, FeedbackSourceStatus, FeedbackStore, NewFeedbackSnapshot, NewPlacementTest,
    PlacementFilter, PlacementResult, PlacementRound, PlacementTest, ProviderSignal, Verdict,
};
pub use lifecycle::LifecycleEvent;
pub use message::{
    MemorySink, MessageRecord, MessageScope, MessageSink, QueueMessagesOutcome, QueuedMessage,
    SentMessage,
};
pub use model::*;
pub use org_sso::{
    NewOrgEmailDomain, NewOrgSsoConnection, OrgEmailDomain, OrgSsoConnection,
    OrgSsoConnectionUpdate, OrgSsoStore, SsoKind,
};
pub use quota::{OrganizationPolicy, UsageMonth};
pub use retention::{RetentionOverrides, RetentionPeriods};
pub use send_limit::{LimitScope, SendAllowance};
pub use server_store::{
    is_valid_delivery_status, ActivityEvent, ApiRequestFilter, ApiRequestRecord, CampaignStats,
    CampaignUpdate, DeliveryRecord, DeliveryStats, HeldDeletion, HoldCancellation,
    IdempotencyLookup, IdempotencyRequest, ImportClick, ImportDelivery, ImportEvent, ImportMessage,
    MessageFilter, MessageShare, MessageStats, MessageVolume, NewApiRequest, NewLayout,
    NewMessageShare, NewStream, NewTemplate, OutboundRelease, OutboundRetry,
    PendingUnsubscribeToken, QueuedDomain, RecipientFilter, RecipientPage, RecipientSort,
    RecipientSummary, SendOperationItem, SendOperationResult, SendPlanItem, SendPlanMessage,
    ServerContext, ServerStore, StatsFilter, StoreSendOutcome, StoredSendResult, TagCount,
    VolumeCounters, VolumeWindows, DELIVERY_STATUSES, HOLD_CANCELLED_DETAILS,
    HOLD_CANCELLED_STATUS, RECIPIENTS_MAX_WINDOW_DAYS, RETRYABLE_OUTBOUND_STATUSES,
};
pub use spf::{
    evaluate as evaluate_spf, evaluate_verifiable as evaluate_spf_verifiable, received_spf_header,
    SpfResolver, SpfResult, SpfVerdict, StaticSpfResolver, UnsupportedKind, UnsupportedTerm,
};
pub use store::{MemoryStore, Store};
pub use template::{
    render as render_template, render_in_layout, wrapper_has_raw_content, RenderError,
};
pub use warmup::{
    GroupLimits, Ramp, SignalVerdict, WarmupAddress, WarmupDecision, WarmupLogEntry, WarmupMode,
    WarmupProfile, WarmupProfiles, WarmupSignal, WarmupState, WarmupStatus, WarmupStore,
    WarmupThresholds,
};
