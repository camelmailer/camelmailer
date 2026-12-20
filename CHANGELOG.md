# Changelog

All notable changes to Camelmailer are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project adheres to [Semantic Versioning](https://semver.org/):
until 1.0.0, minor versions may contain breaking changes (called out
explicitly below).

Releases are cut from tags: `git tag vX.Y.Z && git push origin vX.Y.Z`.
The release workflow refuses to publish unless the tag, the workspace
version in `Cargo.toml` and a matching section in this file agree, and
unless the full test suite (including the PostgreSQL row-level-security
integration tests) is green.

## [Unreleased]

## [0.20.0] - 2026-12-20

### Changed

- **Behaviour change: the server's tracking toggles now take effect.**
  `track_opens` and `track_clicks` were stored and editable, but the worker
  ignored them and tracked every outgoing HTML message. Now links are
  rewritten only while the server tracks clicks, and the open pixel is added
  only while it tracks opens. With both off the HTML goes out unchanged and
  no tracking tokens are created.

  **Before upgrading:** both toggles are off unless somebody switched them
  on, so servers that never did stop recording opens and clicks, and
  `MessageLoaded` and `MessageLinkClicked` webhooks stop for new mail. To keep
  tracking, switch the toggles on in the server settings or with
  `PATCH /api/v2/admin/organizations/{permalink}/servers/{server}` and
  `{"track_opens": true, "track_clicks": true}`. This also works before the
  upgrade. Links in mail that was already sent keep working.

### Added

- **Dashboard: a note when tracking is off.** Server statistics and campaign
  dashboards say so when opens or clicks are not recorded, with a link to the
  server settings, so a 0 % open rate is not mistaken for unread mail.

### Fixed

- **Documentation:** `docs/tracking.md` no longer lists privacy mode as a way
  to turn tracking off. It only affects access to message content and the
  client details in the `Received` header.

## [0.19.0] - 2026-12-18

### Changed

- **TLS uses the aws-lc-rs crypto provider.** The SMTP server (STARTTLS
  and `smtps`), outbound delivery, the IMAP client and outgoing HTTPS
  (webhooks, SSO, captcha, error reporting) moved from *ring* to aws-lc-rs.
  rustls deprecated its *ring* provider because *ring* has no post-quantum
  algorithms, and rustls 0.24 removes it. *ring* is no longer in the
  dependency tree.

- **Building from source needs a C compiler.** aws-lc-rs compiles AWS-LC
  from C. On x86_64 and aarch64 Linux and on macOS a C compiler is enough
  (`build-essential` on Debian and Ubuntu); other targets also need CMake.
  The C code links against the build host's glibc, so the Docker builder
  now uses the same Debian release as the runtime image (bookworm), and the
  .deb packages are built on Ubuntu 22.04 so they still install on Debian 12
  and Ubuntu 22.04.

- **Behaviour change: outgoing HTTPS trusts the system certificate store.** reqwest 0.13
  verifies webhook, SSO and captcha endpoints against the operating
  system's trust store (`ca-certificates` on Linux) instead of a built-in
  copy of the Mozilla roots. A private CA added to the system store is now
  trusted. Outbound SMTP to relays still verifies against the built-in
  roots.

### Fixed

- Docs: the webhook payload text counts nine events, the held messages
  section names the Development-mode hold, and the upgrade notes list
  migration 0058 under 0.18.0.

### Security

- **Post-quantum key exchange.** TLS 1.3 connections now offer the hybrid
  group `X25519MLKEM768` first, on the SMTP server and on outbound
  delivery. Two Camelmailer installations, and any peer that supports it,
  agree on it. Peers without it fall back to P-384, X25519 or P-256 as
  before. See docs/configuration.md.

- **RSA signing moves to rsa 0.10.** DKIM signatures, webhook signatures
  (`X-CamelMailer-Signature`), SAML response verification and the generated
  DKIM and installation keys now use rsa 0.10, which fixes the Marvin timing
  side channel (RUSTSEC-2023-0071). Signatures are byte for byte the same as
  before: tests compare them with fixtures recorded from the previous code
  and checked with openssl. Stored keys in PKCS#8 and PKCS#1 PEM keep
  loading, and new keys are still RSA-2048 in PKCS#8 PEM. rsa 0.9 remains in
  the dependency tree only through webauthn-rs.

## [0.18.0] - 2026-12-18

### Migrations

- **Migration 0058 locks `messages` while it runs.** Adding the stored
  column rewrites the table once. Reads and writes of messages wait until it
  has committed: about 60 seconds for one million messages (1.5 GB) on our
  test machine, roughly 40 seconds per GB of
  `pg_total_relation_size('messages')`. Run `camelmailer initialize` for
  this release at a quiet moment. See docs/high-availability.md, "Upgrade
  notes".

### Changed

- **The recipient detail lists the messages of its range.** The message
  history on a recipient's page now uses the same time range as the counts
  above it, through the new `from`/`to` on the message lists.
- **Time window on the message lists.** `GET /api/v2/server/messages`,
  `/bounces` and `/inbound` accept optional `from` and `to` (RFC 3339, as on
  `/stats` and `/recipients`). A value that does not parse, or a `from`
  after `to`, answers `422 ValidationError`.

- **Recipient lookups use an index.** Migration 0058 adds
  `messages.rcpt_to_lower`, a stored lower-case copy of `rcpt_to`, indexed
  per server with the creation time. The exact `rcpt_to` filter and
  `/recipients/{address}` now read that index instead of scanning the
  server's messages: on a test database with one million messages, one
  address over 365 days went from about 1 to 3 seconds to about 1 ms, and
  the full recipient list over 365 days from about 5 to 8 seconds to about
  2 seconds.

- **Viewers can no longer change messages.** Before, the dashboard handed
  every member a server API key, so a viewer could retry, release or delete
  mail. The credentials list and detail now answer `"key": null` on API
  and SMTP credentials for a viewer, and the dashboard reaches the
  messaging API with the viewer's session, where the server answers `403
  Forbidden` to retry, release, cancel, delete, bulk actions and other
  writes. The dashboard disables those buttons for viewers with a tooltip.
  Server API keys keep full access, so integrations are unaffected.

- **A signing key for setups without a config file.** When no key file
  exists at `camelmailer.signing_key_path`, `camelmailer initialize`
  generates an RSA-2048 key once and stores it in the database (migration
  0060, table `installation_signing_key`). Later runs keep it. The web
  server loads it at start, so the HTTP check of track domains works in
  the default Docker Compose setup and `http_check_url` is set there.
  The stored key is used for nothing else: webhook signing and the DKIM
  fallback for domains without their own key still need the key file, so
  webhooks and mail look the same as before. A configured key file always
  wins. The key is a secret in the database and in its backups; it never
  appears in an API response or a log line. Run `camelmailer initialize`
  (the Compose `migrate` service does) after upgrading. See
  docs/configuration.md.
- Dependency updates: `mailparse` 0.19, the cargo-minor group, the
  dashboard's web-minor group and the GitHub Actions group.

### Added

- **Cancel a hold, as in Postal.** `POST /api/v2/server/messages/{id}/cancel`
  settles a held outgoing message without sending it. The message gets the
  new status `HoldCancelled` and a delivery entry with that status, stays
  in the history, and fires the new webhook event `MessageHoldCancelled`.
  It is final: release, delete and retry refuse it afterwards. The bulk
  endpoint takes `cancel` too. The dashboard shows "Cancel hold" next to
  Release and Delete, "Cancel all held" while filtered by Held, a
  "cancelled" pill and a "Hold cancelled" status filter. Migration 0059
  allows the new status in the `messages` and `deliveries` checks.

- **Session access to the messaging API.** `/api/v2/server` accepts a user
  session (`Authorization: Bearer` plus `X-CamelMailer-Server:
  {org}/{server}`) next to `X-Server-API-Key`. Organization roles apply to
  it: every role reads, and changing data needs `member` or higher.

### Security

- `jsonwebtoken` 12 for OIDC ID token checks. It brings `ed25519-dalek` 3 with
  `curve25519-dalek` 5.1, which clears RUSTSEC-2026-0620, so `deny.toml` no
  longer ignores it. JWT signatures are now checked with `rsa` 0.10, which
  fixes the Marvin timing issue (RUSTSEC-2023-0071) on that path. The
  ignore entry for RUSTSEC-2023-0071 stays because DKIM, webhook and SAML
  signing still use `rsa` 0.9. jsonwebtoken 12 also rejects tokens with
  unknown critical header extensions and `sub`, `iss` or `aud` claims of the
  wrong JSON type.

## [0.17.0] - 2026-12-18

### Changed

- **Behaviour change: Development-mode servers hold outgoing mail (Postal compatibility).** A
  server's `Development` mode (shown as "Sandbox" in the dashboard) was
  stored but never acted on, so its mail was delivered like a Live
  server's. As in Postal, the worker now holds every outgoing message of a
  Development server instead of sending it: the message gets a `Held`
  delivery with the details "Server is in development mode.", its status
  becomes `Held`, the queue row completes and the `MessageHeld` webhook
  fires. The check runs after the suppression list, before tracking, DKIM
  signing, IP-pool selection and warm-up, so held mail takes no warm-up
  allowance. A retryable message (Pending, SoftFail or HardFail) retried
  with `POST /api/v2/server/messages/{id}/retry` on a Development server is
  held, where Postal would send it. A held message released by hand
  (`POST /api/v2/server/messages/{id}/release`) is sent, as in Postal.
  Switching a server to `Live` affects messages submitted or still queued
  after the switch; mail already held can be released. Unlike Postal, incoming
  mail is not held. If the server cannot be read the message is retried
  later rather than sent.

  **Behaviour change:** Development servers, including the "development"
  server that `auth.bootstrap_workspace` creates for new accounts, stop
  delivering after this upgrade.

- **The topology shows live entries by default.** Stale and stopped
  processes and hosts sit behind the Status filter, with a count of how
  many there are. Stopped entries are now removed after 24 hours; entries
  without a heartbeat still go after seven days.

- An empty `CAMELMAILER_NODE_NAME` or `CAMELMAILER_PUBLIC_ADDRESSES` keeps
  the values of the config file instead of clearing them.

- The SSRF address classification moved from the worker into
  `camelmailer_core::net`, shared by webhooks, HTTP routes and the track
  domain check.

- **Recipients endpoint.** `GET /api/v2/server/recipients` lists the
  distinct outgoing recipients of a server in a time window (default the
  last 30 days, at most 365), with message counts per outcome, opens,
  clicks, first and last message and the latest status. It filters by
  address substring and latest status, sorts by last activity or message
  count, pages on the server and reports totals for the whole result.
  `GET /api/v2/server/recipients/{address}` returns the same summary for
  one address. The count runs as one query inside the tenant's row-level
  security transaction. See docs/sending.md, "Recipients".

- **`rcpt_to` filter on the message list.** `GET /api/v2/server/messages`
  (and the bounce and inbound lists) accept `rcpt_to` to match exactly one
  recipient address, case-insensitively.

- **Recipients in the dashboard read the whole window.** The Recipients
  page used to group only the last 100 messages in the browser. It now uses
  the new endpoint with server-side paging, search, a last-status filter and
  a time range of 24 hours, 7 days, 30 days or 90 days, and its CSV export
  pages through the full filtered result. The recipient detail shows the
  counts for the chosen range and pages through every message to the
  address.

- Dependency updates: `rustls` 0.23.49, `hickory-resolver` 0.26.4, `rcgen`,
  `roxmltree`, `rand`, `chrono`, `ipnet` and `zip`. rustls 0.23.49 deprecates
  `ServerConfig::builder()` and `ClientConfig::builder()` and, since 0.23.48,
  the *ring* provider. TLS configs are now built with
  `builder_with_provider` and the same protocol versions as before. The
  *ring* provider stays (aws-lc-rs would need CMake in every build); its
  deprecation is allowed in one helper per crate.

### Added

- **Release and delete held mail, and act on messages in bulk.** A held
  outgoing message (recipient on the suppression list) could not be sent
  or cleared before. `POST /api/v2/server/messages/{id}/release` puts it
  back into the queue as a manual release, and the worker skips the checks
  that hold mail for it, as Postal does. `DELETE /api/v2/server/messages/{id}`
  deletes a held message with its deliveries, opens, clicks, tracking
  tokens and share links. `POST /api/v2/server/messages/bulk` retries,
  releases or deletes up to 500 messages by id, or every message with a
  given status in pages of 500, and reports each message as done or
  skipped with a reason. The dashboard's message list gets row selection
  with Retry, Release and Delete, plus "Retry all soft-failed", "Release
  all held" and "Delete all held" while filtered by that status; the
  message page gets Release and Delete next to "Retry now". Migration 0057
  adds the `manual` flag to `queued_messages`. See `docs/sending.md`.

- **Track domains behind a reverse proxy.** Verification of a per-server
  track domain accepts an HTTP check when the domain has no CNAME to the
  installation: the server fetches
  `<web_protocol>://<track domain>/track/verify/<token>` and verifies the
  domain when this installation answers. Forward `/track/*` to the web
  service and the domain verifies. The token and the answer derive from
  the installation signing key, so nothing is stored. The check only
  connects to public addresses, follows redirects on the same host only
  and gives up after 5 seconds. New public route `GET /track/verify/{token}`;
  track domains carry `http_check_url`. See docs/tracking.md, "Behind a
  reverse proxy".

- **DNS checks cover the installation's own host names**:
  `camelmailer.web_hostname` and `camelmailer.smtp_hostname` must resolve.
  Without `cluster.inbound_hostname` the inbound check falls back to
  `camelmailer.smtp_hostname` and says so. The response lists settings a
  complete check still needs (`missing_configuration`), and the DNS checks
  page shows them, instead of leaving groups out without a word.

- **Topology hints for Docker setups.** Each node carries the addresses it
  is known by (configured, else detected) and hints when every address is
  private or the host name is a container id, naming the setting to set
  (`cluster.public_addresses` / `CAMELMAILER_PUBLIC_ADDRESSES`,
  `cluster.node_name` / `CAMELMAILER_NODE_NAME`). `docker-compose.yml` and
  `.env.example` pass both variables through.

- **Tags for SMTP submissions.** An authenticated SMTP message's `X-CamelMailer-Tag` header sets
  its tag (trimmed, at most 255 characters), as `tag` does for an HTTP send, so delivery events and
  the message list carry it. For Postal compatibility, Postal's `X-Postal-Tag` header is honoured
  too, so senders moving from Postal keep their tags without changing their mail.

- **`message_id` and `tag` in the delivery-event webhooks.** `MessageSent`,
  `MessageDelayed`, `MessageDeliveryFailed` and `MessageHeld` now carry the
  message's `Message-ID` header (without angle brackets, as the bounce and
  tracking events already do) and its tag under `payload.message`. A sender
  that submits over SMTP gets no message id back, so this is the only way to
  match these events to the message it sent without a lookup per message.
  Both fields are additive and `null` when absent.

