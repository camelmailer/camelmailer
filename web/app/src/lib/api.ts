// Typed client for the Camelmailer HTTP APIs.
//
// Every response uses the `{ status, time, data | error }` envelope; this
// client unwraps `data` and throws `ApiError` (carrying the backend error
// `code`, e.g. InvalidCredentials / TOTPRequired / Forbidden) otherwise.
//
// Auth: user sessions send `Authorization: Bearer <token>`. The messaging
// endpoints of a mail server take either an `X-Server-API-Key` or the user
// session plus `X-CamelMailer-Server: {org}/{server}` (see `ServerAuth`).

import type { BulkMessagesRequest, BulkMessagesResponse } from "@/lib/message-bulk"

const BASE_URL: string = process.env.NEXT_PUBLIC_API_URL ?? ""

const TOKEN_KEY = "camelmailer.session_token"

// The token lives in localStorage, which makes it an external store: React
// reads it through useSyncExternalStore (see AuthProvider), so every writer
// has to announce itself. `storage` events cover the other tabs; the
// listener set covers this one, because a tab gets no event for its own
// write.
const tokenListeners = new Set<() => void>()

export function subscribeToken(listener: () => void): () => void {
  tokenListeners.add(listener)
  window.addEventListener("storage", listener)
  return () => {
    tokenListeners.delete(listener)
    window.removeEventListener("storage", listener)
  }
}

export function getToken(): string | null {
  if (typeof window === "undefined") return null
  return localStorage.getItem(TOKEN_KEY)
}
export function setToken(token: string | null) {
  if (typeof window === "undefined") return
  if (token === null) localStorage.removeItem(TOKEN_KEY)
  else localStorage.setItem(TOKEN_KEY, token)
  for (const listener of tokenListeners) listener()
}

export class ApiError extends Error {
  code: string
  status: number
  constructor(code: string, message: string, status: number) {
    super(message)
    this.code = code
    this.status = status
  }
}

type Envelope<T> = {
  status: "success" | "error"
  time: number
  data?: T
  error?: { code: string; message: string }
}

