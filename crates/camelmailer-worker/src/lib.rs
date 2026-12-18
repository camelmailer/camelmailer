//! Camelmailer delivery worker — the Rust port of `script/worker.rb`,
//! `app/lib/message_dequeuer` and `app/senders`.

pub mod arf;
pub mod dkim;
pub mod dmarc;
pub mod feedback;
pub mod imap;
pub mod inspection;
pub mod outbound;
pub mod placement;
pub mod provider;
pub mod reverse_dns;
pub mod sender;
pub mod signer;
pub mod smtp_client;
pub mod ssrf;
pub mod tracking;
pub mod warmup;
pub mod worker;

pub use sender::SmtpSender;
pub use signer::Signer;
pub use smtp_client::SendOutcome;
pub use worker::{
    choose_source_address, shutdown_signal, LoopFailed, ProcessOutcome, Released, WebhookOutcome,
    Worker, DEVELOPMENT_MODE_HOLD_DETAILS, HEARTBEAT_INTERVAL,
};
