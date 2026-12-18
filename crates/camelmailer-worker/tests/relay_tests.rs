//! Relay transport tests for the outbound SMTP client: mandatory STARTTLS
//! on the submission port (no plaintext fallback), implicit TLS (smtps)
//! and AUTH PLAIN — against in-process mock relays. No database needed.

use base64::Engine;
use camelmailer_worker::smtp_client::{
    send_message, ConnectionSecurity, SendOutcome, SendParams, SmtpAuth, TlsMode,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

fn self_signed_acceptor() -> TlsAcceptor {
    acceptor_with_provider(camelmailer_worker::smtp_client::tls_provider())
}

fn acceptor_with_provider(provider: rustls::crypto::CryptoProvider) -> TlsAcceptor {
    let _ = camelmailer_worker::smtp_client::tls_provider().install_default();
    let certified = rcgen::generate_simple_self_signed(vec!["relay.example".into()]).unwrap();
    let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
    let key =
        rustls::pki_types::PrivateKeyDer::try_from(certified.signing_key.serialize_der()).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

/// What the mock relay speaks on the wire.
#[derive(Clone, Copy, PartialEq)]
enum RelayFlavor {
    /// Plaintext only; STARTTLS is not advertised.
    PlainOnly,
    /// Plaintext greeting, STARTTLS advertised and honored.
    StartTls,
    /// STARTTLS advertised and accepted (220), but the "TLS" that follows is
    /// garbage — the client's handshake fails. Models an MX with a broken /
    /// misconfigured STARTTLS. Plaintext delivery on a reconnect still works.
    StartTlsBroken,
    /// TLS from the first byte (smtps).
    Smtps,
}

impl RelayFlavor {
    fn advertises_starttls(self) -> bool {
        matches!(self, RelayFlavor::StartTls | RelayFlavor::StartTlsBroken)
    }
}

struct MockRelay {
    port: u16,
    lines: Arc<Mutex<Vec<String>>>,
    /// The key exchange group of every TLS handshake, in order.
    groups: Arc<Mutex<Vec<rustls::NamedGroup>>>,
}

/// Records the negotiated key exchange group of a finished handshake.
fn record_group(
    groups: &Mutex<Vec<rustls::NamedGroup>>,
    tls: &tokio_rustls::server::TlsStream<impl AsyncRead + AsyncWrite + Unpin>,
) {
    if let Some(group) = tls.get_ref().1.negotiated_key_exchange_group() {
        groups.lock().unwrap().push(group.name());
    }
}

/// Read one CRLF line without over-reading (so a TLS handshake can follow).
async fn read_line(stream: &mut Box<dyn AsyncStream>, buffer: &mut Vec<u8>) -> Option<String> {
    loop {
        if let Some(position) = buffer.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = buffer.drain(..=position).collect();
            line.pop();
            return Some(
                String::from_utf8_lossy(&line)
                    .trim_end_matches('\r')
                    .to_string(),
            );
        }
        let mut chunk = [0u8; 1024];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn mock_relay(flavor: RelayFlavor) -> MockRelay {
    let acceptor = match flavor {
        RelayFlavor::PlainOnly => None,
        _ => Some(self_signed_acceptor()),
    };
    mock_relay_with(flavor, acceptor).await
}

async fn mock_relay_with(flavor: RelayFlavor, acceptor: Option<TlsAcceptor>) -> MockRelay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let captured = lines.clone();
    let groups = Arc::new(Mutex::new(Vec::new()));
    let captured_groups = groups.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let captured = captured.clone();
            let captured_groups = captured_groups.clone();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let mut stream: Box<dyn AsyncStream> = if flavor == RelayFlavor::Smtps {
                    let Ok(tls) = acceptor.as_ref().unwrap().accept(tcp).await else {
                        return;
                    };
                    record_group(&captured_groups, &tls);
                    Box::new(tls)
                } else {
                    Box::new(tcp)
                };
                let mut buffer = Vec::new();
                stream.write_all(b"220 mock relay\r\n").await.ok();
                let mut in_data = false;
                loop {
                    let Some(line) = read_line(&mut stream, &mut buffer).await else {
                        return;
                    };
                    captured.lock().unwrap().push(line.clone());
                    if in_data {
                        if line == "." {
                            in_data = false;
                            stream.write_all(b"250 Accepted\r\n").await.ok();
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let reply: &[u8] = if flavor.advertises_starttls() {
                            b"250-mock\r\n250-STARTTLS\r\n250 OK\r\n"
                        } else {
                            b"250-mock\r\n250 OK\r\n"
                        };
                        stream.write_all(reply).await.ok();
                    } else if upper.starts_with("STARTTLS") && flavor == RelayFlavor::StartTls {
                        stream.write_all(b"220 Ready to start TLS\r\n").await.ok();
                        // The client sends nothing between our 220 and its
                        // handshake, so the read buffer is empty here.
                        assert!(buffer.is_empty());
                        let Ok(tls) = acceptor.as_ref().unwrap().accept(stream).await else {
                            return;
                        };
                        record_group(&captured_groups, &tls);
                        stream = Box::new(tls);
                    } else if upper.starts_with("STARTTLS") && flavor == RelayFlavor::StartTlsBroken
                    {
                        // Accept STARTTLS, then drop the connection instead of
                        // performing the handshake, so the client's TLS layer
                        // fails on EOF. It should then reconnect and deliver in
                        // plaintext.
                        stream.write_all(b"220 Ready to start TLS\r\n").await.ok();
                        return;
                    } else if upper.starts_with("AUTH PLAIN") {
                        stream.write_all(b"235 Authenticated\r\n").await.ok();
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        stream.write_all(b"354 Go ahead\r\n").await.ok();
                    } else if upper.starts_with("QUIT") {
                        stream.write_all(b"221 Bye\r\n").await.ok();
                        return;
                    } else {
                        stream.write_all(b"250 OK\r\n").await.ok();
                    }
                }
            });
        }
    });
    MockRelay {
        port,
        lines,
        groups,
    }
}

