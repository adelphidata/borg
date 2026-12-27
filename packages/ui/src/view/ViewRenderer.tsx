import { useId, useMemo, useState, type FormEvent, type ReactNode } from "react";
import { Markdown } from "../components/Markdown";
import { BarList, CartesianChart, DonutChart, percent } from "./charts";
import {
  cellText,
  chartData,
  columnIndex,
  donutData,
  filterChoices,
  filterKey,
  formatNumber,
  formMessage,
  measureLabel,
  measureUnit,
  measureValue,
  missingFields,
  tableData,
  visibleRows,
  type FilterValue,
  type FormValues,
  type Selections,
} from "./compute";
import type {
  Cell,
  ChartWidget,
  ColumnType,
  Dataset,
  FormField,
  FormWidget,
  Size,
  StatWidget,
  TableSort,
  TableWidget,
  ViewFilter,
  ViewSpec,
  Widget,
} from "./spec";

/**
 * A view: data and a layout of widgets, drawn with the design system.
 *
 * It takes the view and gives back markup. Filters and sorts are state of
 * this component and work on the rows the view carries, so it needs no
 * daemon. A form's answers leave through `onSubmit`; without one (a shared or
 * exported view has nobody to send to) a form is shown and cannot be sent.
 */
export function ViewRenderer({
  spec,
  onSubmit,
  sendHint,
}: {
  spec: ViewSpec;
  /** Gets a filled form as the message to send to Borg. */
  onSubmit?: (message: string) => void;
  /**
   * Shown under a form that cannot be sent: where it can be. A form that is
   * grey for no stated reason looks broken.
   */
  sendHint?: string;
}) {
  const [selections, setSelections] = useState<Selections>({});
  const rows = useMemo(() => visibleRows(spec, selections), [spec, selections]);
  const filters = (spec.filters ?? []).filter((f) => spec.datasets[f.dataset]);
  const filtered = Object.values(selections).some((v) => v.is || v.from || v.to);

  return (
    <div className="@container">
      {filters.length > 0 && (
        <div className="mb-3 flex flex-wrap items-end gap-x-3 gap-y-2">
          {filters.map((filter) => (
            <FilterControl
              key={filterKey(filter)}
              filter={filter}
              dataset={spec.datasets[filter.dataset]}
              value={selections[filterKey(filter)] ?? {}}
              onChange={(value) => setSelections((all) => ({ ...all, [filterKey(filter)]: value }))}
            />
          ))}
          {filtered && (
            <button
              type="button"
              onClick={() => setSelections({})}
              className="h-[30px] cursor-pointer border-0 bg-transparent px-1 text-[12px] text-ink2 underline-offset-2 hover:underline"
            >
              Clear
            </button>
          )}
        </div>
      )}
      <div className="grid grid-cols-4 gap-3">
        {spec.widgets.map((widget) => (
          <WidgetFrame key={widget.id} widget={widget}>
            {body(widget, spec, rows, filtered, onSubmit, sendHint)}
          </WidgetFrame>
        ))}
      </div>
    </div>
  );
}

/** A widget's content. `undefined` for a widget this client cannot draw. */
function body(
  widget: Widget,
  spec: ViewSpec,
  rows: Record<string, Cell[][]>,
  filtered: boolean,
  onSubmit: ((message: string) => void) | undefined,
  sendHint: string | undefined,
): ReactNode {
  switch (widget.type) {
    case "section":
      return null;
    case "text":
      return (
        <div className="text-[13.5px] leading-[1.55] text-ink">
          <Markdown images={false}>{widget.markdown}</Markdown>
        </div>
      );
    case "form":
      return <FormBody widget={widget} onSubmit={onSubmit} sendHint={sendHint} />;
    case "stat":
    case "chart":
    case "table": {
      const dataset = spec.datasets[widget.dataset];
      if (!dataset) return undefined;
      const shown = rows[widget.dataset] ?? dataset.rows;
      if (widget.type === "stat")
        return <StatBody widget={widget} dataset={dataset} rows={shown} />;
      if (shown.length === 0) return <Empty filtered={filtered} />;
      return widget.type === "chart" ? (
        <ChartBody widget={widget} dataset={dataset} rows={shown} />
      ) : (
        <TableBody widget={widget} dataset={dataset} rows={shown} />
      );
    }
    default:
      return undefined;
  }
}

function Empty({ filtered }: { filtered: boolean }) {
  return (
    <div className="py-6 text-center text-[12.5px] text-ink3">
      {filtered ? "Nothing matches the filters" : "No rows"}
    </div>
  );
}

// A row is four columns wide. In a narrow place (the panel beside a
// conversation, a phone) a quarter is too small to read, so widths double.
const SPAN: Record<Size, string> = {
  small: "col-span-2 @2xl:col-span-1",
  half: "col-span-4 @2xl:col-span-2",
  full: "col-span-4",
};

