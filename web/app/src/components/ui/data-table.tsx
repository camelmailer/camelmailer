"use client"

// A reusable, scanning-optimized data table (shadcn + TanStack Table),
// following the datatable-ux rules: prominent search, optional Filter
// dropdowns for a primary dimension, sortable headers with a visible
// affordance, a distinct tinted header, roomy hairline-divided rows, a
// one-scale text-sm chrome, normal-case headers, left-aligned data
// columns (numbers included) with only the trailing actions column
// right-aligned, real loading/empty states and a pagination footer
// (rows-per-page + prev/next). Paging and sorting run client-side, or on
// the server when `manual` is given. Every dashboard table reuses this.

import * as React from "react"
import {
  type CellData,
  type ColumnDef,
  type ColumnFiltersState,
  type Header,
  type PaginationState,
  type RowData,
  type RowSelectionState,
  type SortingState,
  type TableFeatures,
  flexRender,
  functionalUpdate,
  useTable,
} from "@tanstack/react-table"
import {
  ArrowDownIcon,
  ArrowUpIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
  ChevronsUpDownIcon,
  ListFilterIcon,
  SearchIcon,
  XIcon,
} from "lucide-react"

import { cn } from "@/lib/utils"
import {
  type DataTableFeatures,
  dataTableFeatures as features,
  searchRows,
} from "@/components/ui/data-table-features"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"

// meta.align is retained for column defs but no longer drives layout:
// alignment is derived from the column id (only "actions" is right-aligned).
declare module "@tanstack/react-table" {
  // The type parameters have to repeat the library's own signature for the
  // declaration to merge, even though none is used here.
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  interface ColumnMeta<TFeatures extends TableFeatures, TData extends RowData, TValue extends CellData = CellData> {
    align?: "left" | "right"
  }
}

/** A column of a {@link DataTable}. */
export type DataTableColumn<TData extends RowData, TValue extends CellData = CellData> = ColumnDef<
  DataTableFeatures,
  TData,
  TValue
>

/** Server-side paging (and optionally sorting) for a {@link DataTable}: `data`
 *  is already one page, `rowCount` is the total the server reported. */
export type DataTableManual = {
  rowCount: number
  pagination: PaginationState
  onPaginationChange: (pagination: PaginationState) => void
  /** Controlled server-side sorting. Without it, sorting is turned off. */
  sorting?: SortingState
  onSortingChange?: (sorting: SortingState) => void
}

export type DataTableFilter = {
  /** The column id to filter on (its value must match an option value). */
  columnId: string
  label: string
  options: { label: string; value: string }[]
  /** The option selected when the table first renders (default: All). */
  defaultValue?: string
}

const PAGE_SIZES = [10, 20, 50, 100]

/** A native checkbox that can also show the mixed state, which only exists
 *  as a DOM property. */
function SelectBox({
  checked,
  indeterminate = false,
  onChange,
  label,
}: {
  checked: boolean
  indeterminate?: boolean
  onChange: (checked: boolean) => void
  label: string
}) {
  const ref = React.useRef<HTMLInputElement>(null)
  React.useEffect(() => {
    if (ref.current) ref.current.indeterminate = indeterminate
  }, [indeterminate])
  return (
    <input
      ref={ref}
      type="checkbox"
      aria-label={label}
      className="size-4 cursor-pointer accent-primary align-middle"
      checked={checked}
      onChange={(e) => onChange(e.target.checked)}
      onClick={(e) => e.stopPropagation()}
    />
  )
}