fn params(port: u16, security: ConnectionSecurity, auth: Option<SmtpAuth>) -> SendParams {
    SendParams {
        host: "127.0.0.1".into(),
        port,
        helo_hostname: "sender.example".into(),
        mail_from: "sender@org.example".into(),
        rcpt_to: "user@elsewhere.example".into(),
        timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        data_timeout: Duration::from_secs(5),
        // Self-signed mock certificates: verification must be off, but the
        // *security* requirement below still forces TLS where demanded.
        tls_mode: TlsMode::AcceptAny,
        security,
        auth,
        source: Default::default(),
        connection_attempt_delay: Duration::ZERO,
        data_gate: Default::default(),
    }
}

const MESSAGE: &[u8] = b"Subject: Relay\r\n\r\nHello.\r\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mandatory_starttls_soft_fails_instead_of_plaintext_fallback() {
    let relay = mock_relay(RelayFlavor::PlainOnly).await;
    let outcome = send_message(
        &params(relay.port, ConnectionSecurity::RequireStartTls, None),
        MESSAGE,
    )
    .await;
    match outcome {
        SendOutcome::SoftFail { response } => {
            assert!(response.contains("STARTTLS"), "got: {response}")
        }
        other => panic!("expected SoftFail, got {other:?}"),
    }
    // The envelope must never have been sent in plaintext.
    let seen = relay.lines.lock().unwrap().clone();
    assert!(!seen.iter().any(|l| l.starts_with("MAIL FROM")), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mandatory_starttls_upgrades_and_authenticates() {
    let relay = mock_relay(RelayFlavor::StartTls).await;
    let auth = SmtpAuth {
        username: "mailer".into(),
        password: "s3cret".into(),
    };
    let outcome = send_message(
        &params(relay.port, ConnectionSecurity::RequireStartTls, Some(auth)),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: true, .. }),
        "got {outcome:?}"
    );

    let seen = relay.lines.lock().unwrap().clone();
    let expected_token = base64::engine::general_purpose::STANDARD.encode("\0mailer\0s3cret");
    let auth_index = seen
        .iter()
        .position(|l| l == &format!("AUTH PLAIN {expected_token}"))
        .expect("AUTH PLAIN must be sent");
    let starttls_index = seen.iter().position(|l| l == "STARTTLS").unwrap();
    let mail_from_index = seen
        .iter()
        .position(|l| l.starts_with("MAIL FROM"))
        .unwrap();
    // AUTH happens after the TLS handshake, the envelope after AUTH.
    assert!(starttls_index < auth_index && auth_index < mail_from_index);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implicit_tls_relay_delivers_with_auth() {
    let relay = mock_relay(RelayFlavor::Smtps).await;
    let auth = SmtpAuth {
        username: "mailer".into(),
        password: "s3cret".into(),
    };
    let outcome = send_message(
        &params(relay.port, ConnectionSecurity::ImplicitTls, Some(auth)),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: true, .. }),
        "got {outcome:?}"
    );

    let seen = relay.lines.lock().unwrap().clone();
    let expected_token = base64::engine::general_purpose::STANDARD.encode("\0mailer\0s3cret");
    assert!(seen.contains(&format!("AUTH PLAIN {expected_token}")));
    assert!(seen.iter().any(|l| l.starts_with("MAIL FROM")));
    // No STARTTLS on an implicit-TLS connection.
    assert!(!seen.iter().any(|l| l == "STARTTLS"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opportunistic_relays_still_fall_back_to_plaintext() {
    let relay = mock_relay(RelayFlavor::PlainOnly).await;
    let outcome = send_message(
        &params(relay.port, ConnectionSecurity::Opportunistic, None),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: false, .. }),
        "got {outcome:?}"
    );
}