### Fixed

- **No SPF check or `Received-SPF` header on authenticated SMTP submissions
  (Postal compatibility).** The SMTP server evaluated the envelope sender's
  SPF policy against the client IP for every message, and stamped the
  verdict as a `Received-SPF:` header, including mail submitted with an SMTP
  credential or from an SMTP-IP credential's network. A submitting
  application usually connects from an address the sender domain's SPF
  record does not list (a private or container address), so outgoing mail
  carried a misleading `softfail` or `fail` header that receivers then saw.
  A transaction whose recipients are all outgoing (relayed under an SMTP or
  SMTP-IP credential) is now neither checked nor stamped, as in Postal, which
  never adds `Received-SPF` to submitted mail. Incoming mail is checked and
  stamped as before, including a transaction that mixes an incoming (route
  or return-path) recipient with outgoing ones. The verdict now also belongs
  to one transaction: it used to stay on the connection, so a submission
  after an incoming message on the same connection carried that message's
  `Received-SPF`, and a second incoming message reused the first one's
  verdict. The verdict was informational only, so nothing else changes.

### Security

- `serde_json` 1.0.157 (RUSTSEC-2026-0649, -0650, -0659), and `serde`,
  `serde_core`, `serde_derive` and `pin-project-lite` off yanked releases.
  RUSTSEC-2026-0620 (`curve25519-dalek`, AVX-512 backend) is accepted in
  `deny.toml`: in the 4.1 line that backend is compiled only on nightly, and
  Camelmailer builds on the pinned stable toolchain.

## [0.16.0] - 2026-11-15

### Added

- **Optional error reporting to Sentry** or any Sentry-compatible tracker.
  Off until `SENTRY_DSN` (or `logging.sentry_dsn`) is set; without a DSN no
  client starts and nothing leaves the process. The `web-server`,
  `smtp-server` and `worker` roles then report panics, `ERROR` log lines
  (with the preceding `WARN` lines as breadcrumbs) and the error a role
  exits with, tagged with the release, `SENTRY_ENVIRONMENT` and the role.
  Events are scrubbed before they are sent: fields named like mail content,
  addresses or secrets are replaced, and e-mail addresses, URL credentials
  and bearer tokens in text are masked; user and request data is never
  collected. `SENTRY_SAMPLE_RATE` sets the share of errors sent. The cargo
  feature `sentry` is on by default; `--no-default-features` builds without
  it. See docs/configuration.md, "Error reporting".

## [0.15.1] - 2026-11-14

### Fixed

- **DNS checks no longer trust the host's own resolver** (#99). Domain
  verification, the domain health check, the infrastructure DNS checks and
  the workers' reverse-DNS check ask the public resolvers in the new
  `dns.check_resolvers` (default `1.1.1.1` and `9.9.9.9`; IP or IP:port),
  with no system configuration, hosts file or search domains. A container's
  resolver answered the PTR query for the host's IPv6 address with the host
  name, and the checks passed an address that has no public PTR record.
  Delivery and the SPF check of inbound mail keep the system resolver.
- A PTR name without a dot, or under `.local`, `.localdomain`, `.internal`,
  `.lan` or `.home.arpa`, no longer counts as a PTR record; the checks fail
  and name the reason. With `smtp_client.skip_family_without_reverse_dns:
  true` (off by default) such an address now counts as failing.

## [0.15.0] - 2026-11-14

### Changed

- **Behaviour change: spam complaints suppress the complainant by default.**
  `deliverability_feedback.fbl.suppress_complainants` now defaults to `true`:
  a feedback-loop complaint about transactional mail suppresses the
  recipient for that message's stream. Each mail server can choose
  otherwise (`GET`/`PATCH …/servers/{server}/complaint_settings`, and a
  "Spam complaints" section on the server settings page). Complaint
  suppressions are filterable on the Suppressions page and removed with
  Reactivate. Raw ARF reports (they contain recipient data) are emptied after
  `retention.feedback_report_days` (30); the complaint, its suppression and
  the counts stay.
- **Web and SMTP servers drain on SIGTERM.** They stop accepting
  connections; running HTTP requests and SMTP transactions finish within
  `web_server.shutdown_grace_seconds` / `smtp_server.shutdown_grace_seconds`
  (30 s). After the grace, open SMTP sessions get `421 4.3.2 Service shutting
  down` and are closed. A message is queued before its `250` is written, so
  nothing a client saw accepted is lost. Keep the process manager's stop
  timeout above the grace; the compose file sets `init: true` and
  `stop_grace_period: 40s` for web and smtp.
