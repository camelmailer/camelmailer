import { describe, expect, it } from "vitest"
import { trackingOffMessage } from "./tracking-note"

describe("trackingOffMessage", () => {
  it("says nothing while both are tracked", () => {
    expect(trackingOffMessage({ track_opens: true, track_clicks: true })).toBeNull()
  })

  it("names exactly what is off", () => {
    expect(trackingOffMessage({ track_opens: false, track_clicks: false })).toMatch(
      /^Open and click tracking is off/,
    )
    expect(trackingOffMessage({ track_opens: true, track_clicks: false })).toMatch(
      /^Click tracking is off/,
    )
    expect(trackingOffMessage({ track_opens: false, track_clicks: true })).toMatch(
      /^Open tracking is off/,
    )
  })
})