/// Like [`params`] but with an explicit certificate-verification mode, so the
/// direct-MX (AcceptAny) and relay (Verify) semantics can be exercised apart.
fn params_verify(
    port: u16,
    security: ConnectionSecurity,
    tls_mode: TlsMode,
    auth: Option<SmtpAuth>,
) -> SendParams {
    SendParams {
        tls_mode,
        ..params(port, security, auth)
    }
}

// Regression ("Outlook UnknownIssuer"): a direct-MX endpoint delivers over
// STARTTLS to an MX presenting a self-signed / non-webpki certificate, with
// verification OFF (AcceptAny) as `Endpoint::mx` now sets. Before the fix the
// default `openssl_verify_mode = peer` forced Verify here and every such
// handshake soft-failed with `invalid peer certificate: UnknownIssuer`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_mx_delivers_over_tls_without_verifying_certificate() {
    let mx = mock_relay(RelayFlavor::StartTls).await;
    let outcome = send_message(
        &params_verify(
            mx.port,
            ConnectionSecurity::Opportunistic,
            TlsMode::AcceptAny,
            None,
        ),
        MESSAGE,
    )
    .await;
    // Encrypted delivery: marked sent-with-ssl, not a UnknownIssuer soft fail.
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: true, .. }),
        "got {outcome:?}"
    );
    let seen = mx.lines.lock().unwrap().clone();
    assert!(seen.iter().any(|l| l == "STARTTLS"));
    assert!(seen.iter().any(|l| l.starts_with("MAIL FROM")));
}

// Opportunistic (direct-MX) delivery whose STARTTLS handshake fails must fall
// back to a fresh plaintext connection rather than soft-failing forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_mx_falls_back_to_plaintext_when_tls_handshake_fails() {
    let mx = mock_relay(RelayFlavor::StartTlsBroken).await;
    let outcome = send_message(
        &params_verify(
            mx.port,
            ConnectionSecurity::Opportunistic,
            TlsMode::AcceptAny,
            None,
        ),
        MESSAGE,
    )
    .await;
    // Delivered, but in plaintext (the handshake could not complete).
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: false, .. }),
        "got {outcome:?}"
    );
    let seen = mx.lines.lock().unwrap().clone();
    // STARTTLS was attempted on the first connection, then the envelope was
    // delivered (on the plaintext reconnect).
    assert!(seen.iter().any(|l| l == "STARTTLS"));
    assert!(seen.iter().any(|l| l.starts_with("MAIL FROM")));
}

// Certificate verification still protects a *configured relay*: mandatory
// STARTTLS with `openssl_verify_mode = peer` (Verify) against an untrusted
// cert must fail — and never silently fall back to plaintext — whereas `none`
// (AcceptAny) succeeds over TLS. This is the smarthost identity guarantee
// that direct-MX delivery deliberately does not (and cannot) demand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_verify_rejects_untrusted_cert_but_accept_any_succeeds() {
    let relay = mock_relay(RelayFlavor::StartTls).await;
    let rejected = send_message(
        &params_verify(
            relay.port,
            ConnectionSecurity::RequireStartTls,
            TlsMode::Verify,
            None,
        ),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(rejected, SendOutcome::SoftFail { .. }),
        "Verify against an untrusted relay cert must fail, got {rejected:?}"
    );
    // No plaintext fallback for a mandatory-STARTTLS relay.
    let seen = relay.lines.lock().unwrap().clone();
    assert!(!seen.iter().any(|l| l.starts_with("MAIL FROM")), "{seen:?}");

    let relay = mock_relay(RelayFlavor::StartTls).await;
    let accepted = send_message(
        &params_verify(
            relay.port,
            ConnectionSecurity::RequireStartTls,
            TlsMode::AcceptAny,
            None,
        ),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(accepted, SendOutcome::Sent { tls: true, .. }),
        "AcceptAny must deliver over TLS, got {accepted:?}"
    );
}