- A worker records the result of a delivery only while it still holds the
  queue row (#81). `record_outbound_delivery`, and complete/retry/defer on the
  delivery queue, the webhook queue and the lifecycle outbox, check
  `locked_by`; a worker that lost its row records nothing and logs a warning
  (`ProcessOutcome::NotOwner`).
- Graceful worker shutdown hands back deliveries that have not sent `DATA`
  yet (connecting, EHLO, STARTTLS, `MAIL FROM`, `RCPT TO`) at once, without an
  attempt (#82). The release and the `DATA` command exclude each other, so a
  released delivery never sends its message. A delivery past `DATA` keeps its
  lock for the lease as before.

### Added

- **Cluster registry.** Every web, SMTP and worker process registers with its
  node name, role, version and public addresses and heartbeats; a worker
  registers under its lock id, so leases map to nodes. New config group
  `cluster` (`node_name`, `load_balancer_address`, `inbound_hostname`,
  `public_addresses`, `heartbeat_interval_seconds`, `node_stale_seconds`).
  `GET /api/v2/admin/cluster`. The reverse-DNS check uses
  `cluster.public_addresses` when set (instead of a container's private
  address).
- **DNS checks with the exact records to set**
  (`GET /api/v2/admin/dns_checks`, `…/dns_checks/candidate`): A/AAAA of the
  inbound hostname, PTR and forward-confirmed reverse DNS of every sending
  address, EHLO name equal to the PTR name, MX of domains with an inbound
  route and of the return-path domain, and for every verified sending domain
  SPF covering every sending address, the DKIM key the worker signs with and
  a DMARC record. Each check has a copyable instruction.
- **Infrastructure dashboard** (Admin > Infrastructure): topology, DNS checks,
  the add server / add IP wizard, IP metrics and warm-up, provider feedback.
- **IP metrics**: outbound results per day, sending address and receiving
  provider group, with policy refusals and complaints counted apart
  (`GET /api/v2/admin/ip_metrics`). Provider groups are configurable
  (`provider_groups`): built in `microsoft`, `google`, `yahoo` (incl. AOL),
  `apple`, `united_internet` (GMX, WEB.DE, mail.com, 1&1, IONOS), `t_online`,
  and `other`.
- **Adaptive IP warm-up, off by default.** Modes `off`, `slow`, `normal`,
  `fast`, `custom` per pool or address, an allowance per provider group in
  every profile, judged nightly (advance, hold, slow, brake) and braking at
  once on a run of policy refusals; overflow goes to another address of the
  pool with room, otherwise the message waits without an attempt. Provider
  feedback (Postmaster Tools spam rate, SNDS, feedback loops, seed placement)
  brakes, slows or allows the next step. If the warm-up storage cannot be
  read, only addresses known to be warm send. New config group `warmup`;
  `GET /api/v2/admin/ip_warmup`, `…/log`, `PATCH …/addresses/{id}`,
  `…/pools/{id}`.
- **Provider feedback**: Google Postmaster Tools v2, Microsoft SNDS and
  feedback-loop counts, fetched on a schedule by one worker
  (`deliverability_feedback`; each source is off until its credentials are
  configured). `GET /api/v2/admin/deliverability/feedback`.
- **Inbox placement tests** with your own seed mailboxes (read-only IMAP,
  never opens, clicks, replies or moves mail), on a schedule (off by default)
  or on demand; every result is kept with its time.

### Migrations

`0052` cluster_nodes, `0053` ip_delivery_stats and message_sources, `0054`
warm-up tables, `0055` provider feedback (incl. server_feedback_settings and
feedback_reports), `0056` placement tests. All add tables; none changes an
existing column. Run `initialize` before the new version starts.

### Rollback

0.14.0 runs against the 0.15 schema and ignores the new tables. To leave only
warm-up, set every address and pool to `off`. To keep transactional mail to
complainants flowing, set `deliverability_feedback.fbl.suppress_complainants:
false` (or per server).

## [0.14.0] - 2026-11-14

### Changed

- **Behaviour change: servers without an IP pool use IPv6 first again.**
  0.13.0 made such servers try the remote host's IPv4 addresses before its
  IPv6 ones, to keep a dual-stack worker without IPv6 reverse DNS away from
  Microsoft 365's S820 refusal. That went against the normal behaviour of a
  dual-stack host and hid the actual problem, a missing PTR record. The new
  setting `smtp_client.address_family` defaults to `dual_stack`: IPv6 first,
  alternating with IPv4 (RFC 8305). When the remote host has addresses of
  both families, `dual_stack` races them (Happy Eyeballs): if an attempt
  has not connected after `smtp_client.connection_attempt_delay_ms` (250),
  the next address is started alongside it, and the first connection wins.
  A black-holed IPv6 path therefore costs a quarter of a second, not a
  connection timeout. Every attempt keeps its full `open_timeout`, a
  refused attempt starts the next address at once, and every address is
  still tried; `0` connects one address at a time. Moving on to the next
  address when a connection fails stays.
  **If you relied on IPv4 first** because your IPv6 address has no PTR
  record, either give it one (and an SPF entry), or set
  `smtp_client.address_family: prefer_ipv4` (the 0.13.0 order) or
  `ipv4_only`. The reverse-DNS check below tells you which addresses need
  it. Servers with an IP pool are unaffected, and so is delivery through
  `smtp_relays`: a smarthost is reached in the 0.13 order (IPv4 first)
  whatever the family. A server whose pool has no usable address (empty,
  or an address that does not parse) also keeps the 0.13 order and never
  falls back to `dual_stack`.
- A panic while processing one queued message, webhook request or lifecycle
  event no longer takes a worker loop down. The row goes back with one
  attempt counted and waits its backoff, but at least the lock lease, so a
  message that trips a bug cannot cycle through the workers. A worker loop or
  the lock heartbeat that ends on its own still stops the whole worker with
  an error, so the process manager restarts it. Before, a loop that ended
  disappeared silently and the worker ran on with fewer delivery loops.
- `POST /api/v2/admin/ip_pools/{id}/ip_addresses` rejects a `hostname` that
  is not a fully qualified host name (CR/LF, spaces, IP literals, a single
  label, a trailing dot) with 422. Existing rows are not touched.

### Added

- **`smtp_client.address_family`**: `dual_stack` (default), `prefer_ipv4`,
  `ipv4_only` or `ipv6_only`, for providers that offer reverse DNS for one
  family only. It applies to servers without an IP pool.
- **Address family per IP pool** (`address_family` on
  `POST`/`PATCH /api/v2/admin/ip_pools`, and a selector on the IP pools
  page). Without one a pool sends from each address's IPv4 value to IPv4
  remotes, as before. With one, IPv4 connections bind the address's `ipv4`
  and IPv6 connections its `ipv6` value, which until now was stored for
  reference only. A pool address without `ipv6` stays on IPv4 whatever the
  family. Migration `0051`.
- **Reverse-DNS check of the source addresses.** Each worker checks, at
  start and every `smtp_client.reverse_dns_check_interval` seconds (3600;
  `0` turns it off), that every address it may send from has a PTR record
  whose name resolves back to it: both values of every pool address, and
  the IPv4 and IPv6 address its host sends from for servers without a pool.
  Failures are logged as warnings, listed failures-first by
  `GET /api/v2/admin/source_addresses` and on the IP pools page.
- **`smtp_client.skip_family_without_reverse_dns`** (default `false`):
  `dual_stack` and `prefer_ipv4` leave out a family whose source address
  failed the check while the other family's did not.
- **EHLO from the pool address.** With `smtp_client.helo_from_ip_address:
  true` the worker greets with the `hostname` of the IP-pool address a
  delivery is bound to, so EHLO, PTR and A record agree per IP. Falls back to
  `dns.helo_hostname` (else `smtp_hostname`). Off by default. A stored
  hostname that is not a fully qualified host name is skipped with a warning
  and the fallback is used, so CR, LF or spaces never reach the SMTP line.

- **Host-aware IP pools.** With `worker.host_aware_pools: true` a worker
  sends only from the pool addresses its host holds (the addresses on its
  network interfaces, or those listed in `worker.source_addresses`), so workers on several hosts can share
  a pool and send at the same time, each from its own IP. Ties in priority
  are spread by a stable hash of the recipient domain. Mail whose pool has no
  address on the host is skipped at dequeue, or handed back without an
  attempt, with its pool recorded, and retried after
  `worker.foreign_pool_delay_seconds` (env
  `WORKER_FOREIGN_POOL_DELAY_SECONDS`). Mail whose recorded pool is stale (the
  pool was deleted, or the server or stream moved) is taken by any worker and
  re-resolved. Off by default; without it every worker uses the pool's first
  address as before.
- `ServerStore::source_addresses_for` returns every address of the pool a
  message sends from.
- Outgoing queue rows record the IP pool they send from
  (`queued_messages.source_pool_id`, migration `0050`).
- `ProcessOutcome::ForeignPool` for a message handed back to another host,
  `ProcessOutcome::PoolUnavailable` for one handed back because its pool
  could not be read.
- **Delivery leases in seconds, with a heartbeat.** New
  `camelmailer.queued_message_lock_stale_seconds` replaces the lease in days
  when set (minimum 90). A worker refreshes the locks of the rows it works on
  every 30 seconds, so a live worker never loses a row however long a
  delivery takes, and only the rows of a worker that died are taken over.
  Applies to the delivery queue, the webhook queue and the lifecycle outbox.
  Unset, the one-day lease stays; about 300 seconds is recommended, so a
  delivery stopped mid-conversation by a restart moves again within minutes
  rather than a day (`docs/configuration.md`).
- **Graceful worker shutdown.** On SIGTERM or SIGINT the worker stops taking
  new work, waits `worker.shutdown_grace_seconds` (default 8, below Docker's
  default stop timeout of 10 s) for what is in flight, and then stops the
  rest. Rows that had not reached a receiver go back to the queue without
  counting an attempt; a delivery stopped while talking to the receiver, and
  a row whose processing failed half way, keep their lock for the lease as
  after a crash, so nothing a receiver may already have accepted is sent
  again early.

### Fixed

- **A restarted worker no longer strands its deliveries for a day.** The
  worker installed no signal handler, so in a container without an init it
  ignored SIGTERM and was killed after the stop timeout, leaving up to
  `worker.threads` messages and one webhook locked until the one-day stale
  window ran out. The compose file now runs the worker with `init: true` and
  `stop_grace_period: 30s`.
- **PROXY protocol on implicit TLS (port 465).** With
  `smtp_server.proxy_protocol: true` an `smtps` listener ran the TLS
  handshake first and then expected the PROXY line inside the encrypted
  stream, so every connection through a load balancer failed. The server now
  reads the PROXY v1 line from the raw socket before the handshake and sends
  the banner over TLS afterwards. A connection without a valid header is
  closed.
- **PROXY header validation, on every listener.** The client and proxy
  fields must be IP literals of the announced family and the ports numbers;
  before, any six words were accepted and a garbage client "address" reached
  the Received header while SPF and IP credentials silently skipped it.
  `PROXY UNKNOWN` (balancer health checks) is now accepted with the socket's
  address instead of being refused. The plain `smtp` listener now applies the
  same 107-byte cap and 10-second timeout to the header as `smtps`; it used
  to buffer an unterminated first line without limit and wait forever.
  Refused headers are logged as a rate-limited warning. This applies to
  every installation with `smtp_server.proxy_protocol: true`, with no switch
  back: a balancer that sends a malformed header now has its connections
  closed.

## [0.13.1] - 2026-11-05

### Fixed

- **Large messages over TLS reach slow receivers.** The SMTP client never
  flushed what it wrote. A TLS stream keeps encrypted records until it is
  flushed, so once the socket pushed back under a receiver that takes its
  data slowly, the tail of a large message and its final dot could stay in
  the client: the receiver waited for the end of the message until its own
  timeout (`421 4.4.2 timeout exceeded`, Hornetsecurity for one) while the
  worker waited for its reply (`read timeout`). Every command and the
  message body are now flushed.

## [0.13.0] - 2026-11-04

### Added

- **Send an outgoing message again.** `POST /api/v2/server/messages/{id}/retry`
  and a **Retry now** button on the message page. A message waiting for its
  next attempt (`Pending`, `SoftFail`) is due at once and keeps its attempt
  count; one that was given up on (`HardFail`) goes back into the queue with
  a fresh count, after a confirmation in the dashboard. A delivered, bounced
  or held message answers `409 MessageNotRetryable`, a message whose content
  data retention removed `409 MessageContentPurged`.

### Changed

- **SMTP client timeouts follow RFC 5321.** `smtp_client.read_timeout` was
  read from the config but never used: every reply was waited for with
  `open_timeout` (30 seconds). The greeting, TLS handshakes and replies now
  use `read_timeout`, whose default rises from 30 to 300 seconds, and the
  message body with the reply to its final dot uses the new
  `smtp_client.data_timeout` (default 600). Receivers that hold the greeting
  back for unknown senders (Hornetsecurity, for one) no longer fail every
  attempt with `read timeout`. A config that sets `read_timeout: 30`
  explicitly keeps the old wait.
- **Remote address choice without an IP pool.** A server without an IP pool
  now tries the remote host's IPv4 addresses before its IPv6 ones, and moves
  on to the next address when a connection fails instead of failing the
  attempt on the first. Before, a dual-stack worker sent from its own IPv6
  address whenever the MX resolved IPv6-first, which Microsoft 365 refuses
  when that address has no reverse DNS (error S820). A bound pool address
  still pins the family, and now also tries each address of that family.
- **Dashboard toolchain.** The web image and CI run on Node 26, the current
  LTS line; pnpm is installed through npm because Node 26 no longer ships
  corepack. The dashboard is on TypeScript 6 and TanStack Table v9, with
  React 19.3 and the other minor updates of the web dependencies.

## [0.12.0] - 2026-10-31

### Added

- **Inline images.** An attachment with a `content_id` becomes an inline
  part: the HTML body shows it as `cid:<content_id>`, and it sits next to
  the HTML body in a `multipart/related` part instead of being listed as an
  attachment. Mail clients show a logo in place without loading anything
  from the web. An invalid `content_id` (letters, digits and `.-_@+$`, at
  most 250 characters) is a `422 ValidationError`.

### Changed

- **MIME structure.** A message is now built as
  `multipart/mixed` (only with attachments) around `multipart/alternative`
  (text and HTML), with `multipart/related` for inline parts. Without
  attachments there is no `multipart/mixed` container any more.

## [0.11.0] - 2026-10-31

### Changed

- **Fair delivery queue.** The worker no longer takes the oldest message of
  the whole queue. It takes turns between the servers with mail waiting, so
  one server's large send cannot hold back the mail of every other server;
  concurrent workers spread over the servers. Within a server, transactional
  mail is delivered before bulk mail (broadcast streams and campaigns).
  Migration `0049_fair_queue` adds `queued_messages.bulk` and an index; apply
  migrations before running the updated worker.

### Added

- **Dedicated workers.** `worker.servers`, `worker.exclude_servers`
  (`organization/server` permalinks) and `worker.deliver` (`all`,
  `transactional`, `bulk`) scope a worker to part of the queue, for example
  one worker per tenant or one for transactional and one for bulk mail. The
  environment variables `WORKER_THREADS`, `WORKER_SERVERS`,
  `WORKER_EXCLUDE_SERVERS` and `WORKER_DELIVER` override the file, so one
  config file can start differently scoped containers. A worker naming a
  server that does not exist refuses to start.

### Fixed

- **`worker.threads` is honoured.** The setting (default 2) was read but
  never used; a worker process delivered one message at a time. It now runs
  that many delivery loops.

## [0.10.4] - 2026-10-30

### Fixed

- **Sign-up captcha.** The captcha spans the full form width and is always
  English, like the rest of the dashboard, instead of following the browser
  language.

## [0.10.3] - 2026-10-30

### Fixed

- **Checkout dialog size.** The billing checkout dialog is wider and
  scrolls inside the window, so the billing address and card fields no
  longer run off the top and bottom of the screen.

## [0.10.2] - 2026-10-30

### Added

- **Bulk delete in the admin lists.** Organizations and users can be
  selected with checkboxes (or a whole page at once, after search and
  filters) and deleted together behind one confirmation. Each deletion
  is its own request, so a failure names the entry and the rest go
  through.

### Changed

- **Dependencies.** Major upgrades of base64 0.23, tower-http 0.7,
  mail-builder 2, webpki-roots 1, mailparse 0.18, roxmltree 0.21,
  jsonwebtoken 11 (pure-Rust `rust_crypto` backend), rand 0.10,
  x509-cert 0.3 and rcgen 0.14 (tests only). The Docker builder image moves
  to Rust 1.98, matching `rust-toolchain.toml`.

## [0.10.1] - 2026-10-30

### Security

- **Template and layout builder escaping.** Values written into HTML
  attributes (button and image links, image sources, alt text, colours,
  fonts) now escape quotes, so a value cannot close the attribute. Link and
  image URLs accept http(s), mailto, data images, relative paths and
  placeholders only; `javascript:` and other schemes become `#`.
- The digest that equalizes login timing for unknown addresses is hashed
  from a random value per process instead of a fixed string.
- Batch send, batch templated send and message import no longer reserve
  memory sized by the request before validating it.

- **Dashboard: Next.js 16.4.3.** The dashboard ran Next.js 16.2.10, which
  is affected by several critical advisories, among them unauthenticated
  remote code execution in the image optimizer, in `use cache` functions
  and in `next/og`, plus server-side request forgery and denial of
  service in Server Actions. Transitive packages with high severity
  advisories (postcss, sharp, nanoid, browserslist, source-map-js) are
  updated too. Self-hosted installations should upgrade the dashboard
  image.

- **Dependencies with RustSec advisories upgraded.** `cargo deny check
  advisories` no longer reports these:
  - `zip` 2 to 9 (RUSTSEC-2026-0367, RUSTSEC-2026-0368, RUSTSEC-2026-0369).
    The worker only reads DMARC report archives into memory and never calls
    the affected `extract` APIs, but the vulnerable code is gone either way.
  - `quick-xml` 0.37 to 0.42 (RUSTSEC-2026-0194, RUSTSEC-2026-0195). The
    DMARC aggregate-report parser handles attacker-controlled XML. It now
    collects an element's text across the separate entity-reference events
    the new version emits, so `&amp;` and `&#38;` inside a value still
    resolve, and an unknown entity is rejected as malformed XML.
  - `hickory-resolver` 0.24 to 0.26 (`hickory-proto`, RUSTSEC-2026-0119).
    Domain verification, the SPF health check, inbound SPF and MX lookup
    in the worker are adapted to the new resolver API. Behaviour is
    unchanged: "no such record" is still an empty answer, and domain
    verification still falls back to Google's public resolvers when the
    system resolver configuration cannot be read.
  - `rustls-pemfile` (unmaintained, RUSTSEC-2025-0134) is removed. The SMTP
    server reads its certificate chain and private key through
    `rustls::pki_types::pem::PemObject` instead.
  - `rustls`, `rustls-webpki`, `tokio` and `spin` are updated to patched
    releases in `Cargo.lock`.

## [0.10.0] - 2026-10-30

### Added

- **Organization quota and suspension.** An organization can carry a
  `monthly_send_limit` across all of its servers (calendar month, UTC) and
  can be suspended. Both are enforced at the HTTP send endpoints and at SMTP
  submission, next to the per-server limit; the stricter limit decides. New
  error codes `OrganizationQuotaExceeded` (429) and `OrganizationSuspended`
  (403); SMTP answers `550 5.7.1` and `535 Organization has been suspended`.
  Admin API: `GET|PATCH /api/v2/admin/organizations/{org}/limits`,
  `POST …/suspend`, `POST …/unsuspend` (writes for installation
  administrators only). Default unlimited, so nothing changes until set.
- **Monthly usage.** An authoritative per-organization monthly counter,
  written in the transaction that stores each outgoing message, and
  `GET /api/v2/admin/organizations/{org}/usage?month=YYYY-MM` (readable by
  members). The dashboard's usage page reads it instead of summing per-server
  statistics in the browser.
- **Installation lifecycle webhooks** (`lifecycle_webhooks` config group,
  off by default): `organization.created`, `organization.deleted`,
  `user.registered` and `organization.usage_threshold` (80 % and 100 %, once
  each per month), delivered by the worker with retries and signed with
  HMAC-SHA256 (`X-Camelmailer-Signature: t=…,v1=…`).
- **Registration captcha** (`captcha` config group, default `none`): Cap
  compatible server-side verification of `captcha_token` at
  `POST /api/v2/auth/register`, and the Cap widget on the sign-up page.
  `GET /api/v2/auth/features` exposes the provider and endpoint.
- **Configurable data retention** (`retention` config group, overridable per
  organization through `PATCH …/limits`): separate periods for message
  content, message metadata, the webhook log, DMARC reports, the
  authentication log and the API request log, applied hourly by the worker
  in batches. Message content can expire before the message record.
  Expired sessions, password resets, invitations, share links and SSO or
  passkey state are now always deleted at expiry, and deleting a user
  removes their email address from the authentication log. The effective
  periods appear on `GET /api/v2/admin/organizations/{org}` and on the
  dashboard's usage page. Every period defaults to keeping data forever, as
  before.
- **The `camelmailer` crate is also a library.** `camelmailer::main_with`
  with `Extensions { billing, routes, on_start }` lets a separate crate
  build its own binary with a billing provider, extra routes and background
  tasks started with the web server; `camelmailer_api::build_app` assembles
  the whole HTTP application.

### Changed

- **SPF health check without an IP pool.** The check now evaluates the
  domain's SPF against the addresses listed in the installation's own
  `dns.spf_include` record instead of looking for `include:<dns.spf_include>`
  in the text. A flattened record, which lists those addresses rather than
  the include, now reads `ok`, and a warning names any address it misses.
  The text comparison remains the fallback when that record is missing or
  is not made only of `ip4:`/`ip6:` terms.

- **Billing is provider neutral.** `BillingProvider` now offers customer,
  checkout, portal, optional usage view and plans, returning embed sessions
  (a web component with a token, or a link, plus optional companion
  elements sharing the token) that the dashboard renders. The
  open-source build ships `NoBilling` only. `billing.enabled` without a
  provider keeps billing off.
- `camelmailer.message_retention_days` is deprecated in favour of
  `retention.message_metadata_days` and still works as an alias.

### Removed

- **The built-in Stripe integration** (`StripeBilling`) and the hardcoded
  public-beta plan preview in the dashboard. `billing.stripe_secret_key`
  and `billing.portal_return_url` still load, are ignored, and log a
  deprecation warning.

### Fixed

- **SPF lookup limit counted twice.** The evaluator charged each `include:`
  and `redirect=` two of RFC 7208's ten DNS lookups (the mechanism and the
  TXT query it makes), also charged the initial query for the checked
  domain, and charged every MX exchange's address lookup. A valid record
  with `a`, `mx` and a few chained includes, the usual shape of a flattened
  record, evaluated to `permerror` in the domain health check and in the
  `Received-SPF` header of inbound mail. Each lookup mechanism now costs
  one, and MX address lookups have their own limit of ten per `mx` as the
  RFC specifies.

Migrations `0047` and `0048`.

## [0.9.1] - 2026-10-23

### Fixed

- **Tracking in quoted-printable and multipart mail.** The open pixel was
  written raw into the encoded body, so a quoted-printable HTML part (any
  mail with umlauts or long lines) ended in a broken tag such as
  `<img src="" alt="width=&quot;" height=" style=isplay:none">`, and its
  `href=3D"…"` links were never rewritten. Tracking now decodes the first
  `text/html` part of the MIME tree, rewrites it and encodes it again the
  same way; multipart messages are tracked too, other parts stay
  byte-for-byte.

## [0.9.0] - 2026-10-19

### Added

- **Open, click and complaint webhooks.** Three new events, with Postal's
  names and message hash: `MessageLoaded` (the open pixel was loaded),
  `MessageLinkClicked` (a tracked link was followed, with its `url`) and
  `MessageComplained` (a feedback-loop abuse report arrived, with the
  complaining `address`, `feedback_type` and the reporter's
  `user_agent`). Opens and clicks fire on every load and click, like
  Postal, and their requests commit with the recorded event. The webhook
  editor, the test-send endpoint and the OpenAPI spec list all three.
- **Complaints now resolve without the engine's unsubscribe token.** A
  report for mail that carried the sender's own `List-Unsubscribe`
  header (for example from a transactional stream) is matched to the
  original through the quoted `X-CamelMailer-MsgID`, then its
  `Message-ID`, then the most recent outgoing message to the recipient in
  the last 30 days. Such a match fires `MessageComplained` but writes no
  suppression; broadcast complaints keep their stream-scoped suppression
  and opt-out as before.

## [0.8.4] - 2026-09-14

Documentation only: no behaviour changed. Every fix here is a place where
the written contract disagreed with the running server, and every one of
them had already been copied into the SDKs.

### Fixed

- **The OpenAPI spec was missing 21 endpoints, and so was every SDK.**
  Campaigns, broadcast subscribers and template layouts have been routed
  since v0.5, and none of them ever reached
  `web/app/public/openapi.yaml`. The SDKs are written from that spec, so
  all eight of them were missing exactly those three surfaces: not eight
  separate oversights, one contract that nobody checked. The spec now
  documents all 59 server routes, including the request bodies for
  subscriber import, campaign scheduling and layout wrappers.
- `scripts/check-api-coverage.py` compares the router against the spec in
  both directions and runs in CI, so the next endpoint cannot be added
  without being written down. A route with no operation is an
  undocumented endpoint; an operation with no route is a promise the
  server does not keep.
- **The two campaign create routes were described as if they were one.**
  The spec called `POST /streams/{permalink}/campaigns` a way to create a
  draft, with scheduling and sending as separate calls. That handler sets
  the status to `sending` and expands the campaign to the stream's
  subscribers before the response returns; it never reads
  `scheduled_at`. The planning surface is the other route, `POST
  /campaigns`, whose request body was undocumented altogether, so
  `stream`, `scheduled_at` and `send_now` were invisible even though they
  decide the campaign's initial status. Anyone following the old
  description would have broadcast to their whole list while meaning to
  compose something for review, and the SDKs did exactly that.
  `docs/campaigns.md` now names both routes as well.
- **The stream request bodies were undocumented.** `POST /streams`
  accepts a `permalink`; without it the API derives one from the name, so
  a caller that has to know the permalink up front had to create the
  stream and then search the list for the one it just made. Two SDKs
  shipped without a way to set it. `PATCH /streams/{permalink}` had no
  request body at all, which hid its `archived` field, the only way to
  unarchive a stream.


## [0.8.3] - 2026-09-11

### Added

- **Instance-wide oversight in the administration area.** The
  Organizations page used to list names, permalinks and the 2FA flag,
  which said nothing about what a tenant was doing. It now opens with the
  installation's own numbers (organizations, servers, users, outgoing
  volume, bounce rate, held mail) over a switchable window of 24 hours,
  7 days or 30 days, and every tenant carries its traffic, its bounce
  share, its held mail and when it last sent. The point is early
  recognition: a shared sending reputation means one tenant blasting a
  purchased list costs every other tenant inbox placement, and that shape
  is visible here before anyone complains.