async function request<T>(
  method: string,
  path: string,
  body?: unknown,
  headers: Record<string, string> = {},
): Promise<T> {
  const token = getToken()
  const response = await fetch(`${BASE_URL}${path}`, {
    method,
    headers: {
      ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      ...(token && !headers["X-Server-API-Key"]
        ? { Authorization: `Bearer ${token}` }
        : {}),
      ...headers,
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
  })
  let envelope: Envelope<T>
  try {
    envelope = (await response.json()) as Envelope<T>
  } catch {
    throw new ApiError("NetworkError", `HTTP ${response.status}`, response.status)
  }
  if (envelope.status === "error" || !response.ok) {
    const error = envelope.error ?? { code: "UnknownError", message: "Unknown error" }
    throw new ApiError(error.code, error.message, response.status)
  }
  return envelope.data as T
}

export const api = {
  get: <T>(path: string, headers?: Record<string, string>) =>
    request<T>("GET", path, undefined, headers),
  post: <T>(path: string, body?: unknown, headers?: Record<string, string>) =>
    request<T>("POST", path, body, headers),
  patch: <T>(path: string, body?: unknown, headers?: Record<string, string>) =>
    request<T>("PATCH", path, body, headers),
  delete: <T>(path: string, headers?: Record<string, string>) =>
    request<T>("DELETE", path, undefined, headers),
}

// ------------------------------------------------------------------ types

export type User = {
  id: number
  uuid: string
  email_address: string
  first_name: string
  last_name: string
  admin: boolean
  totp_enabled?: boolean
}

export type Organization = {
  id: number
  uuid: string
  name: string
  permalink: string
  /** Org-wide 2FA enforcement: members without TOTP or a passkey get
   *  403 TwoFactorEnforced on every org resource. Owner-only setting. */
  require_two_factor: boolean
}

export type Role = "viewer" | "member" | "admin" | "owner"

// Billing. `enabled: false` unless the build carries a billing provider
// (never on the open-source build); the UI then shows usage only.
export type BillingStatus = {
  enabled: boolean
  provider: string | null
  has_customer: boolean
}

// A provider-supplied UI: a custom element loaded from `script_url` and
// initialised with `token`, or a plain `url` to open.
export type EmbedSession = {
  script_url: string | null
  element: string | null
  token: string | null
  attributes: Record<string, string>
  /** Further elements from the same script, given the same token. */
  companions?: { element: string; attributes?: Record<string, string> }[]
  url: string | null
  expires_at: string | null
}

export type BillingPlan = {
  code: string
  name: string
  description: string | null
  monthly_send_limit: number | null
  price: { amount_minor: number; currency: string; interval: string | null } | null
  features: string[]
}

// Effective data retention of an organization, in days (null = forever).
export type OrganizationRetention = {
  message_content_days: number | null
  message_metadata_days: number | null
  webhook_log_days: number | null
  dmarc_report_days: number | null
  auth_event_days: number | null
  api_request_days: number | null
}

// GET /organizations/{org}/usage: the server-side monthly counter.
export type OrganizationUsage = {
  organization: string
  month: string
  period_start: string
  period_end: string
  sent: number
  limit: number | null
  remaining: number | null
  suspended: boolean
  suspension_reason: string | null
}

export type Membership = {
  role: Role
  created_at: string
  user: User
}

export type MeResponse = {
  user: User
  memberships: { role: Role; organization: Organization }[]
}

// Tenant SSO: an email domain the organization claims for login routing,
// with the DNS TXT challenge that proves ownership.
export type OrgSsoDomain = {
  id: number
  domain: string
  verified: boolean
  created_at: string
  dns_record: DnsRecord
}

export type OrgSsoKind = "oidc" | "saml" | "google" | "microsoft" | "github"

// One per-organization SSO connection. `config` holds the protocol
// fields; secrets come back masked and an unchanged mask keeps the
// stored secret on update.
export type OrgSsoConnection = {
  id: number
  kind: OrgSsoKind
  name: string
  enabled: boolean
  config: Record<string, string>
  default_role: Role
  auto_provision: boolean
  created_at: string
}

// A connection offered to a signed-out user after email discovery.
export type DiscoveredSsoConnection = {
  id: number
  kind: OrgSsoKind
  name: string
  start_url: string
}

export type Server = {
  id: number
  uuid: string
  name: string
  permalink: string
  mode: "Live" | "Development"
  suspended: boolean
  suspension_reason: string | null
  privacy_mode: boolean
  track_opens: boolean
  track_clicks: boolean
  spam_threshold: number | null
  outbound_spam_threshold: number | null
  bounce_hook_url: string | null
  delivery_hook_url: string | null
  inbound_domain: string | null
  color: string | null
  ip_pool_id: number | null
  default_stream_id: number | null
  // Physical postal address shown in the CAN-SPAM footer of broadcast mail.
  broadcast_physical_address: string | null
  // Outgoing messages allowed in the trailing 30 days; null is unlimited.
  // Writable by global administrators only.
  send_limit: number | null
}

/// Per-server 30-day message counters (GET .../servers/stats). `server`
/// is the server permalink; counts are over the last 30 days.
export type ServerStat = {
  server: string
  total: number
  outgoing: number
  incoming: number
  bounced: number
}

/// One window of traffic counters from the administration overview
/// endpoints. Deliberately smaller than `WindowStats`: enough to see how
/// much a tenant sends and whether that traffic is healthy.
export type VolumeCounters = {
  total: number
  outgoing: number
  incoming: number
  sent: number
  held: number
  failed: number
  bounced: number
}

/// The three windows every overview row carries, plus the edges of the
/// activity inside the widest one (null when nothing was sent).
export type VolumeRow = {
  day: VolumeCounters
  week: VolumeCounters
  month: VolumeCounters
  first_message_at: string | null
  last_message_at: string | null
}

/// Which window an overview column reads.
export type VolumeWindow = "day" | "week" | "month"

export type OrganizationVolume = VolumeRow & {
  name: string
  permalink: string
  require_two_factor: boolean
  servers: number
  suspended_servers: number
  members: number
}

export type ServerVolume = VolumeRow & {
  name: string
  permalink: string
  mode: "Live" | "Development"
  suspended: boolean
  suspension_reason: string | null
  send_limit: number | null
}

/// GET /api/v2/admin/overview — the whole installation, organizations
/// busiest first. Administrators only.
export type AdminOverview = {
  generated_at: string
  windows: Record<VolumeWindow, string>
  instance: VolumeRow & {
    organizations: number
    servers: number
    suspended_servers: number
    users: number
  }
  organizations: OrganizationVolume[]
}

/// GET /api/v2/admin/organizations/{permalink}/overview — one tenant,
/// broken down by server.
export type OrganizationOverview = {
  generated_at: string
  windows: Record<VolumeWindow, string>
  organization: OrganizationVolume
  servers: ServerVolume[]
}

/// Full windowed message counters (GET .../servers/{server}/stats and the
/// per-server /api/v2/server/stats). `bounces` breaks the bounced total
/// into hard/soft/undetermined.
export type WindowStats = {
  total: number
  incoming: number
  outgoing: number
  sent: number
  pending: number
  held: number
  bounced: number
  soft_fail: number
  hard_fail: number
  opens: number
  clicks: number
  unique_opens: number
  unique_clicks: number
  bounces?: { hard: number; soft: number; undetermined: number }
}

export type DnsRecord = { name: string; type: string; value: string }

export type Domain = {
  id: number
  uuid: string
  name: string
  verified: boolean
  // null when neither the domain nor the installation has a DKIM key
  dkim_record: DnsRecord | null
  verification_record: DnsRecord
  spf_record: DnsRecord
}

export type Credential = {
  id: number
  uuid: string
  type: "SMTP" | "API" | "SMTP-IP"
  name: string
  /// The secret. `null` for a viewer: viewers do not see API or SMTP keys.
  key: string | null
  hold: boolean
}

export type Route = {
  id: number
  uuid: string
  name: string
  mode: "Endpoint" | "Accept" | "Hold" | "Bounce" | "Reject"
  domain_id: number | null
  endpoint_url: string | null
  token: string
}

export type Webhook = {
  id: number
  uuid: string
  name: string
  url: string
  all_events: boolean
  enabled: boolean
  sign: boolean
  /** Subscribed event names; empty = all events. */
  events: string[]
  /** Extra HTTP headers sent with every delivery request. */
  headers: Record<string, string>
}

export const WEBHOOK_EVENTS = [
  "MessageSent",
  "MessageDelayed",
  "MessageDeliveryFailed",
  "MessageHeld",
  "MessageHoldCancelled",
  "MessageBounced",
  "MessageLoaded",
  "MessageLinkClicked",
  "MessageComplained",
] as const

export type SenderAddress = {
  id: number
  uuid: string
  email_address: string
  verified: boolean
  status: "pending" | "confirmed"
}

export type Suppression = {
  id: number
  type: string
  address: string
  reason: string | null
  // null = server-wide (hard bounces, manual); a set id scopes the opt-out
  // to one message stream (e.g. a broadcast unsubscribe).
  stream_id: number | null
}

/// The stream lookup returned alongside a suppression list, so the UI can
/// name each suppression's scope without a second (messaging-API) call.
export type SuppressionStreamRef = {
  id: number
  name: string
  permalink: string
  stream_type: string
}

export type Invitation = {
  id: number
  uuid: string
  email_address: string
  role: Role
  expires_at: string
  accepted_at: string | null
  invite_token?: string
  invite_url?: string
}

export type AddressFamily = "dual_stack" | "prefer_ipv4" | "ipv4_only" | "ipv6_only"
export type IpPool = {
  id: number
  uuid: string
  name: string
  default: boolean
  /** null: the pool sends from each address's IPv4 value only. */
  address_family: AddressFamily | null
}
export type SourceAddressCheck = {
  address: string
  family: "ipv4" | "ipv6"
  origin: "pool" | "host"
  status: "pass" | "no_ptr" | "mismatch" | "lookup_failed" | "not_public"
  ptr: string[]
  detail: string
  checked_by: string
  checked_at: string
}
/** Whether a feedback-loop complaint about a server's transactional mail
 *  suppresses the recipient. `suppress_complainants` null follows the
 *  installation default. */
export type ComplaintSettings = {
  suppress_complainants: boolean | null
  installation_default: boolean
  effective: boolean
}
export type FeedbackVerdict = "unknown" | "ok" | "warn" | "bad"
export type FeedbackSnapshot = {
  source: string
  provider: "google" | "microsoft" | "yahoo" | "other"
  subject_kind: "domain" | "ip" | "provider"
  subject: string
  data_date: string
  verdict: FeedbackVerdict
  detail: string
  metrics: Record<string, unknown>
  fetched_at: string
}
export type FeedbackSourceStatus = {
  source: string
  enabled: boolean
  last_attempt_at: string | null
  last_success_at: string | null
  last_error: string | null
  consecutive_failures: number
  next_attempt_at: string | null
}
export type FeedbackSource = {
  source: "postmaster_tools" | "snds" | "fbl" | "placement"
  provider: "google" | "microsoft" | "several"
  enabled: boolean
  freshness_seconds: number | null
  status: FeedbackSourceStatus | null
  snapshots: FeedbackSnapshot[]
}
export type PlacementRound = {
  id: number
  trigger: "schedule" | "manual"
  requested_at: string
  started_at: string | null
}
export type PlacementTest = {
  id: number
  round_id: number
  server_id: number
  message_id: number | null
  ip_pool_id: number
  ip_address_id: number
  ip: string
  seed_address: string
  seed_provider: "gmail" | "outlook" | "yahoo" | "imap"
  provider: string
  status: "pending" | "inbox" | "spam" | "missing" | "error"
  folder: string | null
  spf: string | null
  dkim: string | null
  dmarc: string | null
  received_ip: string | null
  helo: string | null
  detail: string
  checks: number
  created_at: string
  checked_at: string | null
}
export type IpAddress = {
  id: number
  uuid: string
  ipv4: string
  ipv6: string | null
  hostname: string
  priority: number
}
export type AdminApiKey = {
  id: number
  uuid: string
  name: string
  key_prefix: string
  key?: string
}
export type AuthEvent = {
  id: number
  user_id: number | null
  email_address: string | null
  event: string
  ip_address: string | null
  user_agent: string | null
  created_at: string
}

export type Features = {
  webauthn: boolean
  registration: boolean
  oidc: { enabled: boolean; name: string }
  saml: { enabled: boolean; name: string }
  sso: SsoProviderInfo[]
  // Hosted-cloud legal links, shown on the auth cards when configured.
  legal: { terms_url: string | null; privacy_url: string | null }
  // Registration captcha; the widget talks to `endpoint` directly.
  captcha?: { provider: "none" | "cap"; endpoint: string | null }
  // Whether a billing provider is active on this installation.
  billing?: boolean
}

export type PasskeyCredential = {
  id: number
  name: string
  created_at: string
  last_used_at: string | null
}

export type Pagination = { page: number; per_page: number; total: number; total_pages: number }

/// One outgoing recipient over a time window (`GET /api/v2/server/recipients`).
export type Recipient = {
  address: string
  messages: number
  sent: number
  pending: number
  held: number
  soft_fail: number
  hard_fail: number
  bounced: number
  opens: number
  clicks: number
  first_message_at: string
  last_message_at: string
  latest_status: string
  latest_message_id: number
}

export type RecipientWindow = { from: string; to: string }

export type RecipientList = {
  recipients: Recipient[]
  window: RecipientWindow
  totals: { recipients: number; messages: number }
  pagination: Pagination
}

// DMARC monitoring
export type HealthStatus = "ok" | "warning" | "missing"

export type DomainHealthCheck = {
  status: HealthStatus
  record_name: string
  found: string[]
  expected: string | null
  problems: string[]
}

export type DomainHealth = {
  domain: string
  checks: {
    spf: DomainHealthCheck
    dkim: DomainHealthCheck
    dmarc: DomainHealthCheck & {
      policy: { p: string | null; sp: string | null; rua: string[]; pct: number } | null
    }
  }
  overall: HealthStatus
  next_step: string
  rua_address: string | null
  compliance: {
    window_days: number
    total: number
    pass: number
    pass_rate: number
  } | null
}

export type DmarcSummary = {
  total: number
  pass: number
  fail: number
  pass_rate: number
  by_source: {
    source_ip: string
    count: number
    spf_aligned_pct: number
    dkim_aligned_pct: number
    disposition_counts: Record<string, number>
  }[]
  by_disposition: Record<string, number>
}

export type DmarcReport = {
  id: number
  domain: string
  org_name: string | null
  org_email: string | null
  report_id: string
  date_range_begin: string
  date_range_end: string
  received_at: string
  record_count: number
}

export type DmarcRecord = {
  id: number
  source_ip: string
  count: number
  disposition: string
  dkim_result: string | null
  spf_result: string | null
  dkim_aligned: boolean
  spf_aligned: boolean
  header_from: string | null
  envelope_from: string | null
}

// server API (X-Server-API-Key) types
export type Message = {
  id: number
  token?: string
  message_id: string | null
  scope: string
  rcpt_to: string
  mail_from: string | null
  subject?: string | null
  tag?: string | null
  status?: string | null
  spam_status?: string | null
  spam_score?: number | null
  threat?: boolean
  size?: number | null
  stream_id?: number | null
  campaign_id?: number | null
  held?: boolean
  bounce?: boolean
  bounce_for_id?: number | null
  bounce_correlated_at?: string | null
  bounce_category?: "hard" | "soft" | "undetermined" | null
  bypassed?: boolean
  created_at: string
  metadata?: unknown
}

export type Delivery = {
  id: number
  status: string
  details: string | null
  output: string | null
  sent_with_ssl?: boolean
  timestamp: string
}

export type Stats = {
  total: number
  incoming: number
  outgoing: number
  sent: number
  pending: number
  held: number
  bounced: number
  soft_fail: number
  hard_fail: number
  opens: number
  clicks: number
  unique_opens: number
  unique_clicks: number
}

export type Stream = {
  id: number
  uuid: string
  name: string
  permalink: string
  stream_type: string
  archived: boolean
  // Reputation isolation: the IP pool this stream sends from (null = the
  // server's pool).
  ip_pool_id: number | null
}

/// An opt-in subscriber of a (broadcast) stream.
export type Subscription = {
  id: number
  address: string
  status: "subscribed" | "unsubscribed"
  created_at: string | null
}

/// A broadcast campaign: one send to a stream's subscribers, expanded
/// asynchronously and attributed for analytics.
export type Campaign = {
  id: number
  stream_id: number
  name: string | null
  subject: string
  from: string
  html_body: string | null
  text_body: string | null
  status: "draft" | "scheduled" | "sending" | "sent" | "failed" | "canceled"
  total: number
  sent: number
  scheduled_at: string | null
  created_at: string | null
  completed_at: string | null
}

/// A campaign with the audience stream it targets (server-level campaigns
/// list/detail carry the stream so the UI can name it without a second call).
export type CampaignWithStream = Campaign & {
  stream: { permalink: string; name: string } | null
}

export type CampaignStats = {
  total: number
  sent: number
  delivered: number
  failed: number
  opened: number
  clicked: number
  unsubscribed: number
}

export type Template = {
  id: number
  uuid: string
  name: string
  permalink: string
  subject: string | null
  html_body: string | null
  text_body: string | null
  archived: boolean
  layout_id: number | null
}

// A reusable wrapper around template bodies (logo, address, social links).
// The HTML wrapper embeds the rendered body via {{{ content }}}.
export type Layout = {
  id: number
  uuid: string
  name: string
  permalink: string
  html_wrapper: string
  text_wrapper: string | null
}

// message share links + deliverability insights
export type MessageShare = { url: string; expires_at: string }

export type SharedMessage = {
  message: Message
  deliveries: Delivery[]
  opens: { ip_address: string | null; user_agent: string | null; created_at: string }[]
  clicks: {
    ip_address: string | null
    user_agent: string | null
    url: string | null
    created_at: string
  }[]
  html_body: string | null
  text_body: string | null
  expires_at: string
}

export type InsightCheck = {
  id: string
  title: string
  status: "ok" | "warning"
  detail: string
}

export type MessageInsights = { generated_at: string; checks: InsightCheck[] }

export type WebhookTestResult = {
  delivered: boolean
  status_code: number | null
  duration_ms: number
  error?: string
}

/** Resolve a public share link — no authentication. */
export const shareApi = {
  message: (token: string) =>
    api.get<SharedMessage>(`/api/v2/share/messages/${encodeURIComponent(token)}`),
}

// -------------------------------------------------------------- auth API

export const authApi = {
  login: (email_address: string, password: string, totp_code?: string) =>
    api.post<{ session_token: string; expires_at: string; user: User }>(
      "/api/v2/auth/login",
      { email_address, password, ...(totp_code ? { totp_code } : {}) },
    ),
  // 403 RegistrationDisabled unless auth.allow_registration is on.
  // With auth.bootstrap_workspace (cloud) the response also carries a
  // ready-made workspace; its api_key is shown exactly once, here.
  register: (fields: {
    email_address: string
    first_name: string
    last_name: string
    password: string
    // Required when features.captcha.provider is not "none".
    captcha_token?: string
  }) =>
    api.post<{
      session_token: string
      expires_at: string
      user: User
      workspace?: { organization: string; server: string; api_key: string }
    }>("/api/v2/auth/register", fields),
  // `end_session_url` is present only for a session that came from an OIDC
  // provider advertising RP-initiated logout; the caller navigates to it so
  // the provider's session ends too.
  logout: () =>
    api.post<{ logged_out: boolean; end_session_url: string | null }>(
      "/api/v2/auth/logout",
    ),
  me: () => api.get<MeResponse>("/api/v2/auth/me"),
  updateMe: (fields: { first_name?: string; last_name?: string }) =>
    api.patch<{ user: User }>("/api/v2/auth/me", fields),
  changePassword: (current_password: string, new_password: string) =>
    api.post<{ password_changed: boolean; session_token: string }>(
      "/api/v2/auth/password",
      { current_password, new_password },
    ),
  requestReset: (email_address: string) =>
    api.post<{ reset_requested: boolean }>("/api/v2/auth/password-reset", { email_address }),
  completeReset: (token: string, new_password: string) =>
    api.post<{ password_reset: boolean }>("/api/v2/auth/password-reset/complete", {
      token,
      new_password,
    }),
  totpEnroll: () =>
    api.post<{ secret: string; otpauth_url: string }>("/api/v2/auth/totp/enroll"),
  totpActivate: (code: string) =>
    api.post<{ totp_enabled: boolean }>("/api/v2/auth/totp/activate", { code }),
  totpDisable: (password: string) =>
    api.post<{ totp_enabled: boolean }>("/api/v2/auth/totp/disable", { password }),
  invitationPreview: (token: string) =>
    api.get<{
      invitation: {
        email_address: string
        role: Role
        expires_at: string
        organization: { name: string; permalink: string } | null
        user_exists: boolean
      }
    }>(`/api/v2/auth/invitations/${token}`),
  invitationAccept: (fields: {
    token: string
    first_name?: string
    last_name?: string
    password?: string
  }) =>
    api.post<{
      accepted: boolean
      account_created: boolean
      user: User
      session_token?: string
    }>("/api/v2/auth/invitations/accept", fields),
  confirmSenderAddress: (token: string) =>
    api.post<{ confirmed: boolean; email_address: string }>(
      "/api/v2/auth/sender-addresses/confirm",
      { token },
    ),
  // 404 SSODisabled when OIDC is off — used to decide whether to render
  // the SSO button.
  oidcStartUrl: () =>
    api.get<{ authorization_url: string }>("/api/v2/auth/oidc/start", {
      Accept: "application/json",
    }),
  // Which optional login features this instance exposes (passkeys,
  // self-registration, OIDC, social sign-in) — unauthenticated, drives
  // the login page.
  features: () => api.get<Features>("/api/v2/auth/features"),
  // Tenant SSO discovery: which connections apply to this email's domain.
  // Empty when the domain is not verified by any organization.
  orgSsoDiscover: (email: string) =>
    api.post<{ connections: DiscoveredSsoConnection[] }>("/api/v2/auth/org-sso/discover", {
      email,
    }),
  // 404 SAMLDisabled when SAML is off — used to decide whether to render
  // the "Sign in with <name>" button.
  samlStartUrl: () =>
    api.get<{ authorization_url: string; name: string }>(
      "/api/v2/auth/saml/start",
      { Accept: "application/json" },
    ),
  // WebAuthn / passkeys. Binary fields inside the options/credential
  // payloads are unpadded base64url — see src/lib/webauthn.ts for the
  // browser-API conversion. 403 WebAuthnDisabled while the feature is off.
  webauthnRegisterStart: () =>
    api.post<{ publicKey: Record<string, unknown> }>(
      "/api/v2/auth/webauthn/register/start",
      {},
    ),
  webauthnRegisterFinish: (name: string, credential: unknown) =>
    api.post<{ credential: PasskeyCredential }>(
      "/api/v2/auth/webauthn/register/finish",
      { name, credential },
    ),
  webauthnCredentials: () =>
    api.get<{ credentials: PasskeyCredential[] }>("/api/v2/auth/webauthn/credentials"),
  webauthnDeleteCredential: (id: number) =>
    api.delete<{ deleted: boolean }>(`/api/v2/auth/webauthn/credentials/${id}`),
  webauthnLoginStart: (email_address: string) =>
    api.post<{ publicKey: Record<string, unknown> }>(
      "/api/v2/auth/webauthn/login/start",
      { email_address },
    ),
  webauthnLoginFinish: (credential: unknown) =>
    api.post<{ session_token: string; expires_at: string; user: User }>(
      "/api/v2/auth/webauthn/login/finish",
      { credential },
    ),
}

export type SsoProviderInfo = {
  id: string
  name: string
  type: "oidc" | "github"
}

/** The browser-facing entry point of a social sign-in provider. */
export function ssoStartUrl(providerId: string): string {
  return `/api/v2/auth/sso/${providerId}/start`
}

// ------------------------------------------------------------- admin API

export const adminApi = {
  // Instance-wide oversight: every organization with its traffic over the
  // last 24 hours, 7 days and 30 days. 403 for a non-admin session.
  overview: () => api.get<{ overview: AdminOverview }>("/api/v2/admin/overview"),
  organizations: {
    list: () =>
      api.get<{ organizations: Organization[]; pagination: Pagination }>(
        "/api/v2/admin/organizations?per_page=100",
      ),
    // The same rollup for one organization, with its servers broken out.
    // Readable by the organization's own members too.
    overview: (permalink: string) =>
      api.get<{ overview: OrganizationOverview }>(
        `/api/v2/admin/organizations/${permalink}/overview`,
      ),
    create: (name: string) =>
      api.post<{ organization: Organization }>("/api/v2/admin/organizations", { name }),
    // Also carries the effective data retention (null = kept forever).
    get: (permalink: string) =>
      api.get<{ organization: Organization; retention?: OrganizationRetention }>(
        `/api/v2/admin/organizations/${permalink}`,
      ),
    // Owner-only; currently the one mutable setting is require_two_factor.
    update: (permalink: string, fields: { require_two_factor?: boolean }) =>
      api.patch<{ organization: Organization }>(
        `/api/v2/admin/organizations/${permalink}`,
        fields,
      ),
    delete: (permalink: string) =>
      api.delete<{ deleted: boolean }>(`/api/v2/admin/organizations/${permalink}`),
  },
  billing: (org: string) => ({
    // 200 with enabled=false when billing is off (self-hosted), never an error.
    get: () => api.get<BillingStatus>(`/api/v2/admin/organizations/${org}/billing`),
    // The rest answer 403 BillingDisabled when off and 502
    // BillingUnavailable when the provider fails.
    plans: () =>
      api.get<{ plans: BillingPlan[] }>(`/api/v2/admin/organizations/${org}/billing/plans`),
    checkout: (plan_code: string) =>
      api.post<{ url: string | null; session: EmbedSession }>(
        `/api/v2/admin/organizations/${org}/billing/checkout`,
        { plan_code },
      ),
    portal: () =>
      api.post<{ url: string | null; session: EmbedSession }>(
        `/api/v2/admin/organizations/${org}/billing/portal`,
      ),
    usage: () =>
      api.post<{ session: EmbedSession | null }>(
        `/api/v2/admin/organizations/${org}/billing/usage`,
      ),
  }),
  // Monthly sending usage across the organization's servers (every member
  // may read it). `month` is YYYY-MM, default the current month (UTC).
  usage: (org: string, month?: string) =>
    api.get<{ usage: OrganizationUsage }>(
      `/api/v2/admin/organizations/${org}/usage${month ? `?month=${encodeURIComponent(month)}` : ""}`,
    ),
  members: (org: string) => ({
    list: () => api.get<{ members: Membership[] }>(`/api/v2/admin/organizations/${org}/members`),
    add: (email_address: string, role: Role) =>
      api.post<{ member: Membership }>(`/api/v2/admin/organizations/${org}/members`, {
        email_address,
        role,
      }),
    setRole: (userId: number, role: Role) =>
      api.patch<{ member: unknown }>(`/api/v2/admin/organizations/${org}/members/${userId}`, {
        role,
      }),
    remove: (userId: number) =>
      api.delete<{ deleted: boolean }>(`/api/v2/admin/organizations/${org}/members/${userId}`),
  }),
  invitations: (org: string) => ({
    list: () =>
      api.get<{ invitations: Invitation[] }>(`/api/v2/admin/organizations/${org}/invitations`),
    create: (email_address: string, role: Role) =>
      api.post<{ invitation: Invitation }>(`/api/v2/admin/organizations/${org}/invitations`, {
        email_address,
        role,
      }),
    revoke: (id: number) =>
      api.delete<{ deleted: boolean }>(`/api/v2/admin/organizations/${org}/invitations/${id}`),
  }),
  // Tenant SSO configuration (admin+): login-routing email domains and
  // the organization's OIDC/SAML/social connections.
  orgSso: (org: string) => {
    const base = `/api/v2/admin/organizations/${org}/sso`
    return {
      domains: {
        list: () => api.get<{ domains: OrgSsoDomain[] }>(`${base}/domains`),
        create: (domain: string) =>
          api.post<{ domain: OrgSsoDomain }>(`${base}/domains`, { domain }),
        verify: (id: number) =>
          api.post<{ domain: OrgSsoDomain }>(`${base}/domains/${id}/verify`, {}),
        delete: (id: number) => api.delete<{ deleted: boolean }>(`${base}/domains/${id}`),
      },
      connections: {
        list: () => api.get<{ connections: OrgSsoConnection[] }>(`${base}/connections`),
        create: (fields: {
          kind: OrgSsoKind
          name: string
          config: Record<string, string>
          default_role?: Role
          auto_provision?: boolean
          enabled?: boolean
        }) => api.post<{ connection: OrgSsoConnection }>(`${base}/connections`, fields),
        update: (
          id: number,
          fields: Partial<{
            name: string
            enabled: boolean
            config: Record<string, string>
            default_role: Role
            auto_provision: boolean
          }>,
        ) =>
          api.patch<{ connection: OrgSsoConnection }>(`${base}/connections/${id}`, fields),
        delete: (id: number) =>
          api.delete<{ deleted: boolean }>(`${base}/connections/${id}`),
      },
    }
  },
  servers: (org: string) => ({
    list: () =>
      api.get<{ servers: Server[]; pagination: Pagination }>(
        `/api/v2/admin/organizations/${org}/servers?per_page=100`,
      ),
    // Per-server 30-day message counters for the dashboard servers table.
    stats: () =>
      api.get<{ stats: ServerStat[] }>(
        `/api/v2/admin/organizations/${org}/servers/stats`,
      ),
    // Full windowed message statistics for one server (admin/Bearer, no
    // server API key) — powers the detailed stats on the server dashboard.
    statsWindow: (server: string, from: Date, to: Date) =>
      api.get<{ stats: WindowStats }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/stats?from=${encodeURIComponent(
          from.toISOString(),
        )}&to=${encodeURIComponent(to.toISOString())}`,
      ),
    get: (server: string) =>
      api.get<{ server: Server }>(`/api/v2/admin/organizations/${org}/servers/${server}`),
    create: (name: string, mode: string) =>
      api.post<{ server: Server }>(`/api/v2/admin/organizations/${org}/servers`, { name, mode }),
    update: (server: string, fields: Partial<Server>) =>
      api.patch<{ server: Server }>(
        `/api/v2/admin/organizations/${org}/servers/${server}`,
        fields,
      ),
    delete: (server: string) =>
      api.delete<{ deleted: boolean }>(`/api/v2/admin/organizations/${org}/servers/${server}`),
    suspend: (server: string, reason?: string) =>
      api.post<{ server: Server }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/suspend`,
        reason ? { reason } : {},
      ),
    unsuspend: (server: string) =>
      api.post<{ server: Server }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/unsuspend`,
      ),
    complaintSettings: (server: string) =>
      api.get<{ complaint_settings: ComplaintSettings }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/complaint_settings`,
      ),
    updateComplaintSettings: (server: string, suppress_complainants: boolean | null) =>
      api.patch<{ complaint_settings: ComplaintSettings }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/complaint_settings`,
        { suppress_complainants },
      ),
    setIpPool: (server: string, ip_pool_id: number | null) =>
      api.post<{ server: Server }>(
        `/api/v2/admin/organizations/${org}/servers/${server}/ip_pool`,
        { ip_pool_id },
      ),
  }),
  domains: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/domains`
    return {
      list: () => api.get<{ domains: Domain[]; pagination: Pagination }>(`${base}?per_page=100`),
      create: (name: string) => api.post<{ domain: Domain }>(base, { name }),
      verify: (name: string) => api.post<{ domain: Domain }>(`${base}/${name}/verify`),
      health: (name: string) => api.get<{ health: DomainHealth }>(`${base}/${name}/health`),
      delete: (name: string) => api.delete<{ deleted: boolean }>(`${base}/${name}`),
    }
  },
  credentials: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/credentials`
    return {
      list: () =>
        api.get<{ credentials: Credential[]; pagination: Pagination }>(`${base}?per_page=100`),
      create: (fields: { type: string; name: string; key?: string }) =>
        api.post<{ credential: Credential }>(base, fields),
      update: (id: number, fields: { name?: string; hold?: boolean }) =>
        api.patch<{ credential: Credential }>(`${base}/${id}`, fields),
      delete: (id: number) => api.delete<{ deleted: boolean }>(`${base}/${id}`),
    }
  },
  routes: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/routes`
    return {
      list: () => api.get<{ routes: Route[]; pagination: Pagination }>(`${base}?per_page=100`),
      create: (fields: {
        name: string
        mode: string
        domain?: string
        endpoint_url?: string
      }) => api.post<{ route: Route }>(base, fields),
      update: (id: number, fields: Record<string, unknown>) =>
        api.patch<{ route: Route }>(`${base}/${id}`, fields),
      delete: (id: number) => api.delete<{ deleted: boolean }>(`${base}/${id}`),
    }
  },
  webhooks: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/webhooks`
    return {
      list: () =>
        api.get<{ webhooks: Webhook[]; pagination: Pagination }>(`${base}?per_page=100`),
      create: (fields: {
        name: string
        url: string
        all_events?: boolean
        sign?: boolean
        events?: string[]
        headers?: Record<string, string>
      }) => api.post<{ webhook: Webhook }>(base, fields),
      update: (
        id: number,
        fields: {
          name?: string
          url?: string
          sign?: boolean
          enabled?: boolean
          events?: string[]
          headers?: Record<string, string>
        },
      ) => api.patch<{ webhook: Webhook }>(`${base}/${id}`, fields),
      enable: (id: number) => api.post<{ webhook: Webhook }>(`${base}/${id}/enable`),
      disable: (id: number) => api.post<{ webhook: Webhook }>(`${base}/${id}/disable`),
      test: (id: number, event: string) =>
        api.post<{ result: WebhookTestResult }>(`${base}/${id}/test`, { event }),
      delete: (id: number) => api.delete<{ deleted: boolean }>(`${base}/${id}`),
    }
  },
  senderAddresses: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/sender_addresses`
    return {
      list: () =>
        api.get<{ sender_addresses: SenderAddress[]; pagination: Pagination }>(
          `${base}?per_page=100`,
        ),
      // When the instance cannot email the confirmation link, the response
      // carries a one-time `verification_token` to relay manually.
      create: (email: string) =>
        api.post<{ sender_address: SenderAddress; verification_token?: string }>(base, {
          email,
        }),
      delete: (id: number) => api.delete<{ deleted: boolean }>(`${base}/${id}`),
    }
  },
  templates: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/templates`
    return {
      copyTo: (permalink: string, target_server: string, overwrite = false) =>
        api.post<{ template: Template; overwritten: boolean }>(
          `${base}/${permalink}/copy_to`,
          { target_server, ...(overwrite ? { overwrite } : {}) },
        ),
    }
  },
  suppressions: (org: string, server: string) => {
    const base = `/api/v2/admin/organizations/${org}/servers/${server}/suppressions`
    return {
      list: () =>
        api.get<{
          suppressions: Suppression[]
          streams: SuppressionStreamRef[]
          pagination: Pagination
        }>(`${base}?per_page=100`),
      create: (fields: { type: string; address: string; reason?: string }) =>
        api.post<{ suppression: Suppression }>(base, fields),
      delete: (address: string) =>
        api.delete<{ deleted: boolean }>(`${base}/${encodeURIComponent(address)}`),
    }
  },
  users: {
    list: () => api.get<{ users: User[]; pagination: Pagination }>("/api/v2/admin/users?per_page=100"),
    create: (fields: {
      email_address: string
      first_name?: string
      last_name?: string
      admin?: boolean
      password?: string
    }) => api.post<{ user: User }>("/api/v2/admin/users", fields),
    update: (id: number, fields: Record<string, unknown>) =>
      api.patch<{ user: User }>(`/api/v2/admin/users/${id}`, fields),
    delete: (id: number) => api.delete<{ deleted: boolean }>(`/api/v2/admin/users/${id}`),
  },
  ipPools: {
    list: () =>
      api.get<{ ip_pools: IpPool[]; pagination: Pagination }>("/api/v2/admin/ip_pools?per_page=100"),
    create: (name: string, isDefault: boolean) =>
      api.post<{ ip_pool: IpPool }>("/api/v2/admin/ip_pools", { name, default: isDefault }),
    update: (
      id: number,
      fields: { name?: string; default?: boolean; address_family?: AddressFamily | null },
    ) => api.patch<{ ip_pool: IpPool }>(`/api/v2/admin/ip_pools/${id}`, fields),
    delete: (id: number) => api.delete<{ deleted: boolean }>(`/api/v2/admin/ip_pools/${id}`),
    addresses: (poolId: number) => ({
      list: () =>
        api.get<{ ip_addresses: IpAddress[]; pagination: Pagination }>(
          `/api/v2/admin/ip_pools/${poolId}/ip_addresses?per_page=100`,
        ),
      create: (fields: { ipv4: string; ipv6?: string; hostname: string; priority?: number }) =>
        api.post<{ ip_address: IpAddress }>(
          `/api/v2/admin/ip_pools/${poolId}/ip_addresses`,
          fields,
        ),
      delete: (id: number) =>
        api.delete<{ deleted: boolean }>(`/api/v2/admin/ip_pools/${poolId}/ip_addresses/${id}`),
    }),
  },
  sourceAddresses: {
    list: () =>
      api.get<{ source_addresses: SourceAddressCheck[]; failing: number }>(
        "/api/v2/admin/source_addresses",
      ),
  },
  deliverabilityFeedback: {
    list: () =>
      api.get<{ sources: FeedbackSource[] }>("/api/v2/admin/deliverability/feedback"),
    placementTests: () =>
      api.get<{
        configured: boolean
        last_round: PlacementRound | null
        placement_tests: PlacementTest[]
      }>("/api/v2/admin/deliverability/placement_tests?limit=1000"),
    runPlacementTests: () =>
      api.post<{ placement_round: PlacementRound }>(
        "/api/v2/admin/deliverability/placement_tests",
        {},
      ),
  },
  adminApiKeys: {
    list: () =>
      api.get<{ admin_api_keys: AdminApiKey[]; pagination: Pagination }>(
        "/api/v2/admin/admin_api_keys?per_page=100",
      ),
    create: (name: string) =>
      api.post<{ admin_api_key: AdminApiKey }>("/api/v2/admin/admin_api_keys", { name }),
    delete: (id: number) =>
      api.delete<{ deleted: boolean }>(`/api/v2/admin/admin_api_keys/${id}`),
  },
  authEvents: {
    list: (limit = 200) =>
      api.get<{ auth_events: AuthEvent[] }>(`/api/v2/admin/auth_events?limit=${limit}`),
  },
}

// ---------------------------------------------- server (messaging) API

/// How the dashboard reaches a server's messaging API: an API key of the
/// server, or the user's session for `{ org, server }`. Session access
/// follows the organization roles on the server side, so a viewer reads
/// but does not change anything.
export type ServerAuth = string | { org: string; server: string }

/// The request headers for `auth`. A session sends no key; `request` adds
/// the bearer token whenever no `X-Server-API-Key` is set.
export function serverAuthHeaders(auth: ServerAuth): Record<string, string> {
  return typeof auth === "string"
    ? { "X-Server-API-Key": auth }
    : { "X-CamelMailer-Server": `${auth.org}/${auth.server}` }
}

/// The messaging access for a server, from its credentials: the key of the
/// first active API credential when the caller may see it, the session
/// otherwise (viewers get no keys). `null` when the server has no active
/// API credential at all, which the views answer with a "create one" hint.
export function messagingAuth(
  credentials: Credential[] | undefined,
  org: string,
  server: string,
): ServerAuth | null {
  const credential = credentials?.find((c) => c.type === "API" && !c.hold)
  if (!credential) return null
  return credential.key ?? { org, server }
}

/// The per-server messaging API, bound to an API key or to the session
/// (see `ServerAuth`).
export function serverApi(auth: ServerAuth) {
  const h = serverAuthHeaders(auth)
  return {
    send: (fields: {
      from: string
      to: string[]
      cc?: string[]
      bcc?: string[]
      subject?: string
      html_body?: string
      text_body?: string
      stream?: string
      tag?: string
    }) =>
      api.post<{ message_id: number; recipients: { rcpt_to: string; status: string; token: string }[] }>(
        "/api/v2/server/messages",
        fields,
        h,
      ),
    sendWithTemplate: (fields: {
      from: string
      to: string[]
      template: string
      template_model?: unknown
      stream?: string
    }) =>
      api.post<{ message_id: number; recipients: unknown[] }>(
        "/api/v2/server/messages/with_template",
        fields,
        h,
      ),
    info: () => api.get<{ server: Server }>("/api/v2/server/", h),
    messages: (params = "") =>
      api.get<{ messages: Message[]; pagination: Pagination }>(
        `/api/v2/server/messages${params}`,
        h,
      ),
    message: (id: number) => api.get<{ message: Message }>(`/api/v2/server/messages/${id}`, h),
    // Distinct outgoing recipients over a time window, paged by the server.
    recipients: (params = "") =>
      api.get<RecipientList>(`/api/v2/server/recipients${params}`, h),
    recipient: (address: string, params = "") =>
      api.get<{ recipient: Recipient; window: RecipientWindow }>(
        `/api/v2/server/recipients/${encodeURIComponent(address)}${params}`,
        h,
      ),
    deliveries: (id: number) =>
      api.get<{ deliveries: Delivery[] }>(`/api/v2/server/messages/${id}/deliveries`, h),
    raw: (id: number) => api.get<{ raw: string }>(`/api/v2/server/messages/${id}/raw`, h),
    share: (id: number, expires_in_hours: number) =>
      api.post<MessageShare>(`/api/v2/server/messages/${id}/share`, { expires_in_hours }, h),
    insights: (id: number) =>
      api.get<MessageInsights>(`/api/v2/server/messages/${id}/insights`, h),
    // Send an outgoing message again now (Pending / SoftFail / HardFail).
    retry: (id: number) =>
      api.post<{ message: Message; requeued: boolean }>(`/api/v2/server/messages/${id}/retry`, {}, h),
    // Send a held outgoing message after all; the check that held it is
    // skipped for this release.
    release: (id: number) =>
      api.post<{ message: Message; released: boolean }>(
        `/api/v2/server/messages/${id}/release`,
        {},
        h,
      ),
    // Cancel the hold: the message stays in the history as HoldCancelled
    // and is never sent.
    cancelHold: (id: number) =>
      api.post<{ message: Message; hold_cancelled: boolean }>(
        `/api/v2/server/messages/${id}/cancel`,
        {},
        h,
      ),
    // Delete a held outgoing message with everything recorded for it.
    deleteHeld: (id: number) =>
      api.delete<{ id: number; deleted: boolean }>(`/api/v2/server/messages/${id}`, h),
    // Retry, release, cancel or delete many messages, by ids or by status
    // filter.
    bulk: (body: BulkMessagesRequest) =>
      api.post<BulkMessagesResponse>("/api/v2/server/messages/bulk", body, h),
    // inbound queue management — the endpoint returns the rows under the
    // "inbound" key (not "messages"), matching the server API contract.
    inbound: (params = "") =>
      api.get<{ inbound: Message[]; pagination: Pagination }>(
        `/api/v2/server/inbound${params}`,
        h,
      ),
    inboundRetry: (id: number) => api.post<unknown>(`/api/v2/server/inbound/${id}/retry`, {}, h),
    inboundBypass: (id: number) =>
      api.post<unknown>(`/api/v2/server/inbound/${id}/bypass`, {}, h),
    stats: () => api.get<{ stats: Stats }>("/api/v2/server/stats", h),
    deliveryStats: () => api.get<{ delivery_stats: unknown }>("/api/v2/server/stats/deliveries", h),
    bounces: () =>
      api.get<{ bounces: Message[]; pagination?: Pagination }>("/api/v2/server/bounces", h),
    streams: {
      list: () => api.get<{ streams: Stream[] }>("/api/v2/server/streams", h),
      create: (fields: { name: string; stream_type?: string }) =>
        api.post<{ stream: Stream }>("/api/v2/server/streams", fields, h),
      update: (permalink: string, fields: Record<string, unknown>) =>
        api.patch<{ stream: Stream }>(`/api/v2/server/streams/${permalink}`, fields, h),
      archive: (permalink: string) =>
        api.post<unknown>(`/api/v2/server/streams/${permalink}/archive`, {}, h),
      // Send the same content to every subscriber of a broadcast stream — each
      // goes through the full broadcast path (opt-in gate, unsubscribe, footer).
      campaign: (
        permalink: string,
        fields: {
          from: string
          subject?: string
          html_body?: string
          text_body?: string
          template?: string
          template_model?: unknown
        },
      ) =>
        api.post<{ queued: number; skipped: number }>(
          `/api/v2/server/streams/${permalink}/send`,
          fields,
          h,
        ),
      // Opt-in subscribers of a (broadcast) stream: broadcast sends are only
      // allowed to addresses with an active subscription here.
      subscribers: (permalink: string) => ({
        list: () =>
          api.get<{ subscribers: Subscription[] }>(
            `/api/v2/server/streams/${permalink}/subscribers`,
            h,
          ),
        add: (address: string, status?: string) =>
          api.post<{ subscriber: Subscription }>(
            `/api/v2/server/streams/${permalink}/subscribers`,
            { address, ...(status ? { status } : {}) },
            h,
          ),
        import: (addresses: string[]) =>
          api.post<{ added: number; total: number }>(
            `/api/v2/server/streams/${permalink}/subscribers/import`,
            { addresses },
            h,
          ),
        complaint: (address: string) =>
          api.post<{ subscriber: Subscription }>(
            `/api/v2/server/streams/${permalink}/subscribers/${encodeURIComponent(
              address,
            )}/complaint`,
            {},
            h,
          ),
        remove: (address: string) =>
          api.delete<{ deleted: boolean }>(
            `/api/v2/server/streams/${permalink}/subscribers/${encodeURIComponent(address)}`,
            h,
          ),
      }),
      // Campaigns: a tracked send to all subscribers, expanded async, with
      // per-campaign analytics.
      campaigns: (permalink: string) => ({
        list: () =>
          api.get<{ campaigns: Campaign[] }>(
            `/api/v2/server/streams/${permalink}/campaigns`,
            h,
          ),
        create: (fields: {
          name?: string
          from: string
          subject: string
          html_body?: string
          text_body?: string
        }) =>
          api.post<{ campaign: Campaign }>(
            `/api/v2/server/streams/${permalink}/campaigns`,
            fields,
            h,
          ),
        get: (id: number) =>
          api.get<{ campaign: Campaign; stats: CampaignStats }>(
            `/api/v2/server/streams/${permalink}/campaigns/${id}`,
            h,
          ),
      }),
    },
    // Server-level broadcast campaigns: a first-class planned send to a
    // broadcast stream's subscribers, with draft/schedule/send-now lifecycle
    // and per-campaign analytics.
    campaigns: {
      list: () =>
        api.get<{ campaigns: CampaignWithStream[] }>("/api/v2/server/campaigns", h),
      create: (fields: {
        stream: string
        name?: string
        from: string
        subject: string
        html_body?: string
        text_body?: string
        scheduled_at?: string
        send_now?: boolean
      }) => api.post<{ campaign: Campaign }>("/api/v2/server/campaigns", fields, h),
      get: (id: number) =>
        api.get<{ campaign: CampaignWithStream; stats: CampaignStats }>(
          `/api/v2/server/campaigns/${id}`,
          h,
        ),
      update: (
        id: number,
        fields: Partial<{
          name: string
          from: string
          subject: string
          html_body: string
          text_body: string
          scheduled_at: string
        }>,
      ) => api.patch<{ campaign: Campaign }>(`/api/v2/server/campaigns/${id}`, fields, h),
      send: (id: number) =>
        api.post<{ campaign: Campaign }>(`/api/v2/server/campaigns/${id}/send`, {}, h),
      cancel: (id: number) =>
        api.post<{ campaign: Campaign }>(`/api/v2/server/campaigns/${id}/cancel`, {}, h),
    },
    dmarc: {
      summary: (params = "") =>
        api.get<{ summary: DmarcSummary }>(`/api/v2/server/dmarc/summary${params}`, h),
      reports: (params = "") =>
        api.get<{ reports: DmarcReport[]; pagination: Pagination }>(
          `/api/v2/server/dmarc/reports${params}`,
          h,
        ),
      report: (id: number) =>
        api.get<{ report: DmarcReport; records: DmarcRecord[] }>(
          `/api/v2/server/dmarc/reports/${id}`,
          h,
        ),
    },
    templates: {
      list: () => api.get<{ templates: Template[] }>("/api/v2/server/templates", h),
      create: (fields: {
        name: string
        subject?: string
        html_body?: string
        text_body?: string
        layout?: string
      }) => api.post<{ template: Template }>("/api/v2/server/templates", fields, h),
      update: (permalink: string, fields: Record<string, unknown>) =>
        api.patch<{ template: Template }>(`/api/v2/server/templates/${permalink}`, fields, h),
      archive: (permalink: string) =>
        api.post<unknown>(`/api/v2/server/templates/${permalink}/archive`, {}, h),
      render: (permalink: string, model: unknown) =>
        api.post<{ rendered: { subject: string | null; html_body: string | null; text_body: string | null } }>(
          `/api/v2/server/templates/${permalink}/render`,
          { template_model: model },
          h,
        ),
    },
    layouts: {
      list: () => api.get<{ layouts: Layout[] }>("/api/v2/server/layouts", h),
      create: (fields: {
        name: string
        html_wrapper: string
        text_wrapper?: string
      }) => api.post<{ layout: Layout }>("/api/v2/server/layouts", fields, h),
      update: (permalink: string, fields: Record<string, unknown>) =>
        api.patch<{ layout: Layout }>(`/api/v2/server/layouts/${permalink}`, fields, h),
      delete: (permalink: string) =>
        api.delete<{ deleted: boolean }>(`/api/v2/server/layouts/${permalink}`, h),
      // Upload a logo (as a base64 data: URL); returns its public serve URL.
      uploadLogo: (permalink: string, dataUrl: string) =>
        api.post<{ url: string }>(
          `/api/v2/server/layouts/${permalink}/logo`,
          { data_url: dataUrl },
          h,
        ),
    },
  }
}
