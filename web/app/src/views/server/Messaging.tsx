"use client"

// Messaging: everything that talks to the per-server API
// (`X-Server-API-Key`). The key is picked from the server's API
// credentials — no credential, no messaging.

import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react"
import Link from "next/link"
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { useRouter } from "next/navigation"
import {
  BanIcon,
  ChevronRightIcon,
  CircleCheckIcon,
  DownloadIcon,
  FileTextIcon,
  InboxIcon,
  KeyRoundIcon,
  LayersIcon,
  MailIcon,
  MegaphoneIcon,
  MoreVerticalIcon,
  PlusIcon,
  RefreshCwIcon,
  ScrollTextIcon,
  SearchIcon,
  SendIcon,
  Share2Icon,
  SparklesIcon,
  SendHorizontalIcon,
  Trash2Icon,
  TriangleAlertIcon,
  UploadIcon,
} from "lucide-react"
import { toast } from "sonner"
import { ConfirmDialog, CopyButton, formatDate, PageHeader } from "@/components/shared"
import { EmptyState } from "@/components/empty-state"
import { FormDialog } from "@/components/form-dialog"
import { DataExportDialog, type ExportColumn } from "@/components/data-export-dialog"
import {
  DataImportDialog,
  runRowImport,
  type ImportColumn,
} from "@/components/data-import-dialog"
import { MessagePill } from "@/components/status-pill"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { DataTable, type DataTableColumn } from "@/components/ui/data-table"
import { Page } from "@/components/page"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/components/ui/tooltip"
import { useAuth } from "@/lib/auth"
import { Switch } from "@/components/ui/switch"
import { Skeleton } from "@/components/ui/skeleton"
import { ChartContainer, type ChartConfig } from "@/components/ui/chart"
import { Cell, Pie, PieChart } from "recharts"
import { cn } from "@/lib/utils"
import {
  adminApi,
  ApiError,
  messagingAuth,
  serverApi,
  type CampaignWithStream,
  type InsightCheck,
  type Layout,
  type Message,
  type Stream,
  type Subscription,
  type Template,
} from "@/lib/api"
import {
  httpStatusPillClass,
  parseRawEmail,
  relativeTime,
  serverApiP1,
  type ApiRequestEntry,
  type ParsedEmail,
} from "@/lib/api-p1"
import { downloadFile, recipientHref } from "@/lib/api-p2"
import {
  extractVariables,
  renderMustache,
  sampleModel,
  sampleValue,
  TEMPLATE_LIBRARY,
  type LibraryTemplate,
} from "@/lib/api-p3"
import { StatusPill } from "@/components/status-pill"
import { SAMPLE_BODY } from "./layout-blocks"
import { useOrgParams } from "@/lib/params"
import {
  actionApplies,
  applicableIds,
  BULK_MESSAGE_LIMIT,
  bulkSummary,
  canChangeMessages,
  filterActionsFor,
  runFilterAction,
  VIEWER_ACTION_HINT,
  type BulkMessageAction,
} from "@/lib/message-bulk"

function errorToast(err: unknown, fallback: string) {
  toast.error(err instanceof ApiError ? err.message : fallback)
}

/// Whether the signed-in user may retry, release, cancel or delete messages
/// of `org`'s servers: members and above. Viewers may not; the server
/// refuses them too, this only keeps the buttons honest.
function useCanChangeMessages(org: string): boolean {
  const { me } = useAuth()
  if (!me) return false
  if (me.user.admin) return true
  return canChangeMessages(me.memberships.find((m) => m.organization.permalink === org)?.role)
}

/// A message action button that a viewer sees disabled, with a tooltip
/// saying why.
function MessageActionButton({
  allowed,
  ...props
}: ComponentProps<typeof Button> & { allowed: boolean }) {
  if (allowed) return <Button {...props} />
  return (
    <TooltipProvider>
      <Tooltip>
        <TooltipTrigger asChild>
          <span tabIndex={0} className="inline-flex">
            <Button {...props} disabled onClick={undefined} />
          </span>
        </TooltipTrigger>
        <TooltipContent>{VIEWER_ACTION_HINT}</TooltipContent>
      </Tooltip>
    </TooltipProvider>
  )
}

/// A lifecycle event pill using the shared color semantics (no
/// status-pill.tsx component — classes on the existing Badge).
type Api = ReturnType<typeof serverApi>

// ---------------------------------------------------------------- send

// The Messaging landing page: the activity list, with a "Send a message"
// CTA (top-right) that opens the send form in a dialog.
export function MessagingHome({ api }: { api: Api }) {
  const { org, server } = useOrgParams()
  return (
    <Page
      variant="fill"
      header={
        <PageHeader
          title="Messaging"
          description="Every message this server has sent and received."
          action={<SendMessageButton org={org} server={server} />}
          className="mb-0"
        />
      }
    >
      <Messages api={api} />
    </Page>
  )
}

// A self-contained "Send a message" launcher: the button plus the send
// form in a dialog — the same lightbox on every server screen. It brings
// its own messaging API context, so it drops in anywhere (the Messaging
// page, an empty state, a recipient view) given just org + server.
export function SendMessageButton({
  org,
  server,
  variant,
  size = "sm",
  className,
  label = "Send a message",
  defaultTo,
}: {
  org: string
  server: string
  variant?: ComponentProps<typeof Button>["variant"]
  size?: ComponentProps<typeof Button>["size"]
  className?: string
  label?: ReactNode
  defaultTo?: string
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button
        variant={variant}
        size={size}
        className={className}
        onClick={() => setOpen(true)}
      >
        <SendIcon className="size-4" /> {label}
      </Button>
      <SendMessageDialog
        org={org}
        server={server}
        open={open}
        onOpenChange={setOpen}
        defaultTo={defaultTo}
      />
    </>
  )
}

// The send form in a dialog, controlled by the caller. Self-contained:
// wraps the form in its own messaging API context so it needs no wiring.
// `defaultTo` pre-fills the recipient (e.g. opened from a recipient view).
export function SendMessageDialog({
  org,
  server,
  open,
  onOpenChange,
  defaultTo,
}: {
  org: string
  server: string
  open: boolean
  onOpenChange: (open: boolean) => void
  defaultTo?: string
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[85vh] overflow-y-auto sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Send a message</DialogTitle>
        </DialogHeader>
        <MessagingApiProvider org={org} server={server}>
          <SendBound
            org={org}
            server={server}
            defaultTo={defaultTo}
            onSent={() => onOpenChange(false)}
          />
        </MessagingApiProvider>
      </DialogContent>
    </Dialog>
  )
}

function SendBound({
  org,
  server,
  defaultTo,
  onSent,
}: {
  org: string
  server: string
  defaultTo?: string
  onSent?: () => void
}) {
  const api = useMessagingApi()
  return <Send api={api} org={org} server={server} defaultTo={defaultTo} onSent={onSent} />
}

// A message has settled once it is delivered, held, or has failed —
// until then the delivery flow keeps polling.
function messageTerminal(message: Message | undefined): boolean {
  if (!message) return false
  if (message.held) return true
  if (message.status === "Sent") return true
  return (
    message.status === "Bounced" || message.status === "HardFail" || message.bounce === true
  )
}