- **Flags, on counters rather than verdicts.** A tenant is flagged as
  **Newly active** (the oldest message inside the 30-day window arrived in
  the last 24 hours while it is sending now, which covers both a fresh
  signup and an account dormant for a month), **Check bounces** (over 10%
  of at least 20 outgoing messages bounced), **Held mail** (outbound spam
  scoring held something, which is the spam filter's own verdict) or
  **Failing** (deliveries ended in HardFail or SoftFail). Flags compose,
  and a strip above the table names every flagged tenant with the reason.
  They decide nothing: the drill-down and the message logs are where a
  judgment gets made. Bounce shares divide by outgoing mail, so a busy
  inbound stream cannot dilute them.
- **An organization detail page** at `/admin/organizations/{permalink}`:
  the three windows as a traffic matrix, every server with its own
  volume, bounce rate, held count, send limit and last message, who has
  access with their role, and suspend or unsuspend per server. Deleting a
  tenant is reachable from here and from the list, and the confirmation
  asks for the permalink to be typed out, because the deletion cascades
  through every server, domain, credential, message and membership and is
  triggered from a list where a mistaken row is easy to hit.
- **`GET /api/v2/admin/overview`** and **`GET
  /api/v2/admin/organizations/{permalink}/overview`**, the endpoints
  behind those pages, so the same oversight can be scripted or fed into
  monitoring. Both report counters over the three fixed windows plus each
  tenant's first and last message; the instance endpoint is reserved for
  administrators (403 for a plain session, 404 for a scoped key) and the
  per-organization one is a read its own members may perform. Both answer
  `503 StorageUnavailable` on an installation without message storage,
  since zeros would read as real numbers. New: `docs/administration.md`.
- **`ServerStore::message_volume`**, one query per tenant covering three
  nested windows. The overview reads every server on the installation, so
  three calls to `message_stats` per server would have multiplied by nine.

## [0.8.2] - 2026-09-10

### Added

- **`smtp_server.auth_requires_tls`** (default `true`), the migration window
  for turning `tls_enabled` on. AUTH is offered and accepted only over TLS,
  and an installation with TLS off is the exception: it has no STARTTLS to
  offer, so AUTH stays available. That makes the switch sharper than it
  looks, because the moment TLS becomes available AUTH starts requiring it,
  and a client configured without STARTTLS fails at that instant. Setting
  this to `false` offers STARTTLS while still accepting an unprotected AUTH,
  so clients upgrade on their own schedule. Every such AUTH is logged at warn
  level with the credential, its server and the client address, and the
  server repeats a warning at startup for as long as the window is open, so
  the state is closed on evidence rather than forgotten.

### Fixed

- **The SMTP TLS certificate is re-read when it changes on disk.** The
  acceptor was built once, when the listeners were bound, so it quietly
  outlived the certificate: an ACME certificate is replaced roughly every 60
  days and the running process kept presenting the expired one until somebody
  restarted the service. Nothing in the process noticed. The certificate and
  key are now stated before each handshake and the acceptor is rebuilt when a
  modification time moves, which is one `stat` per connection that negotiates
  TLS. A file caught mid-write keeps the previous certificate in service and
  is retried on the next handshake, so a renewal can never drop TLS.

## [0.8.1] - 2026-09-10

### Changed

- The product is written **Camelmailer**. The camel-case spelling was
  inconsistent with the brand, and this corrects it across the README, the
  docs, the code comments, the packaging metadata and the dashboard. Visible
  where a name is displayed: the dashboard title and web manifest, the
  systemd unit descriptions and the `.deb` description, the WebAuthn
  `auth.webauthn.rp_name` default, the `app_mail.from_name` default, and the
  TOTP issuer shown when enrolling an authenticator app. Existing TOTP and
  passkey enrolments keep working, because the issuer and `rp_name` are
  labels while `rp_id` and the shared secret carry the identity.
- The header names on the wire keep the spelling they shipped with:
  `X-CamelMailer-MsgID`, `X-CamelMailer-Event`, `X-CamelMailer-UUID`,
  `X-CamelMailer-Signature` and `CamelMailer-Idempotency-Key`. Receivers
  match on those names, and a signature check comparing the string exactly
  would start rejecting every delivery. They are frozen the way
  `X-Postal-MsgID` is, and the code that reads them compares
  case-insensitively, as RFC 9110 allows.
- eslint is a CI gate for the dashboard. The `web` job ran it with
  `continue-on-error` because `web/app/src` carried six errors; those are
  fixed, so the step gates like the others. Five were
  `react-hooks/set-state-in-effect`, and each was addressed on its own terms
  rather than suppressed: a missing invitation token is derived during render,
  a template reset moved into the event handler that causes it, the webhook
  editor seeds itself during render (still keyed on the id, so a background
  refetch leaves unsaved edits alone), and the session token is read through
  `useSyncExternalStore` instead of being mirrored into provider state. The
  one remaining suppression is the SSO callback reading the URL fragment: the
  server never receives it, so rendering from it directly would make server
  and client disagree.
- Signing out now reaches the app's other tabs. The session token was mirrored
  into `AuthProvider` state at mount, so a second tab kept showing a signed-in
  shell until it was reloaded, and a password change (which rotates every
  session and writes the fresh token straight to storage) left the provider
  holding the revoked one. Reading storage through `useSyncExternalStore`
  keeps every writer visible to React, in this tab and in the others.

## [0.8.0] - 2026-09-08

### Added

- **RP-initiated OIDC logout.** Revoking the local session left the identity
  provider's session standing, so the next sign-in succeeded without a prompt
  and the user was not really logged out. `POST /api/v2/auth/logout` now
  answers with `end_session_url` for a session created through OIDC, and the
  dashboard navigates there so the provider ends its session too, returning
  the browser to `/login`. The field is `null` for password, 2FA, WebAuthn,
  GitHub and SAML sessions, and for a provider advertising no
  `end_session_endpoint`. Migration `0046` keeps the `id_token` (passed back
  as `id_token_hint`, which Keycloak and others require) and the resolved
  endpoint on the session row; the endpoint is taken from discovery at login,
  so signing out never waits on the provider. The local session is revoked
  first and unconditionally, whatever happens next. Register
  `{web_protocol}://{web_hostname}/login` as a post-logout redirect URI with
  the provider before enabling this.

### Changed

- The Rust toolchain is pinned in `rust-toolchain.toml` (currently `1.98.1`).
  CI installs `dtolnay/rust-toolchain@stable`, which follows upstream's
  release schedule; when stable moved to 1.98.1 on 2026-09-01 clippy's
  `result_large_err` began firing on pre-existing handler helpers and turned
  `main` red with no code change, while the same command stayed green on a
  developer machine still running 1.96.0. rustup reads the file and uses the
  pinned toolchain whatever the workflow installed, so `cargo clippy` now
  means the same thing locally and in CI. New stable lints arrive when the
  file is bumped rather than on upstream's schedule, which is the point. This
  is not an MSRV declaration.
- CI now covers the dashboard. `ci.yml` gained a `web` job (`tsc --noEmit`,
  vitest, and eslint surfaced without gating) and a `web-image` job that
  builds the dashboard image with `context: web/app`, the same isolation the
  release workflow uses. Previously nothing in CI touched `web/app` and the
  image was built only when a tag was pushed, so a break there surfaced at
  release time rather than in the pull request.
- **The domain SPF health check evaluates the policy instead of comparing
  text.** It asked whether the record contained this installation's
  mechanism, which warns on a domain that authorizes us through an
  `include:` chain and cannot see a hosted SPF service at all. When the
  installation pins its source addresses with an IP pool, the check now
  evaluates the domain's policy against those addresses the way a receiver
  does, following `include:` and `redirect=` inside the RFC 7208 ten-lookup
  budget, and grades `ok` when each one passes. A record using macros
  (`include:%{ir}...`, as hosted SPF services publish), `exists:` or `ptr`
  reports that it could not be verified, naming the term and the record that
  carried it, rather than proposing an edit that may be unnecessary. A failed
  DNS lookup during evaluation reports as retryable. Without an IP pool the
  source address is not knowable from the API, and the check falls back to
  the previous text comparison.
- `camelmailer-core::spf` gained `evaluate_verifiable`, which reports whether
  its answer can be trusted. `evaluate` is unchanged, so the inbound
  `Received-SPF` verdict is exactly what it was; a test pins that for a macro
  record. `DnsError` is now `Clone` so a caller can memoize lookups.

## [0.7.8] - 2026-09-08

### Added

- Optional idempotent submission through `Idempotency-Key` on all four HTTP
  send endpoints and `CamelMailer-Idempotency-Key` on authenticated SMTP
  messages. Server-scoped keys retain completed results for 24 hours, so
  retries return the original result without queuing duplicate recipients.
  Reusing a key for different content or another send operation is rejected.
- Migration `0045` adds tenant-isolated idempotency records. Recipient messages,
  queue entries, unsubscribe tokens and the saved response commit together;
  worker housekeeping removes expired records. Apply migrations before running
  the updated API, SMTP server or worker.

### Changed

- SMTP evaluates send limits after DATA so completed keyed submissions can
  replay even when the server's quota is full. New submissions exceeding the
  allowance receive `550 5.7.1` before storage. HTTP batches count recipients
  already accepted into the batch when evaluating later entries.
- Custom Rust storage implementations must implement the new idempotency
  methods on `ServerStore` and `MessageSink::queue_messages`. Sends without
  a key continue to queue a new message for each submission.

### Fixed

- **Send limits were bypassable on a persistent SMTP connection.** 0.7.7
  cached a server's 30-day usage for the lifetime of the session, and the
  per-transaction reset cleared the accepted recipients without clearing that
  cache. Every transaction after the first on one connection therefore
  measured a stale usage figure against a zeroed recipient count, so a client
  that kept a single connection open could send past its `send_limit` without
  bound. Usage is now read fresh for each DATA transaction. Installations that
  never set a `send_limit` were unaffected, since no limit was enforced for
  them either way.

## [0.7.7] - 2026-09-07

### Added

- **Return-path bounce correlation.** With `dns.return_path_envelope: true`
  and a usable return-path domain, outbound SMTP uses
  `<server-token>@<dns.return_path_domain>` as its envelope sender. The worker
  adds `X-CamelMailer-MsgID` before DKIM signing independently of that flag. The
  worker also accepts Postal's `X-Postal-MsgID` on inbound DSNs. A returned DSN
  carrying that token is linked to the original message through
  `bounce_for_id`; the DSN is recorded as `Processed`, the original as
  `Bounced`, and subscribed webhooks receive `MessageBounced` with
  `original_message` and `bounce` details.

- The dashboard now shows a correlated bounce notification's category,
  correlation time, and a link to its original message. Browser tests cover
  navigation, unmatched notifications, and unavailable originals.

- **Per-server send limits.** A server can carry a `send_limit`: outgoing
  messages allowed in the trailing 30 days (today plus the 29 before it).
  `NULL` is unlimited, which is every existing server, so the feature is
  inert until an operator sets a value. Both submission paths refuse before
  storing anything: the HTTP send API answers `429` with the error code
  `SendLimitExceeded`, and SMTP answers `550 5.7.1` at `RCPT TO` (a 5xx
  because the window is 30 days, so a 4xx would have clients retrying for
  weeks). A request naming more recipients than the remainder is refused
  whole rather than partly stored. Every API send funnels through
  `enqueue_send`, so broadcasts, campaigns and platform mail are covered by
  the same check. Inbound mail and imported history do not count.

  Only a global administrator or a machine key may write `send_limit`
  (`PATCH …/organizations/{org}/servers/{server}`), since a tenant that can
  raise its own limit has none. An absent field leaves the limit alone; an
  explicit `null` clears it. Migration `0044` adds the column plus a
  `server_send_counters` table of daily buckets, written in the same
  transaction as the message. Counting buckets rather than rows in
  `messages` keeps `message_retention_days` from handing a server its quota
  back early; the worker's hourly housekeeping drops buckets once they leave
  every window.

### Changed

- **Return-path upgrade note.** `dns.return_path_envelope` defaults to `false`
  in 0.7.x, including when omitted from YAML. Existing installations preserve
  their submitted `MAIL FROM` even with a real return-path domain configured.
  Before enabling rewriting, route that domain's MX to Camelmailer and publish
  SPF authorizing the outbound worker IPs or relay. Empty, malformed and
  reserved example values still preserve the submitted sender. Bounce intake
  and correlation remain independent of the flag.
- The worker loads the server token alongside the message when rewriting is
  enabled, avoiding an additional database round trip. Queue completion and
  retry operations share helpers while retaining their transaction boundaries
  and existing backoff schedule.

### Security

- **SMTP AUTH now requires a TLS-protected session.** EHLO already withheld
  the `AUTH` capability until after STARTTLS, but the command handler
  accepted `AUTH PLAIN`, `AUTH LOGIN` and `AUTH CRAM-MD5` whatever the
  session state, so a client that sent an unadvertised AUTH (on its own, or
  because an active attacker stripped the capability from the EHLO reply)
  handed its credential over in cleartext. All mechanisms now answer
  `538 5.7.11 Encryption required for requested authentication mechanism`
  until the session is upgraded, and the session never enters a
  credential-reading input mode. An unknown mechanism answers
  `504 5.5.4 Unrecognized authentication type` instead of falling through to
  the generic `502`. Installations with `smtp_server.tls_enabled` off are
  unaffected: they advertise AUTH on the plain session as before, since they
  terminate TLS elsewhere.

### Fixed

- The shared webhook fixture now lives inside the dashboard Docker build
  context, fixing isolated builds.
- A DSN containing several returned message tokens now correlates only the
  first token that matches an outgoing message, consistent with the one-to-one
  `bounce_for_id` relationship.
- Failed DSNs without a matching message or route now finish as `HardFail`
  instead of being dequeued while still reporting `Pending`.
- Processed DSNs remain excluded from bounce-category statistics after
  retention removes their original message.
- Return-path auto-replies and feedback reports no longer correlate as DSNs;
  all return-path mail is inspected first, and ARF complaints are handled
  before delivery-status correlation.
- Only delivery-status reports with `Action: failed` now mark the original
  message as bounced. Delay and successful-delivery reports remain
  non-terminal, including `Action: delayed` reports with a 4.x status.
- Reprocessing a correlated DSN no longer appends duplicate deliveries or
  emits another `MessageBounced` webhook. Correlation and all subscribed
  webhook requests now commit in one database transaction, so a worker crash
  cannot leave the bounce recorded without its event fan-out.
- A stale queue row for an already `Bounced` message is now removed before
  suppression checks, tracking, or SMTP. If an outbound send is already in
  flight when DSN correlation wins the message-row race, none of its `Sent`,
  `SoftFail`, `HardFail`, or `Held` results can replace the bounce, schedule a
  retry, append a delivery, or emit an older delivery-state webhook.
- Concurrent webhook deletion now waits for an in-progress event fan-out to
  commit. It can no longer roll back a post-SMTP message transition and queue
  action, which could leave accepted mail eligible for stale-lock redelivery
  or replace a short soft-failure backoff with the stale-lock interval.
- `MessageBounced` now reports the DSN's persisted spam verdict when inbound
  inspection is enabled instead of the pre-inspection `NotChecked` value.
- `MessageBounced` now decodes and caps subjects and removes angle brackets
  from message IDs to match Postal's payload values.
- Return-path domains are normalized consistently for outbound envelopes and
  SMTP intake, including case, a trailing root dot and IDNA names.
- Processed but uncorrelated return-path messages remain visible in
  bounce-category statistics.
- The SMTP intake once again accepts return-path mail when
  `dns.return_path_domain` is a syntactically valid reserved placeholder; the
  reserved-example rejection only applies when choosing the outbound envelope
  sender. Empty and malformed values remain unable to match an inbound domain.
- The legacy, non-MIME delivery-status-notification fallback now also
  requires a `Reporting-MTA:` field, so a forwarded message that merely
  quotes an earlier DSN's recipient/action/status fields cannot correlate.
- The messaging API now serializes `bounce_correlated_at`, matching every
  other `MessageRecord` field.

## [0.7.6] - 2026-07-23

### Added

- **Per-domain SPF opt-out**, mirroring the DMARC opt-out (0.7.5). A domain
  whose SPF is managed externally — an existing multi-provider record the
  owner will not extend with our `include:` — can disable its SPF health
  check via `PATCH …/domains/{name}` with `{"check_spf": false}` (new
  `check_spf` field, default `true`, migration `0042`). The check then
  reports SPF as `ignored` (no problems, excluded from the `overall` grade
  and from the DMARC "fix SPF/DKIM" next-step). `PATCH` now accepts
  `check_dmarc` and/or `check_spf` (at least one required);
  `AdminStore::set_domain_spf_check` on both stores.

## [0.7.5] - 2026-07-23

### Added

- **Per-domain DMARC opt-out.** A sending domain can disable its DMARC
  health check via `PATCH …/domains/{name}` with `{"check_dmarc": false}`
  (new `check_dmarc` field on the domain, default `true`, migration `0041`).
  When disabled the domain health check reports the DMARC row as `ignored`
  (no problems, and it no longer affects the `overall` grade) — for domains
  whose DNS and DMARC policy are managed externally, where a "missing"
  DMARC record is noise. `AdminStore` gained `set_domain_dmarc_check`
  (both `MemoryStore` and `PgStore`); the health `overall` ranks `ignored`
  like `ok`.

## [0.7.4] - 2026-07-23

### Added

- **Brandable domain-verification challenge.** The ownership-challenge TXT
  record was hardcoded to `_camelmailer-challenge.<domain>` /
  `camelmailer-verification=<token>`. Two new `dns` settings —
  `verification_record_label` (default `_camelmailer-challenge`) and
  `verification_value_prefix` (default `camelmailer-verification`) — let an
  installation rebrand it (e.g. `_revenexxmailer-challenge` /
  `revenexx-verification`). Applied to both sending-domain and org-SSO-domain
  verification, in the record the API returns and in the DNS lookup it checks.

### Changed

- **SPF health proposes a merged record when one already exists.** When a
  sending domain already publishes an SPF record that does not include this
  installation, the domain health check now returns the domain's own record
  *extended* with our mechanism (inserted before the `all` term) as the
  value to publish, instead of a standalone `v=spf1 … ~all` that would create
  a second, invalid `v=spf1` record. New helper
  `camelmailer_core::dmarc::spf_with_mechanism`. Domains with no SPF record
  still get the standalone proposal.

## [0.7.3] - 2026-07-23

### Fixed

- **Credentials addressable by uuid.** `GET/PATCH/DELETE
  …/credentials/{id}` also accepts the credential's uuid — Postal's Admin
  API v2 addressed credentials by uuid, so integrations built against it
  (provisioners fetching an SMTP secret by the uuid they stored) received
  `400 Invalid URL … to a u64` instead of the credential. Unknown uuids
  answer 404 like unknown ids.

## [0.7.2] - 2026-07-22

### Fixed

- **IP-pool deliveries to dual-stack MX hosts.** With an IP-pool source
  address bound (IPv4), the SMTP client connected to the first resolved
  address of the MX host — when that was an AAAA record (Microsoft 365,
  Google resolve IPv6-first) the connect failed with `Address family not
  supported` and the delivery soft-failed forever. The client now filters
  the resolved addresses to the bound source's family and reports a clear
  error when the host has no address in that family.

## [0.7.1] - 2026-07-22

### Added

- **Published web dashboard image.** The release pipeline now builds and
  pushes `ghcr.io/camelmailer/camelmailer-web` (multi-arch, same tags as the
  engine image) from the new `web/app/Dockerfile`. The Next server inside
  proxies `/api` and `/health` to a compose service named `web` on port 5000
  (override at build time with `--build-arg API_PROXY_URL=…`), so the app is
  same-origin and needs no CORS setup. `install/docker-compose.yml` now
  starts the dashboard on `:3000` (`DASHBOARD_PORT` to change it) — the
  prebuilt install is no longer headless.

## [0.7.0] - 2026-07-22

### Security

- **Admin API keys are now stored hashed (SHA-256), never in cleartext.**
  `admin_api_keys` previously kept the full secret in the `key` column and
  compared it literally, so a database read yielded working full-access keys.
  Keys are now stored as the SHA-256 hash of the token (mirroring session,
  invitation and reset tokens) plus a short non-secret display prefix; the
  plaintext is generated at creation, returned/printed exactly once (the
  `POST /api/v2/admin/admin_api_keys` response and the `make-admin-api-key`
  CLI), and never persisted. Presented `X-Admin-API-Key` values are hashed
  before lookup. Migration `0038` replaces the `key` column with `key_hash` +
  `key_prefix`; as there are no real keys yet, existing rows are truncated and
  operators regenerate their keys. Both `MemoryStore` and `PgStore` were
  updated in lockstep.
- **SSRF guard on outbound webhook and HTTP-route-endpoint requests.** The
  delivery worker now resolves the destination host before POSTing to a
  tenant-controlled webhook URL (`camelmailer-worker` `process_next_webhook`)
  or HTTP route endpoint (`process_incoming`) and refuses the request when the
  host is, or resolves to, a loopback, private (RFC1918), link-local,
  unique-local (`fc00::/7`), IPv4-mapped/compatible IPv6, or otherwise
  non-global address. This closes a semi-blind SSRF read primitive (webhook
  reply bodies are stored in the tenant-visible audit log) — for example a
  webhook pointed at `http://169.254.169.254/` cloud metadata. The guard is on
  by default and configurable via the new `camelmailer.outbound_ssrf_protection`
  (bool, default true) and `camelmailer.outbound_allowed_hosts` (explicit
  allowlist) settings. Mirrors Postal's v3.3.7 address-guard fix.
- **Explicit request-body size limit on the message-send routes.** The HTTP
  send handlers (`POST /api/v2/server/messages`, its `/batch`,
  `/with_template` and `/with_template/batch` siblings) now carry an axum
  `DefaultBodyLimit` sized from `smtp_server.max_message_size` (MB) plus
  base64/JSON overhead, so an oversized body is rejected with `413 Payload Too
  Large` instead of being buffered into memory. Previously these routes had no
  explicit cap.

### Fixed

- **OIDC/SSO provisioning tolerates missing name claims.** An identity
  provider that omits `family_name` (or `given_name`, or the combined `name`)
  no longer provisions an account with an empty name or fails to log in. User
  provisioning now prefers the discrete `given_name`/`family_name` claims,
  falls back to splitting the combined `name`, and finally to the email
  local-part, so the first name is always non-empty (a single-token name still
  yields an empty last name, which is correct). Applies to all three flows
  (`oidc.rs`, `sso.rs`, `org_sso_login.rs`) via a shared helper. Authorize-URL
  scopes were verified to be space-separated (URL-encoded to `%20`), not
  concatenated, and a regression test now pins this. Mirrors Postal's OIDC
  login-failure fixes.
- **Long free-text values no longer risk insert failures.** All free-text
  columns (delivery `output`/`details`, tracking `user_agent`, etc.) are
  Postgres `TEXT` (unbounded), and the public, unauthenticated click/open
  tracking endpoints now additionally truncate the attacker-controlled
  `User-Agent` header to 255 characters before storing it. Guards against the
  Postal "Data too long for column" class of crash.
- **Deleting a domain no longer leaves routes dangling in the in-memory
  store.** `MemoryStore::delete_domain` now nulls the `domain_id` of any route
  that referenced the deleted domain, matching the Postgres
  `routes.domain_id … ON DELETE SET NULL` foreign key — so the two stores stay
  in behavioural lockstep and a referenced route survives its domain's
  deletion (Postal-audit route/endpoint-deletion class).

- **Stale delivery/webhook queue locks are now reclaimed.** A worker that
  crashed mid-delivery previously stranded a message or webhook request as
  "locked" forever, because dequeue only considered `locked_by IS NULL`. The
  dequeue predicate now also picks up rows whose lock is older than
  `camelmailer.queued_message_lock_stale_days` (default 1 day) — the config
  knob that existed but was wired to nothing. Applies to both
  `queued_messages` and `webhook_requests`.
- **Tracking rewrites no longer corrupt signed mail.** `apply_tracking` skips
  click-link rewriting and open-pixel injection for cryptographically signed
  messages (top-level `multipart/signed` S/MIME or PGP/MIME, and inline PGP
  clearsigned bodies), which a rewrite would otherwise invalidate.
- **IDN destination domains are Punycode-encoded before MX resolution.** The
  delivery worker now IDNA/ASCII-encodes the recipient domain before the
  DNS/MX lookup and connection (`camelmailer-worker` `sender.rs`), so mail to a
  Unicode domain such as `münchen.de` is correctly resolved as
  `xn--mnchen-3ya.de` instead of failing to find any MX records. ASCII domains
  are unaffected.
- **Synthesized Message-IDs use the sending domain, not the server hostname.**
  When an outgoing message built via the HTTP send API carries no `Message-ID`,
  one is now synthesized with the From-address domain as its host part
  (`camelmailer-core` `mime::build_message`) instead of leaking the
  installation's `gethostname()` into `<…@host>`. This keeps the Message-ID
  aligned with the sending domain for DKIM/DMARC and threading. An explicit
  Message-ID override is still respected.
- **Click-tracking preserves the exact original URL.** The link rewrite now
  HTML-entity-decodes `href` values (`&amp;` → `&`, numeric `&#38;`/`&#x26;`)
  before storing them (`camelmailer-worker` `tracking::rewrite_links`), so the
  `/track/c/<token>` redirect reconstructs the URL the sender intended rather
  than a literal `a=1&amp;b=2`. URL percent-encoding (`%20`) is left untouched,
  and long URLs are stored unbounded (`TEXT`), so nothing is truncated.

### Added

- **Scoped admin API keys.** Database-backed admin keys can be created with
  an organization scope or, narrower, a single-server scope
  (`POST /api/v2/admin/admin_api_keys` with `organization`/`server`
  permalinks; `make-admin-api-key [name] --org <permalink> --server
  <permalink>`). A scoped key only reaches its subtree — every other path,
  including the organizations index and all global resources, answers 404 so
  existence is never leaked. Inside its subtree a scoped key still counts as
  a machine key (it may `{"force": true}` domain verification). Unscoped
  keys and the global config key keep full access. Migration `0039` adds the
  nullable `organization_id`/`server_id` columns with `ON DELETE CASCADE`,
  so deleting a tenant revokes its keys.
- **Per-server track domains.** A mail server can carry its own click/open
  tracking domains
  (`/api/v2/admin/organizations/{org}/servers/{server}/track_domains`,
  CRUD + `POST …/{id}/verify`): when a server has a verified track domain,
  the delivery worker's link/pixel rewrites and the broadcast
  List-Unsubscribe headers use it (first verified by id) instead of the
  installation-wide `dns.track_domain`, which stays the fallback.
  Verification resolves the domain's CNAME live (it must point at the web
  hostname or the installation track domain; the `DnsResolver` trait gained
  a `cname` lookup) and machine keys may skip the check with
  `{"force": true}`, mirroring sending domains. Migration `0040` adds the
  `track_domains` table (`ON DELETE CASCADE` with the server).
