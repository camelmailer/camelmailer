//! Camelmailer Admin API v2 — the Rust port of `app/controllers/admin_api/`.
mod admin_overview;
pub mod app;
mod app_mailer;
pub mod auth_api;
pub mod billing;
pub mod captcha;
mod cluster_api;
pub mod cors;
mod deliverability;
pub mod dns;
pub mod dns_checks;
mod memberships;
pub mod oidc;
pub mod org_sso_api;
pub mod org_sso_login;
mod resources;
pub mod saml;
pub mod scim;
pub mod server_api;
pub mod share;
pub mod sso;
pub mod track_proof;
pub mod tracking;
mod webauthn;
pub mod webhook_send;
mod workspace;
mod xmldsig;

mod insights;
pub mod installation_key;
mod ip_metrics;
mod ip_warmup;
mod lifecycle;
mod quota;
pub mod warmup_config;

pub use app::{build_app, build_assets_router, build_router, ApiState};
pub use auth_api::build_auth_router;
pub use billing::{
    BillingError, BillingOrganization, BillingProvider, EmbedCompanion, EmbedSession, MockBilling,
    NoBilling, Plan, Price,
};
pub use cors::cors_layer;
pub use dns::HickoryDnsResolver;
pub use oidc::build_oidc_router;
pub use org_sso_login::build_org_sso_login_router;
pub use saml::build_saml_router;
pub use scim::build_scim_router;
pub use server_api::{build_server_router, run_campaign_scheduler, run_scheduler_tick};
pub use share::build_share_router;
pub use sso::{build_sso_router, GithubEmail, GithubOauth, GithubUser, HttpGithub};
pub use tracking::{tracking_router, unsubscribe_router, TrackingState};
pub use webhook_send::{ReqwestWebhookSender, WebhookSender};