function WidgetFrame({ widget, children }: { widget: Widget; children: ReactNode }) {
  if (children === undefined) return null;
  if (widget.type === "section") {
    return (
      <h3 className="col-span-4 m-0 mt-2 text-[13.5px] leading-none font-medium text-ink first:mt-0">
        {widget.title}
      </h3>
    );
  }
  return (
    <section
      className={`min-w-0 rounded-[12px] border border-line bg-surface p-3.5 ${SPAN[widget.size] ?? SPAN.full}`}
    >
      {widget.title && widget.type !== "chart" && widget.type !== "stat" && (
        <WidgetTitle>{widget.title}</WidgetTitle>
      )}
      {children}
    </section>
  );
}

function WidgetTitle({ children }: { children: ReactNode }) {
  return <h3 className="m-0 mb-2.5 text-[12px] leading-[1.3] font-medium text-ink2">{children}</h3>;
}

// ── filters ─────────────────────────────────────────────────────────────────

const CONTROL =
  "h-[30px] rounded-[8px] border border-field bg-surface px-2 text-[12.5px] text-ink outline-none focus:border-focus";

function FilterControl({
  filter,
  dataset,
  value,
  onChange,
}: {
  filter: ViewFilter;
  dataset: Dataset;
  value: FilterValue;
  onChange: (value: FilterValue) => void;
}) {
  const id = useId();
  const column = dataset.columns[columnIndex(dataset, filter.column)];
  const choices = useMemo(() => filterChoices(dataset, filter.column), [dataset, filter.column]);
  if (!column) return null;
  if (column.type === "date") {
    return (
      <fieldset className="m-0 flex min-w-0 flex-col gap-1 border-0 p-0">
        <legend className="mb-1 p-0 text-[11px] leading-none text-ink3">{column.label}</legend>
        <div className="flex items-center gap-1.5">
          <input
            type="date"
            aria-label={`${column.label} from`}
            className={CONTROL}
            value={value.from ?? ""}
            onChange={(e) => onChange({ ...value, from: e.target.value || undefined })}
          />
          <span className="text-[11.5px] text-ink3">to</span>
          <input
            type="date"
            aria-label={`${column.label} to`}
            className={CONTROL}
            value={value.to ?? ""}
            onChange={(e) => onChange({ ...value, to: e.target.value || undefined })}
          />
        </div>
      </fieldset>
    );
  }
  return (
    <div className="flex min-w-0 flex-col gap-1">
      <label htmlFor={id} className="text-[11px] leading-none text-ink3">
        {column.label}
      </label>
      <select
        id={id}
        className={`${CONTROL} max-w-[200px]`}
        value={value.is ?? ""}
        onChange={(e) => onChange({ is: e.target.value || undefined })}
      >
        <option value="">All</option>
        {choices.map((choice) => (
          <option key={choice} value={choice}>
            {choice}
          </option>
        ))}
      </select>
    </div>
  );
}

// ── stat ────────────────────────────────────────────────────────────────────

function StatBody({
  widget,
  dataset,
  rows,
}: {
  widget: StatWidget;
  dataset: Dataset;
  rows: Cell[][];
}) {
  const value = measureValue(dataset, rows, widget.value);
  const unit = measureUnit(dataset, widget.value);
  const full = value === null ? "—" : formatNumber(value, unit);
  // A headline is read at a glance: past a million it is rounded, and the
  // exact figure is on hover.
  const short = value !== null && Math.abs(value) >= 1_000_000;
  return (
    <>
      <WidgetTitle>{widget.title ?? measureLabel(dataset, widget.value)}</WidgetTitle>
      <div
        className="text-[26px] leading-[1.1] font-medium text-ink tabular-nums"
        title={short ? full : undefined}
      >
        {short ? formatNumber(value, unit, true) : full}
      </div>
    </>
  );
}

// ── chart ───────────────────────────────────────────────────────────────────

const KIND_WORD = {
  bar: "Bar chart",
  line: "Line chart",
  area: "Area chart",
  donut: "Donut chart",
};

