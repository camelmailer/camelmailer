import { describe, expect, it, vi } from "vitest"
import {
  fetchAllPages,
  parseRecipientRange,
  recipientFailed,
  recipientMessagesParams,
  recipientParams,
  recipientWindow,
} from "./recipients"

const now = new Date("2026-12-18T12:00:00Z")

describe("recipientWindow", () => {
  it("ends at now and starts the range's length before", () => {
    expect(recipientWindow("24h", now)).toEqual({
      from: "2026-12-17T12:00:00.000Z",
      to: "2026-12-18T12:00:00.000Z",
    })
    expect(recipientWindow("90d", now).from).toBe("2026-09-19T12:00:00.000Z")
  })
})

describe("parseRecipientRange", () => {
  it("falls back to 30 days for unknown values", () => {
    expect(parseRecipientRange("7d")).toBe("7d")
    expect(parseRecipientRange("1y")).toBe("30d")
    expect(parseRecipientRange(null)).toBe("30d")
  })
})

describe("recipientParams", () => {
  it("always carries the window and leaves defaults out", () => {
    const params = new URLSearchParams(recipientParams({ range: "30d" }, now).slice(1))
    expect(params.get("from")).toBe("2026-11-18T12:00:00.000Z")
    expect(params.get("to")).toBe("2026-12-18T12:00:00.000Z")
    expect([...params.keys()].sort()).toEqual(["from", "to"])
  })

  it("adds search, status, sort and paging", () => {
    const params = new URLSearchParams(
      recipientParams(
        {
          range: "7d",
          query: "  a+b@x.example ",
          status: "Bounced",
          sort: "messages",
          page: 3,
          perPage: 50,
        },
        now,
      ).slice(1),
    )
    expect(params.get("query")).toBe("a+b@x.example")
    expect(params.get("status")).toBe("Bounced")
    expect(params.get("sort")).toBe("messages")
    expect(params.get("page")).toBe("3")
    expect(params.get("per_page")).toBe("50")
  })

  it("drops the all status and page 1", () => {
    const params = new URLSearchParams(
      recipientParams({ range: "24h", status: "all", page: 1, query: " " }, now).slice(1),
    )
    expect(params.has("status")).toBe(false)
    expect(params.has("page")).toBe(false)
    expect(params.has("query")).toBe(false)
  })
})

describe("recipientFailed", () => {
  it("adds hard failures and bounces", () => {
    expect(recipientFailed({ hard_fail: 2, bounced: 3 })).toBe(5)
  })
})

describe("fetchAllPages", () => {
  it("collects every page in order", async () => {
    const fetchPage = vi.fn(async (page: number) => ({
      items: [page * 10, page * 10 + 1],
      totalPages: 3,
    }))
    expect(await fetchAllPages(fetchPage)).toEqual([10, 11, 20, 21, 30, 31])
    expect(fetchPage).toHaveBeenCalledTimes(3)
  })

  it("stops at maxPages", async () => {
    const fetchPage = vi.fn(async (page: number) => ({ items: [page], totalPages: 50 }))
    expect(await fetchAllPages(fetchPage, 2)).toEqual([1, 2])
    expect(fetchPage).toHaveBeenCalledTimes(2)
  })

  it("stops early on an empty page", async () => {
    const fetchPage = vi.fn(async (page: number) => ({
      items: page < 2 ? [page] : [],
      totalPages: 5,
    }))
    expect(await fetchAllPages(fetchPage)).toEqual([1])
    expect(fetchPage).toHaveBeenCalledTimes(2)
  })
})

describe("recipientMessagesParams", () => {
  it("asks for the address's outgoing messages in the same window as the counts", () => {
    const params = new URLSearchParams(
      recipientMessagesParams("Jane+news@example.com", "7d", 2, 20, now).slice(1),
    )
    expect(params.get("scope")).toBe("outgoing")
    expect(params.get("rcpt_to")).toBe("Jane+news@example.com")
    expect(params.get("from")).toBe(recipientWindow("7d", now).from)
    expect(params.get("to")).toBe(recipientWindow("7d", now).to)
    expect(params.get("page")).toBe("2")
    expect(params.get("per_page")).toBe("20")
  })
})