// The post-send view inside the dialog: instead of closing, we show what
// happened to the message — the recipients it went to, and each delivery
// attempt as the worker processes it, including the failure reason if the
// receiving server rejected it. Polls until the message settles.
function SentFlow({
  api,
  org,
  server,
  messageId,
  recipients,
  onReset,
  onClose,
}: {
  api: Api
  org: string
  server: string
  messageId: number
  recipients: string[]
  onReset: () => void
  onClose?: () => void
}) {
  const messageQuery = useQuery({
    queryKey: ["sapi-message", messageId],
    queryFn: () => api.message(messageId),
    refetchInterval: (query) =>
      messageTerminal(query.state.data?.message) ? false : 2500,
  })
  const message = messageQuery.data?.message
  const isDelivered = !!message && message.status === "Sent" && !message.held
  const isFailed =
    !!message &&
    (message.status === "Bounced" || message.status === "HardFail" || message.bounce === true)
  const isHeld = message?.held === true
  const isTerminal = isDelivered || isFailed || isHeld

  const deliveriesQuery = useQuery({
    queryKey: ["sapi-deliveries", messageId],
    queryFn: () => api.deliveries(messageId),
    refetchInterval: isTerminal ? false : 2500,
  })
  const deliveries = deliveriesQuery.data?.deliveries ?? []

  const tone = isFailed ? "failed" : isDelivered ? "ok" : isHeld ? "held" : "pending"
  const StatusIcon = tone === "ok" ? CircleCheckIcon : tone === "pending" ? RefreshCwIcon : TriangleAlertIcon
  const iconClass =
    tone === "ok"
      ? "text-emerald-600"
      : tone === "failed"
        ? "text-red-600"
        : tone === "held"
          ? "text-amber-600"
          : "text-muted-foreground animate-spin"
  const headline =
    tone === "ok"
      ? "Message delivered"
      : tone === "failed"
        ? "Delivery failed"
        : tone === "held"
          ? "Held for review"
          : "Message queued"
  const subline =
    tone === "ok"
      ? "The receiving server accepted the message."
      : tone === "failed"
        ? "The receiving server rejected the message — see the attempt below."
        : tone === "held"
          ? "The message was held and needs review before it can be delivered."
          : "Queued for delivery. This updates automatically as it goes out."

  return (
    <div className="grid min-w-0 gap-4">
      <div className="flex items-start gap-3 rounded-lg border p-4">
        <StatusIcon className={cn("mt-0.5 size-5 shrink-0", iconClass)} />
        <div className="min-w-0">
          <p className="font-medium">{headline}</p>
          <p className="text-sm text-muted-foreground">{subline}</p>
        </div>
      </div>

      {recipients.length > 0 && (
        <div className="grid gap-2">
          <Label>Recipients</Label>
          <ul className="grid gap-1.5">
            {recipients.map((address) => (
              <li key={address} className="flex items-center justify-between gap-2 text-sm">
                <span className="truncate">{address}</span>
                {message ? (
                  <MessagePill message={message} />
                ) : (
                  <Badge variant="outline">Queued</Badge>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      <div className="grid gap-2">
        <div className="flex items-center gap-2">
          <Label>Delivery attempts</Label>
          {!isTerminal && (
            <RefreshCwIcon className="size-3.5 animate-spin text-muted-foreground" />
          )}
        </div>
        {deliveries.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            {isTerminal
              ? "No delivery attempts were recorded."
              : "Waiting for the delivery worker to pick this up…"}
          </p>
        ) : (
          <div className="grid gap-2">
            {deliveries.map((delivery) => (
              <div key={delivery.id} className="min-w-0 rounded-md border p-2 text-xs">
                <div className="flex flex-wrap items-center gap-2">
                  <MessagePill message={{ status: delivery.status, held: false }} />
                  <span className="text-muted-foreground">{formatDate(delivery.timestamp)}</span>
                  {delivery.sent_with_ssl && <Badge variant="outline">TLS</Badge>}
                </div>
                {delivery.details && <p className="mt-1.5">{delivery.details}</p>}
                {delivery.output && (
                  <pre className="mt-1.5 overflow-x-auto rounded bg-muted p-2 font-mono whitespace-pre-wrap break-all">
                    {delivery.output}
                  </pre>
                )}
              </div>
            ))}
          </div>
        )}
      </div>

      <div className="flex items-center gap-2">
        <Button variant="outline" onClick={onReset}>
          <SendIcon className="size-4" /> Send another
        </Button>
        <Button asChild variant="ghost">
          <Link href={`/orgs/${org}/servers/${server}/messaging/${messageId}`}>View details</Link>
        </Button>
        {onClose && (
          <Button className="ml-auto" onClick={onClose}>
            Done
          </Button>
        )}
      </div>
    </div>
  )
}

export function Send({
  api,
  org,
  server,
  defaultTo = "",
  onSent,
}: {
  api: Api
  org: string
  server: string
  defaultTo?: string
  onSent?: () => void
}) {
  // You can only send from a verified identity: a confirmed sender
  // address, or any local part on a verified domain.
  const senders = useQuery({
    queryKey: ["senders", org, server],
    queryFn: () => adminApi.senderAddresses(org, server).list(),
  })
  const domainsQuery = useQuery({
    queryKey: ["domains", org, server],
    queryFn: () => adminApi.domains(org, server).list(),
  })
  const confirmedSenders = (senders.data?.sender_addresses ?? []).filter(
    (s) => s.verified || s.status === "confirmed",
  )
  const verifiedDomains = (domainsQuery.data?.domains ?? []).filter((d) => d.verified)

  // The From picker holds either `addr:<email>` (a ready-made sender
  // address) or `domain:<name>` (compose a custom local part on a
  // verified domain); `from` is derived from the two.
  const [fromChoice, setFromChoice] = useState("")
  const [fromLocal, setFromLocal] = useState("")
  const fromDomain = fromChoice.startsWith("domain:") ? fromChoice.slice("domain:".length) : null
  const from = fromChoice.startsWith("addr:")
    ? fromChoice.slice("addr:".length)
    : fromDomain && fromLocal.trim()
      ? `${fromLocal.trim()}@${fromDomain}`
      : ""

  const [to, setTo] = useState(defaultTo)
  const [subject, setSubject] = useState("")
  const [textBody, setTextBody] = useState("")
  const [htmlBody, setHtmlBody] = useState("")
  const [htmlMode, setHtmlMode] = useState(false)

  const [templatePermalink, setTemplatePermalink] = useState("none")
  const templates = useQuery({ queryKey: ["sapi-templates"], queryFn: api.templates.list })
  const activeTemplate = templates.data?.templates.find((t) => t.permalink === templatePermalink)
  const templateVars = useMemo(
    () =>
      activeTemplate
        ? extractVariables(
            activeTemplate.subject,
            activeTemplate.html_body,
            activeTemplate.text_body,
          )
        : [],
    [activeTemplate],
  )

  // The template model, filled through one form field per variable — or
  // as raw JSON in expert mode.
  const [modelFields, setModelFields] = useState<Record<string, string>>({})
  const [expertModel, setExpertModel] = useState(false)
  const [modelJson, setModelJson] = useState("{}")

  // Picking a template starts from a clean model. Both callers go through
  // here, so the reset lives with the event that causes it.
  function chooseTemplate(permalink: string) {
    setTemplatePermalink(permalink)
    setModelFields({})
    setExpertModel(false)
    setModelJson("{}")
  }

  // Toggling expert mode carries the values across: fields → JSON on the
  // way in, best-effort JSON → fields on the way out.
  function toggleExpertModel(on: boolean) {
    if (on) {
      setModelJson(JSON.stringify(modelFields, null, 2))
    } else {
      try {
        const parsed = JSON.parse(modelJson || "{}")
        if (parsed && typeof parsed === "object") {
          setModelFields(
            Object.fromEntries(
              Object.entries(parsed as Record<string, unknown>).map(([k, v]) => [
                k,
                typeof v === "string" ? v : JSON.stringify(v),
              ]),
            ),
          )
        }
      } catch {
        // Unparseable JSON — keep the fields as they were.
      }
    }
    setExpertModel(on)
  }

  // After a successful send we keep the dialog open and switch to the
  // delivery flow (below) instead of closing.
  const queryClient = useQueryClient()
  const [sent, setSent] = useState<{ messageId: number; recipients: string[] } | null>(null)

  const send = useMutation({
    mutationFn: async () => {
      const recipients = to.split(",").map((address) => address.trim()).filter(Boolean)
      if (templatePermalink !== "none") {
        let model: unknown = modelFields
        if (expertModel) {
          try {
            model = JSON.parse(modelJson || "{}")
          } catch {
            throw new ApiError("ValidationError", "The template model is not valid JSON", 422)
          }
        }
        return api.sendWithTemplate({
          from,
          to: recipients,
          template: templatePermalink,
          template_model: model,
        })
      }
      return api.send({
        from,
        to: recipients,
        subject,
        ...(textBody ? { text_body: textBody } : {}),
        ...(htmlMode && htmlBody ? { html_body: htmlBody } : {}),
      })
    },
    onSuccess: (data) => {
      const messageId = (data as { message_id: number }).message_id
      const recipients = to.split(",").map((address) => address.trim()).filter(Boolean)
      setSent({ messageId, recipients })
      toast.success("Message queued")
      // The activity list, recipient history and stats behind the dialog
      // are now stale — refresh them so the new message shows up.
      queryClient.invalidateQueries({ queryKey: ["sapi-messages"] })
      queryClient.invalidateQueries({ queryKey: ["recipient-messages"] })
      queryClient.invalidateQueries({ queryKey: ["sapi-stats"] })
    },
    onError: (err) => errorToast(err, "Sending failed"),
  })

  const identityLoading = senders.isLoading || domainsQuery.isLoading
  const hasIdentity = confirmedSenders.length > 0 || verifiedDomains.length > 0
  const canSend = from.includes("@") && to.includes("@")

  // Sent: hand off to the live delivery flow.
  if (sent) {
    return (
      <SentFlow
        api={api}
        org={org}
        server={server}
        messageId={sent.messageId}
        recipients={sent.recipients}
        onClose={onSent}
        onReset={() => {
          setSent(null)
          setTo("")
          setSubject("")
          setTextBody("")
          setHtmlBody("")
          setHtmlMode(false)
          chooseTemplate("none")
        }}
      />
    )
  }

  return (
    <div className="grid gap-4">
      {!hasIdentity && !identityLoading && (
        <p className="rounded-md border border-dashed p-3 text-sm text-muted-foreground">
          You need a verified domain or sender address before you can send.{" "}
          <Link
            href={`/orgs/${org}/servers/${server}/domains`}
            className="font-medium text-foreground underline underline-offset-2"
          >
            Verify a domain
          </Link>
          .
        </p>
      )}

      <div className="grid gap-2">
        <Label>From</Label>
        <Select
          value={fromChoice}
          onValueChange={(value) => {
            setFromChoice(value)
            setFromLocal("")
          }}
        >
          <SelectTrigger>
            <SelectValue placeholder="Choose a verified address" />
          </SelectTrigger>
          <SelectContent>
            {confirmedSenders.map((sender) => (
              <SelectItem key={`addr:${sender.email_address}`} value={`addr:${sender.email_address}`}>
                {sender.email_address}
              </SelectItem>
            ))}
            {verifiedDomains.map((domain) => (
              <SelectItem key={`domain:${domain.name}`} value={`domain:${domain.name}`}>
                Custom address on @{domain.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {fromDomain && (
          <div className="flex items-center gap-2">
            <Input
              value={fromLocal}
              onChange={(e) => setFromLocal(e.target.value)}
              placeholder="hello"
              className="max-w-[12rem]"
            />
            <span className="text-sm text-muted-foreground">@{fromDomain}</span>
          </div>
        )}
      </div>

      <div className="grid gap-2">
        <Label>To</Label>
        <Input
          value={to}
          onChange={(e) => setTo(e.target.value)}
          placeholder="recipient@example.com, another@example.com"
        />
        <p className="text-xs text-muted-foreground">Separate multiple recipients with commas.</p>
      </div>

      <div className="grid gap-2">
        <Label>Template</Label>
        <Select value={templatePermalink} onValueChange={chooseTemplate}>
          <SelectTrigger>
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="none">No template — compose below</SelectItem>
            {templates.data?.templates
              .filter((template) => !template.archived)
              .map((template) => (
                <SelectItem key={template.id} value={template.permalink}>
                  {template.name}
                </SelectItem>
              ))}
          </SelectContent>
        </Select>
      </div>

      {templatePermalink === "none" ? (
        <>
          <div className="grid gap-2">
            <Label>Subject</Label>
            <Input value={subject} onChange={(e) => setSubject(e.target.value)} />
          </div>
          <div className="grid gap-2">
            <Label>Text body</Label>
            <Textarea rows={6} value={textBody} onChange={(e) => setTextBody(e.target.value)} />
          </div>
          <div className="flex items-center justify-between rounded-md border p-3">
            <div className="grid gap-0.5">
              <Label htmlFor="html-mode">Send HTML email (expert mode)</Label>
              <p className="text-xs text-muted-foreground">
                Add a hand-written HTML body alongside the plain text.
              </p>
            </div>
            <Switch id="html-mode" checked={htmlMode} onCheckedChange={setHtmlMode} />
          </div>
          {htmlMode && (
            <div className="grid gap-2">
              <Label>HTML body</Label>
              <Textarea
                rows={8}
                value={htmlBody}
                onChange={(e) => setHtmlBody(e.target.value)}
                className="font-mono text-xs"
              />
            </div>
          )}
        </>
      ) : (
        <div className="grid gap-3">
          <div className="flex items-center justify-between">
            <Label>Template variables</Label>
            <label className="flex items-center gap-2 text-xs text-muted-foreground">
              Edit as JSON (expert mode)
              <Switch checked={expertModel} onCheckedChange={toggleExpertModel} />
            </label>
          </div>
          {expertModel ? (
            <Textarea
              rows={8}
              value={modelJson}
              onChange={(e) => setModelJson(e.target.value)}
              className="font-mono text-xs"
            />
          ) : templateVars.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              This template has no variables — nothing to fill in.
            </p>
          ) : (
            <div className="grid gap-3">
              {templateVars.map((name) => (
                <div key={name} className="grid gap-1.5">
                  <Label className="font-mono text-xs">{`{{ ${name} }}`}</Label>
                  <Input
                    value={modelFields[name] ?? ""}
                    onChange={(e) =>
                      setModelFields((prev) => ({ ...prev, [name]: e.target.value }))
                    }
                    placeholder={sampleValue(name)}
                  />
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      <Button
        className="justify-self-start"
        onClick={() => send.mutate()}
        disabled={send.isPending || !canSend}
      >
        {send.isPending ? "Sending…" : "Send message"}
      </Button>
    </div>
  )
}

// ------------------------------------------------------------ messages

const SHARE_EXPIRY_OPTIONS = [
  { value: "24", label: "24 hours" },
  { value: "48", label: "48 hours" },
  { value: "168", label: "7 days" },
]

/// "Share" (kebab action of the message detail): pick an expiry, generate
/// the public link, copy it. The URL is shown exactly once.
function ShareDialog({ api, id, onClose }: { api: Api; id: number; onClose: () => void }) {
  const [expiry, setExpiry] = useState("48")
  const [result, setResult] = useState<{ url: string; expires_at: string } | null>(null)

  const generate = useMutation({
    mutationFn: () => api.share(id, Number(expiry)),
    onSuccess: (share) => setResult(share),
    onError: (err) => errorToast(err, "Could not create the share link"),
  })

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Share message #{id}</DialogTitle>
        </DialogHeader>
        <p className="text-sm text-muted-foreground">
          Anyone with the link can view this message, including its content and
          delivery timeline, until the link expires. No account is needed.
        </p>
        {result ? (
          <div className="grid gap-2">
            <Label>Share link</Label>
            <div className="flex items-center gap-2">
              <code className="min-w-0 flex-1 break-all rounded bg-muted px-2 py-1 text-xs">
                {result.url}
              </code>
              <CopyButton value={result.url} />
            </div>
            <p className="text-xs text-muted-foreground">
              Expires {formatDate(result.expires_at)}.
            </p>
          </div>
        ) : (
          <div className="grid gap-2">
            <Label>Link expires after</Label>
            <Select value={expiry} onValueChange={setExpiry}>
              <SelectTrigger className="w-40">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {SHARE_EXPIRY_OPTIONS.map((option) => (
                  <SelectItem key={option.value} value={option.value}>
                    {option.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            {result ? "Done" : "Cancel"}
          </Button>
          {!result && (
            <Button onClick={() => generate.mutate()} disabled={generate.isPending}>
              {generate.isPending ? "Generating…" : "Generate link"}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/// One deliverability check as an expandable row (title always shown, the
/// coaching detail behind a disclosure). Warnings default to open so the
/// actionable advice is visible without a click.
function InsightRow({ check }: { check: InsightCheck }) {
  const warn = check.status === "warning"
  const [open, setOpen] = useState(warn)
  return (
    <div
      className={`rounded-md border ${
        warn
          ? "border-amber-600/30 bg-amber-600/5 dark:border-amber-400/30 dark:bg-amber-400/5"
          : "border-green-600/20 bg-green-600/5 dark:border-green-400/20 dark:bg-green-400/5"
      }`}
    >
      <button
        type="button"
        onClick={() => setOpen((o) => !o)}
        aria-expanded={open}
        className="flex w-full items-center gap-2 p-2 text-left"
      >
        {warn ? (
          <TriangleAlertIcon className="size-4 shrink-0 text-amber-600 dark:text-amber-400" />
        ) : (
          <CircleCheckIcon className="size-4 shrink-0 text-green-600 dark:text-green-400" />
        )}
        <span className="min-w-0 flex-1 truncate text-sm font-medium">{check.title}</span>
        <ChevronRightIcon
          className={`size-4 shrink-0 text-muted-foreground transition-transform ${
            open ? "rotate-90" : ""
          }`}
        />
      </button>
      {open && (
        <p className="px-2 pb-2 pl-8 text-xs text-muted-foreground">{check.detail}</p>
      )}
    </div>
  )
}

/// The "Insights" tab: a deliverability coach. Two sections — "Doing
/// great" (ok) and "Improve" (warning) — over the server-side checks,
/// each with a section counter, plus the "Report generated on …" footer.
function InsightsPanel({ api, id }: { api: Api; id: number }) {
  const insights = useQuery({
    queryKey: ["sapi-insights", id],
    queryFn: () => api.insights(id),
  })
  if (insights.isLoading) {
    return <p className="text-sm text-muted-foreground">Analyzing…</p>
  }
  const data = insights.data
  if (!data) {
    return <p className="text-sm text-muted-foreground">Insights are unavailable.</p>
  }
  const great = data.checks.filter((check) => check.status === "ok")
  const improve = data.checks.filter((check) => check.status === "warning")

  if (data.checks.length === 0) {
    return (
      <EmptyState
        icon={CircleCheckIcon}
        title="Nothing to analyze yet"
        description="Deliverability insights appear once this message has been processed."
      />
    )
  }

  return (
    <div className="grid gap-4">
      {improve.length === 0 && (
        <div className="flex items-center gap-2 rounded-md border border-green-600/30 bg-green-600/10 p-3 text-sm text-green-700 dark:border-green-400/30 dark:bg-green-400/10 dark:text-green-400">
          <CircleCheckIcon className="size-4 shrink-0" />
          No issues found. This message follows deliverability best practices.
        </div>
      )}
      {improve.length > 0 && (
        <div className="grid gap-2">
          <h3 className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wide text-amber-600 dark:text-amber-400">
            Improve
            <Badge variant="destructive" className="px-1.5">
              {improve.length}
            </Badge>
          </h3>
          {improve.map((check) => (
            <InsightRow key={check.id} check={check} />
          ))}
        </div>
      )}
      {great.length > 0 && (
        <div className="grid gap-2">
          <h3 className="flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wide text-green-700 dark:text-green-400">
            Doing great
            <Badge variant="secondary" className="px-1.5">
              {great.length}
            </Badge>
          </h3>
          {great.map((check) => (
            <InsightRow key={check.id} check={check} />
          ))}
        </div>
      )}
      <p className="text-xs text-muted-foreground">
        Report generated on {formatDate(data.generated_at)}.
      </p>
    </div>
  )
}

/// The delivery timestamp, tolerant of the API's `created_at` field name.
function deliveryTime(delivery: { timestamp?: string; created_at?: string }): string {
  return delivery.timestamp ?? delivery.created_at ?? ""
}

type TimelineStage = {
  key: string
  label: string
  at: string | null
  reached: boolean
  tone: "done" | "bad" | "pending"
}

/// The horizontal lifecycle timeline: Sent → Delivered → Opened → Clicked,
/// with the Delivered node flipping to Bounced / Held on failure.
function EventTimeline({
  message,
  deliveries,
  opens,
  clicks,
}: {
  message: Message
  deliveries: { status: string; timestamp?: string; created_at?: string }[]
  opens: { created_at: string }[]
  clicks: { created_at: string }[]
}) {
  const delivered = deliveries.find((d) => d.status === "Sent" || d.status === "Delivered")
  const firstOpen = [...opens].sort((a, b) => a.created_at.localeCompare(b.created_at))[0]
  const firstClick = [...clicks].sort((a, b) => a.created_at.localeCompare(b.created_at))[0]
  const failed =
    message.status === "Bounced" ||
    message.status === "HardFail" ||
    message.bounce === true
  const lastFail = deliveries
    .filter((d) => d.status !== "Sent" && d.status !== "Delivered")
    .slice(-1)[0]

  const cancelled = deliveries.filter((d) => d.status === "HoldCancelled").slice(-1)[0]
  const middle: TimelineStage = message.held
    ? { key: "held", label: "Held", at: message.created_at, reached: true, tone: "bad" }
    : message.status === "HoldCancelled"
      ? {
          key: "cancelled",
          label: "Hold cancelled",
          at: cancelled ? deliveryTime(cancelled) : message.created_at,
          reached: true,
          tone: "bad",
        }
      : failed
      ? {
          key: "bounced",
          label: "Bounced",
          at: lastFail ? deliveryTime(lastFail) : message.created_at,
          reached: true,
          tone: "bad",
        }
      : {
          key: "delivered",
          label: "Delivered",
          at: delivered ? deliveryTime(delivered) : null,
          reached: !!delivered,
          tone: "done",
        }

  const stages: TimelineStage[] = [
    { key: "sent", label: "Sent", at: message.created_at, reached: true, tone: "done" },
    middle,
    {
      key: "opened",
      label: "Opened",
      at: firstOpen?.created_at ?? null,
      reached: !!firstOpen,
      tone: "done",
    },
    {
      key: "clicked",
      label: "Clicked",
      at: firstClick?.created_at ?? null,
      reached: !!firstClick,
      tone: "done",
    },
  ]

  return (
    <ol className="flex items-start gap-1 overflow-x-auto py-2">
      {stages.map((stage, index) => (
        <li key={stage.key} className="flex min-w-24 flex-1 items-start gap-1">
          <div className="flex flex-col items-center gap-1 text-center">
            <span
              className={`flex size-6 items-center justify-center rounded-full text-[10px] font-semibold ${
                !stage.reached
                  ? "border border-dashed border-border text-muted-foreground"
                  : stage.tone === "bad"
                    ? "bg-red-600/15 text-red-700 dark:text-red-400"
                    : "bg-green-600/15 text-green-700 dark:text-green-400"
              }`}
            >
              {stage.reached ? "✓" : index + 1}
            </span>
            <span
              className={`text-xs font-medium ${stage.reached ? "" : "text-muted-foreground"}`}
            >
              {stage.label}
            </span>
            <span className="whitespace-nowrap text-[10px] text-muted-foreground">
              {stage.at ? relativeTime(stage.at) : "—"}
            </span>
          </div>
          {index < stages.length - 1 && (
            <span
              className={`mt-3 h-px flex-1 ${
                stages[index + 1].reached ? "bg-green-600/40" : "bg-border"
              }`}
            />
          )}
        </li>
      ))}
    </ol>
  )
}

/// A copyable label:value cell of the metadata grid.
function MetaRow({
  label,
  value,
  copy,
}: {
  label: string
  value: string | null | undefined
  copy?: boolean
}) {
  return (
    <>
      <span className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
        {label}
      </span>
      <span className="flex min-w-0 items-center gap-1 break-all">
        <span className="min-w-0 flex-1">{value || "—"}</span>
        {copy && value && <CopyButton value={value} />}
      </span>
    </>
  )
}

/// Initial `?tab=` value (client-only; no useSearchParams so no Suspense
/// boundary is required and the build stays static-safe).
function initialTab(fallback: string): string {
  if (typeof window === "undefined") return fallback
  return new URLSearchParams(window.location.search).get("tab") || fallback
}

/// The rich message-detail content — metadata grid, lifecycle timeline
/// and the Preview / Plain Text / HTML / Raw / Insights tabs. It owns all
/// the per-message queries and reads everything from the message id, so it
/// drops straight into the detail page below.
function MessageDetailBody({ api, id, org, server }: { api: Api; id: number; org: string; server: string }) {
  const p1 = useMessagingApiP1()
  const message = useQuery({ queryKey: ["sapi-message", id], queryFn: () => api.message(id) })
  const deliveries = useQuery({
    queryKey: ["sapi-deliveries", id],
    queryFn: () => api.deliveries(id),
  })
  const opens = useQuery({ queryKey: ["p1-opens", id], queryFn: () => p1.opens(id) })
  const clicks = useQuery({ queryKey: ["p1-clicks", id], queryFn: () => p1.clicks(id) })
  const insights = useQuery({
    queryKey: ["sapi-insights", id],
    queryFn: () => api.insights(id),
  })
  // Raw MIME → display bodies, headers, attachments. 404 in privacy mode.
  const raw = useQuery({
    queryKey: ["p1-raw", id],
    queryFn: () => p1.rawMime(id),
    retry: false,
  })
  const parsed: ParsedEmail | null = useMemo(
    () => (raw.data ? parseRawEmail(raw.data.raw_message) : null),
    [raw.data],
  )
  const privacyMode =
    raw.error instanceof ApiError && raw.error.code === "NotAvailable"

  const [tab, setTab] = useState(() => initialTab("preview"))

  // Reflect the active tab in the URL for a shareable deep link.
  useEffect(() => {
    if (typeof window === "undefined") return
    const url = new URL(window.location.href)
    url.searchParams.set("tab", tab)
    window.history.replaceState(window.history.state, "", url)
  }, [tab])

  const warnings =
    insights.data?.checks.filter((check) => check.status === "warning").length ?? 0
  const m = message.data?.message
  const html = parsed?.htmlBody ?? null
  const text = parsed?.textBody ?? null
  const replyTo = parsed?.headers["reply-to"] ?? null
  const attachments = parsed?.attachments ?? []

  if (!m) {
    return (
      <p className="text-sm text-muted-foreground">
        {message.isLoading ? "Loading…" : "This message could not be loaded."}
      </p>
    )
  }

  return (
    <div className="space-y-4">
      <div className="grid grid-cols-[5.5rem_1fr] gap-x-3 gap-y-1.5 text-sm sm:grid-cols-[5.5rem_1fr_5.5rem_1fr]">
        <MetaRow label="From" value={m.mail_from} />
        <MetaRow label="Subject" value={m.subject} />
        <MetaRow label="To" value={m.rcpt_to} />
        <MetaRow label="ID" value={m.message_id ?? String(m.id)} copy />
        <MetaRow label="Reply-To" value={replyTo} />
        <MetaRow
          label="Attach."
          value={
            attachments.length
              ? attachments.map((a) => a.filename ?? a.contentType).join(", ")
              : "None"
          }
        />
      </div>

      {m.bounce && (
        <section aria-label="Bounce notification" className="rounded-md border bg-muted/30 p-3 text-sm">
          <p className="font-medium">Bounce notification</p>
          {m.bounce_for_id != null ? (
            <p className="mt-1">
              Bounce for{" "}
              <Link
                href={`/orgs/${org}/servers/${server}/messaging/${m.bounce_for_id}`}
                className="text-primary underline underline-offset-4"
              >
                original message #{m.bounce_for_id}
              </Link>
            </p>
          ) : (
            <p className="mt-1 text-muted-foreground">No original message matched.</p>
          )}
          {(m.bounce_category || m.bounce_correlated_at) && (
            <dl className="mt-2 flex flex-wrap gap-x-6 gap-y-1 text-muted-foreground">
              {m.bounce_category && (
                <div className="flex gap-1">
                  <dt>Category:</dt>
                  <dd>{m.bounce_category === "hard" ? "Hard" : m.bounce_category === "soft" ? "Soft" : "Undetermined"}</dd>
                </div>
              )}
              {m.bounce_correlated_at && (
                <div className="flex gap-1">
                  <dt>Matched:</dt>
                  <dd><time dateTime={m.bounce_correlated_at}>{formatDate(m.bounce_correlated_at)}</time></dd>
                </div>
              )}
            </dl>
          )}
        </section>
      )}

      <div className="rounded-md border bg-muted/30 px-2">
        <EventTimeline
          message={m}
          deliveries={deliveries.data?.deliveries ?? []}
          opens={opens.data?.opens ?? []}
          clicks={clicks.data?.clicks ?? []}
        />
      </div>

      <Tabs value={tab} onValueChange={setTab}>
        <TabsList className="mb-2 flex-wrap">
          <TabsTrigger value="preview">Preview</TabsTrigger>
          <TabsTrigger value="text">Plain Text</TabsTrigger>
          <TabsTrigger value="html">HTML</TabsTrigger>
          <TabsTrigger value="raw">Raw</TabsTrigger>
          <TabsTrigger value="insights">
            Insights
            {warnings > 0 && (
              <Badge variant="destructive" className="ml-1 px-1.5">
                {warnings}
              </Badge>
            )}
          </TabsTrigger>
        </TabsList>

        <div>
          <TabsContent value="preview">
            {privacyMode ? (
              <PrivacyNote />
            ) : html ? (
              <iframe
                title="Message preview"
                sandbox=""
                srcDoc={html}
                className="h-[60svh] w-full rounded-md border bg-white"
              />
            ) : (
              <p className="text-sm text-muted-foreground">
                {raw.isLoading ? "Loading…" : "No HTML part to preview."}
              </p>
            )}
          </TabsContent>
          <TabsContent value="text">
            {privacyMode ? (
              <PrivacyNote />
            ) : text ? (
              <pre className="overflow-auto whitespace-pre-wrap rounded-md bg-muted p-3 text-xs">
                {text}
              </pre>
            ) : (
              <p className="text-sm text-muted-foreground">
                {raw.isLoading ? "Loading…" : "No plain-text part."}
              </p>
            )}
          </TabsContent>
          <TabsContent value="html">
            {privacyMode ? (
              <PrivacyNote />
            ) : html ? (
              <div className="relative">
                <div className="absolute right-2 top-2">
                  <CopyButton value={html} />
                </div>
                <pre className="overflow-x-hidden rounded-md bg-muted p-3 pr-10 text-xs whitespace-pre-wrap break-all">
                  {html}
                </pre>
              </div>
            ) : (
              <p className="text-sm text-muted-foreground">
                {raw.isLoading ? "Loading…" : "No HTML part."}
              </p>
            )}
          </TabsContent>
          <TabsContent value="raw">
            <div className="relative">
              <div className="absolute right-2 top-2">
                <CopyButton value={JSON.stringify(m, null, 2)} />
              </div>
              <pre className="overflow-auto rounded-md bg-muted p-3 text-xs">
                {JSON.stringify(m, null, 2)}
              </pre>
            </div>
          </TabsContent>
          <TabsContent value="insights">
            <InsightsPanel api={api} id={id} />
          </TabsContent>
        </div>
      </Tabs>
    </div>
  )
}

/// The message detail as a full page (its own route): a back link to the
/// activity list, a header (subject as title, sender / recipient / date as
/// the subline, plus the Share action), then the rich detail body.
export function MessageDetailPage({
  api,
  org,
  server,
  id,
}: {
  api: Api
  org: string
  server: string
  id: number
}) {
  // Same query key as the body — react-query dedupes the fetch; here it
  // only feeds the header (subject, addresses, status, date).
  const message = useQuery({ queryKey: ["sapi-message", id], queryFn: () => api.message(id) })
  const [sharing, setSharing] = useState(false)
  const [confirmRetry, setConfirmRetry] = useState(false)
  const queryClient = useQueryClient()
  const m = message.data?.message
  const canRetry = !!m && actionApplies("retry", m)
  const isHeld = !!m && actionApplies("release", m)
  const mayChange = useCanChangeMessages(org)
  const [confirmRelease, setConfirmRelease] = useState(false)
  const [confirmCancel, setConfirmCancel] = useState(false)
  const cancelHold = useMutation({
    mutationFn: () => api.cancelHold(id),
    onSuccess: () => {
      toast.success("Hold cancelled. The message will not be sent.")
      queryClient.invalidateQueries({ queryKey: ["sapi-message", id] })
      queryClient.invalidateQueries({ queryKey: ["sapi-deliveries", id] })
      queryClient.invalidateQueries({ queryKey: ["sapi-messages"] })
    },
    onError: (err) => errorToast(err, "Cancelling the hold failed"),
  })
  const [confirmDelete, setConfirmDelete] = useState(false)
  const router = useRouter()
  const release = useMutation({
    mutationFn: () => api.release(id),
    onSuccess: () => {
      toast.success("Released. Delivery starts shortly.")
      queryClient.invalidateQueries({ queryKey: ["sapi-message", id] })
      queryClient.invalidateQueries({ queryKey: ["sapi-deliveries", id] })
      queryClient.invalidateQueries({ queryKey: ["sapi-messages"] })
    },
    onError: (err) => errorToast(err, "Release failed"),
  })
  const remove = useMutation({
    mutationFn: () => api.deleteHeld(id),
    onSuccess: () => {
      toast.success("Held message deleted")
      queryClient.invalidateQueries({ queryKey: ["sapi-messages"] })
      router.push(`/orgs/${org}/servers/${server}/messaging`)
    },
    onError: (err) => errorToast(err, "Delete failed"),
  })
  const retry = useMutation({
    mutationFn: () => api.retry(id),
    onSuccess: () => {
      toast.success("Queued for delivery now")
      queryClient.invalidateQueries({ queryKey: ["sapi-message", id] })
      queryClient.invalidateQueries({ queryKey: ["sapi-deliveries", id] })
    },
    onError: (err) => errorToast(err, "Retry failed"),
  })
  // A message given up on was refused or timed out for days; sending it
  // again is a deliberate step. One still in the queue just goes now.
  const startRetry = () => (m?.status === "HardFail" ? setConfirmRetry(true) : retry.mutate())

  return (
    <Page
      header={
        <PageHeader
          className="mb-0 items-start"
          backHref={`/orgs/${org}/servers/${server}/messaging`}
          backLabel="Messages"
          title={m?.subject || `Message #${id}`}
          description={
            <span className="flex flex-wrap items-center gap-x-2 gap-y-1">
              {m && <MessagePill message={m} />}
              <span>From {m?.mail_from ?? "…"}</span>
              <span>To {m?.rcpt_to ?? "…"}</span>
              {m && <span>{formatDate(m.created_at)}</span>}
            </span>
          }
          action={
            <div className="flex gap-2">
              {canRetry && (
                <MessageActionButton
                  allowed={mayChange}
                  variant="outline"
                  size="sm"
                  onClick={startRetry}
                  disabled={retry.isPending}
                >
                  <RefreshCwIcon className="size-4" /> {retry.isPending ? "Retrying…" : "Retry now"}
                </MessageActionButton>
              )}
              {isHeld && (
                <>
                  <MessageActionButton
                    allowed={mayChange}
                    variant="outline"
                    size="sm"
                    onClick={() => setConfirmRelease(true)}
                    disabled={release.isPending}
                  >
                    <SendHorizontalIcon className="size-4" />{" "}
                    {release.isPending ? "Releasing…" : "Release"}
                  </MessageActionButton>
                  <MessageActionButton
                    allowed={mayChange}
                    variant="outline"
                    size="sm"
                    onClick={() => setConfirmCancel(true)}
                    disabled={cancelHold.isPending}
                  >
                    <BanIcon className="size-4" />{" "}
                    {cancelHold.isPending ? "Cancelling…" : "Cancel hold"}
                  </MessageActionButton>
                  <MessageActionButton
                    allowed={mayChange}
                    variant="outline"
                    size="sm"
                    onClick={() => setConfirmDelete(true)}
                    disabled={remove.isPending}
                  >
                    <Trash2Icon className="size-4" /> Delete
                  </MessageActionButton>
                </>
              )}
              <Button variant="outline" size="sm" onClick={() => setSharing(true)}>
                <Share2Icon className="size-4" /> Share email
              </Button>
            </div>
          }
        />
      }
    >
      <MessageDetailBody api={api} id={id} org={org} server={server} />

      {sharing && <ShareDialog api={api} id={id} onClose={() => setSharing(false)} />}
      <ConfirmDialog
        open={confirmRetry}
        onOpenChange={setConfirmRetry}
        title="Send this message again?"
        description="Delivery of this message failed and was given up. It goes back into the queue and is attempted again right away, with a fresh count of attempts."
        confirmLabel="Send again"
        onConfirm={() => retry.mutateAsync().then(
          () => undefined,
          () => undefined, // already shown by onError
        )}
      />
      <ConfirmDialog
        open={confirmRelease}
        onOpenChange={setConfirmRelease}
        title="Release this message?"
        description="It was held and not sent. Released, it goes into the queue and is sent without the check that held it, even if the recipient is on the suppression list."
        confirmLabel="Release"
        onConfirm={() => release.mutateAsync().then(
          () => undefined,
          () => undefined, // already shown by onError
        )}
      />
      <ConfirmDialog
        open={confirmCancel}
        onOpenChange={setConfirmCancel}
        title="Cancel the hold on this message?"
        description="The message will not be sent. It stays in the history marked as hold cancelled, and it cannot be released afterwards."
        confirmLabel="Cancel hold"
        onConfirm={() => cancelHold.mutateAsync().then(
          () => undefined,
          () => undefined, // already shown by onError
        )}
      />
      <ConfirmDialog
        open={confirmDelete}
        onOpenChange={setConfirmDelete}
        title="Delete this held message?"
        description="The message, its content and its delivery history are removed for good. It will not be sent."
        confirmLabel="Delete"
        onConfirm={() => remove.mutateAsync().then(
          () => undefined,
          () => undefined, // already shown by onError
        )}
      />
    </Page>
  )
}

function PrivacyNote() {
  return (
    <p className="text-sm text-muted-foreground">
      This server runs in privacy mode. Message content is not retained, so there is nothing
      to show here.
    </p>
  )
}

const TIME_RANGES = [
  { value: "all", label: "All time", ms: null as number | null },
  { value: "24h", label: "Last 24h", ms: 86_400_000 },
  { value: "7d", label: "Last 7 days", ms: 7 * 86_400_000 },
  { value: "30d", label: "Last 30 days", ms: 30 * 86_400_000 },
]

const STATUS_FILTERS = [
  { value: "all", label: "Any status" },
  { value: "Sent", label: "Delivered" },
  { value: "Pending", label: "Queued" },
  { value: "Held", label: "Held" },
  { value: "HoldCancelled", label: "Hold cancelled" },
  { value: "Bounced", label: "Bounced" },
  { value: "SoftFail", label: "Soft fail" },
  { value: "HardFail", label: "Hard fail" },
]

/// Activity — the event-oriented message stream (masterplan §4.2): one
/// row per message with its lifecycle pill, recipient (links to the
/// message detail — recipient detail lands in P2), subject, tag and a
/// relative time. Omni-search over sender/subject/recipient/tag plus the
/// Time × Status × Tag × Stream filter row.
export function Messages({ api }: { api: Api }) {
  const p1 = useMessagingApiP1()
  const { org, server } = useOrgParams()
  const [scope, setScope] = useState("all")
  const [query, setQuery] = useState("")
  const [status, setStatus] = useState("all")
  const [tag, setTag] = useState("all")
  const [stream, setStream] = useState("all")
  const [range, setRange] = useState("all")

  // Opening a message now navigates to its own detail page (not a dialog).
  const messageHref = (id: number) => `/orgs/${org}/servers/${server}/messaging/${id}`

  const tags = useQuery({ queryKey: ["p1-tags"], queryFn: p1.tags })
  const streams = useQuery({ queryKey: ["sapi-streams"], queryFn: api.streams.list })

  const params = useMemo(() => {
    const q = new URLSearchParams({ per_page: "50" })
    // Omitting scope returns both directions — that's "All".
    if (scope !== "all") q.set("scope", scope)
    if (query) q.set("query", query)
    if (status !== "all") q.set("status", status)
    if (tag !== "all") q.set("tag", tag)
    if (stream !== "all") q.set("stream", stream)
    return `?${q.toString()}`
  }, [scope, query, status, tag, stream])

  const messages = useQuery({
    queryKey: ["sapi-messages", params],
    queryFn: () => api.messages(params),
    // Keep the activity list current on its own — no manual reload.
    refetchInterval: 15_000,
  })

  // Time window is not a server-side filter on /messages, so it applies
  // client-side to the fetched page.
  const cutoff = TIME_RANGES.find((r) => r.value === range)?.ms ?? null
  const rows = useMemo(() => {
    const now = new Date().getTime()
    return (messages.data?.messages ?? []).filter(
      (m) => cutoff == null || now - new Date(m.created_at).getTime() <= cutoff,
    )
  }, [messages.data, cutoff])
  const hasFilters = query || status !== "all" || tag !== "all" || stream !== "all" || range !== "all"
  const [exportOpen, setExportOpen] = useState(false)

  // Bulk actions: on the selected rows, or on everything matching the
  // status filter. Release and delete ask first; retry goes at once.
  const queryClient = useQueryClient()
  const [confirming, setConfirming] = useState<BulkIntent | null>(null)
  const [running, setRunning] = useState(false)
  const filterActions = filterActionsFor(status, scope)
  const mayChange = useCanChangeMessages(org)

  async function runBulk(intent: BulkIntent) {
    setRunning(true)
    try {
      let done = 0
      let skipped = 0
      let more = false
      if (intent.ids) {
        for (let i = 0; i < intent.ids.length; i += BULK_MESSAGE_LIMIT) {
          const page = await api.bulk({
            action: intent.action,
            ids: intent.ids.slice(i, i + BULK_MESSAGE_LIMIT),
          })
          done += page.done
          skipped += page.skipped
        }
      } else {
        ;({ done, skipped, more } = await runFilterAction(api.bulk, intent.action, status))
      }
      const summary = bulkSummary(intent.action, done, skipped)
      if (done > 0) toast.success(more ? `${summary} More remain, run it again.` : summary)
      else toast.error(summary)
      intent.clear?.()
    } catch (err) {
      errorToast(err, "The bulk action failed")
    } finally {
      setRunning(false)
      queryClient.invalidateQueries({ queryKey: ["sapi-messages"] })
    }
  }

  function startBulk(intent: BulkIntent) {
    if (intent.action === "retry") void runBulk(intent)
    else setConfirming(intent)
  }

  const exportColumns: ExportColumn<Message>[] = [
    { key: "id", label: "ID", accessor: (m) => m.id },
    { key: "status", label: "Status", accessor: (m) => m.status ?? "" },
    { key: "mail_from", label: "From", accessor: (m) => m.mail_from ?? "" },
    { key: "rcpt_to", label: "Recipient", accessor: (m) => m.rcpt_to },
    { key: "subject", label: "Subject", accessor: (m) => m.subject ?? "" },
    { key: "tag", label: "Tag", accessor: (m) => m.tag ?? "" },
    { key: "created_at", label: "Time", accessor: (m) => m.created_at },
  ]

  const columns: DataTableColumn<Message>[] = [
    {
      id: "event",
      header: "Event",
      accessorFn: (m) => m.status ?? "",
      cell: ({ row }) => <MessagePill message={row.original} />,
    },
    {
      id: "recipient",
      header: "Recipient",
      accessorFn: (m) => m.rcpt_to,
      cell: ({ row }) => (
        // recipient history, not the message — hence stopPropagation
        <Link
          href={recipientHref(org, server, row.original.rcpt_to)}
          className="block max-w-48 truncate font-medium text-primary underline-offset-2 hover:underline"
          onClick={(e) => e.stopPropagation()}
        >
          {row.original.rcpt_to}
        </Link>
      ),
    },
    {
      id: "subject",
      header: "Subject",
      accessorFn: (m) => m.subject ?? "",
      cell: ({ row }) => (
        <Link
          href={messageHref(row.original.id)}
          className="block max-w-64 truncate text-left transition-colors group-hover:text-primary hover:underline"
        >
          {row.original.subject ?? "—"}
        </Link>
      ),
    },
    {
      id: "tag",
      header: "Tag",
      accessorFn: (m) => m.tag ?? "",
      cell: ({ row }) =>
        row.original.tag ? (
          <Badge variant="secondary" className="font-normal">
            {row.original.tag}
          </Badge>
        ) : (
          <span className="text-muted-foreground">—</span>
        ),
    },
    {
      id: "time",
      header: "Time",
      accessorFn: (m) => m.created_at,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span
          className="whitespace-nowrap text-muted-foreground"
          title={formatDate(row.original.created_at)}
        >
          {relativeTime(row.original.created_at)}
        </span>
      ),
    },
    {
      id: "actions",
      header: "",
      enableSorting: false,
      meta: { align: "right" },
      cell: ({ row }) => (
        <Button variant="ghost" size="icon" aria-label="View message" asChild>
          <Link href={messageHref(row.original.id)}>
            <ChevronRightIcon className="size-4" />
          </Link>
        </Button>
      ),
    },
  ]

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="mb-4 flex shrink-0 flex-wrap items-center gap-2">
        <div className="relative w-full md:w-1/3">
          <SearchIcon className="absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
          <Input
            className="h-8 pl-8"
            placeholder="Search sender, subject, recipient, tag…"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <Select value={scope} onValueChange={setScope}>
          <SelectTrigger size="sm" className="w-32">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">All</SelectItem>
            <SelectItem value="outgoing">Outgoing</SelectItem>
            <SelectItem value="incoming">Incoming</SelectItem>
          </SelectContent>
        </Select>
        <Select value={range} onValueChange={setRange}>
          <SelectTrigger size="sm" className="w-36">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {TIME_RANGES.map((r) => (
              <SelectItem key={r.value} value={r.value}>
                {r.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select value={status} onValueChange={setStatus}>
          <SelectTrigger size="sm" className="w-36">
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
        <Select value={tag} onValueChange={setTag}>
          <SelectTrigger size="sm" className="w-36">
            <SelectValue placeholder="Any tag" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">Any tag</SelectItem>
            {tags.data?.tags.map((t) => (
              <SelectItem key={t.tag} value={t.tag}>
                {t.tag} ({t.count})
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select value={stream} onValueChange={setStream}>
          <SelectTrigger size="sm" className="w-36">
            <SelectValue placeholder="Any stream" />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">Any stream</SelectItem>
            {streams.data?.streams
              .filter((s) => !s.archived)
              .map((s) => (
                <SelectItem key={s.id} value={s.permalink}>
                  {s.name}
                </SelectItem>
              ))}
          </SelectContent>
        </Select>
        <div className="ml-auto flex flex-wrap gap-2">
          {filterActions.map((action) => (
            <MessageActionButton
              key={action}
              allowed={mayChange}
              variant="outline"
              size="sm"
              disabled={running || rows.length === 0}
              onClick={() => startBulk({ action })}
            >
              {BULK_ACTION_ICON[action]} {FILTER_ACTION_LABEL[action]}
            </MessageActionButton>
          ))}
          <Button
            variant="outline"
            size="sm"
            onClick={() => setExportOpen(true)}
            disabled={rows.length === 0}
          >
            <DownloadIcon className="size-4" /> Export
          </Button>
        </div>
      </div>
      <DataExportDialog
        open={exportOpen}
        onOpenChange={setExportOpen}
        title="Export messages"
        filename={`messages-${server}`}
        columns={exportColumns}
        rows={rows}
      />
      {rows.length === 0 ? (
        hasFilters ? (
          <EmptyState
            icon={SearchIcon}
            title="No events match"
            description="Try a broader search, a wider time range, or clear a filter."
          />
        ) : (
          <EmptyState
            icon={MailIcon}
            title="No activity yet"
            description="Send your first message and watch every delivery, open and click stream in here."
          >
            <SendMessageButton org={org} server={server} />
          </EmptyState>
        )
      ) : (
        // Search + Time/Status/Tag/Stream above hit the API (server-side);
        // the DataTable's own search is a local refine over the loaded page.
        <DataTable
          columns={columns}
          data={rows}
          loading={messages.isPending}
          searchable={false}
          fillHeight
          emptyText="No events match."
          initialPageSize={20}
          getRowId={(m) => String(m.id)}
          bulkActions={(selected, clear) =>
            (["retry", "release", "cancel", "delete"] as const).map((action) => {
              const ids = applicableIds(action, selected)
              if (ids.length === 0) return null
              return (
                <MessageActionButton
                  key={action}
                  allowed={mayChange}
                  variant={action === "delete" ? "destructive" : "outline"}
                  size="sm"
                  className="h-7"
                  disabled={running}
                  onClick={() => startBulk({ action, ids, clear })}
                >
                  {BULK_ACTION_ICON[action]} {BULK_ACTION_LABEL[action]} {ids.length}
                </MessageActionButton>
              )
            })
          }
        />
      )}
      <ConfirmDialog
        open={confirming !== null}
        onOpenChange={(open) => !open && setConfirming(null)}
        title={confirming ? bulkConfirmTitle(confirming) : ""}
        description={confirming ? BULK_CONFIRM_TEXT[confirming.action] : ""}
        confirmLabel={confirming ? BULK_CONFIRM_LABEL[confirming.action] : ""}
        onConfirm={async () => {
          if (confirming) await runBulk(confirming)
        }}
      />
    </div>
  )
}

/// A bulk action waiting to run: on `ids` (a selection, cleared when done)
/// or, without ids, on everything matching the status filter.
type BulkIntent = { action: BulkMessageAction; ids?: number[]; clear?: () => void }

const BULK_ACTION_LABEL: Record<BulkMessageAction, string> = {
  retry: "Retry",
  release: "Release",
  cancel: "Cancel hold",
  delete: "Delete",
}

const FILTER_ACTION_LABEL: Record<BulkMessageAction, string> = {
  retry: "Retry all soft-failed",
  release: "Release all held",
  cancel: "Cancel all held",
  delete: "Delete all held",
}

const BULK_ACTION_ICON: Record<BulkMessageAction, ReactNode> = {
  retry: <RefreshCwIcon className="size-4" />,
  release: <SendHorizontalIcon className="size-4" />,
  cancel: <BanIcon className="size-4" />,
  delete: <Trash2Icon className="size-4" />,
}

const BULK_CONFIRM_LABEL: Record<BulkMessageAction, string> = {
  retry: "Retry",
  release: "Release",
  cancel: "Cancel hold",
  delete: "Delete",
}

const BULK_CONFIRM_TEXT: Record<BulkMessageAction, string> = {
  retry: "The messages go back into the queue and are sent again.",
  release:
    "Released messages go into the queue and are sent without the check that held them, even if a recipient is on the suppression list.",
  cancel:
    "The messages will not be sent. They stay in the history marked as hold cancelled and cannot be released afterwards.",
  delete:
    "The messages, their content and their delivery history are removed for good. They will not be sent.",
}

/// The other filters (tag, stream, search, time) narrow the list only; the
/// "all" actions reach every held message of the server, and say so.
function bulkConfirmTitle(intent: BulkIntent): string {
  const n = intent.ids?.length ?? 0
  const noun = n === 1 ? "message" : "messages"
  if (intent.action === "cancel") {
    return intent.ids
      ? `Cancel the hold on ${n} ${noun}?`
      : "Cancel the hold on every held message of this server?"
  }
  const verb = intent.action === "delete" ? "Delete" : "Release"
  if (!intent.ids) return `${verb} every held message of this server?`
  return `${verb} ${n} held ${noun}?`
}

// ------------------------------------------------------------ API logs

const LOG_METHODS = ["all", "GET", "POST", "PATCH", "DELETE"]
const LOG_STATUS_CLASSES = [
  { value: "all", label: "Any status" },
  { value: "2xx", label: "2xx success" },
  { value: "3xx", label: "3xx redirect" },
  { value: "4xx", label: "4xx client" },
  { value: "5xx", label: "5xx server" },
]

function LogStatusPill({ code }: { code: number }) {
  return (
    <Badge variant="outline" className={httpStatusPillClass(code)}>
      {code}
    </Badge>
  )
}

/// The API request-log view (masterplan §4.8/Resend `/logs`): the server's
/// own request log with Endpoint / Method / Status (traffic-light pill) /
/// Time, filterable by time range, method and status class.
export function LogsView() {
  const p1 = useMessagingApiP1()
  const [query, setQuery] = useState("")
  const [method, setMethod] = useState("all")
  const [status, setStatus] = useState("all")
  const [range, setRange] = useState("24h")

  const params = useMemo(() => {
    const q = new URLSearchParams({ per_page: "100" })
    if (method !== "all") q.set("method", method)
    if (status !== "all") q.set("status", status)
    const ms = TIME_RANGES.find((r) => r.value === range)?.ms
    if (ms) q.set("from", new Date(new Date().getTime() - ms).toISOString())
    return `?${q.toString()}`
  }, [method, status, range])

  const logs = useQuery({
    queryKey: ["p1-logs", params],
    queryFn: () => p1.logs(params),
    refetchInterval: 30_000,
  })
  const rows: ApiRequestEntry[] = logs.data?.requests ?? []
  const filtered = query
    ? rows.filter((r) => r.path.toLowerCase().includes(query.toLowerCase()))
    : rows
  const hasFilters = method !== "all" || status !== "all"
  const [exportOpen, setExportOpen] = useState(false)

  const exportColumns: ExportColumn<ApiRequestEntry>[] = [
    { key: "method", label: "Method", accessor: (e) => e.method },
    { key: "path", label: "Endpoint", accessor: (e) => e.path },
    { key: "status_code", label: "Status", accessor: (e) => e.status_code },
    { key: "duration_ms", label: "Latency (ms)", accessor: (e) => e.duration_ms },
    { key: "created_at", label: "Time", accessor: (e) => e.created_at },
  ]

  const columns: DataTableColumn<ApiRequestEntry>[] = [
    {
      id: "method",
      header: "Method",
      accessorFn: (e) => e.method,
      cell: ({ row }) => (
        <Badge variant="outline" className="font-mono text-[10px]">
          {row.original.method}
        </Badge>
      ),
    },
    {
      id: "endpoint",
      header: "Endpoint",
      accessorFn: (e) => e.path,
      cell: ({ row }) => (
        <span className="block max-w-80 truncate font-mono text-xs transition-colors group-hover:text-primary">
          {row.original.path}
        </span>
      ),
    },
    {
      id: "status",
      header: "Status",
      accessorFn: (e) => e.status_code,
      cell: ({ row }) => <LogStatusPill code={row.original.status_code} />,
    },
    {
      id: "latency",
      header: "Latency",
      accessorFn: (e) => e.duration_ms,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="text-muted-foreground">{row.original.duration_ms}ms</span>
      ),
    },
    {
      id: "time",
      header: "Time",
      accessorFn: (e) => e.created_at,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span
          className="whitespace-nowrap text-muted-foreground"
          title={formatDate(row.original.created_at)}
        >
          {relativeTime(row.original.created_at)}
        </span>
      ),
    },
  ]

  return (
    <Page
      variant="fill"
      header={
        <PageHeader
          title="API logs"
          description="Every authenticated call to this server's API: method, endpoint, status and latency."
          className="mb-0"
        />
      }
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <div className="mb-4 flex shrink-0 flex-wrap items-center gap-2">
          <div className="relative w-full md:w-1/3">
          <SearchIcon className="absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
          <Input
            className="h-8 pl-8"
            placeholder="Search endpoints…"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
        </div>
        <Select value={range} onValueChange={setRange}>
          <SelectTrigger size="sm" className="w-36">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {TIME_RANGES.filter((r) => r.value !== "all").map((r) => (
              <SelectItem key={r.value} value={r.value}>
                {r.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select value={method} onValueChange={setMethod}>
          <SelectTrigger size="sm" className="w-32">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {LOG_METHODS.map((m) => (
              <SelectItem key={m} value={m}>
                {m === "all" ? "Any method" : m}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Select value={status} onValueChange={setStatus}>
          <SelectTrigger size="sm" className="w-40">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {LOG_STATUS_CLASSES.map((s) => (
              <SelectItem key={s.value} value={s.value}>
                {s.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Button
          variant="outline"
          size="sm"
          className="ml-auto"
          onClick={() => setExportOpen(true)}
          disabled={filtered.length === 0}
        >
          <DownloadIcon className="size-4" /> Export
        </Button>
        </div>
        <DataExportDialog
          open={exportOpen}
          onOpenChange={setExportOpen}
          title="Export API logs"
          filename="api-logs"
          columns={exportColumns}
          rows={filtered}
        />
        {rows.length === 0 ? (
          <EmptyState
            icon={ScrollTextIcon}
            title={hasFilters ? "No requests match" : "No requests logged yet"}
            description={
              hasFilters
                ? "Widen the time range or clear a filter."
                : "Calls to this server's messaging API show up here as soon as they arrive."
            }
          />
        ) : (
          <DataTable
            columns={columns}
            data={filtered}
            loading={logs.isPending}
            searchable={false}
            fillHeight
            emptyText="No requests match your search."
            initialPageSize={20}
          />
        )}
      </div>
    </Page>
  )
}

// --------------------------------------------------------------- queue

export function InboundQueue({ api }: { api: Api }) {
  const queryClient = useQueryClient()
  const inbound = useQuery({
    queryKey: ["sapi-inbound"],
    queryFn: () => api.inbound("?per_page=50"),
  })
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["sapi-inbound"] })
  const rows = inbound.data?.inbound ?? []
  const [exportOpen, setExportOpen] = useState(false)
  const statusOptions = useMemo(
    () =>
      [...new Set(rows.map((m) => m.status ?? "").filter(Boolean))].map((s) => ({
        label: s,
        value: s,
      })),
    [rows],
  )

  const exportColumns: ExportColumn<Message>[] = [
    { key: "id", label: "ID", accessor: (m) => m.id },
    { key: "rcpt_to", label: "To", accessor: (m) => m.rcpt_to },
    { key: "subject", label: "Subject", accessor: (m) => m.subject ?? "" },
    { key: "status", label: "Status", accessor: (m) => m.status ?? "" },
    { key: "held", label: "Held", accessor: (m) => !!m.held },
    { key: "created_at", label: "Time", accessor: (m) => m.created_at },
  ]

  const columns: DataTableColumn<Message>[] = [
    {
      id: "id",
      header: "#",
      accessorFn: (m) => m.id,
      meta: { align: "right" },
      cell: ({ row }) => <span className="text-muted-foreground">{row.original.id}</span>,
    },
    {
      id: "to",
      header: "To",
      accessorFn: (m) => m.rcpt_to,
      cell: ({ row }) => (
        <span className="block max-w-48 truncate">{row.original.rcpt_to}</span>
      ),
    },
    {
      id: "subject",
      header: "Subject",
      accessorFn: (m) => m.subject ?? "",
      cell: ({ row }) => (
        <span className="block max-w-64 truncate font-medium transition-colors group-hover:text-primary">
          {row.original.subject ?? "—"}
        </span>
      ),
    },
    {
      id: "status",
      header: "Status",
      accessorFn: (m) => m.status ?? "",
      filterFn: "equalsString",
      cell: ({ row }) => <MessagePill message={row.original} />,
    },
    {
      id: "actions",
      header: "",
      enableSorting: false,
      meta: { align: "right" },
      cell: ({ row }) => (
        <div className="space-x-2">
          <Button
            variant="outline"
            size="sm"
            onClick={async () => {
              try {
                await api.inboundRetry(row.original.id)
                invalidate()
                toast.success("Requeued")
              } catch (err) {
                errorToast(err, "Retry failed")
              }
            }}
          >
            Retry
          </Button>
          {row.original.held && (
            <Button
              variant="outline"
              size="sm"
              onClick={async () => {
                try {
                  await api.inboundBypass(row.original.id)
                  invalidate()
                  toast.success("Hold bypassed")
                } catch (err) {
                  errorToast(err, "Bypass failed")
                }
              }}
            >
              Bypass hold
            </Button>
          )}
        </div>
      ),
    },
  ]

  return (
    <Page
      variant="fill"
      header={
        <PageHeader
          title="Queue"
          description="Inbound deliveries and held messages waiting — retry failures or bypass holds."
          className="mb-0"
          action={
            <Button
              variant="outline"
              size="sm"
              onClick={() => setExportOpen(true)}
              disabled={rows.length === 0}
            >
              <DownloadIcon className="size-4" /> Export
            </Button>
          }
        />
      }
    >
      <div className="flex min-h-0 flex-1 flex-col">
        <DataExportDialog
          open={exportOpen}
          onOpenChange={setExportOpen}
          title="Export queue"
          filename="queue"
          columns={exportColumns}
          rows={rows}
        />
        {rows.length === 0 ? (
          <EmptyState
            icon={InboxIcon}
            title="Nothing waiting"
            description="Failed inbound deliveries and held messages show up here for retry or bypass."
          />
        ) : (
          <DataTable
            columns={columns}
            data={rows}
            loading={inbound.isPending}
            searchKeys={["rcpt_to", "subject"]}
            searchPlaceholder="Search held & inbound…"
            filters={
              statusOptions.length > 1
                ? [{ columnId: "status", label: "Any status", options: statusOptions }]
                : []
            }
            fillHeight
            emptyText="Nothing matches your search."
            initialPageSize={20}
          />
        )}
      </div>
    </Page>
  )
}

// --------------------------------------------------------------- stats

export function StatsView({ api }: { api: Api }) {
  const stats = useQuery({ queryKey: ["sapi-stats"], queryFn: api.stats, refetchInterval: 15_000 })
  const bounces = useQuery({ queryKey: ["sapi-bounces"], queryFn: api.bounces })
  const s = stats.data?.stats

  const bounceColumns: DataTableColumn<Message>[] = [
    {
      id: "to",
      header: "To",
      accessorFn: (m) => m.rcpt_to,
      cell: ({ row }) => (
        <span className="block max-w-64 truncate font-medium transition-colors group-hover:text-primary">
          {row.original.rcpt_to}
        </span>
      ),
    },
    {
      id: "subject",
      header: "Subject",
      accessorFn: (m) => m.subject ?? "",
      cell: ({ row }) => (
        <span className="block max-w-64 truncate">{row.original.subject ?? "—"}</span>
      ),
    },
    {
      id: "created",
      header: "Created",
      accessorFn: (m) => m.created_at,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="whitespace-nowrap text-muted-foreground">
          {formatDate(row.original.created_at)}
        </span>
      ),
    },
  ]

  const tiles: [string, number | undefined][] = [
    ["Total", s?.total],
    ["Outgoing", s?.outgoing],
    ["Incoming", s?.incoming],
    ["Sent", s?.sent],
    ["Pending", s?.pending],
    ["Held", s?.held],
    ["Bounced", s?.bounced],
    ["Soft fails", s?.soft_fail],
    ["Hard fails", s?.hard_fail],
    ["Opens", s?.opens],
    ["Clicks", s?.clicks],
  ]

  return (
    <div className="space-y-6">
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4 lg:grid-cols-6">
        {tiles.map(([label, value]) => (
          <Card key={label}>
            <CardContent className="p-4">
              <p className="text-xs text-muted-foreground">{label}</p>
              <p className="text-2xl font-semibold tabular-nums">{value ?? "—"}</p>
            </CardContent>
          </Card>
        ))}
      </div>
      <div>
        <h3 className="mb-2 font-medium">Recent bounces</h3>
        {bounces.data?.bounces.length === 0 ? (
          <EmptyState
            icon={CircleCheckIcon}
            title="No bounces recorded"
            description="Your bounce list is clean. Deliverability is looking good."
          />
        ) : (
          <DataTable
            columns={bounceColumns}
            data={bounces.data?.bounces ?? []}
            loading={bounces.isPending}
            searchKeys={["rcpt_to", "subject"]}
            searchPlaceholder="Search bounces…"
            emptyText="No bounces match your search."
            initialPageSize={20}
          />
        )}
      </div>
    </div>
  )
}

// ------------------------------------------------------------- streams

export function Streams({ api }: { api: Api }) {
  const queryClient = useQueryClient()
  const { org, server } = useOrgParams()
  const streams = useQuery({ queryKey: ["sapi-streams"], queryFn: api.streams.list })
  const [open, setOpen] = useState(false)
  const [name, setName] = useState("")
  const [type, setType] = useState("transactional")
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["sapi-streams"] })

  // Opening a stream navigates to its own detail page (like the message list).
  const detailHref = (permalink: string) =>
    `/orgs/${org}/servers/${server}/streams/${encodeURIComponent(permalink)}`

  const create = useMutation({
    mutationFn: () => api.streams.create({ name, stream_type: type }),
    onSuccess: () => {
      invalidate()
      setOpen(false)
      setName("")
    },
    onError: (err) => errorToast(err, "Could not create the stream"),
  })

  const columns: DataTableColumn<Stream>[] = [
    {
      id: "name",
      header: "Name",
      accessorFn: (s) => s.name,
      cell: ({ row }) => (
        <Link
          href={detailHref(row.original.permalink)}
          className="block max-w-64 truncate font-medium transition-colors group-hover:text-primary hover:underline"
        >
          {row.original.name}
        </Link>
      ),
    },
    {
      id: "permalink",
      header: "Permalink",
      accessorFn: (s) => s.permalink,
      cell: ({ row }) => (
        <span className="font-mono text-xs text-muted-foreground">{row.original.permalink}</span>
      ),
    },
    {
      id: "type",
      header: "Type",
      accessorFn: (s) => s.stream_type,
      cell: ({ row }) => <Badge variant="outline">{row.original.stream_type}</Badge>,
    },
    {
      id: "status",
      header: "Status",
      enableSorting: false,
      accessorFn: (s) => (s.archived ? "archived" : "active"),
      filterFn: (row, _id, value) => (row.original.archived ? "archived" : "active") === value,
      cell: ({ row }) => (
        <StatusPill status={row.original.archived ? "Archived" : "Active"} />
      ),
    },
    {
      id: "actions",
      header: "",
      enableSorting: false,
      meta: { align: "right" },
      cell: ({ row }) => (
        <div className="flex items-center justify-end gap-1">
          {!row.original.archived && (
            <Button
              variant="ghost"
              size="sm"
              onClick={async () => {
                try {
                  await api.streams.archive(row.original.permalink)
                  invalidate()
                } catch (err) {
                  errorToast(err, "Could not archive the stream")
                }
              }}
            >
              Archive
            </Button>
          )}
          <Button variant="ghost" size="icon" aria-label="View stream" asChild>
            <Link href={detailHref(row.original.permalink)}>
              <ChevronRightIcon className="size-4" />
            </Link>
          </Button>
        </div>
      ),
    },
  ]

  return (
    <Page
      variant="fill"
      header={
        <PageHeader
          title="Streams"
          description="Group outgoing mail (transactional / broadcast / inbound) for stats and policies."
          action={
            <Button size="sm" onClick={() => setOpen(true)}>
              <PlusIcon className="size-4" /> New stream
            </Button>
          }
          className="mb-0"
        />
      }
    >
      <div className="flex min-h-0 flex-1 flex-col">
        {streams.isSuccess && streams.data.streams.length === 0 ? (
          <EmptyState
            icon={LayersIcon}
            title="No streams yet"
            description="Streams separate transactional from broadcast mail for cleaner stats and policies."
            action={{ label: "New stream", onClick: () => setOpen(true) }}
          />
        ) : (
          <DataTable
            columns={columns}
            data={streams.data?.streams ?? []}
            loading={streams.isPending}
            searchKeys={["name", "permalink"]}
            searchPlaceholder="Search streams…"
            fillHeight
            emptyText="No streams match your search."
            initialPageSize={20}
            filters={[
              {
                columnId: "status",
                label: "Status",
                options: [
                  { label: "Active", value: "active" },
                  { label: "Archived", value: "archived" },
                ],
              },
            ]}
          />
        )}
      </div>
      <FormDialog
        open={open}
        onOpenChange={setOpen}
        title="New stream"
        onSubmit={() => create.mutate()}
        busy={create.isPending}
        submitDisabled={!name.trim()}
      >
        <div className="grid gap-4">
          <div className="grid gap-2">
            <Label>Name</Label>
            <Input value={name} onChange={(e) => setName(e.target.value)} placeholder="Newsletter" />
          </div>
          <div className="grid gap-2">
            <Label>Type</Label>
            <Select value={type} onValueChange={setType}>
              <SelectTrigger>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="transactional">transactional</SelectItem>
                <SelectItem value="broadcast">broadcast</SelectItem>
              </SelectContent>
            </Select>
          </div>
        </div>
      </FormDialog>
    </Page>
  )
}

/// One message stream as a full page (its own route): a back link to the
/// streams list, a header (stream name as title, type / permalink as the
/// subline, plus the archive + "view messages" actions), then a details
/// section. The messaging API has no single-get for a stream, so we read
/// the list and find by permalink — the same shape Templates/TemplateEditor
/// use for a single template.
// A minimal client-side CSV parse for the subscriber import. Accepts a
// single column of addresses, or a multi-column CSV that carries an
// `address` / `email` header (the shape Excel exports as CSV). Only rows
// whose chosen cell looks like an email address are kept.
function parseAddressesFromCsv(text: string): string[] {
  const clean = text.replace(/^﻿/, "")
  const lines = clean.split(/\r?\n/).map((l) => l.trim()).filter(Boolean)
  if (lines.length === 0) return []
  const splitRow = (line: string) =>
    line.split(",").map((c) => c.trim().replace(/^"(.*)"$/, "$1").trim())
  const header = splitRow(lines[0]).map((c) => c.toLowerCase())
  const headerCol = header.findIndex(
    (c) => c === "address" || c === "email" || c === "email_address",
  )
  const hasHeader = headerCol >= 0
  const col = hasHeader ? headerCol : 0
  const out: string[] = []
  for (let i = hasHeader ? 1 : 0; i < lines.length; i++) {
    const cells = splitRow(lines[i])
    const value = (cells[col] ?? cells[0] ?? "").trim()
    if (value.includes("@")) out.push(value)
  }
  return out
}

// The downloadable import template: one `address` column plus an example row.
const SUBSCRIBERS_CSV_TEMPLATE = "address\nsubscriber@example.com\n"

// Delivery-outcome colors for the stream dashboard donut.
const DELIVERY_COLORS: Record<string, string> = {
  delivered: "#10b981",
  bounced: "#ef4444",
  held: "#f59e0b",
  pending: "#94a3b8",
}
const deliveryChartConfig = {
  delivered: { label: "Delivered", color: DELIVERY_COLORS.delivered },
  bounced: { label: "Bounced", color: DELIVERY_COLORS.bounced },
  held: { label: "Held", color: DELIVERY_COLORS.held },
  pending: { label: "Queued", color: DELIVERY_COLORS.pending },
} satisfies ChartConfig

export function StreamDetail({
  api,
  org,
  server,
  permalink,
}: {
  api: Api
  org: string
  server: string
  permalink: string
}) {
  const queryClient = useQueryClient()
  const streams = useQuery({ queryKey: ["sapi-streams"], queryFn: api.streams.list })
  const stream = streams.data?.streams.find((s) => s.permalink === permalink)
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["sapi-streams"] })

  // Broadcast streams are marketing streams: surface the opt-outs suppressed
  // on this stream (the management-API suppression list carries the scope).
  const isBroadcast = stream?.stream_type === "broadcast"
  const suppressions = useQuery({
    queryKey: ["suppressions", org, server],
    queryFn: () => adminApi.suppressions(org, server).list(),
    enabled: isBroadcast,
  })
  const streamUnsubs = (suppressions.data?.suppressions ?? []).filter(
    (s) => s.stream_id === stream?.id,
  )

  // Compliance: the server's postal address goes in the broadcast footer.
  const serverRec = useQuery({
    queryKey: ["server", org, server],
    queryFn: () => adminApi.servers(org).get(server),
    enabled: isBroadcast,
  })

  // Opt-in subscribers (broadcast only): consent gate for marketing sends.
  const subscribers = useQuery({
    queryKey: ["sapi-subscribers", permalink],
    queryFn: () => api.streams.subscribers(permalink).list(),
    enabled: isBroadcast,
  })
  const subs = subscribers.data?.subscribers ?? []
  const [newSub, setNewSub] = useState("")
  const invalidateSubs = () =>
    queryClient.invalidateQueries({ queryKey: ["sapi-subscribers", permalink] })
  const addSub = useMutation({
    mutationFn: () => api.streams.subscribers(permalink).add(newSub.trim()),
    onSuccess: () => {
      invalidateSubs()
      setNewSub("")
    },
    onError: (err) => errorToast(err, "Could not add the subscriber"),
  })
  const removeSub = useMutation({
    mutationFn: (address: string) => api.streams.subscribers(permalink).remove(address),
    onSuccess: invalidateSubs,
    onError: (err) => errorToast(err, "Could not remove the subscriber"),
  })
  const complain = useMutation({
    mutationFn: (address: string) => api.streams.subscribers(permalink).complaint(address),
    onSuccess: () => {
      invalidateSubs()
      toast.success("Recorded as a spam complaint")
    },
    onError: (err) => errorToast(err, "Could not record the complaint"),
  })
  const [importText, setImportText] = useState("")
  const fileInputRef = useRef<HTMLInputElement>(null)
  const importSubs = useMutation({
    mutationFn: (addresses: string[]) =>
      api.streams.subscribers(permalink).import(addresses),
    onSuccess: (data) => {
      invalidateSubs()
      setImportText("")
      toast.success(`Added ${data.added} subscriber${data.added === 1 ? "" : "s"}`)
    },
    onError: (err) => errorToast(err, "Could not import subscribers"),
  })
  // Paste box → split on whitespace, commas or semicolons.
  const importFromText = () =>
    importSubs.mutate(
      importText.split(/[\s,;]+/).map((a) => a.trim()).filter(Boolean),
    )
  // CSV upload (Excel exports CSV too): parse client-side, then import.
  const importFromFile = async (file: File) => {
    let addresses: string[]
    try {
      addresses = parseAddressesFromCsv(await file.text())
    } catch {
      toast.error("Could not read that file")
      return
    }
    if (addresses.length === 0) {
      toast.error("No email addresses found in that file")
      return
    }
    importSubs.mutate(addresses)
  }

  // Reputation isolation: which IP pool this stream sends from. The pool is
  // shown in the header and edited in the stream dialog (below).
  const pools = useQuery({ queryKey: ["admin", "ip-pools"], queryFn: adminApi.ipPools.list })
  const poolName =
    stream?.ip_pool_id == null
      ? "Server default pool"
      : (pools.data?.ip_pools.find((p) => p.id === stream.ip_pool_id)?.name ??
        `Pool #${stream.ip_pool_id}`)

  const archive = useMutation({
    mutationFn: () => api.streams.archive(permalink),
    onSuccess: () => {
      invalidate()
      toast.success("Stream archived")
    },
    onError: (err) => errorToast(err, "Could not archive the stream"),
  })

  // Edit the stream's name/type/status/IP pool in a dialog (permalink is immutable).
  const [editOpen, setEditOpen] = useState(false)
  const [edit, setEdit] = useState({
    name: "",
    stream_type: "",
    archived: false,
    ip_pool_id: null as number | null,
  })
  const saveEdit = useMutation({
    mutationFn: () =>
      api.streams.update(permalink, {
        name: edit.name,
        stream_type: edit.stream_type,
        archived: edit.archived,
        ip_pool_id: edit.ip_pool_id,
      }),
    onSuccess: () => {
      invalidate()
      setEditOpen(false)
      toast.success("Stream updated")
    },
    onError: (err) => errorToast(err, "Could not update the stream"),
  })

  // The server's CAN-SPAM postal address (server-level, admin API), edited
  // from the Settings tab of a broadcast stream. Seeded once it arrives.
  const [physicalAddress, setPhysicalAddress] = useState<string | null>(null)
  if (isBroadcast && physicalAddress === null && serverRec.data) {
    setPhysicalAddress(serverRec.data.server.broadcast_physical_address ?? "")
  }
  const saveAddress = useMutation({
    mutationFn: () =>
      adminApi.servers(org).update(server, {
        broadcast_physical_address: physicalAddress ?? "",
      }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["server", org, server] })
      toast.success("Physical address saved")
    },
    onError: (err) => errorToast(err, "Could not save the address"),
  })

  // Recent campaigns targeting this stream (broadcast only), for the dashboard.
  const campaignsQuery = useQuery({
    queryKey: ["sapi-campaigns", org, server],
    queryFn: () => api.campaigns.list(),
    enabled: isBroadcast,
  })
  const streamCampaigns = (campaignsQuery.data?.campaigns ?? []).filter(
    (c) => c.stream?.permalink === permalink,
  )

  // Messages in this stream: one page for the Messages tab table.
  const streamMessages = useQuery({
    queryKey: ["sapi-messages", `?stream=${permalink}&per_page=100`],
    queryFn: () =>
      api.messages(`?stream=${encodeURIComponent(permalink)}&per_page=100`),
    refetchInterval: 15_000,
  })

  // Dashboard counters: true per-stream totals read from the messages
  // pagination (per_page=1 keeps each call to a single row).
  const countParam = `?stream=${encodeURIComponent(permalink)}&per_page=1`
  const volumeQ = useQuery({
    queryKey: ["stream-count", permalink, "all"],
    queryFn: () => api.messages(countParam),
  })
  const deliveredQ = useQuery({
    queryKey: ["stream-count", permalink, "sent"],
    queryFn: () => api.messages(`${countParam}&status=Sent`),
  })
  const bouncedQ = useQuery({
    queryKey: ["stream-count", permalink, "bounced"],
    queryFn: () => api.messages(`${countParam}&status=Bounced`),
  })
  const heldQ = useQuery({
    queryKey: ["stream-count", permalink, "held"],
    queryFn: () => api.messages(`${countParam}&status=Held`),
  })
  const pendingQ = useQuery({
    queryKey: ["stream-count", permalink, "pending"],
    queryFn: () => api.messages(`${countParam}&status=Pending`),
  })
  const countsLoading =
    volumeQ.isLoading ||
    deliveredQ.isLoading ||
    bouncedQ.isLoading ||
    heldQ.isLoading ||
    pendingQ.isLoading
  const counts = {
    volume: volumeQ.data?.pagination.total ?? 0,
    delivered: deliveredQ.data?.pagination.total ?? 0,
    bounced: bouncedQ.data?.pagination.total ?? 0,
    held: heldQ.data?.pagination.total ?? 0,
    pending: pendingQ.data?.pagination.total ?? 0,
  }

  // The active tab, deep-linked via ?tab= (client-only, no Suspense needed).
  const [tab, setTab] = useState(() => initialTab("dashboard"))
  useEffect(() => {
    if (typeof window === "undefined") return
    const url = new URL(window.location.href)
    url.searchParams.set("tab", tab)
    window.history.replaceState(window.history.state, "", url)
  }, [tab])

  const backHref = `/orgs/${org}/servers/${server}/streams`

  // Same list query as the streams list — react-query dedupes the fetch;
  // until it settles (or if the permalink is unknown) show a light state.
  if (!stream) {
    return (
      <Page
        header={
          <PageHeader
            className="mb-0"
            backHref={backHref}
            backLabel="Streams"
            title={permalink}
          />
        }
      >
        <p className="text-sm text-muted-foreground">
          {streams.isLoading ? "Loading…" : "This stream could not be found."}
        </p>
      </Page>
    )
  }

  // Seed the edit dialog from the current stream, then open it.
  const openEdit = () => {
    setEdit({
      name: stream.name,
      stream_type: stream.stream_type,
      archived: stream.archived,
      ip_pool_id: stream.ip_pool_id ?? null,
    })
    setEditOpen(true)
  }

  const subscribedCount = subs.filter((s) => s.status === "subscribed").length

  const dashTiles: [string, number][] = [
    ["Volume", counts.volume],
    ["Delivered", counts.delivered],
    ["Bounced", counts.bounced],
    ["Held", counts.held],
    ["Queued", counts.pending],
    ...(isBroadcast
      ? ([
          ["Subscribers", subscribedCount],
          ["Unsubscribed", streamUnsubs.length],
        ] as [string, number][])
      : []),
  ]

  const deliveryData = [
    { key: "delivered", label: "Delivered", value: counts.delivered },
    { key: "bounced", label: "Bounced", value: counts.bounced },
    { key: "held", label: "Held", value: counts.held },
    { key: "pending", label: "Queued", value: counts.pending },
  ].filter((d) => d.value > 0)

  const messageHref = (id: number) => `/orgs/${org}/servers/${server}/messaging/${id}`
  const messageColumns: DataTableColumn<Message>[] = [
    {
      id: "event",
      header: "Event",
      accessorFn: (m) => m.status ?? "",
      cell: ({ row }) => <MessagePill message={row.original} />,
    },
    {
      id: "recipient",
      header: "Recipient",
      accessorFn: (m) => m.rcpt_to,
      cell: ({ row }) => (
        <Link
          href={recipientHref(org, server, row.original.rcpt_to)}
          className="block max-w-48 truncate font-medium text-primary underline-offset-2 hover:underline"
          onClick={(e) => e.stopPropagation()}
        >
          {row.original.rcpt_to}
        </Link>
      ),
    },
    {
      id: "subject",
      header: "Subject",
      accessorFn: (m) => m.subject ?? "",
      cell: ({ row }) => (
        <Link
          href={messageHref(row.original.id)}
          className="block max-w-64 truncate transition-colors group-hover:text-primary hover:underline"
        >
          {row.original.subject ?? "—"}
        </Link>
      ),
    },
    {
      id: "tag",
      header: "Tag",
      accessorFn: (m) => m.tag ?? "",
      cell: ({ row }) =>
        row.original.tag ? (
          <Badge variant="secondary" className="font-normal">
            {row.original.tag}
          </Badge>
        ) : (
          <span className="text-muted-foreground">—</span>
        ),
    },
    {
      id: "time",
      header: "Time",
      accessorFn: (m) => m.created_at,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span
          className="whitespace-nowrap text-muted-foreground"
          title={formatDate(row.original.created_at)}
        >
          {relativeTime(row.original.created_at)}
        </span>
      ),
    },
  ]

  const subscriberColumns: DataTableColumn<Subscription>[] = [
    {
      id: "address",
      header: "Address",
      accessorFn: (s) => s.address,
      cell: ({ row }) => (
        <span className="block max-w-72 truncate font-medium">{row.original.address}</span>
      ),
    },
    {
      id: "status",
      header: "Status",
      accessorFn: (s) => s.status,
      cell: ({ row }) => (
        <Badge variant={row.original.status === "subscribed" ? "secondary" : "outline"}>
          {row.original.status}
        </Badge>
      ),
    },
    {
      id: "added",
      header: "Added",
      accessorFn: (s) => s.created_at ?? "",
      cell: ({ row }) => (
        <span className="whitespace-nowrap text-muted-foreground">
          {row.original.created_at ? formatDate(row.original.created_at) : "—"}
        </span>
      ),
    },
    {
      id: "actions",
      header: "",
      enableSorting: false,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="flex justify-end gap-2">
          {row.original.status === "subscribed" && (
            <Button
              variant="ghost"
              size="sm"
              onClick={() => complain.mutate(row.original.address)}
              disabled={complain.isPending}
            >
              Mark complaint
            </Button>
          )}
          <Button
            variant="ghost"
            size="sm"
            onClick={() => removeSub.mutate(row.original.address)}
            disabled={removeSub.isPending}
          >
            Remove
          </Button>
        </span>
      ),
    },
  ]

  const campaignColumns: DataTableColumn<CampaignWithStream>[] = [
    {
      id: "subject",
      header: "Subject",
      accessorFn: (c) => c.subject,
      cell: ({ row }) => (
        <Link
          href={`/orgs/${org}/servers/${server}/campaigns/${row.original.id}`}
          className="block max-w-72 truncate font-medium transition-colors group-hover:text-primary hover:underline"
        >
          {row.original.subject || `Campaign #${row.original.id}`}
        </Link>
      ),
    },
    {
      id: "status",
      header: "Status",
      accessorFn: (c) => c.status,
      cell: ({ row }) => (
        <Badge variant="outline" className="capitalize">
          {row.original.status}
        </Badge>
      ),
    },
    {
      id: "progress",
      header: "Progress",
      accessorFn: (c) => c.sent,
      meta: { align: "right" },
      cell: ({ row }) => (
        <span className="tabular-nums text-muted-foreground">
          {row.original.sent}/{row.original.total}
        </span>
      ),
    },
  ]

  return (
    <Page
      header={
        <PageHeader
          className="mb-0 items-start"
          backHref={backHref}
          backLabel="Streams"
          title={stream.name}
          description={
            <span className="flex flex-wrap items-center gap-2">
              <StatusPill status={stream.archived ? "Archived" : "Active"} />
              <span>
                {stream.stream_type} · {stream.permalink} · {poolName}
              </span>
            </span>
          }
          action={
            !isBroadcast ? (
              <div className="flex flex-wrap items-center gap-2">
                <Button variant="outline" size="sm" onClick={openEdit}>
                  Edit
                </Button>
                {!stream.archived && (
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={() => archive.mutate()}
                    disabled={archive.isPending}
                  >
                    {archive.isPending ? "Archiving…" : "Archive"}
                  </Button>
                )}
              </div>
            ) : undefined
          }
        />
      }
    >
      <Tabs value={tab} onValueChange={setTab}>
        <TabsList className="mb-4 flex-wrap">
          <TabsTrigger value="dashboard">Dashboard</TabsTrigger>
          <TabsTrigger value="messages">Messages</TabsTrigger>
          {isBroadcast && <TabsTrigger value="subscribers">Subscribers</TabsTrigger>}
          {isBroadcast && <TabsTrigger value="settings">Settings</TabsTrigger>}
        </TabsList>

        {/* --------------------------------------------------- Dashboard */}
        <TabsContent value="dashboard" className="space-y-6">
          {countsLoading ? (
            <div className="grid grid-cols-2 gap-3 sm:grid-cols-4 lg:grid-cols-5">
              {dashTiles.map(([label]) => (
                <Card key={label}>
                  <CardContent className="p-4">
                    <p className="text-xs text-muted-foreground">{label}</p>
                    <Skeleton className="mt-2 h-7 w-12" />
                  </CardContent>
                </Card>
              ))}
            </div>
          ) : (
            <div className="grid grid-cols-2 gap-3 sm:grid-cols-4 lg:grid-cols-5">
              {dashTiles.map(([label, value]) => (
                <Card key={label}>
                  <CardContent className="p-4">
                    <p className="text-xs text-muted-foreground">{label}</p>
                    <p className="text-2xl font-semibold tabular-nums">
                      {value.toLocaleString()}
                    </p>
                  </CardContent>
                </Card>
              ))}
            </div>
          )}

          <Card>
            <CardContent className="p-4">
              <h3 className="mb-3 text-sm font-medium">Delivery outcomes</h3>
              {countsLoading ? (
                <Skeleton className="h-40 w-40 rounded-full" />
              ) : counts.volume === 0 ? (
                <p className="text-sm text-muted-foreground">
                  No messages have been sent on this stream yet.
                </p>
              ) : (
                <div className="flex flex-wrap items-center gap-6">
                  <ChartContainer config={deliveryChartConfig} className="aspect-square h-40">
                    <PieChart>
                      <Pie
                        data={deliveryData}
                        dataKey="value"
                        nameKey="label"
                        innerRadius="60%"
                        outerRadius="100%"
                        strokeWidth={2}
                        isAnimationActive={false}
                      >
                        {deliveryData.map((d) => (
                          <Cell key={d.key} fill={DELIVERY_COLORS[d.key]} />
                        ))}
                      </Pie>
                    </PieChart>
                  </ChartContainer>
                  <dl className="space-y-1.5 text-sm">
                    {deliveryData.map((d) => (
                      <div key={d.key} className="flex items-center gap-2">
                        <span
                          className="size-2.5 rounded-sm"
                          style={{ backgroundColor: DELIVERY_COLORS[d.key] }}
                        />
                        <dt className="w-24 text-muted-foreground">{d.label}</dt>
                        <dd className="font-medium tabular-nums">{d.value}</dd>
                      </div>
                    ))}
                  </dl>
                </div>
              )}
            </CardContent>
          </Card>

          {isBroadcast && (
            <div>
              <div className="mb-2 flex items-center justify-between">
                <h3 className="text-sm font-medium">Recent campaigns</h3>
                <Button variant="outline" size="sm" asChild>
                  <Link href={`/orgs/${org}/servers/${server}/campaigns/new`}>
                    <MegaphoneIcon className="size-4" /> New campaign
                  </Link>
                </Button>
              </div>
              {campaignsQuery.isLoading ? (
                <Skeleton className="h-24 w-full" />
              ) : streamCampaigns.length === 0 ? (
                <EmptyState
                  icon={MegaphoneIcon}
                  title="No campaigns yet"
                  description="Broadcast to this stream's subscribers by creating a campaign."
                />
              ) : (
                <DataTable
                  columns={campaignColumns}
                  data={streamCampaigns.slice(0, 10)}
                  searchable={false}
                  emptyText="No campaigns for this stream."
                  initialPageSize={10}
                />
              )}
            </div>
          )}
        </TabsContent>

        {/* ---------------------------------------------------- Messages */}
        <TabsContent value="messages">
          {streamMessages.isPending ? (
            <Skeleton className="h-64 w-full" />
          ) : (streamMessages.data?.messages ?? []).length === 0 ? (
            <EmptyState
              icon={MailIcon}
              title="No messages in this stream yet"
              description="Messages sent on this stream will appear here."
            />
          ) : (
            <DataTable
              columns={messageColumns}
              data={streamMessages.data?.messages ?? []}
              searchKeys={["rcpt_to", "subject"]}
              searchPlaceholder="Search recipient or subject…"
              emptyText="No messages match your search."
              initialPageSize={20}
            />
          )}
        </TabsContent>

        {/* ------------------------------------------------- Subscribers */}
        {isBroadcast && (
          <TabsContent value="subscribers" className="space-y-4">
            <div>
              <p className="max-w-2xl text-sm text-muted-foreground">
                Broadcast messages may only be sent to opted-in subscribers. Add addresses
                here; an unsubscribe removes consent automatically.
              </p>
            </div>

            <div className="flex flex-wrap items-end gap-2">
              <div className="grid gap-1.5">
                <Label className="text-xs text-muted-foreground">Add a subscriber</Label>
                <Input
                  value={newSub}
                  onChange={(e) => setNewSub(e.target.value)}
                  placeholder="subscriber@example.com"
                  className="h-9 w-72 max-w-full"
                />
              </div>
              <Button
                onClick={() => addSub.mutate()}
                disabled={!newSub.trim() || addSub.isPending}
              >
                Add subscriber
              </Button>
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                onClick={() =>
                  downloadFile("subscribers-template.csv", SUBSCRIBERS_CSV_TEMPLATE)
                }
              >
                <DownloadIcon className="size-4" /> Download template
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => fileInputRef.current?.click()}
                disabled={importSubs.isPending}
              >
                <UploadIcon className="size-4" /> Import CSV
              </Button>
              <span className="text-xs text-muted-foreground">
                CSV with an <code>address</code> column (Excel-exported CSV works too).
              </span>
              <input
                ref={fileInputRef}
                type="file"
                accept=".csv,text/csv"
                className="hidden"
                onChange={(e) => {
                  const file = e.target.files?.[0]
                  if (file) importFromFile(file)
                  e.target.value = ""
                }}
              />
            </div>

            <div className="grid max-w-2xl gap-2">
              <Label className="text-xs text-muted-foreground">
                Or paste addresses (one per line or comma-separated)
              </Label>
              <Textarea
                rows={3}
                value={importText}
                onChange={(e) => setImportText(e.target.value)}
                placeholder={"a@example.com\nb@example.com"}
                className="font-mono text-xs"
              />
              <Button
                variant="outline"
                size="sm"
                className="justify-self-start"
                onClick={importFromText}
                disabled={!importText.trim() || importSubs.isPending}
              >
                Import pasted addresses
              </Button>
            </div>

            {subscribers.isLoading ? (
              <Skeleton className="h-48 w-full" />
            ) : subs.length === 0 ? (
              <EmptyState
                icon={MailIcon}
                title="No subscribers yet"
                description="Add addresses above or import a CSV to build this stream's audience."
              />
            ) : (
              <DataTable
                columns={subscriberColumns}
                data={subs}
                searchKeys={["address"]}
                searchPlaceholder="Search subscribers…"
                emptyText="No subscribers match your search."
                initialPageSize={20}
              />
            )}
          </TabsContent>
        )}

        {/* ---------------------------------------------------- Settings */}
        {isBroadcast && (
          <TabsContent value="settings" className="space-y-4">
            <Card>
              <CardContent className="space-y-3 p-4">
                <div className="flex items-center justify-between gap-2">
                  <h3 className="text-sm font-medium">Stream</h3>
                  <div className="flex items-center gap-2">
                    <Button variant="outline" size="sm" onClick={openEdit}>
                      Edit stream
                    </Button>
                    {!stream.archived && (
                      <Button
                        variant="outline"
                        size="sm"
                        onClick={() => archive.mutate()}
                        disabled={archive.isPending}
                      >
                        {archive.isPending ? "Archiving…" : "Archive"}
                      </Button>
                    )}
                  </div>
                </div>
                <dl className="grid grid-cols-[7rem_1fr] gap-x-3 gap-y-1.5 text-sm">
                  <dt className="text-muted-foreground">Name</dt>
                  <dd className="font-medium">{stream.name}</dd>
                  <dt className="text-muted-foreground">Permalink</dt>
                  <dd className="font-mono text-xs">{stream.permalink}</dd>
                  <dt className="text-muted-foreground">Status</dt>
                  <dd>{stream.archived ? "Archived" : "Active"}</dd>
                  <dt className="text-muted-foreground">IP pool</dt>
                  <dd>{poolName}</dd>
                </dl>
                <p className="text-xs text-muted-foreground">
                  Broadcast streams should use a separate IP pool to keep marketing
                  reputation isolated from transactional mail.
                </p>
              </CardContent>
            </Card>

            <Card>
              <CardContent className="space-y-3 p-4">
                <div>
                  <h3 className="text-sm font-medium">Physical mailing address</h3>
                  <p className="mt-1 max-w-2xl text-sm text-muted-foreground">
                    Shown in the CAN-SPAM footer of every broadcast message. Required for
                    marketing mail. This is a server-level setting shared by all broadcast
                    streams on this server.
                  </p>
                </div>
                {serverRec.isLoading ? (
                  <Skeleton className="h-20 w-full max-w-2xl" />
                ) : (
                  <div className="grid max-w-2xl gap-2">
                    <Textarea
                      rows={3}
                      value={physicalAddress ?? ""}
                      onChange={(e) => setPhysicalAddress(e.target.value)}
                      placeholder={"Acme Inc.\n123 Main Street\nSpringfield, ST 00000"}
                    />
                    <Button
                      size="sm"
                      className="justify-self-start"
                      onClick={() => saveAddress.mutate()}
                      disabled={saveAddress.isPending}
                    >
                      {saveAddress.isPending ? "Saving…" : "Save address"}
                    </Button>
                  </div>
                )}
              </CardContent>
            </Card>
          </TabsContent>
        )}
      </Tabs>

      <Dialog open={editOpen} onOpenChange={setEditOpen}>
        <DialogContent className="sm:max-w-md">
          <DialogHeader>
            <DialogTitle>Edit stream</DialogTitle>
          </DialogHeader>
          <div className="grid gap-4">
            <div className="grid gap-2">
              <Label>Name</Label>
              <Input
                value={edit.name}
                onChange={(e) => setEdit({ ...edit, name: e.target.value })}
              />
            </div>
            <div className="grid gap-2">
              <Label>Type</Label>
              <Select
                value={edit.stream_type}
                onValueChange={(v) => setEdit({ ...edit, stream_type: v })}
              >
                <SelectTrigger className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="transactional">transactional</SelectItem>
                  <SelectItem value="broadcast">broadcast</SelectItem>
                  <SelectItem value="inbound">inbound</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="grid gap-2">
              <Label>Status</Label>
              <Select
                value={edit.archived ? "archived" : "active"}
                onValueChange={(v) => setEdit({ ...edit, archived: v === "archived" })}
              >
                <SelectTrigger className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="active">Active</SelectItem>
                  <SelectItem value="archived">Archived</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="grid gap-2">
              <Label>IP pool</Label>
              <Select
                value={edit.ip_pool_id?.toString() ?? "none"}
                onValueChange={(v) =>
                  setEdit({ ...edit, ip_pool_id: v === "none" ? null : Number(v) })
                }
              >
                <SelectTrigger className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="none">Server default pool</SelectItem>
                  {pools.data?.ip_pools.map((p) => (
                    <SelectItem key={p.id} value={p.id.toString()}>
                      {p.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              <p className="text-xs text-muted-foreground">
                Broadcast streams should use a separate pool to keep marketing reputation
                isolated from transactional mail.
              </p>
            </div>
            <div className="grid gap-2">
              <Label>Permalink</Label>
              <Input value={stream.permalink} disabled className="font-mono text-xs" />
              <p className="text-xs text-muted-foreground">The permalink cannot be changed.</p>
            </div>
            <DialogFooter>
              <Button
                onClick={() => saveEdit.mutate()}
                disabled={saveEdit.isPending || !edit.name.trim()}
              >
                {saveEdit.isPending ? "Saving…" : "Save changes"}
              </Button>
            </DialogFooter>
          </div>
        </DialogContent>
      </Dialog>
    </Page>
  )
}

// ----------------------------------------------------------- templates

/// A scaled, sandboxed thumbnail of an HTML body — a fixed 600px canvas
/// shrunk into the card. Variables are filled with sample values so the
/// preview reads like a rendered mail, not raw Mustache.
function TemplateThumbnail({
  html,
  subject,
  textBody,
  wrapper,
}: {
  html: string | null
  subject?: string | null
  textBody?: string | null
  // Optional layout HTML wrapper ({{{ content }}}); when set, the rendered
  // body is wrapped in it so the thumbnail shows the branded shell.
  wrapper?: string | null
}) {
  if (!html) {
    return (
      <div className="flex aspect-[16/10] items-center justify-center rounded-t-md border-b bg-muted/40 text-xs text-muted-foreground">
        Plain-text template
      </div>
    )
  }
  const model = sampleModel(subject, html, textBody)
  const body = renderMustache(html, model)
  const rendered = wrapper
    ? renderMustache(wrapper, { ...(typeof model === "object" && model !== null ? model : {}), content: body })
    : body
  return <ThumbnailFrame rendered={rendered} />
}

// A layout thumbnail: the wrapper rendered around sample body content, so the
// layouts gallery shows each layout as a real mail (like the template cards).
function LayoutThumbnail({ wrapper }: { wrapper: string }) {
  const hasContent = /\{\{\{\s*content\s*\}\}\}|\{\{&\s*content\s*\}\}/.test(wrapper)
  if (!hasContent) {
    return (
      <div className="flex aspect-[16/10] items-center justify-center rounded-t-md border-b bg-muted/40 text-xs text-muted-foreground">
        No preview
      </div>
    )
  }
  const rendered = renderMustache(wrapper, {
    product: "Acme",
    unsubscribe_url: "#",
    content: SAMPLE_BODY,
  })
  return <ThumbnailFrame rendered={rendered} />
}

// A 600×450 render of the mail scaled to exactly fill the card width, measured
// with a ResizeObserver. 600px ≈ the email's own 560px body, so the preview
// reads at a natural size instead of floating tiny in a too-wide viewport.
function ThumbnailFrame({ rendered }: { rendered: string }) {
  const DESIGN_W = 600
  const DESIGN_H = 450
  const ref = useRef<HTMLDivElement>(null)
  const [scale, setScale] = useState(0.52)
  useEffect(() => {
    const el = ref.current
    if (!el) return
    const ro = new ResizeObserver(() => {
      if (el.clientWidth) setScale(el.clientWidth / DESIGN_W)
    })
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  return (
    <div ref={ref} className="relative aspect-[4/3] w-full overflow-hidden rounded-t-md border-b bg-white">
      <iframe
        title="Template thumbnail"
        sandbox=""
        srcDoc={rendered}
        tabIndex={-1}
        aria-hidden
        className="pointer-events-none absolute left-0 top-0 origin-top-left"
        style={{
          width: `${DESIGN_W}px`,
          height: `${DESIGN_H}px`,
          transform: `scale(${scale})`,
          border: "0",
        }}
      />
    </div>
  )
}

/// "Start from library" — the gallery-wizard over the 20 bundled
/// templates (masterplan §4.7). Each entry previews its thumbnail; Import
/// calls the create API with the full body.
function LibraryWizard({
  api,
  existingPermalinks,
  onClose,
  onImported,
}: {
  api: Api
  existingPermalinks: Set<string>
  onClose: () => void
  onImported: () => void
}) {
  const [importing, setImporting] = useState<string | null>(null)
  const [query, setQuery] = useState("")

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return TEMPLATE_LIBRARY
    return TEMPLATE_LIBRARY.filter((t) =>
      [t.name, t.permalink, t.description, t.subject].some((field) =>
        field.toLowerCase().includes(q),
      ),
    )
  }, [query])

  const importedCount = TEMPLATE_LIBRARY.filter((t) =>
    existingPermalinks.has(t.permalink),
  ).length

  async function importTemplate(template: LibraryTemplate) {
    setImporting(template.permalink)
    try {
      await api.templates.create({
        name: template.name,
        subject: template.subject,
        html_body: template.html_body,
        text_body: template.text_body,
      })
      toast.success(`Imported “${template.name}”`)
      onImported()
    } catch (err) {
      errorToast(err, "Could not import the template")
    } finally {
      setImporting(null)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="w-[96vw] gap-3 sm:max-w-5xl">
        <DialogHeader>
          <DialogTitle>Start from the library</DialogTitle>
          <p className="text-sm text-muted-foreground">
            {TEMPLATE_LIBRARY.length} production-ready transactional templates: account
            lifecycle, security, collaboration and commerce. Import one to make it your own.
          </p>
        </DialogHeader>
        <div className="relative">
          <SearchIcon className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground" />
          <Input
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Search templates by name, subject or keyword…"
            className="pl-9"
          />
        </div>

        {/* Fixed-height, scrollable body so the dialog never grows past the
            viewport and its height stays stable while the search filters. */}
        <div className="h-[56vh] overflow-y-auto rounded-md border bg-muted/20 p-4">
          {filtered.length === 0 ? (
            <div className="flex h-full flex-col items-center justify-center gap-1 text-center text-sm text-muted-foreground">
              <p className="font-medium text-foreground">No templates match “{query}”</p>
              <p>Try a different name or keyword.</p>
            </div>
          ) : (
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
              {filtered.map((template) => {
                const already = existingPermalinks.has(template.permalink)
                return (
                  <Card
                    key={template.permalink}
                    className="flex flex-col gap-0 overflow-hidden p-0 transition-shadow hover:shadow-md"
                  >
                    <TemplateThumbnail
                      html={template.html_body}
                      subject={template.subject}
                      textBody={template.text_body}
                    />
                    <CardContent className="flex flex-1 flex-col gap-2 p-4">
                      <div className="min-w-0 space-y-1">
                        <p className="truncate text-sm font-semibold">{template.name}</p>
                        <p className="truncate font-mono text-[11px] text-muted-foreground">
                          {template.subject}
                        </p>
                      </div>
                      <p className="line-clamp-2 flex-1 text-xs text-muted-foreground">
                        {template.description}
                      </p>
                      <Button
                        size="sm"
                        className="mt-1 w-full"
                        variant={already ? "outline" : "default"}
                        disabled={already || importing !== null}
                        onClick={() => importTemplate(template)}
                      >
                        {already ? (
                          <>
                            <CircleCheckIcon className="size-4" /> Imported
                          </>
                        ) : importing === template.permalink ? (
                          "Importing…"
                        ) : (
                          "Import"
                        )}
                      </Button>
                    </CardContent>
                  </Card>
                )
              })}
            </div>
          )}
        </div>

        <DialogFooter className="items-center sm:justify-between">
          <span className="text-xs text-muted-foreground">
            {filtered.length} shown · {importedCount} of {TEMPLATE_LIBRARY.length} imported
          </span>
          <Button variant="outline" onClick={onClose}>
            Done
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/// "Copy to server…" — pushes the template to a sibling server of the same
/// organization via the management API (member role or above).
function CopyTemplateDialog({
  org,
  server,
  template,
  onClose,
}: {
  org: string
  server: string
  template: Template
  onClose: () => void
}) {
  const servers = useQuery({
    queryKey: ["servers", org],
    queryFn: () => adminApi.servers(org).list(),
  })
  const targets =
    servers.data?.servers.filter((candidate) => candidate.permalink !== server) ?? []
  const [target, setTarget] = useState("")
  const [overwrite, setOverwrite] = useState(false)
  const [busy, setBusy] = useState(false)

  async function copy() {
    setBusy(true)
    try {
      await adminApi.templates(org, server).copyTo(template.permalink, target, overwrite)
      toast.success(`Copied "${template.name}" to ${target}`)
      onClose()
    } catch (err) {
      if (err instanceof ApiError && err.status === 422 && !overwrite) {
        toast.error(`${err.message}. Enable "Overwrite" to replace it.`)
      } else {
        errorToast(err, "Could not copy the template")
      }
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Copy “{template.name}” to another server</DialogTitle>
        </DialogHeader>
        {targets.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            This organization has no other server to copy to.
          </p>
        ) : (
          <div className="grid gap-4">
            <div className="grid gap-2">
              <Label>Target server (same organization)</Label>
              <Select value={target || undefined} onValueChange={setTarget}>
                <SelectTrigger>
                  <SelectValue placeholder="Choose a server…" />
                </SelectTrigger>
                <SelectContent>
                  {targets.map((candidate) => (
                    <SelectItem key={candidate.id} value={candidate.permalink}>
                      {candidate.name}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                className="size-4 accent-primary"
                checked={overwrite}
                onChange={(e) => setOverwrite(e.target.checked)}
              />
              Overwrite if “{template.permalink}” already exists there
            </label>
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Cancel
          </Button>
          <Button onClick={copy} disabled={busy || !target}>
            Copy
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/// The templates gallery (masterplan §4.7): rendered mini-thumbnails,
/// slug badge and Published/Archived status; "New template" and Edit open
/// the focus-mode split editor (a route), "Start from library" the
/// gallery-wizard, "Copy to server…" the sibling-server push.
export function Templates({
  api,
  org,
  server,
  view,
}: {
  api: Api
  org: string
  server: string
  view: "templates" | "layouts"
}) {
  const router = useRouter()
  const queryClient = useQueryClient()
  const templates = useQuery({ queryKey: ["sapi-templates"], queryFn: api.templates.list })
  const layouts = useQuery({ queryKey: ["sapi-layouts"], queryFn: api.layouts.list })
  const wrapperById = useMemo(() => {
    const map = new Map<number, string>()
    for (const l of layouts.data?.layouts ?? []) map.set(l.id, l.html_wrapper)
    return map
  }, [layouts.data])
  const layoutPermalinkById = useMemo(() => {
    const map = new Map<number, string>()
    for (const l of layouts.data?.layouts ?? []) map.set(l.id, l.permalink)
    return map
  }, [layouts.data])
  const [library, setLibrary] = useState(false)
  const [copying, setCopying] = useState<Template | null>(null)
  const [exportOpen, setExportOpen] = useState(false)
  const [importOpen, setImportOpen] = useState(false)
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["sapi-templates"] })
  const invalidateLayouts = () => queryClient.invalidateQueries({ queryKey: ["sapi-layouts"] })

  const base = `/orgs/${org}/servers/${server}/templates`
  const layoutsBase = `/orgs/${org}/servers/${server}/layouts`
  const editorHref = (permalink: string) => `${base}/${encodeURIComponent(permalink)}`
  const layoutHref = (permalink: string) => `${layoutsBase}/${encodeURIComponent(permalink)}`
  const existingPermalinks = new Set(templates.data?.templates.map((t) => t.permalink) ?? [])
  const templateRows = templates.data?.templates ?? []
  const layoutRows = layouts.data?.layouts ?? []

  // Templates and layouts carry HTML bodies, so JSON is the natural export
  // shape; the export dialog still offers CSV too.
  const templateExportColumns: ExportColumn<Template>[] = [
    { key: "name", label: "Name", accessor: (t) => t.name },
    { key: "permalink", label: "Permalink", accessor: (t) => t.permalink },
    { key: "subject", label: "Subject", accessor: (t) => t.subject ?? "" },
    { key: "html_body", label: "HTML body", accessor: (t) => t.html_body ?? "" },
    { key: "text_body", label: "Text body", accessor: (t) => t.text_body ?? "" },
    {
      key: "layout",
      label: "Layout",
      accessor: (t) => (t.layout_id ? layoutPermalinkById.get(t.layout_id) ?? "" : ""),
    },
    { key: "archived", label: "Archived", accessor: (t) => t.archived },
  ]
  const templateImportColumns: ImportColumn[] = [
    { key: "name", label: "Name", example: "Welcome email", required: true },
    { key: "subject", label: "Subject", example: "Welcome to {{ product }}" },
    { key: "html_body", label: "HTML body", example: "<h1>Hello {{ name }}</h1>" },
    { key: "text_body", label: "Text body", example: "Hello {{ name }}" },
    { key: "layout", label: "Layout permalink", example: "" },
  ]
  const layoutExportColumns: ExportColumn<Layout>[] = [
    { key: "name", label: "Name", accessor: (l) => l.name },
    { key: "permalink", label: "Permalink", accessor: (l) => l.permalink },
    { key: "html_wrapper", label: "HTML wrapper", accessor: (l) => l.html_wrapper },
    { key: "text_wrapper", label: "Text wrapper", accessor: (l) => l.text_wrapper ?? "" },
  ]
  const layoutImportColumns: ImportColumn[] = [
    { key: "name", label: "Name", example: "Default layout", required: true },
    {
      key: "html_wrapper",
      label: "HTML wrapper",
      example: "<html><body>{{{ content }}}</body></html>",
      required: true,
    },
    { key: "text_wrapper", label: "Text wrapper", example: "{{{ content }}}" },
  ]

  return (
    <Page
      variant="scroll"
      header={
        <div className="mb-0 flex flex-wrap items-center justify-between gap-3">
          <Tabs
            value={view}
            onValueChange={(v) => router.push(v === "layouts" ? layoutsBase : base)}
          >
            <TabsList>
              <TabsTrigger value="templates">Templates</TabsTrigger>
              <TabsTrigger value="layouts">Layouts</TabsTrigger>
            </TabsList>
          </Tabs>
          <div className="flex items-center gap-2">
            <Button variant="outline" size="sm" onClick={() => setImportOpen(true)}>
              <UploadIcon className="size-4" /> Import
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => setExportOpen(true)}
              disabled={(view === "templates" ? templateRows.length : layoutRows.length) === 0}
            >
              <DownloadIcon className="size-4" /> Export
            </Button>
            {view === "templates" ? (
              <>
                <Button variant="outline" size="sm" onClick={() => setLibrary(true)}>
                  <SparklesIcon className="size-4" /> Start from library
                </Button>
                <Button size="sm" onClick={() => router.push(`${base}/new`)}>
                  <PlusIcon className="size-4" /> New template
                </Button>
              </>
            ) : (
              <Button size="sm" onClick={() => router.push(`${layoutsBase}/new`)}>
                <PlusIcon className="size-4" /> New layout
              </Button>
            )}
          </div>
        </div>
      }
    >
      {view === "layouts" ? (
        layoutRows.length === 0 ? (
          <EmptyState
            icon={LayersIcon}
            title="No layouts yet"
            description="A layout is the shared shell (logo, header, footer) that wraps every mail. Create one and templates can use it."
            action={{ label: "New layout", onClick: () => router.push(`${layoutsBase}/new`) }}
          />
        ) : (
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
            {layoutRows.map((layout) => (
              <Card key={layout.id} className="gap-0 overflow-hidden p-0">
                <Link href={layoutHref(layout.permalink)} aria-label={`Edit ${layout.name}`}>
                  <LayoutThumbnail wrapper={layout.html_wrapper} />
                </Link>
                <CardContent className="grid gap-2 p-3">
                  <div className="min-w-0">
                    <Link
                      href={layoutHref(layout.permalink)}
                      className="block truncate text-sm font-medium transition-colors hover:text-primary hover:underline"
                    >
                      {layout.name}
                    </Link>
                    <p className="truncate font-mono text-xs text-muted-foreground">
                      {layout.permalink}
                    </p>
                  </div>
                  <div className="mt-1 flex flex-wrap items-center gap-2">
                    <Button variant="outline" size="sm" asChild>
                      <Link href={layoutHref(layout.permalink)}>Edit</Link>
                    </Button>
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={async () => {
                        try {
                          await api.layouts.create({
                            name: `${layout.name} (copy)`,
                            html_wrapper: layout.html_wrapper,
                            ...(layout.text_wrapper ? { text_wrapper: layout.text_wrapper } : {}),
                          })
                          toast.success(`Duplicated “${layout.name}”`)
                          invalidateLayouts()
                        } catch (err) {
                          errorToast(err, "Could not duplicate the layout")
                        }
                      }}
                    >
                      Duplicate
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="text-muted-foreground hover:text-destructive"
                      onClick={async () => {
                        try {
                          await api.layouts.delete(layout.permalink)
                          invalidateLayouts()
                        } catch (err) {
                          errorToast(err, "Could not delete the layout")
                        }
                      }}
                    >
                      Delete
                    </Button>
                  </div>
                </CardContent>
              </Card>
            ))}
          </div>
        )
      ) : templates.data?.templates.length === 0 ? (
        <EmptyState
          icon={FileTextIcon}
          title="No templates yet"
          description="Write a Mustache-style template once and render it with fresh data on every send, or start from one of 20 ready-made designs."
          action={{ label: "New template", onClick: () => router.push(`${base}/new`) }}
          secondaryAction={{ label: "Start from library", onClick: () => setLibrary(true) }}
        />
      ) : (
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2 lg:grid-cols-3">
          {templates.data?.templates.map((template) => (
            <Card key={template.id} className="gap-0 overflow-hidden p-0">
              <TemplateThumbnail
                html={template.html_body}
                subject={template.subject}
                textBody={template.text_body}
                wrapper={template.layout_id ? wrapperById.get(template.layout_id) : null}
              />
              <CardContent className="grid gap-2 p-3">
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0">
                    <Link
                      href={editorHref(template.permalink)}
                      className="block truncate text-sm font-medium transition-colors hover:text-primary hover:underline"
                    >
                      {template.name}
                    </Link>
                    <p className="truncate font-mono text-xs text-muted-foreground">
                      {template.permalink}
                    </p>
                  </div>
                  <StatusPill status={template.archived ? "draft" : "published"} />
                </div>
                <p className="truncate text-xs text-muted-foreground">{template.subject ?? "—"}</p>
                <div className="mt-1 flex flex-wrap items-center gap-2">
                  <Button variant="outline" size="sm" asChild>
                    <Link href={editorHref(template.permalink)}>Edit</Link>
                  </Button>
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={async () => {
                      try {
                        const layoutPermalink = template.layout_id
                          ? layoutPermalinkById.get(template.layout_id)
                          : undefined
                        await api.templates.create({
                          name: `${template.name} (copy)`,
                          ...(template.subject ? { subject: template.subject } : {}),
                          ...(template.html_body ? { html_body: template.html_body } : {}),
                          ...(template.text_body ? { text_body: template.text_body } : {}),
                          ...(layoutPermalink ? { layout: layoutPermalink } : {}),
                        })
                        toast.success(`Duplicated “${template.name}”`)
                        invalidate()
                      } catch (err) {
                        errorToast(err, "Could not duplicate the template")
                      }
                    }}
                  >
                    Duplicate
                  </Button>
                  <Button variant="outline" size="sm" onClick={() => setCopying(template)}>
                    Copy to server…
                  </Button>
                  {!template.archived && (
                    <Button
                      variant="ghost"
                      size="sm"
                      onClick={async () => {
                        try {
                          await api.templates.archive(template.permalink)
                          invalidate()
                        } catch (err) {
                          errorToast(err, "Could not archive the template")
                        }
                      }}
                    >
                      Archive
                    </Button>
                  )}
                </div>
              </CardContent>
            </Card>
          ))}
        </div>
      )}
      {library && (
        <LibraryWizard
          api={api}
          existingPermalinks={existingPermalinks}
          onClose={() => setLibrary(false)}
          onImported={invalidate}
        />
      )}
      {copying && (
        <CopyTemplateDialog
          org={org}
          server={server}
          template={copying}
          onClose={() => setCopying(null)}
        />
      )}
      {view === "templates" ? (
        <>
          <DataExportDialog
            open={exportOpen}
            onOpenChange={setExportOpen}
            title="Export templates"
            defaultFormat="json"
            filename={`templates-${server}`}
            columns={templateExportColumns}
            rows={templateRows}
          />
          <DataImportDialog
            open={importOpen}
            onOpenChange={setImportOpen}
            title="Import templates"
            templateFilename="templates-template"
            columns={templateImportColumns}
            onDone={invalidate}
            onImport={(imported, onProgress) =>
              runRowImport(
                imported,
                (r) =>
                  api.templates.create({
                    name: r.name,
                    ...(r.subject ? { subject: r.subject } : {}),
                    ...(r.html_body ? { html_body: r.html_body } : {}),
                    ...(r.text_body ? { text_body: r.text_body } : {}),
                    ...(r.layout ? { layout: r.layout } : {}),
                  }),
                onProgress,
              )
            }
          />
        </>
      ) : (
        <>
          <DataExportDialog
            open={exportOpen}
            onOpenChange={setExportOpen}
            title="Export layouts"
            defaultFormat="json"
            filename={`layouts-${server}`}
            columns={layoutExportColumns}
            rows={layoutRows}
          />
          <DataImportDialog
            open={importOpen}
            onOpenChange={setImportOpen}
            title="Import layouts"
            templateFilename="layouts-template"
            columns={layoutImportColumns}
            onDone={invalidateLayouts}
            onImport={(imported, onProgress) =>
              runRowImport(
                imported,
                (r) =>
                  api.layouts.create({
                    name: r.name,
                    html_wrapper: r.html_wrapper,
                    ...(r.text_wrapper ? { text_wrapper: r.text_wrapper } : {}),
                  }),
                onProgress,
              )
            }
          />
        </>
      )}
    </Page>
  )
}

// ---------------------------------------------------------------- shell

const MessagingContext = createContext<Api | null>(null)
type ApiP1 = ReturnType<typeof serverApiP1>
const MessagingP1Context = createContext<ApiP1 | null>(null)

/// The server API bound to the first active API credential; only
/// available inside <MessagingShell>.
export function useMessagingApi(): Api {
  const api = useContext(MessagingContext)
  if (!api) throw new Error("useMessagingApi must be used inside MessagingShell")
  return api
}

/// The P1 additions to the server API (tags, logs, opens/clicks, raw),
/// bound to the same credential. Only available inside <MessagingShell>.
export function useMessagingApiP1(): ApiP1 {
  const api = useContext(MessagingP1Context)
  if (!api) throw new Error("useMessagingApiP1 must be used inside MessagingShell")
  return api
}


// Provides the server messaging API contexts (base + P1), bound to an
// active API credential — or a "connect a credential" prompt if none.
// Reusable outside the messaging tabs (e.g. the Statistics block on the
// server dashboard).
export function MessagingApiProvider({
  org,
  server,
  children,
}: {
  org: string
  server: string
  children: React.ReactNode
}) {
  const credentials = useQuery({
    queryKey: ["credentials", org, server],
    queryFn: () => adminApi.credentials(org, server).list(),
  })
  const apiKey = useMemo(
    () => messagingAuth(credentials.data?.credentials, org, server),
    [credentials.data, org, server],
  )
  const api = useMemo(() => (apiKey ? serverApi(apiKey) : null), [apiKey])
  const apiP1 = useMemo(() => (apiKey ? serverApiP1(apiKey) : null), [apiKey])

  if (credentials.isLoading) {
    return <p className="text-sm text-muted-foreground">Loading…</p>
  }
  if (!api || !apiP1) {
    return (
      <EmptyState
        icon={KeyRoundIcon}
        title="Connect an API credential"
        description="Delivery stats come from the server's own API. Create an API credential to light this up."
        action={{
          label: "Create API credential",
          href: `/orgs/${org}/servers/${server}/credentials`,
        }}
      />
    )
  }
  return (
    <MessagingContext.Provider value={api}>
      <MessagingP1Context.Provider value={apiP1}>{children}</MessagingP1Context.Provider>
    </MessagingContext.Provider>
  )
}

// The messaging "Summary" (delivery counters + recent bounces), self-
// contained for use outside the messaging tabs (e.g. the server dashboard).
function StatsViewBound() {
  const api = useMessagingApi()
  return <StatsView api={api} />
}

export function ServerSummary({ org, server }: { org: string; server: string }) {
  return (
    <MessagingApiProvider org={org} server={server}>
      <StatsViewBound />
    </MessagingApiProvider>
  )
}

// Standalone (own server-nav item) wrappers for messaging resources that
// moved out of the messaging tab bar. Each binds the messaging API.
function StreamsBound() {
  const api = useMessagingApi()
  return <Streams api={api} />
}
export function ServerStreams({ org, server }: { org: string; server: string }) {
  return (
    <MessagingApiProvider org={org} server={server}>
      <StreamsBound />
    </MessagingApiProvider>
  )
}

function QueueBound() {
  const api = useMessagingApi()
  return <InboundQueue api={api} />
}
export function ServerQueue({ org, server }: { org: string; server: string }) {
  return (
    <MessagingApiProvider org={org} server={server}>
      <QueueBound />
    </MessagingApiProvider>
  )
}

export function ServerLogs({ org, server }: { org: string; server: string }) {
  return (
    <MessagingApiProvider org={org} server={server}>
      <LogsView />
    </MessagingApiProvider>
  )
}

function TemplatesBound({
  org,
  server,
  view,
}: {
  org: string
  server: string
  view: "templates" | "layouts"
}) {
  const api = useMessagingApi()
  return <Templates api={api} org={org} server={server} view={view} />
}
export function ServerTemplates({
  org,
  server,
  view = "templates",
}: {
  org: string
  server: string
  view?: "templates" | "layouts"
}) {
  return (
    <MessagingApiProvider org={org} server={server}>
      <TemplatesBound org={org} server={server} view={view} />
    </MessagingApiProvider>
  )
}

// The messaging area no longer has a tab bar — it just provides the
// server messaging API context to its (single) page.
export function MessagingShell({
  org,
  server,
  children,
}: {
  org: string
  server: string
  children: React.ReactNode
}) {
  return (
    <MessagingApiProvider org={org} server={server}>
      {children}
    </MessagingApiProvider>
  )
}