function ChartBody({
  widget,
  dataset,
  rows,
}: {
  widget: ChartWidget;
  dataset: Dataset;
  rows: Cell[][];
}) {
  const [asTable, setAsTable] = useState(false);
  const xColumn = dataset.columns[columnIndex(dataset, widget.x)];
  const measure = measureLabel(dataset, widget.y);
  const title = widget.title ?? `${measure} by ${xColumn?.label ?? widget.x}`;
  const label = `${KIND_WORD[widget.chart]}: ${title}`;

  const donut = useMemo(
    () => (widget.chart === "donut" ? donutData(dataset, dataset.rows, rows, widget) : null),
    [dataset, rows, widget],
  );
  const data = useMemo(
    () => (widget.chart === "donut" ? null : chartData(dataset, dataset.rows, rows, widget)),
    [dataset, rows, widget],
  );

  let chart: ReactNode;
  let table: { head: string[]; rows: string[][] };
  if (donut) {
    chart = <DonutChart data={donut} label={label} />;
    table = {
      head: [xColumn?.label ?? widget.x, measure, "Share"],
      rows: donut.slices.map((s) => [s.label, formatNumber(s.value, donut.unit), percent(s.share)]),
    };
  } else if (data) {
    // A ranking of named things reads best as rows. Dates and numbers run
    // along an axis, and so does anything with parts or a value under zero.
    const named = xColumn?.type === "text" || xColumn?.type === "bool";
    const ranking =
      widget.chart === "bar" &&
      named &&
      data.series.length === 1 &&
      data.series[0].values.every((v) => v === null || v >= 0);
    chart = ranking ? (
      <BarList data={data} label={label} />
    ) : (
      <CartesianChart data={data} kind={widget.chart as "bar" | "line" | "area"} label={label} />
    );
    table = {
      head: [xColumn?.label ?? widget.x, ...data.series.map((s) => s.label)],
      rows: data.categories.map((c, i) => [
        c.label,
        ...data.series.map((s) => {
          const v = s.values[i];
          return v === null ? "" : formatNumber(v, data.unit);
        }),
      ]),
    };
  } else {
    return null;
  }

  return (
    <>
      <div className="mb-2.5 flex items-start justify-between gap-3">
        <h3 className="m-0 text-[12px] leading-[1.3] font-medium text-ink2">{title}</h3>
        <button
          type="button"
          aria-pressed={asTable}
          onClick={() => setAsTable((on) => !on)}
          className="flex-none cursor-pointer border-0 bg-transparent p-0 text-[11.5px] leading-[1.3] text-ink3 underline-offset-2 hover:text-ink hover:underline"
        >
          {asTable ? "Chart" : "Table"}
        </button>
      </div>
      {asTable ? <PlainTable head={table.head} rows={table.rows} /> : chart}
    </>
  );
}

const TH = "border-b border-line px-2 py-1.5 text-left text-[11.5px] font-medium text-ink3";
const TD = "border-b border-line2 px-2 py-1.5 text-[12.5px] text-ink";