export function DataTable<TData extends RowData>({
  columns,
  data,
  searchPlaceholder = "Search…",
  searchKeys,
  searchable = true,
  filters = [],
  loading = false,
  emptyText = "Nothing here yet.",
  initialPageSize = 10,
  actions,
  fillHeight = false,
  getRowId,
  bulkActions,
  manual,
}: {
  columns: DataTableColumn<TData>[]
  data: TData[]
  searchPlaceholder?: string
  /** Row fields the global search matches against (defaults to all string cells). */
  searchKeys?: (keyof TData)[]
  /** Hide the built-in search box (e.g. when the page already searches server-side). */
  searchable?: boolean
  filters?: DataTableFilter[]
  loading?: boolean
  emptyText?: string
  initialPageSize?: number
  actions?: React.ReactNode
  /** Fill the parent's height: the rows scroll inside the bordered box with a
   *  sticky header, while the toolbar and pagination stay pinned. Use inside a
   *  <Page variant="fill">. */
  fillHeight?: boolean
  /** A stable id per row, so a selection survives a refetch. */
  getRowId?: (row: TData) => string
  /** Turns on row selection: a checkbox column in front, and these actions
   *  in the toolbar while rows are selected. The header checkbox takes the
   *  rows of the current page, after search and filters. */
  bulkActions?: (selected: TData[], clear: () => void) => React.ReactNode
  /** Page (and sort) on the server. Search and filters then live outside
   *  the table (`searchable={false}`), since the rows are only one page. */
  manual?: DataTableManual
}) {
  const [sorting, setSorting] = React.useState<SortingState>([])
  const [columnFilters, setColumnFilters] = React.useState<ColumnFiltersState>(() =>
    filters
      .filter((f) => f.defaultValue !== undefined)
      .map((f) => ({ id: f.columnId, value: f.defaultValue })),
  )
  const [globalFilter, setGlobalFilter] = React.useState("")
  const [rowSelection, setRowSelection] = React.useState<RowSelectionState>({})

  const allColumns = React.useMemo<DataTableColumn<TData>[]>(() => {
    if (!bulkActions) return columns
    const select: DataTableColumn<TData> = {
      id: "select",
      enableSorting: false,
      header: ({ table }) => (
        <SelectBox
          label="Select all rows on this page"
          checked={table.getIsAllPageRowsSelected()}
          // v9: "some" means at least one, so a full page is not mixed.
          indeterminate={table.getIsSomePageRowsSelected() && !table.getIsAllPageRowsSelected()}
          onChange={(checked) => table.toggleAllPageRowsSelected(checked)}
        />
      ),
      cell: ({ row }) => (
        <SelectBox
          label="Select row"
          checked={row.getIsSelected()}
          onChange={(checked) => row.toggleSelected(checked)}
        />
      ),
    }
    return [select, ...columns]
  }, [bulkActions, columns])

  const manualSorting = !!manual?.onSortingChange
  const table = useTable({
    features,
    data,
    columns: allColumns,
    state: {
      sorting: manualSorting ? (manual!.sorting ?? []) : sorting,
      columnFilters,
      globalFilter,
      rowSelection,
      ...(manual ? { pagination: manual.pagination } : {}),
    },
    enableRowSelection: !!bulkActions,
    onRowSelectionChange: setRowSelection,
    getRowId: getRowId ? (row) => getRowId(row) : undefined,
    onSortingChange: manualSorting
      ? (updater) => manual!.onSortingChange!(functionalUpdate(updater, manual!.sorting ?? []))
      : setSorting,
    onColumnFiltersChange: setColumnFilters,
    onGlobalFilterChange: setGlobalFilter,
    globalFilterFn: searchRows<TData>(searchKeys),
    initialState: { pagination: { pageIndex: 0, pageSize: initialPageSize } },
    ...(manual
      ? {
          manualPagination: true,
          manualSorting,
          enableSorting: manualSorting,
          rowCount: manual.rowCount,
          onPaginationChange: (updater) =>
            manual.onPaginationChange(functionalUpdate(updater, manual.pagination)),
        }
      : {}),
  })

  const rows = table.getRowModel().rows
  const total = manual ? manual.rowCount : table.getFilteredRowModel().rows.length
  const { pageIndex, pageSize } = table.state.pagination
  const first = total === 0 ? 0 : pageIndex * pageSize + 1
  const last = Math.min((pageIndex + 1) * pageSize, total)

  // Only rows still in the data count, so a deleted row drops out by itself.
  const selected = table.getSelectedRowModel().rows.map((row) => row.original)
  const clearSelection = () => setRowSelection({})

  const showToolbar = searchable || filters.length > 0 || !!actions || !!bulkActions

  // Fill mode renders the header and body as SEPARATE tables so the scrollbar
  // sits beside the rows only (not over the header) and the header underline
  // stays put. We mirror the body's natural column widths onto the header and
  // reserve the body's scrollbar width behind the header background, so the
  // two stay pixel-aligned.
  const bodyScrollRef = React.useRef<HTMLDivElement>(null)
  const headerScrollRef = React.useRef<HTMLDivElement>(null)
  const bodyTableRef = React.useRef<HTMLTableElement>(null)
  const [colWidths, setColWidths] = React.useState<number[]>([])
  const [scrollbarW, setScrollbarW] = React.useState(0)

  React.useEffect(() => {
    if (!fillHeight) return
    const measure = () => {
      const scroller = bodyScrollRef.current
      if (scroller) {
        const sbw = scroller.offsetWidth - scroller.clientWidth
        setScrollbarW((p) => (Math.abs(p - sbw) < 0.5 ? p : sbw))
      }
      const firstRow = bodyTableRef.current?.querySelector<HTMLTableRowElement>(
        "tbody > tr[data-row]",
      )
      if (firstRow && firstRow.children.length === allColumns.length) {
        const widths = Array.from(firstRow.children).map(
          (c) => (c as HTMLElement).getBoundingClientRect().width,
        )
        setColWidths((p) =>
          p.length === widths.length && p.every((w, i) => Math.abs(w - widths[i]) < 0.5)
            ? p
            : widths,
        )
      }
    }
    measure()
    const ro = new ResizeObserver(measure)
    const s = bodyScrollRef.current
    const t = bodyTableRef.current
    if (s) ro.observe(s)
    if (t) ro.observe(t)
    return () => ro.disconnect()
  }, [fillHeight, rows.length, allColumns.length, pageIndex, pageSize])

  // Shared cell renderers so header/body markup is identical in both modes.
  const renderHeadCell = (header: Header<DataTableFeatures, TData, CellData>) => {
    const canSort = header.column.getCanSort()
    const sorted = header.column.getIsSorted()
    // Only the trailing actions column is right-aligned; data stays left.
    const right = header.column.id === "actions"
    return (
      <TableHead
        key={header.id}
        className={cn(
          "h-10 text-xs font-medium text-muted-foreground",
          right && "text-right",
          header.column.id === "select" && "w-10",
        )}
      >
        {header.isPlaceholder ? null : canSort ? (
          <button
            type="button"
            onClick={header.column.getToggleSortingHandler()}
            className={cn(
              "flex cursor-pointer items-center gap-1 select-none hover:text-primary",
              right && "ml-auto flex-row-reverse",
              sorted && "text-primary",
            )}
          >
            {flexRender(header.column.columnDef.header, header.getContext())}
            {sorted === "asc" ? (
              <ArrowUpIcon className="size-3.5" />
            ) : sorted === "desc" ? (
              <ArrowDownIcon className="size-3.5" />
            ) : (
              <ChevronsUpDownIcon className="size-3.5 opacity-50" />
            )}
          </button>
        ) : (
          flexRender(header.column.columnDef.header, header.getContext())
        )}
      </TableHead>
    )
  }

  const bodyRowsNode = loading ? (
    Array.from({ length: 5 }).map((_, i) => (
      <TableRow key={i} className="hover:bg-transparent">
        {allColumns.map((_c, j) => (
          <TableCell key={j} className="py-3">
            <div className="h-4 w-2/3 animate-pulse rounded bg-muted" />
          </TableCell>
        ))}
      </TableRow>
    ))
  ) : rows.length === 0 ? (
    <TableRow className="hover:bg-transparent">
      <TableCell
        colSpan={allColumns.length}
        className="py-10 text-center text-sm text-muted-foreground"
      >
        {emptyText}
      </TableCell>
    </TableRow>
  ) : (
    rows.map((row) => (
      <TableRow
        key={row.id}
        data-row
        data-state={row.getIsSelected() ? "selected" : undefined}
        className="group"
      >
        {/* No column-visibility feature: every cell is visible. */}
        {row.getAllCells().map((cell) => (
          <TableCell
            key={cell.id}
            className={cn(
              "py-3",
              cell.column.id === "actions" && "text-right",
              cell.column.id === "select" && "w-10",
            )}
          >
            {flexRender(cell.column.columnDef.cell, cell.getContext())}
          </TableCell>
        ))}
      </TableRow>
    ))
  )

  return (
    <div className={cn("flex flex-col gap-3", fillHeight && "min-h-0 flex-1")}>
      {/* Toolbar: search + filters (left), actions (right). */}
      {showToolbar && (
      <div className={cn("flex flex-wrap items-center gap-2", fillHeight && "shrink-0")}>
        {searchable && (
          <div className="relative w-full md:w-1/3">
            <SearchIcon className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={globalFilter}
              onChange={(e) => setGlobalFilter(e.target.value)}
              placeholder={searchPlaceholder}
              className="h-8 pl-9"
            />
          </div>
        )}
        {filters.map((f) => {
          const col = table.getColumn(f.columnId)
          const active = (col?.getFilterValue() as string | undefined) ?? ""
          const activeLabel = f.options.find((o) => o.value === active)?.label
          return (
            <DropdownMenu key={f.columnId}>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="outline"
                  size="sm"
                  className={cn("gap-2", active && "border-primary/40 text-primary")}
                >
                  <ListFilterIcon className="size-4" />
                  {activeLabel ?? f.label}
                  <ChevronsUpDownIcon className="size-3.5 opacity-60" />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="start" className="min-w-44">
                <DropdownMenuLabel className="text-xs text-muted-foreground">
                  {f.label}
                </DropdownMenuLabel>
                <DropdownMenuCheckboxItem
                  checked={!active}
                  onCheckedChange={() => col?.setFilterValue(undefined)}
                >
                  All
                </DropdownMenuCheckboxItem>
                <DropdownMenuSeparator />
                {f.options.map((o) => (
                  <DropdownMenuCheckboxItem
                    key={o.value}
                    checked={active === o.value}
                    onCheckedChange={() =>
                      col?.setFilterValue(active === o.value ? undefined : o.value)
                    }
                  >
                    {o.label}
                  </DropdownMenuCheckboxItem>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>
          )
        })}
        {bulkActions && selected.length > 0 && (
          <div className="flex items-center gap-2 rounded-md border border-primary/30 bg-primary/5 py-0.5 pr-0.5 pl-3 text-sm">
            <span className="tabular-nums">{selected.length} selected</span>
            {bulkActions(selected, clearSelection)}
            <Button variant="ghost" size="icon" className="size-7" onClick={clearSelection}>
              <XIcon className="size-4" />
              <span className="sr-only">Clear selection</span>
            </Button>
          </div>
        )}
        {actions && <div className="ml-auto flex items-center gap-2">{actions}</div>}
      </div>
      )}

      {/* Table. */}
      {fillHeight ? (
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border">
          {/* Header: full width, its bottom border stays put. The body's
              scrollbar width is reserved behind the header background so the
              two tables line up; horizontal scroll is mirrored from the body. */}
          <div
            ref={headerScrollRef}
            className="shrink-0 overflow-x-auto overflow-y-hidden border-b bg-muted [&::-webkit-scrollbar]:hidden"
            style={{ paddingRight: scrollbarW, scrollbarWidth: "none" }}
          >
            <table
              className="w-full caption-bottom text-sm"
              style={colWidths.length ? { tableLayout: "fixed" } : undefined}
            >
              {colWidths.length > 0 && (
                <colgroup>
                  {colWidths.map((w, i) => (
                    <col key={i} style={{ width: `${w}px` }} />
                  ))}
                </colgroup>
              )}
              <TableHeader>
                {table.getHeaderGroups().map((hg) => (
                  <TableRow key={hg.id} className="border-0 hover:bg-transparent">
                    {hg.headers.map(renderHeadCell)}
                  </TableRow>
                ))}
              </TableHeader>
            </table>
          </div>
          {/* Body: the only scroller, so the scrollbar sits beside the rows. */}
          <div
            ref={bodyScrollRef}
            className="min-h-0 flex-1 overflow-auto"
            onScroll={(e) => {
              if (headerScrollRef.current)
                headerScrollRef.current.scrollLeft = e.currentTarget.scrollLeft
            }}
          >
            <table ref={bodyTableRef} className="w-full caption-bottom text-sm">
              <TableBody>{bodyRowsNode}</TableBody>
            </table>
          </div>
        </div>
      ) : (
        <div className="overflow-hidden rounded-lg border">
          <Table>
            <TableHeader className="bg-muted/60">
              {table.getHeaderGroups().map((hg) => (
                <TableRow key={hg.id} className="hover:bg-transparent">
                  {hg.headers.map(renderHeadCell)}
                </TableRow>
              ))}
            </TableHeader>
            <TableBody>{bodyRowsNode}</TableBody>
          </Table>
        </div>
      )}

      {/* Footer: range + rows-per-page (left), prev / page / next (right). */}
      <div
        className={cn(
          "flex flex-wrap items-center gap-3 text-sm text-muted-foreground",
          fillHeight && "shrink-0 border-t pt-3",
        )}
      >
        <span>
          Showing {first}–{last} of {total}
        </span>
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button variant="outline" size="sm" className="gap-1.5">
              {pageSize} / page
              <ChevronsUpDownIcon className="size-3.5 opacity-60" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="start">
            {PAGE_SIZES.map((s) => (
              <DropdownMenuCheckboxItem
                key={s}
                checked={pageSize === s}
                onCheckedChange={() => table.setPageSize(s)}
              >
                {s} per page
              </DropdownMenuCheckboxItem>
            ))}
          </DropdownMenuContent>
        </DropdownMenu>
        <div className="ml-auto flex items-center gap-2">
          <Button
            variant="outline"
            size="sm"
            onClick={() => table.previousPage()}
            disabled={!table.getCanPreviousPage()}
          >
            <ChevronLeftIcon className="size-4" /> Previous
          </Button>
          <span className="tabular-nums">
            Page {pageIndex + 1} of {table.getPageCount() || 1}
          </span>
          <Button
            variant="outline"
            size="sm"
            onClick={() => table.nextPage()}
            disabled={!table.getCanNextPage()}
          >
            Next <ChevronRightIcon className="size-4" />
          </Button>
        </div>
      </div>
    </div>
  )
}
