import { describe, expect, it, vi } from "vitest"
import type { Message } from "@/lib/api"
import {
  actionApplies,
  applicableIds,
  bulkSummary,
  canChangeMessages,
  filterActionsFor,
  runFilterAction,
  type BulkMessagesRequest,
  type BulkMessagesResponse,
} from "@/lib/message-bulk"

function message(id: number, status: string, scope = "outgoing"): Message {
  return { id, status, scope, rcpt_to: "r@example.com" } as Message
}

describe("actionApplies", () => {
  it("retries queued and failed outgoing mail", () => {
    for (const status of ["Pending", "SoftFail", "HardFail"]) {
      expect(actionApplies("retry", message(1, status))).toBe(true)
    }
    for (const status of ["Sent", "Bounced", "Held"]) {
      expect(actionApplies("retry", message(1, status))).toBe(false)
    }
  })

  it("releases, cancels and deletes held outgoing mail only", () => {
    expect(actionApplies("release", message(1, "Held"))).toBe(true)
    expect(actionApplies("cancel", message(1, "Held"))).toBe(true)
    expect(actionApplies("delete", message(1, "Held"))).toBe(true)
    expect(actionApplies("cancel", message(1, "Sent"))).toBe(false)
    expect(actionApplies("release", message(1, "SoftFail"))).toBe(false)
    expect(actionApplies("delete", message(1, "Sent"))).toBe(false)
  })

  it("never applies to incoming mail", () => {
    expect(actionApplies("release", message(1, "Held", "incoming"))).toBe(false)
    expect(actionApplies("retry", message(1, "SoftFail", "incoming"))).toBe(false)
  })

  it("treats a cancelled hold as final", () => {
    for (const action of ["retry", "release", "cancel", "delete"] as const) {
      expect(actionApplies(action, message(1, "HoldCancelled"))).toBe(false)
    }
  })
})

describe("canChangeMessages", () => {
  it("lets members and above change messages, viewers not", () => {
    for (const role of ["member", "admin", "owner", "root"]) {
      expect(canChangeMessages(role)).toBe(true)
    }
    for (const role of ["viewer", null, undefined]) {
      expect(canChangeMessages(role)).toBe(false)
    }
  })
})

describe("applicableIds", () => {
  it("keeps the order of the selection", () => {
    const rows = [message(3, "Held"), message(1, "Sent"), message(2, "Held")]
    expect(applicableIds("release", rows)).toEqual([3, 2])
    expect(applicableIds("retry", rows)).toEqual([])
  })
})

describe("filterActionsFor", () => {
  it("offers retry for soft fails and release, cancel or delete for held mail", () => {
    expect(filterActionsFor("SoftFail", "all")).toEqual(["retry"])
    expect(filterActionsFor("Held", "outgoing")).toEqual(["release", "cancel", "delete"])
    expect(filterActionsFor("Sent", "all")).toEqual([])
    expect(filterActionsFor("Held", "incoming")).toEqual([])
  })
})

describe("bulkSummary", () => {
  it("counts what was done and skipped", () => {
    expect(bulkSummary("release", 3, 0)).toBe("Released 3 messages.")
    expect(bulkSummary("delete", 1, 2)).toBe("Deleted 1 message. 2 skipped.")
    expect(bulkSummary("retry", 0, 4)).toBe("No message was queued. 4 skipped.")
    expect(bulkSummary("cancel", 2, 0)).toBe("Cancelled the hold on 2 messages.")
    expect(bulkSummary("cancel", 0, 1)).toBe("No message was cancelled. 1 skipped.")
  })
})

describe("runFilterAction", () => {
  function page(done: number, skipped: number, next: number | null): BulkMessagesResponse {
    return {
      action: "retry",
      results: [],
      done,
      skipped,
      more: next !== null,
      next_after_id: next,
    }
  }

  it("follows the cursor until nothing is left", async () => {
    const call = vi
      .fn<(body: BulkMessagesRequest) => Promise<BulkMessagesResponse>>()
      .mockResolvedValueOnce(page(500, 0, 900))
      .mockResolvedValueOnce(page(10, 2, null))
    const result = await runFilterAction(call, "retry", "SoftFail")
    expect(result).toEqual({ done: 510, skipped: 2, more: false })
    expect(call).toHaveBeenNthCalledWith(1, {
      action: "retry",
      filter: { status: "SoftFail" },
      limit: 500,
    })
    expect(call).toHaveBeenNthCalledWith(2, {
      action: "retry",
      filter: { status: "SoftFail", after_id: 900 },
      limit: 500,
    })
  })

  it("stops after the page limit and says more is left", async () => {
    const call = vi.fn(async () => page(500, 0, 1))
    const result = await runFilterAction(call, "release", "Held", 2)
    expect(result).toEqual({ done: 1000, skipped: 0, more: true })
    expect(call).toHaveBeenCalledTimes(2)
  })
})