/** A chart's numbers as a table: the first column names the group. */
function PlainTable({ head, rows }: { head: string[]; rows: string[][] }) {
  return (
    <div className="max-h-[260px] overflow-auto">
      <table className="w-full border-collapse">
        <thead>
          <tr>
            {head.map((h, i) => (
              <th key={i} scope="col" className={`${TH} ${i > 0 ? "text-right" : ""}`}>
                {h}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, r) => (
            <tr key={r}>
              {row.map((cell, i) =>
                i === 0 ? (
                  <th key={i} scope="row" className={`${TD} text-left font-normal`}>
                    {cell}
                  </th>
                ) : (
                  <td key={i} className={`${TD} text-right tabular-nums`}>
                    {cell}
                  </td>
                ),
              )}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

// ── table ───────────────────────────────────────────────────────────────────

// A date or a number cut over two lines is hard to read down a column; the
// table scrolls sideways in a narrow place.
const CELL: Partial<Record<ColumnType, string>> = {
  number: "text-right tabular-nums whitespace-nowrap",
  date: "whitespace-nowrap",
};

/** Rows put in the page at a time. A data set can hold thousands. */
const PAGE = 100;

function TableBody({
  widget,
  dataset,
  rows,
}: {
  widget: TableWidget;
  dataset: Dataset;
  rows: Cell[][];
}) {
  const [clicked, setClicked] = useState<TableSort | undefined>();
  const [shown, setShown] = useState(PAGE);
  const data = useMemo(
    () => tableData(dataset, rows, widget, clicked),
    [dataset, rows, widget, clicked],
  );
  const sort = clicked ?? widget.sort;
  const press = (column: string) =>
    setClicked({ column, dir: sort?.column === column && sort.dir === "asc" ? "desc" : "asc" });

  return (
    <>
      <div className="max-h-[440px] overflow-auto">
        <table className="w-full border-collapse">
          <thead>
            <tr>
              {data.columns.map(({ column }) => {
                const dir = sort?.column === column.id ? sort.dir : undefined;
                const numeric = column.type === "number";
                return (
                  <th
                    key={column.id}
                    scope="col"
                    aria-sort={
                      dir === "asc" ? "ascending" : dir === "desc" ? "descending" : undefined
                    }
                    className={`sticky top-0 bg-surface p-0 ${numeric ? "text-right" : "text-left"}`}
                  >
                    <button
                      type="button"
                      onClick={() => press(column.id)}
                      className={`w-full cursor-pointer border-0 border-b border-line bg-transparent px-2 py-1.5 text-[11.5px] font-medium whitespace-nowrap hover:text-ink ${
                        numeric ? "text-right" : "text-left"
                      } ${dir ? "text-ink" : "text-ink3"}`}
                    >
                      {column.label}
                      {dir && <span aria-hidden> {dir === "asc" ? "↑" : "↓"}</span>}
                    </button>
                  </th>
                );
              })}
            </tr>
          </thead>
          <tbody>
            {data.rows.slice(0, shown).map((row, r) => (
              <tr key={r}>
                {data.columns.map(({ index, column }) => (
                  <td key={column.id} className={`${TD} ${CELL[column.type] ?? ""}`}>
                    {cellText(row[index], column)}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {data.rows.length > shown && (
        <button
          type="button"
          onClick={() => setShown((n) => n + PAGE)}
          className="mt-2 cursor-pointer border-0 bg-transparent p-0 text-[12px] text-ink2 underline-offset-2 hover:underline"
        >
          Show more ({data.rows.length - shown} left)
        </button>
      )}
    </>
  );
}

// ── form ────────────────────────────────────────────────────────────────────

const INPUT =
  "w-full rounded-[8px] border border-field bg-surface2 px-2.5 py-2 text-[13px] text-ink outline-none placeholder:text-ink3 focus:border-focus disabled:opacity-60";

function FormBody({
  widget,
  onSubmit,
  sendHint,
}: {
  widget: FormWidget;
  onSubmit?: (message: string) => void;
  sendHint?: string;
}) {
  const base = useId();
  const [values, setValues] = useState<FormValues>({});
  // The answers are a message in the conversation once sent. The button rests
  // until something changes, so a second press does not send them again.
  const [sent, setSent] = useState(false);
  const off = onSubmit === undefined;
  const set = (id: string, value: string | boolean) => {
    setValues((all) => ({ ...all, [id]: value }));
    setSent(false);
  };
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (off || sent || missingFields(widget, values).length > 0) return;
    onSubmit(formMessage(widget, values));
    setSent(true);
  };
  const ready = !off && !sent && missingFields(widget, values).length === 0;

  return (
    <form onSubmit={submit} className="flex flex-col gap-3">
      {widget.fields.map((field) => (
        <Field
          key={field.id}
          id={`${base}-${field.id}`}
          field={field}
          value={values[field.id]}
          disabled={off}
          onChange={(value) => set(field.id, value)}
        />
      ))}
      <button
        type="submit"
        disabled={!ready}
        className="h-[34px] cursor-pointer self-start rounded-[9px] border-0 bg-neon px-4 text-[13px] font-medium text-on-neon disabled:cursor-default disabled:opacity-50"
      >
        {sent ? "Sent" : widget.submit}
      </button>
      {off && sendHint && <p className="m-0 text-[12px] leading-[1.45] text-ink3">{sendHint}</p>}
    </form>
  );
}

function Field({
  id,
  field,
  value,
  disabled,
  onChange,
}: {
  id: string;
  field: FormField;
  value: string | boolean | undefined;
  disabled: boolean;
  onChange: (value: string | boolean) => void;
}) {
  if (field.type === "checkbox") {
    return (
      <label htmlFor={id} className="flex cursor-pointer items-center gap-2 text-[13px] text-ink">
        <input
          id={id}
          type="checkbox"
          checked={value === true}
          disabled={disabled}
          onChange={(e) => onChange(e.target.checked)}
          className="h-[15px] w-[15px] accent-[var(--focus)]"
        />
        {field.label}
      </label>
    );
  }
  const text = typeof value === "string" ? value : "";
  const shared = { id, disabled, required: field.required, className: INPUT };
  const placeholder = field.placeholder;
  let control: ReactNode;
  if (field.type === "textarea") {
    control = (
      <textarea
        {...shared}
        placeholder={placeholder}
        rows={3}
        value={text}
        onChange={(e) => onChange(e.target.value)}
      />
    );
  } else if (field.type === "select") {
    control = (
      <select {...shared} value={text} onChange={(e) => onChange(e.target.value)}>
        <option value="" />
        {(field.options ?? []).map((option) => (
          <option key={option} value={option}>
            {option}
          </option>
        ))}
      </select>
    );
  } else {
    control = (
      <input
        {...shared}
        placeholder={placeholder}
        type={field.type}
        value={text}
        onChange={(e) => onChange(e.target.value)}
      />
    );
  }
  return (
    <div className="flex flex-col gap-1.5">
      <label htmlFor={id} className="text-[12px] leading-none font-medium text-ink2">
        {field.label}
        {field.required && <span className="text-ink3"> (required)</span>}
      </label>
      {control}
    </div>
  );
}