/// A receiver that holds its greeting back for `delay`, as Hornetsecurity
/// does for a sender it does not know yet, then accepts the message.
async fn slow_greeting_mx(delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if stream
                    .write_all(b"220 slow.example ESMTP\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut buffer = Vec::new();
                let mut in_data = false;
                let mut chunk = [0u8; 1024];
                loop {
                    let Ok(read) = stream.read(&mut chunk).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    while let Some(end) = buffer.windows(2).position(|w| w == b"\r\n") {
                        let line: Vec<u8> = buffer.drain(..end + 2).collect();
                        let line = String::from_utf8_lossy(&line[..end]).to_string();
                        let reply: &[u8] = if in_data {
                            if line != "." {
                                continue;
                            }
                            in_data = false;
                            b"250 queued\r\n"
                        } else if line.starts_with("DATA") {
                            in_data = true;
                            b"354 go ahead\r\n"
                        } else if line.starts_with("QUIT") {
                            b"221 bye\r\n"
                        } else {
                            b"250 ok\r\n"
                        };
                        if stream.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_back_greeting_is_waited_for_with_the_read_timeout() {
    let port = slow_greeting_mx(Duration::from_millis(1500)).await;
    let mut slow = params(port, ConnectionSecurity::Opportunistic, None);
    slow.tls_mode = TlsMode::Disabled;
    // The connect timeout is shorter than the delay; the greeting is read
    // with the read timeout, so the message still goes out.
    slow.timeout = Duration::from_millis(500);
    slow.read_timeout = Duration::from_secs(5);
    let outcome = send_message(&slow, MESSAGE).await;
    assert!(
        matches!(outcome, SendOutcome::Sent { .. }),
        "held-back greeting must be waited for: {outcome:?}"
    );

    // A read timeout shorter than the delay fails the attempt retryably and
    // says so in the delivery log.
    slow.read_timeout = Duration::from_millis(500);
    match send_message(&slow, MESSAGE).await {
        SendOutcome::SoftFail { response } => {
            assert!(response.contains("read timeout"), "{response}")
        }
        other => panic!("expected a soft failure, got {other:?}"),
    }
}

// End-to-end through the address-family code (#80): a normal message to a
// receiver that holds its greeting back is still delivered under each
// family, and with `dual_stack` racing on, a remote address that refuses the
// connection (here `localhost`'s IPv6 address when the resolver returns one,
// since the mock listens on 127.0.0.1 only) is passed over for the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_greeting_receiver_still_gets_the_message_under_every_family() {
    use camelmailer_worker::smtp_client::{AddressFamily, OutboundSource};

    let port = slow_greeting_mx(Duration::from_millis(1500)).await;
    for family in [
        AddressFamily::DualStack,
        AddressFamily::PreferIpv4,
        AddressFamily::Ipv4Only,
    ] {
        for delay in [Duration::ZERO, Duration::from_millis(250)] {
            let mut slow = params(port, ConnectionSecurity::Opportunistic, None);
            slow.host = "localhost".into();
            slow.tls_mode = TlsMode::Disabled;
            slow.timeout = Duration::from_millis(500);
            slow.read_timeout = Duration::from_secs(5);
            slow.source = OutboundSource::system(family);
            slow.connection_attempt_delay = delay;
            let outcome = send_message(&slow, MESSAGE).await;
            assert!(
                matches!(outcome, SendOutcome::Sent { .. }),
                "{family}, delay {delay:?}: {outcome:?}"
            );
        }
    }
}

// The outbound client offers the hybrid post-quantum group first; a receiving
// MTA on the same provider settles on it, over STARTTLS and implicit TLS.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_negotiates_x25519mlkem768_with_a_post_quantum_mta() {
    for (flavor, security) in [
        (RelayFlavor::StartTls, ConnectionSecurity::RequireStartTls),
        (RelayFlavor::Smtps, ConnectionSecurity::ImplicitTls),
    ] {
        let relay = mock_relay(flavor).await;
        let outcome = send_message(&params(relay.port, security, None), MESSAGE).await;
        assert!(
            matches!(outcome, SendOutcome::Sent { tls: true, .. }),
            "got {outcome:?}"
        );
        assert_eq!(
            *relay.groups.lock().unwrap(),
            vec![rustls::NamedGroup::X25519MLKEM768]
        );
    }
}

// An MTA without post-quantum support (classical groups only) still gets
// encrypted delivery: the first ClientHello carries an X25519 share next to
// the hybrid one, so no retry is needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_falls_back_to_classical_key_exchange_for_an_older_mta() {
    use rustls::crypto::aws_lc_rs::kx_group;
    let classical = rustls::crypto::CryptoProvider {
        kx_groups: vec![kx_group::X25519, kx_group::SECP256R1],
        ..camelmailer_worker::smtp_client::tls_provider()
    };
    let mx = mock_relay_with(
        RelayFlavor::StartTls,
        Some(acceptor_with_provider(classical)),
    )
    .await;
    let outcome = send_message(
        &params(mx.port, ConnectionSecurity::Opportunistic, None),
        MESSAGE,
    )
    .await;
    assert!(
        matches!(outcome, SendOutcome::Sent { tls: true, .. }),
        "got {outcome:?}"
    );
    assert_eq!(*mx.groups.lock().unwrap(), vec![rustls::NamedGroup::X25519]);
}