- **Global server resolver.** `GET /api/v2/admin/servers/find/{permalink}`
  finds a server by permalink across all organizations and returns it joined
  with its organization — the one-call tenant-slug resolver for platform
  integrations. 404 when no server matches; 422 when the permalink exists in
  several organizations (ambiguous). Reserved for unscoped machine keys and
  instance admins.
- **Configurable message retention housekeeper.** A new
  `camelmailer.message_retention_days` setting (default `0` = keep forever)
  lets an operator opt in to automatic deletion of old stored messages. When
  set above zero, the worker's hourly housekeeping (`Worker::housekeep`) prunes
  messages older than the window together with their dependent rows
  (deliveries, opens/loads, links, link_clicks, tracking tokens and any queued
  entries), in FK-safe order and per-tenant under row-level security, via the
  new `ServerStore::prune_messages` (implemented on both `MemoryStore` and
  `PgStore`). The default keeps every message, so nothing is deleted unless
  configured.
- **Non-sending historical message import.** A new admin endpoint,
  `POST …/servers/{server}/messages/import`, writes past messages as
  completed records (with their original timestamps, delivery attempts,
  opens and clicks) WITHOUT ever queuing or delivering them, so a migration
  can carry a server's message history over without re-sending a single
  mail. The batch is capped (500 messages and 50 MB of decoded raw per
  request) as a cloud rate/size guard, and per-message failures are reported
  individually rather than failing the whole batch. This backs the
  [camelmailer-migrate](https://github.com/camelmailer/camelmailer-migrate)
  Postal history import.
- **DKIM key import on domain creation.** `POST …/servers/{server}/domains`
  now accepts an optional `dkim_private_key` (PKCS#8 or PKCS#1 PEM). When
  present it is validated and stored as the domain's signing key instead of
  generating a fresh one, so a migration can carry a domain's existing DKIM
  key over unchanged. This backs the
  [camelmailer-migrate](https://github.com/camelmailer/camelmailer-migrate)
  Postal migration tool.
- **Inbound SPF evaluation (record-only, non-blocking).** Received mail is now
  SPF-checked: the SMTP server evaluates the envelope-From (MAIL FROM) domain's
  SPF policy against the connecting client IP and prepends the verdict as a
  `Received-SPF:` header on the stored message
  (pass/fail/softfail/neutral/none/temperror/permerror). It is purely
  informational — the receive path never rejects on the result. The bounded
  evaluator (`camelmailer-core` `spf`) supports `all`, `ip4`, `ip6`, `a`, `mx`,
  `include` and `redirect=` with the RFC 7208 ten-lookup cap (no macro engine),
  behind the reusable `SpfResolver` DNS abstraction; production uses a
  hickory-backed resolver (`camelmailer-smtp` `HickorySpfResolver`) wired in by
  `SmtpServer::run`, and tests drive it with an in-memory stub.

## [0.6.0] - 2026-07-18

### Added

- **Dashboard overhaul.** A wave of dashboard capabilities, all documented
  under `docs/`:
  - **DMARC compliance dashboard.** Aggregate-report ingestion feeds a per
    domain view with a compliance rate plus SPF and DKIM alignment rates,
    sending sources grouped and classified as compliant, forwarded,
    non-compliant or threat, a daily volume series, and a one-click action
    to create the inbound route that ingests reports at
    `internal://dmarc-reports`.
  - **Block-based template and layout editors.** Templates author their body
    from stackable blocks (heading, subheading, text, button, image, list,
    divider, spacer, footer) with Editor, HTML and Plain-Text modes and a
    live layout-wrapped preview. Layouts are reusable shells with a color
    scheme (primary, background, text, font) and an uploaded logo stored in
    Postgres and served from `GET /assets/layouts/{uuid}/logo`; templates
    wrap their body through `{{{ content }}}`.
  - **Tabbed stream and campaign views.** Streams show Dashboard, Messages,
    and (for broadcast) Subscribers with CSV import and Settings. Campaigns
    show Dashboard, Recipients and Messages, and the campaign compose form
    uses the block editor.
  - **`campaign_id` message filter.** `GET /api/v2/server/messages` accepts
    `?campaign_id=<id>`, and every message payload now carries `campaign_id`.
  - **Layout logo endpoints.** `POST /api/v2/server/layouts/{permalink}/logo`
    stores a logo image (up to 1 MB) and returns its served URL; the public
    `GET /assets/layouts/{uuid}/logo` serves it.
  - **Import and export across resource lists.** CSV, JSON and Excel-CSV
    export with a column picker, and CSV import with a downloadable template,
    on Domains, Routes, Webhooks, Suppressions and more (Credentials and
    Recipients export only; credential secrets are never exported).
  - **Cloud pricing preview.** A public-beta cap of 5,000 emails per month,
    a planned Base package (€5 / 5,000 emails per month, cloud, with in-app
    open and click tracking), and an auto-upgrade versus buy-packages choice.
    Pricing launches after the beta.

## [0.5.0] - 2026-07-16

### Added

- **Broadcast (marketing) message streams.** A stream typed `broadcast`
  now enforces the four things marketing mail needs, while `transactional`
  and `inbound` streams keep their existing behavior:
  - **One-click unsubscribe** (RFC 8058): every broadcast message carries a
    `List-Unsubscribe` header (a signed `https://…/track/u/{token}` URL plus
    a `mailto:`) and `List-Unsubscribe-Post: List-Unsubscribe=One-Click`.
    The public endpoint records the opt-out as a suppression scoped to that
    stream only, so a marketing opt-out never blocks transactional mail.
  - **Stream-scoped suppressions**: `suppressions.stream_id` distinguishes
    server-wide suppressions (hard bounces, manual entries) from per-stream
    opt-outs; the send gate blocks an address when a suppression matches
    `stream_id IS NULL` or the message's stream.
  - **CAN-SPAM compliance footer** built from a per-server
    `broadcast_physical_address`, appended to the HTML and text bodies with
    a visible unsubscribe link.
  - **Opt-in subscribers**: a `subscriptions` table keyed by
    `(server_id, stream_id, address)` with a `subscribed | unsubscribed`
    status; broadcast sends to a non-subscribed address are rejected with
    `422`. Manage subscribers (add, import, remove) from the stream view.
  - **Per-stream IP pool** (`message_streams.ip_pool_id`) so broadcast mail
    sends from its own pool and keeps its reputation isolated. The worker
    resolves the stream pool first, then the server pool.
- **Campaigns.** A first-class entity to plan, schedule and send a
  broadcast to a stream's subscribers: draft, schedule for later (an
  in-process scheduler claims due campaigns per tenant), async expansion
  into one message per subscriber tagged with the `campaign_id`,
  per-campaign analytics, and cancel.
- **Automatic complaint ingestion (FBL/ARF)**: abuse reports are parsed
  into `complaint` suppressions and flip the matching subscriber to
  `unsubscribed`.
- **Documentation**: a full set of feature guides under `docs/`
  (sending, message streams, broadcast, campaigns, suppressions, templates,
  sending domains, inbound routing, webhooks, tracking and deliverability),
  plus a documentation index.

### Changed

- **Stream detail** now surfaces the IP pool in the header and edits it in
  the stream dialog, keeps the suppressions link in the header, and moves
  campaigns into their own area.
- **Green "Active" status pills** across the resource tables and detail
  headers, with a shared `statusTone` mapping.
- **Sidebar organization switcher** moved into the sidebar and reworked as
  a lightbox that holds the organizations table (name, role, server count,
  search); the account menu was restructured (My Account, billing portal,
  admin, docs, changelog).
- **Recipients** are now a standalone sidebar view alongside Messaging.

## [0.4.1] - 2026-07-12

### Fixed

- **Auth gate on the app root**: visiting the dashboard root while signed
  in no longer bounces to the login screen. `/` and `/login` now redirect
  an existing session straight to `/dashboard` (auth is client-side, so a
  server redirect couldn't see it).
- **Outbound direct-to-MX delivery no longer soft-fails on
  `invalid peer certificate: UnknownIssuer`.** Direct-MX delivery now uses
  opportunistic TLS *without* certificate verification (like an MTA's
  `smtp_tls_security_level = may`) and falls back to a fresh plaintext
  connection if the STARTTLS handshake fails, instead of forcing verification
  against webpki roots — which failed against virtually every real MX
  (Microsoft/Outlook and many others), stalling mail forever in retry.
  `smtp.openssl_verify_mode` now governs certificate verification for
  **configured relays only** (a smarthost with a known identity): `peer`
  verifies, `none` accepts any; `smtps://` relays keep implicit TLS with
  verification by default.
- **Credentials page crash**: opening a server's API-keys & SMTP view
  (`/orgs/<org>/servers/<server>/credentials`) could throw
  `TypeError: Cannot read properties of undefined (reading 'length')` and
  blank the page when a listed credential arrived without its secret `key`
  or a dependent query had not loaded yet. The credential helpers
  (`maskKey`, `deriveSmtpHost`) and the key/SMTP render sites are now
  defensive: a missing/empty/`null`/`undefined` key masks to `""` instead
  of throwing, `deriveSmtpHost` tolerates unloaded domains and a nullish
  fallback host, and the page renders regardless. Added vitest unit tests
  covering the empty/missing-field edge cases for `maskKey`,
  `deriveSmtpHost` and `relativeTime`.

## [0.4.0] - 2026-07-12

### Added

- **Redesigned dashboard** on the shadcn dashboard-01 layout: collapsible
  icon sidebar with an organization switcher and per-server navigation, a
  ⌘K command palette, breadcrumb header, dark mode, and empty states with
  one-click actions across every resource list. New accounts land in a
  ready-made workspace and are guided by an onboarding checklist.
- **Activity, messages & analytics**: a lifecycle event stream with
  omni-search and time/status/tag/stream filters; a message detail with a
  Sent→Delivered→Opened→Clicked timeline and Preview / Plain text / HTML /
  Raw / Insights tabs (deep-linkable); dashboard KPI cards and a stacked
  delivery chart with bounce/complaint risk lines; an API request log view.
- **Deliverability & trust**: a domain detail with grouped DNS records
  (verification / SPF / DKIM), per-record status and a health check; a
  DMARC compliance view; a recipient detail with a per-address event
  timeline and SMTP delivery proof; suppression reactivation and CSV export.
- **Tools**: a template gallery with a split code/live-preview editor and a
  one-click starter library, a webhook editor with event selection, custom
  headers, a live example payload and test-send, an API-keys view with
  "last used" plus a copy-first SMTP settings panel, and a per-language
  Setup tab with runnable snippets.
- **Polish**: a deliverability insights coach on each message, a route-aware
  `</>` API code panel (curl + SDK snippets), a statistics view with
  sentence KPIs and a clickable bounce breakdown, and a usage & billing
  page (Stripe portal on the cloud).
- **Bootstrap workspace** (`auth.bootstrap_workspace`, default off; meant
  for the cloud): brand-new accounts — self-registration and the very
  first OIDC/SAML/social-SSO auto-provisioning — automatically get an
  organization "\<FirstName>'s Team" (user as owner; permalink slugged,
  collisions suffixed `-2`, `-3`, …), a server `production` and, for
  registration only, an API credential `default`. `POST
  /api/v2/auth/register` then returns `workspace: { organization, server,
  api_key }` — the key appears exactly once, there; SSO provisioning
  creates no credential (no response channel to show a key once).
  Bootstrap failures are logged and never fail the account creation.
- **Org-wide 2FA enforcement** (Postmark pattern):
  `organizations.require_two_factor` (migration 0024), readable via `GET`
  and settable via the new `PATCH /api/v2/admin/organizations/{org}`
  (owner-only). While on, session users without an active second factor
  (activated TOTP or ≥ 1 passkey) get a stable `403 TwoFactorEnforced` on
  every resource of the organization — enforced centrally in the RBAC
  layer, global admins included (no backdoor); admin API keys are
  unaffected and non-members keep their indistinguishable 404. New
  `AuthStore::user_has_two_factor` on both stores backs the check. The
  web app gains an owner-only "Require two-factor authentication" toggle
  in Organization → Settings and a full-page "Enable 2FA to access this
  organization" card (linking to Account → Security) whenever the API
  answers `TwoFactorEnforced`.
- **Public share links for message details** —
  `POST /api/v2/server/messages/{id}/share` (`expires_in_hours`, default
  48, max 168) returns a one-time URL `<frontend_url>/share/m/<token>`;
  the token is random and stored **only as a SHA-256 hash** (table
  `message_shares`, a cross-tenant lookup like tracking tokens). The
  unauthenticated `GET /api/v2/share/messages/{token}` serves the full
  support context — message, deliveries, opens, clicks and the decoded
  HTML/text bodies — while the link is valid; unknown tokens answer
  `404 NotFound`, expired ones the stable `404 ShareLinkExpired`. The
  dashboard grows a "Share" action in the message detail (expiry picker,
  generated URL with copy) and a public read-only page at
  `/share/m/<token>` (meta, delivery timeline, HTML/text tabs).

- **Deliverability insights per message** —
  `GET /api/v2/server/messages/{id}/insights` evaluates a rule catalog
  from stored data plus one live DNS lookup: plain-text part present,
  subject present and ≤ 78 characters, no no-reply From, links and
  images on the From domain (URL shorteners called out), body under
  100 KB, From domain verified, DMARC record published (a DNS failure
  skips the check instead of failing the request), and
  DKIM active (domain or installation key). The dashboard shows an
  "Insights" tab in the message detail with DOING GREAT / IMPROVE
  sections, a warning-count badge and the generation timestamp.

- **Webhook test sends** —
  `POST /api/v2/admin/organizations/{org}/servers/{server}/webhooks/{id}/test`
  with `{ "event": "MessageSent" }` synchronously delivers a realistic
  sample payload (marked `"test": true`) to the webhook URL, including
  the custom headers and the RSA signature exactly as the worker sends
  them (10 s timeout), and reports
  `{ delivered, status_code, duration_ms, error? }`. The dashboard adds
  a "Send test" action per webhook with event picker, result pill and
  the sample payload (JSON, copyable).
- **Observability for the messaging API** — four pieces:
  **Credential usage**: credentials now report `last_used_at` in the
  management API (`GET …/credentials`), stamped on every successful
  API-key authentication and SMTP AUTH; null until first use.
  **Tags as a first-class dimension**: `GET /api/v2/server/tags` lists
  the tags used in the last 30 days with message counts (most used
  first, tenant-scoped), and `GET /api/v2/server/stats?tag=` scopes
  every counter (including opens/clicks) to one tag
  (`GET /api/v2/server/messages?tag=` already filtered).
  **Bounce classification**: terminally failed deliveries and processed
  inbound bounces (DSNs) are classified `hard` (5xx / enhanced status
  `5.x.x` — permanent), `soft` (4xx / `4.x.x` — retries exhausted) or
  `undetermined` (connection errors, unparsable output; DSNs are read
  from their `Status:`/`Diagnostic-Code:` fields only). The category is
  persisted on the message (`bounce_category`, migration 0027), exposed
  on messages/bounces and broken down in stats as
  `bounces: { hard, soft, undetermined }` — unclassified bounces count
  as undetermined.
  **API request log**: every authenticated request to
  `/api/v2/server/*` is logged asynchronously (fire-and-forget — it can
  neither slow down nor fail the request) with method, path (no query
  string), status code, duration and a truncated user agent — never
  bodies or API keys (new `api_requests` table, migration 0028).
  `GET /api/v2/server/logs` lists the entries newest first, paginated,
  filterable by status class (`2xx`…`5xx`), method and time window;
  worker housekeeping deletes entries older than 30 days (hourly).

## [0.3.0] - 2026-07-11

### Added

- **DMARC monitoring** (see `docs/dmarc.md`) — three pieces:
  a live **domain health check**
  (`GET /api/v2/admin/organizations/{org}/servers/{server}/domains/{name}/health`)
  that resolves SPF, DKIM (`<selector>._domainkey.<domain>`) and DMARC
  (`_dmarc.<domain>`) via DNS, grades each check ok/warning/missing with
  the found records, the expected value and concrete problems, and
  recommends the next policy step (no DMARC → `p=none` with `rua=`;
  `p=none` with high compliance on recent reports → `p=quarantine`;
  `p=quarantine` with high compliance → `p=reject`).
  **Aggregate-report ingestion (RUA)**: inbound routes may target
  `internal://dmarc-reports` (the only accepted non-HTTP endpoint); the
  worker then parses arriving mail as RFC 7489 aggregate reports
  (`.xml`, `.xml.gz`, `.zip` attachments or XML directly in the body)
  into the new RLS-protected `dmarc_reports` / `dmarc_report_records`
  tables (tenant = server, FORCE row-level security like `messages`);
  unparseable reports are held like any undeliverable inbound message —
  they never crash the worker.
  **Compliance API + dashboard**: `GET /api/v2/server/dmarc/summary`
  (pass rate, top-20 sources with alignment percentages, dispositions),
  `GET /api/v2/server/dmarc/reports` (paginated) and
  `GET /api/v2/server/dmarc/reports/{id}` (rows included), plus a
  "DMARC" tab per server in the dashboard with the health traffic
  lights, the compliance summary, the sources table and the RUA setup
  hint. Ingested report messages get the new `Processed` status.

- **Stripe billing for the hosted cloud** — a new `billing` config group
  (`enabled`, `stripe_secret_key`, `portal_return_url`; the secret is
  never logged). When enabled, organization admins/owners get
  `GET /api/v2/admin/organizations/{org}/billing` (billing status) and
  `POST /api/v2/admin/organizations/{org}/billing/portal`, which lazily
  creates the Stripe customer (idempotent — an existing customer is
  reused; the id is stored in `organizations.billing_customer_id` only
  after Stripe reported success) and returns a billing-portal URL the
  dashboard redirects to ("Billing Portal" in the organization
  settings). Stripe failures surface as the stable `BillingUnavailable`
  error code; disabled billing answers `403 BillingDisabled`.
  **Self-hosted installations are unaffected**: billing defaults to
  disabled, the status endpoint reports `enabled: false` and the
  dashboard shows no billing UI at all.
- **Webhook trigger granularity + custom headers** — webhooks carry an
  `events` list (any of `MessageSent`, `MessageDelayed`,
  `MessageDeliveryFailed`, `MessageHeld`; empty = all events, so existing
  webhooks keep firing unchanged) and a `headers` map of extra HTTP
  headers (e.g. `Authorization`) set on every delivery request alongside
  the signature headers. The worker filters events at enqueue time;
  create/update via the management API validates event names (unknown
  name → `ValidationError` listing the valid ones) and header syntax
  (values are never logged or echoed). New `PATCH …/webhooks/{id}`;
  the dashboard's webhook form gained event checkboxes and a header
  key/value list.
- **Per-address sender signatures** — `sender_addresses`: a server may
  send From an exact address once its owner confirms it, without a
  verified sending domain. `POST/GET/DELETE
  /api/v2/admin/organizations/{org}/servers/{server}/sender_addresses`
  creates the address with a hashed verification token and (with
  `app_mail` enabled) emails a confirmation link
  (`{frontend_url}/sender-addresses/confirm?token=…`) to exactly that
  address — otherwise the token is returned to the operator once.
  Public `POST /api/v2/auth/sender-addresses/confirm` redeems the
  single-use token. From-authorization on both the HTTP and SMTP send
  paths now accepts a verified sending domain OR a confirmed sender
  address (exact, case-insensitive match). Dashboard: a "Senders" tab
  per server plus a public confirm page.
- **Template push between servers** — `POST
  /api/v2/admin/organizations/{org}/servers/{server}/templates/{permalink}/copy_to`
  with `{ "target_server": "<permalink>" }` copies a template to another
  server of the same organization (member role or above; a target
  outside the organization is an indistinguishable 404). An existing
  permalink on the target is a 422 `ValidationError` unless
  `{ "overwrite": true }` is passed. Dashboard: a "Copy to server…"
  action in the Templates view.
- **Per-domain DKIM keys** — every domain created through the API gets
  its own RSA-2048 signing key; the worker signs with the domain key
  when present and falls back to the installation key
  (`camelmailer.signing_key_path`) otherwise — the fallback stays valid
  forever, so existing domains keep working. The domain endpoints return
  a ready-to-publish `dkim_record`
  (`<dns.dkim_identifier>._domainkey.<domain>`); the private key is
  never exposed.
- **DNS-based domain verification** — domains carry a stable
  `verification_token`; `GET …/domains/{name}` returns
  `verification_record` (`_camelmailer-challenge.<domain>` TXT with
  `camelmailer-verification=<token>`) and an `spf_record`
  recommendation. `POST …/domains/{name}/verify` now checks the TXT
  record live (hickory-resolver) and answers 422 `ValidationError`
  naming the missing record on failure; operators with the
  `X-Admin-API-Key` machine key may skip the check with
  `{"force": true}` (user sessions get 403). The dashboard shows the
  three records with copy buttons and surfaces the API's error message
  on Verify.
- **Social sign-in with multiple providers (Google / Microsoft /
  GitHub)** — a new `auth.sso_providers` list configures any number of
  "Continue with …" providers side by side, each served under
  `GET /api/v2/auth/sso/{id}/start` and `…/{id}/callback` (register the
  redirect URI `https://<host>/api/v2/auth/sso/{id}/callback` with the
  provider). `type: oidc` runs the authorization-code flow with PKCE
  and full ID-token validation like the enterprise `oidc` group (which
  keeps working unchanged alongside); Microsoft's multi-tenant `common`
  issuer is supported by validating the per-tenant `iss` claim against
  the `https://login.microsoftonline.com/<tenant-guid>/v2.0` pattern
  while signature, `aud`, `exp` and `nonce` stay strict. `type: github`
  runs GitHub's OAuth2 flow and requires a verified email address
  (`422 SSOEmailUnavailable` otherwise). Per provider:
  `allowed_email_domains` and `auto_provision` (default true). Accounts
  link per provider (new `sso_identities` table), so one account can
  hold Google, Microsoft and GitHub links at once. The new public
  `GET /api/v2/auth/features` endpoint lists the configured providers
  (`{id, name, type}` — never secrets) and drives the new
  "Continue with {name}" / "Sign up with {name}" buttons on the login
  and registration pages.
- **Passkeys (WebAuthn)** — users can register passkeys (Touch ID,
  Windows Hello, security keys) on Account → Security and sign in with
  them (`/api/v2/auth/webauthn/*`, built on `webauthn-rs`). Opt-in via
  the `auth.webauthn` group (`enabled`, `rp_id`, `rp_origin`,
  `rp_name`); while disabled the endpoints answer `403 WebAuthnDisabled`.
  Login start/finish is enumeration-safe (generic response with
  deterministic fake credential ids for unknown addresses), ceremony
  state is server-side, short-lived and single-use, signature counters
  are verified and persisted (clone detection), and passkey logins,
  registrations and deletions land on the audit log.
- **`GET /api/v2/auth/features`** — public discovery of the optional
  sign-in features (`webauthn`, `registration`, `oidc {enabled, name}`);
  the login page uses it to decide which buttons/links to render.
- **SAML 2.0 single sign-on** — Camelmailer can act as a SAML service
  provider (`saml` config group: `enabled`, `name`, `idp_sso_url`,
  `idp_certificate`, `sp_entity_id`, `auto_provision`,
  `allowed_email_domains`). HTTP-Redirect binding for the AuthnRequest,
  HTTP-POST binding at `/api/v2/auth/saml/acs`, SP metadata at
  `/api/v2/auth/saml/metadata`. Responses are strictly validated:
  rsa-sha256 XML signature against the configured IdP certificate
  (unsigned assertions are rejected, `ds:KeyInfo` is ignored),
  audience, destination, `InResponseTo` against stored single-use
  request state, `NotBefore`/`NotOnOrAfter`, and an assertion-id replay
  cache. Accounts resolve by email with optional auto-provisioning;
  the login page shows a "Sign in with <name>" button when enabled.
- **SCIM 2.0 provisioning** (RFC 7643/7644, Users core) under
  `/scim/v2` (`scim` config group: `enabled`, `bearer_token`).
  Discovery (`ServiceProviderConfig`, `ResourceTypes`, `Schemas`),
  Users CRUD with `startIndex`/`count` pagination and the
  `userName eq "…"` filter, PATCH/PUT of `active`, `userName` and
  `name`; `DELETE` deactivates instead of hard-deleting. Deactivated
  accounts (`active: false`, new `user_auth.disabled` flag) are blocked
  from password, OIDC and SAML login and password resets, and their
  sessions are revoked — login answers the new stable error code
  `AccountDisabled`.

## [0.2.0] - 2026-07-11

### Added

- **Multi-port SMTP intake** — the SMTP server can listen on several
  ports at once via `smtp_server.listeners` (each `{ port, mode }`),
  alongside `default_port`. Mode `smtp` is plaintext + optional STARTTLS
  (587-style submission); mode `smtps` is implicit TLS from the first
  byte (port 465, requires `tls_enabled`). Sessions on `smtps` start in
  the TLS state: AUTH available immediately, messages marked as received
  over TLS. Defaults to no extra listeners (unchanged behaviour).
- **Relay URLs with port, TLS mode and credentials** —
  `camelmailer.smtp_relays` now understands `smtp://host:25`
  (opportunistic STARTTLS), `smtp://host:587` (STARTTLS **enforced** —
  soft failure instead of a plaintext fallback), `smtps://host:465`
  (implicit TLS) and `smtp://user:pass@host:587` (AUTH PLAIN after the
  TLS handshake, userinfo percent-decoded) — the smarthost path when the
  provider blocks outbound port 25.

## [0.1.0] - 2026-07-11

The first Camelmailer release — a transactional email platform in one
Rust binary and one PostgreSQL database. Camelmailer began as a
ground-up Rust rewrite of [Postal](https://github.com/postalserver/postal)
(MIT) and is an independent project.

### Added

- **SMTP server** — full protocol state machine (PROXY protocol,
  HELO/EHLO, STARTTLS via rustls, AUTH PLAIN/LOGIN/CRAM-MD5, all routing
  branches, dot-unstuffing, size limits, loop detection, From/Sender
  domain authentication).
- **Delivery worker** — `SKIP LOCKED` queue, MX/relay delivery with
  opportunistic outbound STARTTLS, IP-pool source addresses, exponential
  backoff, suppression holds, DKIM signing (RFC 6376), open/click
  tracking rewrite, rspamd/ClamAV inspection (opt-in), HTTP route
  delivery, webhook queue with retries and RSA signing.
- **HTTP APIs** (74 endpoints, one OpenAPI 3.0 spec, stable
  `{ status, time, data | error }` envelope):
  - Messaging (`/api/v2/server`, `X-Server-API-Key`): send raw/templated,
    single/batch; messages, deliveries, opens, clicks, raw source; stats,
    bounces, streams, inbound with bypass/retry; templates with a safe
    Mustache-subset renderer and dry-run preview.
  - Management (`/api/v2/admin`, `X-Admin-API-Key` or Bearer):
    organizations, servers, domains, credentials, routes, webhooks,
    suppressions, users, IP pools, admin API keys, auth audit log.
  - Accounts (`/api/v2/auth`): login with lockout and TOTP 2FA,
    self-registration (`auth.allow_registration`), password resets,
    invitations, OIDC single sign-on (code flow + PKCE); RBAC
    (viewer/member/admin/owner per organization, plus global admins).
- **Platform mail (dogfooding)** — password-reset, invitation and
  welcome mails are sent through the installation's own pipeline via a
  configurable tenant credential (`app_mail` config group).
- **Tenant isolation in the database** — one PostgreSQL database;
  row-level security with `FORCE ROW LEVEL SECURITY` on message data,
  enforced per-transaction via `set_config('camelmailer.server_id', …)`.
- **Web dashboard** — Next.js app (shadcn/ui): login/2FA/SSO,
  registration, organizations and roles, servers with all resources,
  sending and message browsing.
- **Template library** — 20 ready-to-clone transactional templates with
  a one-command import script.
- **Install paths** — from source (Docker Compose), prebuilt multi-arch
  images on GHCR with a single-file compose, and `.deb` packages
  (amd64/arm64) with systemd units.
- **Postal compatibility** — existing `postal.yml` config files load
  unchanged (`postal:` group alias, `POSTAL_CONFIG_FILE_PATH`).

[Unreleased]: https://github.com/camelmailer/camelmailer/compare/v0.16.0...HEAD
[0.16.0]: https://github.com/camelmailer/camelmailer/compare/v0.15.1...v0.16.0
[0.15.1]: https://github.com/camelmailer/camelmailer/compare/v0.15.0...v0.15.1
[0.15.0]: https://github.com/camelmailer/camelmailer/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/camelmailer/camelmailer/compare/v0.13.1...v0.14.0
[0.13.1]: https://github.com/camelmailer/camelmailer/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/camelmailer/camelmailer/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/camelmailer/camelmailer/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/camelmailer/camelmailer/compare/v0.10.4...v0.11.0
[0.10.4]: https://github.com/camelmailer/camelmailer/compare/v0.10.3...v0.10.4
[0.10.3]: https://github.com/camelmailer/camelmailer/compare/v0.10.2...v0.10.3
[0.10.2]: https://github.com/camelmailer/camelmailer/compare/v0.10.1...v0.10.2
[0.10.1]: https://github.com/camelmailer/camelmailer/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/camelmailer/camelmailer/compare/v0.9.1...v0.10.0
[0.9.1]: https://github.com/camelmailer/camelmailer/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/camelmailer/camelmailer/compare/v0.8.4...v0.9.0
[0.8.0]: https://github.com/camelmailer/camelmailer/compare/v0.7.8...v0.8.0
[0.7.8]: https://github.com/camelmailer/camelmailer/compare/v0.7.7...v0.7.8
[0.7.7]: https://github.com/camelmailer/camelmailer/compare/v0.7.6...v0.7.7
[0.7.6]: https://github.com/camelmailer/camelmailer/compare/v0.7.5...v0.7.6
[0.7.5]: https://github.com/camelmailer/camelmailer/compare/v0.7.4...v0.7.5
[0.7.4]: https://github.com/camelmailer/camelmailer/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/camelmailer/camelmailer/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/camelmailer/camelmailer/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/camelmailer/camelmailer/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/camelmailer/camelmailer/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/camelmailer/camelmailer/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/camelmailer/camelmailer/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/camelmailer/camelmailer/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/camelmailer/camelmailer/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/camelmailer/camelmailer/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/camelmailer/camelmailer/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/camelmailer/camelmailer/releases/tag/v0.1.0
