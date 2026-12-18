"use client"

// Recipients. The list shows everyone this server sent to in a time window
// (24 hours to 90 days), aggregated and paged by the server API. The detail
// answers "the customer says the mail never arrived": counts per outcome in
// the window, and the messages to this address in the same window, paged,
// with expandable per-delivery SMTP details. Linked from the Messages list and
// the suppression list.

import { useState } from "react"
import Link from "next/link"
import { useRouter } from "next/navigation"
import { keepPreviousData, useQuery } from "@tanstack/react-query"
import {
  ChevronDownIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
  DownloadIcon,
  KeyRoundIcon,
  MailIcon,
  SearchIcon,
} from "lucide-react"
import { formatDate, PageHeader } from "@/components/shared"
import { Page } from "@/components/page"
import { EmptyState } from "@/components/empty-state"
import { DataExportDialog, type ExportColumn } from "@/components/data-export-dialog"
import { MessagePill, messageStatus, statusDotClass } from "@/components/status-pill"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { DataTable, type DataTableColumn } from "@/components/ui/data-table"
import { Input } from "@/components/ui/input"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { cn } from "@/lib/utils"
import { ApiError, serverApi, type Message, type Recipient } from "@/lib/api"
import { relativeTime } from "@/lib/api-p1"
import { recipientHref, useServerMessagingApi } from "@/lib/api-p2"
import {
  DEFAULT_RECIPIENT_RANGE,
  fetchAllPages,
  RECIPIENT_RANGES,
  recipientFailed,
  recipientMessagesParams,
  recipientParams,
  recipientRangeLabel,
  recipientWindow,
  type RecipientRange,
  type RecipientSortKey,
} from "@/lib/recipients"
import { SendMessageButton } from "@/views/server/Messaging"

type Api = ReturnType<typeof serverApi>

