// Pure helpers for the Recipients views: the time ranges, the query string
// for GET /api/v2/server/recipients, and paging through a whole result for
// an export. No React here, so vitest covers it directly.

import type { Recipient } from "@/lib/api"

export const RECIPIENT_RANGES = [
  { value: "24h", label: "Last 24 hours", hours: 24 },
  { value: "7d", label: "Last 7 days", hours: 7 * 24 },
  { value: "30d", label: "Last 30 days", hours: 30 * 24 },
  { value: "90d", label: "Last 90 days", hours: 90 * 24 },
] as const

export type RecipientRange = (typeof RECIPIENT_RANGES)[number]["value"]

export const DEFAULT_RECIPIENT_RANGE: RecipientRange = "30d"

/// A range value from the URL or a select, falling back to the default for
/// anything unknown.
export function parseRecipientRange(value: string | null | undefined): RecipientRange {
  return RECIPIENT_RANGES.find((r) => r.value === value)?.value ?? DEFAULT_RECIPIENT_RANGE
}

export function recipientRangeLabel(range: RecipientRange): string {
  return RECIPIENT_RANGES.find((r) => r.value === range)!.label
}

/// The `from`/`to` instants of a range, ending at `now`.
export function recipientWindow(range: RecipientRange, now: Date): { from: string; to: string } {
  const hours = RECIPIENT_RANGES.find((r) => r.value === range)!.hours
  return {
    from: new Date(now.getTime() - hours * 3_600_000).toISOString(),
    to: now.toISOString(),
  }
}

export type RecipientSortKey = "last_activity" | "messages"

export type RecipientQuery = {
  range: RecipientRange
  query?: string
  status?: string
  sort?: RecipientSortKey
  page?: number
  perPage?: number
}

/// The query string (with a leading `?`) for the recipients endpoint. Empty
/// search and "all" status are left out; the window is computed from `now`
/// at call time, so callers key their cache on the range, not on the instant.
export function recipientParams(q: RecipientQuery, now: Date): string {
  const { from, to } = recipientWindow(q.range, now)
  const params = new URLSearchParams({ from, to })
  const query = q.query?.trim()
  if (query) params.set("query", query)
  if (q.status && q.status !== "all") params.set("status", q.status)
  if (q.sort && q.sort !== "last_activity") params.set("sort", q.sort)
  if (q.page && q.page > 1) params.set("page", String(q.page))
  if (q.perPage) params.set("per_page", String(q.perPage))
  return `?${params.toString()}`
}

/// The query string (with a leading `?`) for one page of a recipient's
/// message history in a range, via GET /api/v2/server/messages. It uses the
/// same window as the recipient's counts, so pass the same `now` to both and
/// the history matches the numbers above it.
export function recipientMessagesParams(
  address: string,
  range: RecipientRange,
  page: number,
  perPage: number,
  now: Date,
): string {
  const { from, to } = recipientWindow(range, now)
  const params = new URLSearchParams({
    scope: "outgoing",
    rcpt_to: address,
    from,
    to,
    page: String(page),
    per_page: String(perPage),
  })
  return `?${params.toString()}`
}

/// Failed deliveries of a recipient: hard failures plus bounces.
export function recipientFailed(r: Pick<Recipient, "hard_fail" | "bounced">): number {
  return r.hard_fail + r.bounced
}

/// Fetch every page of a paged endpoint, in order, and return all items.
/// Stops at `totalPages` (as reported by the first response) or at
/// `maxPages`, whichever comes first, so a runaway export stays bounded.
export async function fetchAllPages<T>(
  fetchPage: (page: number) => Promise<{ items: T[]; totalPages: number }>,
  maxPages = 1000,
): Promise<T[]> {
  const first = await fetchPage(1)
  const items = [...first.items]
  const last = Math.min(first.totalPages, maxPages)
  for (let page = 2; page <= last; page++) {
    const next = await fetchPage(page)
    items.push(...next.items)
    if (next.items.length === 0) break
  }
  return items
}
