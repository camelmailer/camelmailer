/// What the dashboard says where opens and clicks are shown while the server
/// does not track them; `null` when both are tracked.
export function trackingOffMessage(server: {
  track_opens: boolean
  track_clicks: boolean
}): string | null {
  if (server.track_opens && server.track_clicks) return null
  if (!server.track_opens && !server.track_clicks) {
    return "Open and click tracking is off for this server. New mail records no opens or clicks."
  }
  return server.track_opens
    ? "Click tracking is off for this server. New mail records no clicks."
    : "Open tracking is off for this server. New mail records no opens."
}
