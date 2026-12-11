//! The server layer's inbound SPF check: evaluated for incoming mail and
//! recorded as a `Received-SPF:` header, but skipped for a transaction whose
//! recipients are all outgoing submissions under a credential. Postal never
//! stamps Received-SPF on submitted mail. The verdict belongs to one
//! transaction and never carries over to the next on the same connection.

use base64::Engine;
use camelmailer_config::SmtpListenerMode;
use camelmailer_core::testing::Fixtures;
use camelmailer_core::{CredentialType, MemorySink, RouteMode, StaticSpfResolver};
use camelmailer_smtp::SmtpServer;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct LineClient {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl LineClient {
    async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (read_half, write_half) = stream.into_split();
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
        }
    }

    async fn read_line(&mut self) -> String {
        let mut line = String::new();
        self.reader.read_line(&mut line).await.unwrap();
        line.trim_end().to_string()
    }

    async fn read_reply(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let line = self.read_line().await;
            let done = line.len() < 4 || line.as_bytes()[3] != b'-';
            lines.push(line);
            if done {
                return lines;
            }
        }
    }

    async fn send(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .unwrap();
    }

    async fn command(&mut self, line: &str) -> Vec<String> {
        self.send(line).await;
        self.read_reply().await
    }
}

/// A resolver whose SPF policy for `sender.example` permits nobody, so any
/// evaluation from 127.0.0.1 yields `fail` and a `Received-SPF:` header.
fn failing_spf_resolver() -> Arc<StaticSpfResolver> {
    let resolver = StaticSpfResolver::new();
    resolver.add_txt("sender.example", "v=spf1 -all");
    Arc::new(resolver)
}

async fn start(fixtures: &Fixtures, sink: Arc<MemorySink>) -> u16 {
    let mut config = camelmailer_config::Config::default();
    config.camelmailer.smtp_hostname = "postal.example.com".into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server =
        SmtpServer::new(config, fixtures.store(), sink).with_spf_resolver(failing_spf_resolver());
    tokio::spawn(async move {
        server
            .serve_listeners(vec![(listener, SmtpListenerMode::Smtp)])
            .await
            .ok();
    });
    port
}

async fn open(port: u16) -> LineClient {
    let mut client = LineClient::connect(port).await;
    let banner = client.read_line().await;
    assert!(banner.starts_with("220 "), "{banner}");
    client.command("EHLO client.example").await;
    client
}

async fn authenticate(client: &mut LineClient, key: &str) {
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("\0XX\0{key}"));
    let reply = client.command(&format!("AUTH PLAIN {auth}")).await;
    assert!(reply[0].starts_with("235 Granted for"), "{reply:?}");
}

/// Run one transaction from `sender@sender.example` to `rcpts` on an open
/// connection.
async fn transaction(client: &mut LineClient, rcpts: &[&str]) {
    let reply = client.command("MAIL FROM:<sender@sender.example>").await;
    assert_eq!(reply, vec!["250 OK"]);
    for rcpt_to in rcpts {
        let reply = client.command(&format!("RCPT TO:<{rcpt_to}>")).await;
        assert_eq!(reply, vec!["250 OK"], "RCPT TO:<{rcpt_to}>");
    }
    let reply = client.command("DATA").await;
    assert_eq!(reply, vec!["354 Go ahead"]);
    client.send("From: sender@sender.example").await;
    client.send("Subject: SPF").await;
    client.send("").await;
    client.send("Hello.").await;
    let reply = client.command(".").await;
    assert_eq!(reply, vec!["250 OK"]);
}

/// Run one transaction from `sender@sender.example` to `rcpt_to` on its own
/// connection, authenticating first when `credential_key` is given.
async fn send(port: u16, credential_key: Option<&str>, rcpt_to: &str) {
    let mut client = open(port).await;
    if let Some(key) = credential_key {
        authenticate(&mut client, key).await;
    }
    transaction(&mut client, &[rcpt_to]).await;
    client.command("QUIT").await;
}

fn raw(message: &camelmailer_core::QueuedMessage) -> String {
    String::from_utf8_lossy(&message.raw_message).into_owned()
}

fn only_raw(sink: &MemorySink) -> String {
    let messages = sink.messages();
    assert_eq!(messages.len(), 1);
    String::from_utf8_lossy(&messages[0].raw_message).into_owned()
}

