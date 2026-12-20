"use client"

import Link from "next/link"
import { useQuery } from "@tanstack/react-query"
import { InfoIcon } from "lucide-react"
import { adminApi } from "@/lib/api"
import { trackingOffMessage } from "@/lib/tracking-note"

/// Shown next to open and click numbers while the server does not track
/// them, so a 0 % rate is not read as "nobody opened it".
export function TrackingNote({ org, server }: { org: string; server: string }) {
  const record = useQuery({
    queryKey: ["server", org, server],
    queryFn: () => adminApi.servers(org).get(server),
  })
  const message = record.data ? trackingOffMessage(record.data.server) : null
  if (!message) return null
  return (
    <p className="flex items-start gap-2 text-sm text-muted-foreground">
      <InfoIcon className="mt-0.5 size-4 shrink-0" aria-hidden />
      <span>
        {message}{" "}
        <Link
          href={`/orgs/${org}/servers/${server}/settings`}
          className="underline underline-offset-4 hover:text-foreground"
        >
          Server settings
        </Link>
      </span>
    </p>
  )
}