/// The time range picker shared by the list and the detail.
function RangeSelect({
  value,
  onChange,
}: {
  value: RecipientRange
  onChange: (value: RecipientRange) => void
}) {
  return (
    <Select value={value} onValueChange={(v) => onChange(v as RecipientRange)}>
      <SelectTrigger size="sm" className="w-40" aria-label="Time range">
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        {RECIPIENT_RANGES.map((r) => (
          <SelectItem key={r.value} value={r.value}>
            {r.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}

/// A recipient's latest status as the same pill the message rows use.
function LatestPill({ status }: { status: string }) {
  return <MessagePill message={{ status, held: status === "Held" }} />
}

// ------------------------------------------------------------ timeline

/// The delivery attempts of one message, fetched lazily when expanded —
/// raw SMTP responses are the proof of delivery.
function DeliveryDetails({ api, id }: { api: Api; id: number }) {
  const deliveries = useQuery({
    queryKey: ["sapi-deliveries", id],
    queryFn: () => api.deliveries(id),
  })
  if (deliveries.isLoading) {
    return <p className="text-xs text-muted-foreground">Loading deliveries…</p>
  }
  if (!deliveries.data || deliveries.data.deliveries.length === 0) {
    return <p className="text-xs text-muted-foreground">No delivery attempts yet.</p>
  }
  return (
    <div className="grid gap-2">
      {deliveries.data.deliveries.map((delivery) => (
        <div key={delivery.id} className="rounded-md border p-2 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <MessagePill message={{ status: delivery.status, held: false }} />
            <span className="text-muted-foreground">{formatDate(delivery.timestamp)}</span>
            {delivery.sent_with_ssl && <Badge variant="outline">TLS</Badge>}
          </div>
          {delivery.details && <p className="mt-1.5">{delivery.details}</p>}
          {delivery.output && (
            <pre className="mt-1.5 overflow-x-auto rounded bg-muted p-2 font-mono">
              {delivery.output}
            </pre>
          )}
        </div>
      ))}
    </div>
  )
}

function TimelineItem({
  api,
  message,
  onOpen,
}: {
  api: Api
  message: Message
  onOpen: () => void
}) {
  const [expanded, setExpanded] = useState(false)
  const status = messageStatus(message)
  return (
    <li className="relative pb-6 pl-6 last:pb-0">
      {/* tone-colored dot on the timeline rail */}
      <span
        className={cn(
          "absolute left-0 top-1.5 size-2.5 -translate-x-1/2 rounded-full ring-4 ring-background",
          statusDotClass(status),
        )}
        aria-hidden
      />
      <div className="flex flex-wrap items-center gap-2">
        <MessagePill message={message} />
        <button
          type="button"
          onClick={onOpen}
          className="text-left text-sm font-medium hover:underline"
        >
          {message.subject ?? `Message #${message.id}`}
        </button>
        <span className="text-xs text-muted-foreground">{formatDate(message.created_at)}</span>
      </div>
      <button
        type="button"
        onClick={() => setExpanded((value) => !value)}
        className="mt-1 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
      >
        {expanded ? (
          <ChevronDownIcon className="size-3.5" />
        ) : (
          <ChevronRightIcon className="size-3.5" />
        )}
        Deliveries
      </button>
      {expanded && (
        <div className="mt-2">
          <DeliveryDetails api={api} id={message.id} />
        </div>
      )}
    </li>
  )
}

// ---------------------------------------------------------------- view

const HISTORY_PAGE_SIZE = 25

export function RecipientDetail({
  org,
  server,
  email,
}: {
  org: string
  server: string
  email: string
}) {
  const { api, isLoading } = useServerMessagingApi(org, server)
  const router = useRouter()
  const [range, setRange] = useState<RecipientRange>(DEFAULT_RECIPIENT_RANGE)
  const [page, setPage] = useState(1)
  // The instant the window ends. Counts and history read the same window, so
  // the history lists exactly the messages the counts are made of. It moves
  // when the range changes.
  const [windowEnd, setWindowEnd] = useState(() => new Date())
  const changeRange = (next: RecipientRange) => {
    setRange(next)
    setWindowEnd(new Date())
    setPage(1)
  }

  // Counts over the window. A 404 means no outgoing message to this address
  // in the window, shown as zeros.
  const summaryQuery = useQuery({
    queryKey: ["recipient-summary", org, server, email, range, windowEnd.getTime()],
    queryFn: async () => {
      const { from, to } = recipientWindow(range, windowEnd)
      const params = `?${new URLSearchParams({ from, to }).toString()}`
      try {
        return (await api!.recipient(email, params)).recipient
      } catch (error) {
        if (error instanceof ApiError && error.status === 404) return null
        throw error
      }
    },
    enabled: api !== null,
  })

  // Every message to exactly this address in the window, newest first, paged.
  const messagesQuery = useQuery({
    queryKey: ["recipient-messages", org, server, email, range, windowEnd.getTime(), page],
    queryFn: () =>
      api!.messages(recipientMessagesParams(email, range, page, HISTORY_PAGE_SIZE, windowEnd)),
    enabled: api !== null,
    placeholderData: keepPreviousData,
  })
  const messages = messagesQuery.data?.messages ?? []
  const pagination = messagesQuery.data?.pagination

  const summary = summaryQuery.data
  const kpis: [string, number | undefined][] = [
    ["Messages", summary === null ? 0 : summary?.messages],
    ["Delivered", summary === null ? 0 : summary?.sent],
    ["Failed", summary === null ? 0 : summary && recipientFailed(summary)],
    ["Held", summary === null ? 0 : summary?.held],
    ["Opens", summary === null ? 0 : summary?.opens],
    ["Clicks", summary === null ? 0 : summary?.clicks],
  ]

  return (
    <Page
      header={
        <PageHeader
          className="mb-0 items-start"
          backHref={`/orgs/${org}/servers/${server}/recipients`}
          backLabel="Recipients"
          title={email}
          description="Delivery history of this address on this server."
          action={
            <SendMessageButton
              org={org}
              server={server}
              variant="outline"
              size="sm"
              defaultTo={email}
            />
          }
        />
      }
    >
      <div className="space-y-4">
      {!api && !isLoading ? (
        <EmptyState
          icon={KeyRoundIcon}
          title="Connect an API credential"
          description="Recipient history talks to the server's own API. Create an API credential first, then come back here."
          action={{
            label: "Create API credential",
            href: `/orgs/${org}/servers/${server}/credentials`,
          }}
        />
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <RangeSelect value={range} onChange={changeRange} />
            <span className="text-sm text-muted-foreground">
              Counts and history for messages sent in the {recipientRangeLabel(range).toLowerCase()}.
            </span>
          </div>
          <div className="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-6">
            {kpis.map(([label, value]) => (
              <Card key={label}>
                <CardContent className="p-4">
                  <p className="text-xs text-muted-foreground">{label}</p>
                  <p className="text-2xl font-semibold tabular-nums">
                    {value === undefined ? "–" : value.toLocaleString()}
                  </p>
                </CardContent>
              </Card>
            ))}
          </div>

          <div className="flex flex-wrap items-baseline justify-between gap-2 pt-2">
            <h2 className="text-sm font-medium">Messages to this address</h2>
            {pagination && pagination.total > 0 && (
              <span className="text-sm text-muted-foreground tabular-nums">
                {pagination.total.toLocaleString()} message{pagination.total === 1 ? "" : "s"},
                newest first
              </span>
            )}
          </div>

          {messagesQuery.isLoading || isLoading ? (
            <p className="text-sm text-muted-foreground">Loading history…</p>
          ) : messages.length === 0 ? (
            <EmptyState
              icon={MailIcon}
              title="No messages to this address"
              description={`This server sent nothing to this recipient in the ${recipientRangeLabel(range).toLowerCase()}.`}
            >
              <SendMessageButton org={org} server={server} variant="outline" defaultTo={email} />
            </EmptyState>
          ) : (
            api && (
              <>
                <ol
                  className={cn(
                    "relative ml-1.5 border-l",
                    messagesQuery.isPlaceholderData && "opacity-60",
                  )}
                >
                  {messages.map((message) => (
                    <TimelineItem
                      key={message.id}
                      api={api}
                      message={message}
                      onOpen={() =>
                        router.push(`/orgs/${org}/servers/${server}/messaging/${message.id}`)
                      }
                    />
                  ))}
                </ol>
                {pagination && pagination.total_pages > 1 && (
                  <div className="flex items-center justify-end gap-2 text-sm text-muted-foreground">
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => setPage((p) => Math.max(1, p - 1))}
                      disabled={page <= 1}
                    >
                      <ChevronLeftIcon className="size-4" /> Newer
                    </Button>
                    <span className="tabular-nums">
                      Page {page} of {pagination.total_pages}
                    </span>
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={() => setPage((p) => p + 1)}
                      disabled={page >= pagination.total_pages}
                    >
                      Older <ChevronRightIcon className="size-4" />
                    </Button>
                  </div>
                )}
              </>
            )
          )}
        </>
      )}
      </div>
    </Page>
  )
}

// ---------------------------------------------------------------- list

const STATUS_FILTERS = [
  { value: "all", label: "Any last status" },
  { value: "Sent", label: "Delivered" },
  { value: "Pending", label: "Queued" },
  { value: "Held", label: "Held" },
  { value: "SoftFail", label: "Soft fail" },
  { value: "HardFail", label: "Hard fail" },
  { value: "Bounced", label: "Bounced" },
]

/// Column ids that sort on the server, and the API sort they map to.
const SORT_BY_COLUMN: Record<string, RecipientSortKey> = {
  messages: "messages",
  last: "last_activity",
}

const EXPORT_PAGE_SIZE = 100

/// The standalone Recipients view (its own sidebar item, after Messaging):
/// the distinct addresses this server sent to in a time window, with counts
/// per outcome, the latest status and the last activity. The server
/// aggregates, sorts and pages; each row opens the recipient detail.
export function RecipientsList({ org, server }: { org: string; server: string }) {
  const { api, isLoading } = useServerMessagingApi(org, server)
  const [exportOpen, setExportOpen] = useState(false)
  const [range, setRange] = useState<RecipientRange>(DEFAULT_RECIPIENT_RANGE)
  const [query, setQuery] = useState("")
  const [status, setStatus] = useState("all")
  const [sortColumn, setSortColumn] = useState<keyof typeof SORT_BY_COLUMN>("last")
  const [pagination, setPagination] = useState({ pageIndex: 0, pageSize: 20 })
  const sort = SORT_BY_COLUMN[sortColumn]

  // Any filter change starts again at the first page.
  const firstPage = () => setPagination((p) => ({ ...p, pageIndex: 0 }))

  const listQuery = useQuery({
    queryKey: [
      "recipients-list",
      org,
      server,
      range,
      query.trim(),
      status,
      sort,
      pagination.pageIndex,
      pagination.pageSize,
    ],
    // The window is computed when the request runs, so the cache key holds
    // the range rather than a moving instant.
    queryFn: () =>
      api!.recipients(
        recipientParams(
          {
            range,
            query,
            status,
            sort,
            page: pagination.pageIndex + 1,
            perPage: pagination.pageSize,
          },
          new Date(),
        ),
      ),
    enabled: api !== null,
    placeholderData: keepPreviousData,
  })
  const rows = listQuery.data?.recipients ?? []
  const totals = listQuery.data?.totals

  // Export the whole filtered result, not only the visible page.
  const loadAllRows = () => {
    const now = new Date()
    return fetchAllPages(async (page) => {
      const data = await api!.recipients(
        recipientParams({ range, query, status, sort, page, perPage: EXPORT_PAGE_SIZE }, now),
      )
      return { items: data.recipients, totalPages: data.pagination.total_pages }
    })
  }

  const count = (key: keyof Recipient, header: string): DataTableColumn<Recipient> => ({
    id: key,
    header,
    enableSorting: false,
    accessorFn: (r) => r[key],
    cell: ({ row }) => (
      <span className="tabular-nums">{Number(row.original[key]).toLocaleString()}</span>
    ),
  })

  const columns: DataTableColumn<Recipient>[] = [
    {
      id: "address",
      header: "Recipient",
      enableSorting: false,
      accessorFn: (r) => r.address,
      cell: ({ row }) => (
        <Link
          href={recipientHref(org, server, row.original.address)}
          className="block max-w-[26rem] truncate font-medium transition-colors group-hover:text-primary hover:underline"
        >
          {row.original.address}
        </Link>
      ),
    },
    {
      id: "messages",
      header: "Messages",
      accessorFn: (r) => r.messages,
      cell: ({ row }) => (
        <span className="tabular-nums">{row.original.messages.toLocaleString()}</span>
      ),
    },
    count("sent", "Delivered"),
    {
      id: "failed",
      header: "Failed",
      enableSorting: false,
      accessorFn: (r) => recipientFailed(r),
      cell: ({ row }) => (
        <span className="tabular-nums">{recipientFailed(row.original).toLocaleString()}</span>
      ),
    },
    count("soft_fail", "Soft fail"),
    count("held", "Held"),
    count("opens", "Opens"),
    count("clicks", "Clicks"),
    {
      id: "status",
      header: "Last status",
      enableSorting: false,
      accessorFn: (r) => r.latest_status,
      cell: ({ row }) => <LatestPill status={row.original.latest_status} />,
    },
    {
      id: "last",
      header: "Last activity",
      accessorFn: (r) => r.last_message_at,
      cell: ({ row }) => (
        <span
          className="whitespace-nowrap text-muted-foreground"
          title={formatDate(row.original.last_message_at)}
        >
          {relativeTime(row.original.last_message_at)}
        </span>
      ),
    },
  ]

  const exportColumns: ExportColumn<Recipient>[] = [
    { key: "address", label: "Recipient", accessor: (r) => r.address },
    { key: "messages", label: "Messages", accessor: (r) => r.messages },
    { key: "sent", label: "Delivered", accessor: (r) => r.sent },
    { key: "pending", label: "Queued", accessor: (r) => r.pending },
    { key: "held", label: "Held", accessor: (r) => r.held },
    { key: "soft_fail", label: "Soft fail", accessor: (r) => r.soft_fail },
    { key: "hard_fail", label: "Hard fail", accessor: (r) => r.hard_fail },
    { key: "bounced", label: "Bounced", accessor: (r) => r.bounced },
    { key: "opens", label: "Opens", accessor: (r) => r.opens },
    { key: "clicks", label: "Clicks", accessor: (r) => r.clicks },
    { key: "latest_status", label: "Last status", accessor: (r) => r.latest_status },
    { key: "first_message_at", label: "First message", accessor: (r) => r.first_message_at },
    { key: "last_message_at", label: "Last activity", accessor: (r) => r.last_message_at },
  ]

  const description = totals
    ? `${totals.recipients.toLocaleString()} recipient${totals.recipients === 1 ? "" : "s"} and ${totals.messages.toLocaleString()} message${totals.messages === 1 ? "" : "s"} in the ${recipientRangeLabel(range).toLowerCase()}.`
    : "Everyone this server sent to, with their latest delivery status."

  return (
    <Page
      variant="fill"
      header={
        <PageHeader
          title="Recipients"
          description={description}
          className="mb-0"
          action={
            <Button
              variant="outline"
              size="sm"
              onClick={() => setExportOpen(true)}
              disabled={!totals || totals.recipients === 0}
            >
              <DownloadIcon className="size-4" /> Export
            </Button>
          }
        />
      }
    >
      <DataExportDialog
        open={exportOpen}
        onOpenChange={setExportOpen}
        title="Export recipients"
        description={`Download all ${(totals?.recipients ?? 0).toLocaleString()} recipients that match the current filters, in the ${recipientRangeLabel(range).toLowerCase()}.`}
        filename={`recipients-${server}-${range}`}
        columns={exportColumns}
        loadRows={loadAllRows}
        rowCount={totals?.recipients ?? 0}
      />
      {!api && !isLoading ? (
        <EmptyState
          icon={KeyRoundIcon}
          title="Connect an API credential"
          description="The recipient list talks to the server's own API. Create an API credential first, then come back here."
          action={{
            label: "Create API credential",
            href: `/orgs/${org}/servers/${server}/credentials`,
          }}
        />
      ) : (
        <div className="flex min-h-0 flex-1 flex-col">
          <div className="mb-3 flex shrink-0 flex-wrap items-center gap-2">
            <div className="relative w-full md:w-1/3">
              <SearchIcon className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground" />
              <Input
                className="h-8 pl-9"
                placeholder="Search recipients…"
                value={query}
                onChange={(e) => {
                  setQuery(e.target.value)
                  firstPage()
                }}
              />
            </div>
            <RangeSelect
              value={range}
              onChange={(value) => {
                setRange(value)
                firstPage()
              }}
            />
            <Select
              value={status}
              onValueChange={(value) => {
                setStatus(value)
                firstPage()
              }}
            >
              <SelectTrigger size="sm" className="w-40" aria-label="Last status">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {STATUS_FILTERS.map((s) => (
                  <SelectItem key={s.value} value={s.value}>
                    {s.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <DataTable
            columns={columns}
            data={rows}
            loading={listQuery.isLoading || isLoading}
            fillHeight
            searchable={false}
            emptyText={
              query || status !== "all"
                ? "No recipients match these filters."
                : `No messages sent in the ${recipientRangeLabel(range).toLowerCase()}.`
            }
            getRowId={(r) => r.address.toLowerCase()}
            manual={{
              rowCount: totals?.recipients ?? 0,
              pagination,
              onPaginationChange: (next) =>
                setPagination(
                  next.pageSize !== pagination.pageSize ? { ...next, pageIndex: 0 } : next,
                ),
              sorting: [{ id: sortColumn, desc: true }],
              onSortingChange: (next) => {
                const id = next[0]?.id
                if (id && id in SORT_BY_COLUMN) {
                  setSortColumn(id as keyof typeof SORT_BY_COLUMN)
                  firstPage()
                }
              },
            }}
          />
        </div>
      )}
    </Page>
  )
}
