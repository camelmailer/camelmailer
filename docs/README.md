# Camelmailer documentation

Camelmailer is a self-hosted or EU-cloud transactional email platform: a
Rust backend (HTTP API, SMTP server, delivery worker) with a Next.js
dashboard. These pages document how the product behaves so you can
integrate against it and run it in production.

New here? Start with the [Quickstart](quickstart.md) to boot the stack and
send your first message in about five minutes, then read
[Sending email](sending.md).

## Getting started

| Page | What it covers |
|---|---|
| [Quickstart](quickstart.md) | Boot the full stack with Docker Compose and send a message over the HTTP API |
| [Installing on Debian / Ubuntu](install-deb.md) | Native `.deb` packages, systemd units, and the config file |
| [Configuration](configuration.md) | The single YAML file: DKIM signing key, DNS, TLS, SMTP relays, and the production checklist |

## Sending mail

| Page | What it covers |
|---|---|
| [Sending email](sending.md) | The send API and SMTP submission: payload fields, attachments, custom headers, and the response envelope |
| [Message streams](streams.md) | The three stream types (transactional, broadcast, inbound), permalinks, per-stream IP pool, and archiving |
| [Templates](templates.md) | The supported Mustache subset, variables, HTML and text pairing, and the bundled template library |
| [Tracking](tracking.md) | Open pixels and click rewriting, the tracking domain, and privacy considerations |

## Marketing and broadcast

| Page | What it covers |
|---|---|
| [Broadcast streams](broadcast.md) | One-click unsubscribe, the CAN-SPAM footer, opt-in subscribers, and reputation isolation |
| [Campaigns](campaigns.md) | The campaign entity, scheduling, async expansion into per-recipient messages, analytics, and cancel |
| [Suppressions and complaints](suppressions.md) | Bounce, unsubscribe, and complaint suppressions; server-wide versus stream-scoped scope; feedback loops (FBL/ARF) |

## Deliverability and authentication

| Page | What it covers |
|---|---|
| [Sending domains](domains.md) | Adding a domain, DKIM (per-domain key with installation fallback), SPF, and DNS verification |
| [DMARC monitoring](dmarc.md) | Domain health checks and DMARC aggregate report ingestion |
| [Deliverability and IP pools](deliverability.md) | IP pools, the stream then server then default resolution order, IP metrics, and the adaptive warm-up |
| [Provider feedback](provider-feedback.md) | Google Postmaster Tools, Microsoft SNDS, feedback loops (JMRP, CFL) and seed inbox placement: setup, signals, privacy |

## Receiving and integrating

| Page | What it covers |
|---|---|
| [Inbound mail and routing](inbound.md) | Inbound streams, routes, and the HTTP endpoint and internal target kinds |
| [Webhooks](webhooks.md) | Event types, the payload envelope, RSA signature verification, and retry semantics |
| [Accounts, RBAC and SSO](authentication.md) | User accounts, two-factor authentication, organization roles, invitations, OIDC and SAML, and SCIM |

## Running the installation

| Page | What it covers |
|---|---|
| [High availability](high-availability.md) | Several nodes behind a load balancer: PROXY protocol, worker leases, heartbeats and graceful shutdown, which processes may run more than once, the DNS model, migrations that lock a table, failure modes and rollback |
| [Infrastructure dashboard](infrastructure-dashboard.md) | Topology, DNS checks with the exact records to set, the add server / add IP wizard, IP metrics and warm-up, provider feedback |
| [Administration and abuse monitoring](administration.md) | The instance overview, per-organization traffic, the flags worth watching, suspending a server, and deleting a tenant |

## Account and cloud

| Page | What it covers |
|---|---|
| [Data retention](retention.md) | How long each kind of data is kept, organization overrides, and the cleanup job |
| [Usage and billing](pricing.md) | The monthly usage figure, organization limits, and where billing lives |
| [Import and export](import-export.md) | CSV and JSON export, and CSV import, across the dashboard resource lists |

## Reference

The full HTTP API is described by the OpenAPI 3.0 spec at
[`web/app/public/openapi.yaml`](../web/app/public/openapi.yaml). Every
response follows the `{ status, time, data | error }` envelope, and list
endpoints paginate with `page` and `per_page`.

## A note on local development

The Docker Compose stack runs the web server, the SMTP server, and the
delivery worker together, so mail flows end to end. If you run only the
web server (for API development), messages are accepted and queued but stay
undelivered until a worker runs, and delivery-time behavior such as DKIM
signing, open and click tracking, and inbound feedback-loop ingestion does
not occur. Each page calls out where this applies.

## Getting help

Deployment questions, DNS puzzles and what we are building next happen on
**[Discord](https://discord.gg/7UQpwx2jQg)**. Anything that should stay
searchable, a bug or a feature request, belongs in
[issues](https://github.com/camelmailer/camelmailer/issues).
