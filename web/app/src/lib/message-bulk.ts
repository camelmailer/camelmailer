// Bulk actions on outgoing messages (retry, release, cancel, delete), shared by the
// message list and the message detail page. Pure helpers, no React, so the
// rules about which message allows which action live in one tested place.

import type { Message } from "@/lib/api"

export type BulkMessageAction = "retry" | "release" | "cancel" | "delete"

export type BulkMessageResult = {
  id: number
  result: "done" | "skipped"
  reason?: string
  message?: string
}

export type BulkMessagesResponse = {
  action: BulkMessageAction
  results: BulkMessageResult[]
  done: number
  skipped: number
  more: boolean
  next_after_id: number | null
}

export type BulkMessagesRequest =
  | { action: BulkMessageAction; ids: number[] }
  | {
      action: BulkMessageAction
      filter: { status: string; after_id?: number }
      limit?: number
    }

/// The most ids one bulk request takes (the API answers 422 above it).
export const BULK_MESSAGE_LIMIT = 500

/// Outgoing statuses the API sends again on "retry".
export const RETRYABLE_STATUSES = ["Pending", "SoftFail", "HardFail"]

/// Whether `action` applies to `message`. Only outgoing mail: incoming
/// mail is retried or bypassed from the inbound queue.
export function actionApplies(action: BulkMessageAction, message: Message): boolean {
  if (message.scope !== "outgoing") return false
  const status = message.status ?? ""
  return action === "retry" ? RETRYABLE_STATUSES.includes(status) : status === "Held"
}

/// The ids of `messages` that `action` applies to, in the given order.
export function applicableIds(action: BulkMessageAction, messages: Message[]): number[] {
  return messages.filter((m) => actionApplies(action, m)).map((m) => m.id)
}

/// The "everything with this status" actions offered while the list is
/// filtered by `status`: retry all soft-failed; release, cancel or delete
/// all held. Nothing while the list shows incoming mail only.
export function filterActionsFor(status: string, scope: string): BulkMessageAction[] {
  if (scope === "incoming") return []
  if (status === "SoftFail") return ["retry"]
  if (status === "Held") return ["release", "cancel", "delete"]
  return []
}

/// Roles allowed to change messages (retry, release, cancel, delete). The
/// server enforces the same rule for session access; `root` is a global
/// admin, `null` a user whose role is not known yet.
export function canChangeMessages(role: string | null | undefined): boolean {
  return role === "root" || role === "owner" || role === "admin" || role === "member"
}

/// The tooltip on a message action a viewer cannot use.
export const VIEWER_ACTION_HINT = "Viewers can look at messages but not change them."

function count(value: number, noun = "message"): string {
  return `${value.toLocaleString("en-US")} ${value === 1 ? noun : `${noun}s`}`
}

const DONE_VERB: Record<BulkMessageAction, string> = {
  retry: "Queued",
  release: "Released",
  cancel: "Cancelled the hold on",
  delete: "Deleted",
}

/// The toast after a bulk action, e.g. "Released 3 messages. 1 skipped."
export function bulkSummary(action: BulkMessageAction, done: number, skipped: number): string {
  const head =
    done > 0 ? `${DONE_VERB[action]} ${count(done)}.` : `No message was ${pastTense(action)}.`
  return skipped > 0 ? `${head} ${skipped.toLocaleString("en-US")} skipped.` : head
}

const PAST_TENSE: Record<BulkMessageAction, string> = {
  retry: "queued",
  release: "released",
  cancel: "cancelled",
  delete: "deleted",
}

function pastTense(action: BulkMessageAction): string {
  return PAST_TENSE[action]
}

/// Act on every outgoing message with `status`, one API page at a time,
/// until the API reports nothing more or `maxPages` pages are done. The
/// cursor (`after_id`) moves past skipped messages, so one that cannot be
/// acted on does not stall the loop.
export async function runFilterAction(
  call: (body: BulkMessagesRequest) => Promise<BulkMessagesResponse>,
  action: BulkMessageAction,
  status: string,
  maxPages = 20,
): Promise<{ done: number; skipped: number; more: boolean }> {
  let done = 0
  let skipped = 0
  let afterId: number | undefined
  for (let page = 0; page < maxPages; page++) {
    const response = await call({
      action,
      filter: afterId === undefined ? { status } : { status, after_id: afterId },
      limit: BULK_MESSAGE_LIMIT,
    })
    done += response.done
    skipped += response.skipped
    if (!response.more || response.next_after_id == null) {
      return { done, skipped, more: false }
    }
    afterId = response.next_after_id
  }
  return { done, skipped, more: true }
}