#[tokio::test]
async fn an_authenticated_submission_gets_no_received_spf_header() {
    let fixtures = Fixtures::new();
    fixtures.verified_server_domain("sender.example");
    let credential = fixtures.credential(CredentialType::Smtp, "spf-auth-key");
    let sink = Arc::new(MemorySink::new());
    let port = start(&fixtures, sink.clone()).await;

    send(port, Some(&credential.key), "user@elsewhere.example").await;

    let messages = sink.messages();
    assert_eq!(messages[0].credential_id, Some(credential.id));
    let raw = only_raw(&sink);
    assert!(!raw.contains("Received-SPF:"), "{raw}");
    assert!(raw.contains("Received: "), "{raw}");
}

#[tokio::test]
async fn a_submission_by_ip_credential_gets_no_received_spf_header() {
    let fixtures = Fixtures::new();
    fixtures.verified_server_domain("sender.example");
    let credential = fixtures.credential(CredentialType::SmtpIp, "127.0.0.0/8");
    let sink = Arc::new(MemorySink::new());
    let port = start(&fixtures, sink.clone()).await;

    send(port, None, "user@elsewhere.example").await;

    let messages = sink.messages();
    assert_eq!(messages[0].credential_id, Some(credential.id));
    let raw = only_raw(&sink);
    assert!(!raw.contains("Received-SPF:"), "{raw}");
}

#[tokio::test]
async fn incoming_mail_still_gets_the_received_spf_header() {
    let fixtures = Fixtures::new();
    let domain = fixtures.verified_server_domain("example.com");
    fixtures.route("info", Some(domain.id), RouteMode::Endpoint);
    let sink = Arc::new(MemorySink::new());
    let port = start(&fixtures, sink.clone()).await;

    send(port, None, "info@example.com").await;

    let messages = sink.messages();
    assert_eq!(messages[0].credential_id, None);
    let raw = only_raw(&sink);
    assert!(
        raw.contains("Received-SPF: fail (postal.example.com: domain of sender@sender.example"),
        "{raw}"
    );
}

#[tokio::test]
async fn a_submission_after_incoming_mail_on_the_same_connection_gets_no_received_spf_header() {
    let fixtures = Fixtures::new();
    let domain = fixtures.verified_server_domain("example.com");
    fixtures.verified_server_domain("sender.example");
    fixtures.route("info", Some(domain.id), RouteMode::Endpoint);
    let credential = fixtures.credential(CredentialType::Smtp, "spf-auth-key");
    let sink = Arc::new(MemorySink::new());
    let port = start(&fixtures, sink.clone()).await;

    let mut client = open(port).await;
    transaction(&mut client, &["info@example.com"]).await;
    authenticate(&mut client, &credential.key).await;
    transaction(&mut client, &["user@elsewhere.example"]).await;
    client.command("QUIT").await;

    let messages = sink.messages();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].credential_id, None);
    assert!(
        raw(&messages[0]).contains("Received-SPF: fail (postal.example.com"),
        "{}",
        raw(&messages[0])
    );
    assert_eq!(messages[1].credential_id, Some(credential.id));
    assert!(
        !raw(&messages[1]).contains("Received-SPF:"),
        "{}",
        raw(&messages[1])
    );
}

#[tokio::test]
async fn a_transaction_with_an_incoming_recipient_keeps_the_received_spf_header() {
    let fixtures = Fixtures::new();
    let domain = fixtures.verified_server_domain("example.com");
    fixtures.verified_server_domain("sender.example");
    let route = fixtures.route("info", Some(domain.id), RouteMode::Endpoint);
    fixtures.credential(CredentialType::SmtpIp, "127.0.0.0/8");
    let sink = Arc::new(MemorySink::new());
    let port = start(&fixtures, sink.clone()).await;

    // The route recipient comes first, before the IP credential applies; the
    // outside recipient then relays under the IP credential.
    let mut client = open(port).await;
    transaction(&mut client, &["info@example.com", "user@elsewhere.example"]).await;
    client.command("QUIT").await;

    let messages = sink.messages();
    let incoming = messages
        .iter()
        .find(|message| message.route_id == Some(route.id))
        .expect("the route's copy");
    assert!(
        raw(incoming).contains("Received-SPF: fail (postal.example.com"),
        "{}",
        raw(incoming)
    );
}
