import type {
  Agg,
  Bucket,
  Cell,
  ChartWidget,
  Column,
  Dataset,
  FormWidget,
  Measure,
  TableSort,
  TableWidget,
  ViewSpec,
} from "./spec";
import { BUCKETS } from "./spec";

/**
 * What a view shows, worked out from its rows.
 *
 * All of it runs in the browser, on the rows the view carries: a filter, a
 * sort or an exported file needs no daemon. Nothing here touches the DOM.
 */

/** The series palette has eight steps; a ninth series is never a new colour. */
export const MAX_SERIES = 8;
/** Where the series past the palette go. */
export const OTHER = "Other";
/** A text cell with nothing in it, as a group. */
export const BLANK = "(blank)";
/** The most groups one chart draws. */
const MAX_POINTS = 500;

/** Where a column is in each row, `-1` when the data set has no such column. */
export function columnIndex(dataset: Dataset, id: string | undefined): number {
  return id === undefined ? -1 : dataset.columns.findIndex((c) => c.id === id);
}

// ── text ────────────────────────────────────────────────────────────────────

const CURRENCY = new Set(["$", "€", "£", "¥"]);
const plain = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
const compact = new Intl.NumberFormat(undefined, {
  notation: "compact",
  maximumFractionDigits: 1,
});

/** A number's digits with its sign and unit: a currency sign in front, the rest behind. */
function withUnit(body: string, negative: boolean, unit: string | undefined): string {
  const sign = negative ? "-" : "";
  if (!unit) return sign + body;
  if (CURRENCY.has(unit)) return `${sign}${unit}${body}`;
  return unit === "%" ? `${sign}${body}%` : `${sign}${body} ${unit}`;
}

/** A number as a person reads it. `short` is for a headline. */
export function formatNumber(value: number, unit?: string, short = false): string {
  return withUnit((short ? compact : plain).format(Math.abs(value)), value < 0, unit);
}

/** Whether `format` writes `value` (not negative) in full: `1.25K`, and not `1.3K`, for 1,250. */
function writesInFull(format: Intl.NumberFormat, value: number): boolean {
  if (value === 0) return true;
  let digits = "";
  for (const part of format.formatToParts(value)) {
    if (part.type === "integer" || part.type === "fraction") digits += part.value;
    else if (part.type === "decimal") digits += ".";
  }
  const shown = Number(digits);
  if (!(shown > 0)) return false;
  // The word behind the digits ("K", "M", another language's own) stands for
  // a power of ten; which one follows from the two numbers.
  const scale = 10 ** Math.round(Math.log10(value / shown));
  return Math.abs(shown * scale - value) <= value * 1e-9;
}

/**
 * The labels of an axis: short, and each one the value of its line.
 *
 * One rounding for every axis is wrong for some: lines at 1,200, 1,250 and
 * 1,300 would read "1.2K, 1.3K, 1.3K", and lines 0.02 apart "0, 0, 0, 0.1".
 * So an axis takes the fewest decimals that write every one of its lines in
 * full.
 */
export function tickLabels(ticks: number[], unit?: string): string[] {
  for (let decimals = 0; decimals <= 3; decimals++) {
    const format = new Intl.NumberFormat(undefined, {
      notation: "compact",
      maximumFractionDigits: decimals,
      numberingSystem: "latn",
    });
    if (ticks.every((tick) => writesInFull(format, Math.abs(tick)))) {
      return ticks.map((tick) => withUnit(format.format(Math.abs(tick)), tick < 0, unit));
    }
  }
  return ticks.map((tick) => formatNumber(tick, unit));
}

/** Year, month (1–12) and day of a stored date. */
function dateParts(text: string): [number, number, number] | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})/.exec(text.trim());
  return m ? [Number(m[1]), Number(m[2]), Number(m[3])] : null;
}

const utc = { timeZone: "UTC" } as const;
const dayYearFmt = new Intl.DateTimeFormat(undefined, {
  ...utc,
  month: "short",
  day: "numeric",
  year: "numeric",
});
const dayFmt = new Intl.DateTimeFormat(undefined, { ...utc, month: "short", day: "numeric" });
const monthFmt = new Intl.DateTimeFormat(undefined, { ...utc, month: "short", year: "numeric" });

/** A stored date (`2026-01-05`, with or without a time) as a person reads it. */
export function formatDate(text: string): string {
  const parts = dateParts(text);
  if (!parts) return text;
  const day = dayYearFmt.format(Date.UTC(parts[0], parts[1] - 1, parts[2]));
  const time = /^[T ](\d{2}:\d{2})/.exec(text.trim().slice(10));
  return time ? `${day}, ${time[1]}` : day;
}

/** A cell as the table shows it. */
export function cellText(cell: Cell | undefined, column: Column): string {
  if (cell === null || cell === undefined) return "";
  if (typeof cell === "number") return formatNumber(cell, column.unit);
  if (typeof cell === "boolean") return cell ? "Yes" : "No";
  return column.type === "date" ? formatDate(cell) : cell;
}

/** A cell as a group or a filter names it. Empty for an empty cell. */
export function choiceText(cell: Cell | undefined): string {
  if (cell === null || cell === undefined) return "";
  if (typeof cell === "boolean") return cell ? "Yes" : "No";
  return String(cell);
}

const natural = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });

// ── filters ─────────────────────────────────────────────────────────────────

/** What one filter is set to. A text or bool filter uses `is`; a date one the bounds. */
export interface FilterValue {
  is?: string;
  from?: string;
  to?: string;
}

/** Every filter's setting, by `filterKey`. A filter that is not set is absent. */
export type Selections = Record<string, FilterValue>;

export function filterKey(filter: { dataset: string; column: string }): string {
  return `${filter.dataset}\n${filter.column}`;
}

/** The values a text or bool filter offers, in reading order. */
export function filterChoices(dataset: Dataset, column: string): string[] {
  const index = columnIndex(dataset, column);
  if (index < 0) return [];
  const seen = new Set<string>();
  for (const row of dataset.rows) {
    const text = choiceText(row[index]);
    if (text !== "") seen.add(text);
  }
  return [...seen].sort(natural.compare);
}

function passes(cell: Cell | undefined, column: Column, value: FilterValue): boolean {
  if (column.type === "date") {
    if (!value.from && !value.to) return true;
    if (typeof cell !== "string") return false;
    const day = cell.trim().slice(0, 10);
    return (!value.from || day >= value.from) && (!value.to || day <= value.to);
  }
  return !value.is || choiceText(cell) === value.is;
}

/** Each data set's rows after the filters, by data set name. */
export function visibleRows(spec: ViewSpec, selections: Selections): Record<string, Cell[][]> {
  const out: Record<string, Cell[][]> = {};
  for (const [name, dataset] of Object.entries(spec.datasets)) {
    const tests = (spec.filters ?? [])
      .filter((f) => f.dataset === name)
      .map((f) => ({ index: columnIndex(dataset, f.column), value: selections[filterKey(f)] }))
      .filter((t): t is { index: number; value: FilterValue } => t.index >= 0 && !!t.value);
    out[name] =
      tests.length === 0
        ? dataset.rows
        : dataset.rows.filter((row) =>
            tests.every((t) => passes(row[t.index], dataset.columns[t.index], t.value)),
          );
  }
  return out;
}

// ── measures ────────────────────────────────────────────────────────────────

/**
 * One number from many rows. `null` when there is nothing to work from: an
 * average of no numbers is not zero. A sum of none is.
 */
export function aggregate(rows: Cell[][], index: number, agg: Agg): number | null {
  if (agg === "count") {
    if (index < 0) return rows.length;
    return rows.filter((row) => row[index] !== null && row[index] !== undefined).length;
  }
  let n = 0;
  let sum = 0;
  let min = Infinity;
  let max = -Infinity;
  for (const row of rows) {
    const value = row[index];
    if (typeof value !== "number") continue;
    n += 1;
    sum += value;
    if (value < min) min = value;
    if (value > max) max = value;
  }
  if (n === 0) return agg === "sum" ? 0 : null;
  if (agg === "sum") return sum;
  if (agg === "avg") return sum / n;
  return agg === "min" ? min : max;
}

/** The measure over these rows. */
export function measureValue(dataset: Dataset, rows: Cell[][], measure: Measure): number | null {
  return aggregate(rows, columnIndex(dataset, measure.column), measure.agg);
}

/** The unit a measure's number carries. A count is a bare number. */
export function measureUnit(dataset: Dataset, measure: Measure): string | undefined {
  if (measure.agg === "count") return undefined;
  return dataset.columns[columnIndex(dataset, measure.column)]?.unit;
}

const AGG_WORD: Record<Agg, string> = {
  sum: "",
  avg: "Average ",
  min: "Lowest ",
  max: "Highest ",
  count: "Count of ",
};

/** What a measure is called where no title says it. */
export function measureLabel(dataset: Dataset, measure: Measure): string {
  const column = dataset.columns[columnIndex(dataset, measure.column)];
  if (!column) return "Count";
  const word = AGG_WORD[measure.agg];
  return word === "" ? column.label : word + column.label.toLowerCase();
}

/** Parts of a whole add up under these; an average of averages does not. */
function isAdditive(agg: Agg): boolean {
  return agg === "sum" || agg === "count";
}

// ── dates along an axis ─────────────────────────────────────────────────────

const pad = (n: number) => String(n).padStart(2, "0");
const isoDay = (ms: number) => new Date(ms).toISOString().slice(0, 10);
const DAY_MS = 86_400_000;

/** The group a date falls in. Keys of one bucket sort as text in time order. */
export function bucketKey(text: string, bucket: Bucket): string | null {
  const parts = dateParts(text);
  if (!parts) return null;
  const [y, m, d] = parts;
  if (bucket === "year") return String(y);
  if (bucket === "quarter") return `${y}-Q${Math.ceil(m / 3)}`;
  if (bucket === "month") return `${y}-${pad(m)}`;
  const ms = Date.UTC(y, m - 1, d);
  if (bucket === "day") return isoDay(ms);
  // A week is named by its Monday.
  return isoDay(ms - ((new Date(ms).getUTCDay() + 6) % 7) * DAY_MS);
}

/** The key that follows `key` in time. */
/** How many groups lie from `first` to `last`, both keys of `bucket`, ends included. */
function spanOf(first: string, last: string, bucket: Bucket): number {
  const year = (key: string) => Number(key.slice(0, 4));
  const years = year(last) - year(first);
  if (bucket === "year") return years + 1;
  if (bucket === "quarter") return years * 4 + Number(last.slice(6)) - Number(first.slice(6)) + 1;
  if (bucket === "month") {
    return years * 12 + Number(last.slice(5, 7)) - Number(first.slice(5, 7)) + 1;
  }
  const days = (Date.parse(`${last}T00:00:00Z`) - Date.parse(`${first}T00:00:00Z`)) / DAY_MS;
  return Math.round(days / (bucket === "week" ? 7 : 1)) + 1;
}

/**
 * The bucket a time line is drawn in.
 *
 * A bucket that was asked for is kept, unless the range from the first date
 * to the last is longer in it than a chart draws (`MAX_POINTS` groups): to
 * cut such a line would drop its newest data without a word, and the next
 * coarser bucket keeps every row.
 *
 * With no bucket asked for, the groups take the rhythm of the data: the
 * finest bucket in which at least half the groups hold a row. Monthly
 * numbers drawn by day are sixty points among eighteen hundred empty days.
 *
 * `dates` are the data set before the filters, so a filter does not change
 * what a group means.
 */
function fitBucket(dates: Cell[], asked: Bucket | undefined): Bucket {
  const days = new Set<string>();
  for (const cell of dates) {
    const day = typeof cell === "string" ? bucketKey(cell, "day") : null;
    if (day !== null) days.add(day);
  }
  if (days.size === 0) return asked ?? "day";
  let first = "";
  let last = "";
  for (const day of days) {
    if (first === "" || day < first) first = day;
    if (day > last) last = day;
  }
  let fallback: Bucket | undefined;
  for (const bucket of BUCKETS.slice(asked ? BUCKETS.indexOf(asked) : 0)) {
    const span = spanOf(bucketKey(first, bucket)!, bucketKey(last, bucket)!, bucket);
    if (span > MAX_POINTS) continue;
    if (asked) return bucket;
    const filled = new Set([...days].map((day) => bucketKey(day, bucket))).size;
    if (filled * 2 >= span) return bucket;
    // Too thin in every bucket: irregular dates. The finest that fits.
    fallback ??= bucket;
  }
  return fallback ?? "year";
}

function nextKey(key: string, bucket: Bucket): string {
  const y = Number(key.slice(0, 4));
  if (bucket === "year") return String(y + 1);
  if (bucket === "quarter") {
    const q = Number(key.slice(6));
    return q === 4 ? `${y + 1}-Q1` : `${y}-Q${q + 1}`;
  }
  if (bucket === "month") {
    const m = Number(key.slice(5, 7));
    return m === 12 ? `${y + 1}-01` : `${y}-${pad(m + 1)}`;
  }
  return isoDay(Date.parse(`${key}T00:00:00Z`) + (bucket === "week" ? 7 : 1) * DAY_MS);
}

/** A bucket as an axis names it. Days carry the year only when asked. */
export function bucketLabel(key: string, bucket: Bucket, withYear: boolean): string {
  if (bucket === "year") return key;
  if (bucket === "quarter") return `${key.slice(5)} ${key.slice(0, 4)}`;
  if (bucket === "month") return monthFmt.format(Date.parse(`${key}-01T00:00:00Z`));
  return (withYear ? dayYearFmt : dayFmt).format(Date.parse(`${key}T00:00:00Z`));
}

// ── charts ──────────────────────────────────────────────────────────────────

/** A series or a slice, with the step of the palette it holds. */
export interface Slot {
  key: string;
  label: string;
  /** 0-based step of the series palette. */
  slot: number;
}

export interface ChartSeries extends Slot {
  /** One value per category. `null` draws nothing. */
  values: (number | null)[];
}

export interface ChartData {
  categories: { key: string; label: string }[];
  series: ChartSeries[];
  /** The series of one category add up to a whole, so they can stack. */
  additive: boolean;
  unit?: string;
}

/**
 * Give each group a palette step, from **all** the rows.
 *
 * A colour follows the thing it names, so the steps come from the unfiltered
 * data: a filter that removes a series does not repaint those that stay. The
 * largest groups keep a step of their own; with more groups than `keep`, the
 * rest share `Other` on the last step.
 */
function slotsOf(
  rows: Cell[][],
  keyOf: (row: Cell[]) => string | null,
  valueIndex: number,
  agg: Agg,
  keep: number,
): Map<string, Slot> {
  const groups = groupBy(rows, keyOf);
  const ranked = [...groups.entries()]
    .map(([key, group]) => ({ key, size: Math.abs(aggregate(group, valueIndex, agg) ?? 0) }))
    .sort((a, b) => b.size - a.size || natural.compare(a.key, b.key));
  const named = ranked.length > keep ? keep - 1 : ranked.length;
  const slots = new Map<string, Slot>();
  ranked.forEach(({ key }, i) => {
    slots.set(
      key,
      i < named ? { key, label: key, slot: i } : { key: OTHER, label: OTHER, slot: named },
    );
  });
  return slots;
}

function groupBy<K>(rows: Cell[][], keyOf: (row: Cell[]) => K | null): Map<K, Cell[][]> {
  const groups = new Map<K, Cell[][]>();
  for (const row of rows) {
    const key = keyOf(row);
    if (key === null) continue;
    const group = groups.get(key);
    if (group) group.push(row);
    else groups.set(key, [row]);
  }
  return groups;
}

/** How a chart's x column turns a row into a group, and names the group. */
function axisOf(dataset: Dataset, widget: ChartWidget, all: Cell[][] = []) {
  const index = columnIndex(dataset, widget.x);
  const column: Column | undefined = dataset.columns[index];
  // A time line fills its gaps, so its length is the range and not the row
  // count. A ranking fills none: it is by day unless a bucket was asked for.
  const bucket =
    column?.type !== "date"
      ? undefined
      : widget.sort === "x"
        ? fitBucket(
            all.map((row) => row[index]),
            widget.bucket,
          )
        : (widget.bucket ?? "day");
  const keyOf = (row: Cell[]): string | null => {
    const cell = row[index];
    if (bucket) return typeof cell === "string" ? bucketKey(cell, bucket) : null;
    if (column?.type === "number") return typeof cell === "number" ? String(cell) : null;
    return choiceText(cell) || BLANK;
  };
  const compare = (a: string, b: string): number => {
    if (bucket) return a < b ? -1 : a > b ? 1 : 0;
    if (column?.type === "number") return Number(a) - Number(b);
    return natural.compare(a, b);
  };
  const labels = (keys: string[]): string[] => {
    if (bucket) {
      const withYear = new Set(keys.map((k) => k.slice(0, 4))).size > 1;
      return keys.map((k) => bucketLabel(k, bucket, withYear));
    }
    if (column?.type === "number") return keys.map((k) => formatNumber(Number(k), column.unit));
    return keys;
  };
  return { known: index >= 0, bucket, keyOf, compare, labels };
}

const EMPTY: ChartData = { categories: [], series: [], additive: true };

/**
 * A bar, line or area chart's groups and series.
 *
 * `all` is the data set before the filters and `rows` after them: the colours
 * come from the first, the numbers from the second.
 */
export function chartData(
  dataset: Dataset,
  all: Cell[][],
  rows: Cell[][],
  widget: ChartWidget,
): ChartData {
  const axis = axisOf(dataset, widget, all);
  if (!axis.known) return EMPTY;
  const yIndex = columnIndex(dataset, widget.y.column);
  const sIndex = columnIndex(dataset, widget.series);
  const agg = widget.y.agg;
  const additive = isAdditive(agg);

  const seriesKey = (row: Cell[]) => choiceText(row[sIndex]) || BLANK;
  const slots =
    sIndex < 0
      ? null
      : slotsOf(
          all.filter((row) => axis.keyOf(row) !== null),
          seriesKey,
          yIndex,
          agg,
          MAX_SERIES,
        );
  const slotOf = (row: Cell[]): Slot =>
    slots?.get(seriesKey(row)) ?? { key: "", label: measureLabel(dataset, widget.y), slot: 0 };

  const byX = groupBy(rows, axis.keyOf);
  const present = new Map<string, Slot>();
  const cells = new Map<string, Map<string, number | null>>();
  for (const [x, group] of byX) {
    const bySeries = new Map<string, Cell[][]>();
    for (const row of group) {
      const slot = slotOf(row);
      present.set(slot.key, slot);
      const part = bySeries.get(slot.key);
      if (part) part.push(row);
      else bySeries.set(slot.key, [row]);
    }
    const values = new Map<string, number | null>();
    for (const [key, part] of bySeries) values.set(key, aggregate(part, yIndex, agg));
    cells.set(x, values);
  }

  const total = (x: string) =>
    [...(cells.get(x)?.values() ?? [])].reduce<number>((sum, v) => sum + (v ?? 0), 0);
  let keys = [...byX.keys()].sort(axis.compare);
  if (widget.sort === "x") {
    if (axis.bucket && keys.length > 1) {
      // A month with no rows is still a month: without it the line would
      // join its neighbours as if no time had passed.
      const filled: string[] = [];
      const last = keys[keys.length - 1];
      for (let k = keys[0]; k <= last && filled.length < MAX_POINTS;) {
        filled.push(k);
        k = nextKey(k, axis.bucket);
      }
      keys = filled;
    }
  } else {
    const sign = widget.sort === "value" ? 1 : -1;
    keys.sort((a, b) => sign * (total(a) - total(b)));
  }
  keys = keys.slice(0, Math.min(widget.limit ?? MAX_POINTS, MAX_POINTS));

  const missing = additive ? 0 : null;
  const labels = axis.labels(keys);
  return {
    categories: keys.map((key, i) => ({ key, label: labels[i] })),
    series: [...present.values()]
      .sort((a, b) => a.slot - b.slot)
      .map((slot) => ({
        ...slot,
        values: keys.map((x) => {
          const value = cells.get(x)?.get(slot.key);
          return value === undefined ? missing : value;
        }),
      })),
    additive,
    unit: measureUnit(dataset, widget.y),
  };
}

export interface Slice extends Slot {
  value: number;
  /** 0–1 of the ring. */
  share: number;
}

export interface DonutData {
  slices: Slice[];
  total: number;
  unit?: string;
}

/**
 * A donut's slices. Each group of the x column is a slice; a group with
 * nothing or less than nothing has no share of a whole and is left out.
 * `limit` names that many slices and the rest become `Other`, so the ring is
 * still the whole.
 */
export function donutData(
  dataset: Dataset,
  all: Cell[][],
  rows: Cell[][],
  widget: ChartWidget,
): DonutData {
  const axis = axisOf(dataset, widget);
  const unit = measureUnit(dataset, widget.y);
  if (!axis.known) return { slices: [], total: 0, unit };
  const yIndex = columnIndex(dataset, widget.y.column);
  const agg = widget.y.agg;
  const keep = widget.limit === undefined ? MAX_SERIES : Math.min(widget.limit + 1, MAX_SERIES);
  const slots = slotsOf(all, axis.keyOf, yIndex, agg, keep);
  const groups = groupBy(rows, (row) => {
    const key = axis.keyOf(row);
    return key === null ? null : (slots.get(key)?.key ?? null);
  });

  const raw: { slot: Slot; value: number }[] = [];
  // Every folded group holds its own copy of the `Other` slot; one slice each.
  const distinct = new Map([...slots.values()].map((slot) => [slot.key, slot]));
  for (const slot of distinct.values()) {
    const value = aggregate(groups.get(slot.key) ?? [], yIndex, agg);
    if (value !== null && value > 0) raw.push({ slot, value });
  }
  const total = raw.reduce((sum, s) => sum + s.value, 0);
  const labelOf = (slot: Slot) => (slot.key === OTHER ? OTHER : axis.labels([slot.key])[0]);
  const order = (a: (typeof raw)[number], b: (typeof raw)[number]): number => {
    // `Other` is what is left, so it closes the ring whatever its size.
    if ((a.slot.key === OTHER) !== (b.slot.key === OTHER)) return a.slot.key === OTHER ? 1 : -1;
    if (widget.sort === "x") return axis.compare(a.slot.key, b.slot.key);
    return widget.sort === "value" ? a.value - b.value : b.value - a.value;
  };
  return {
    slices: raw.sort(order).map(({ slot, value }) => ({
      ...slot,
      label: labelOf(slot),
      value,
      share: value / total,
    })),
    total,
    unit,
  };
}

// ── tables ──────────────────────────────────────────────────────────────────

export interface TableData {
  columns: { index: number; column: Column }[];
  rows: Cell[][];
}

function compareCells(a: Cell | undefined, b: Cell | undefined): number {
  if (typeof a === "number" && typeof b === "number") return a - b;
  if (typeof a === "boolean" && typeof b === "boolean") return Number(a) - Number(b);
  return natural.compare(String(a), String(b));
}

function sorted(rows: Cell[][], index: number, dir: TableSort["dir"]): Cell[][] {
  const sign = dir === "asc" ? 1 : -1;
  const blank = (cell: Cell | undefined) => cell === null || cell === undefined;
  return [...rows].sort((a, b) => {
    // An empty cell is last in both directions: it is not the smallest value.
    if (blank(a[index]) || blank(b[index]))
      return Number(blank(a[index])) - Number(blank(b[index]));
    return sign * compareCells(a[index], b[index]);
  });
}

/**
 * A table's columns and rows.
 *
 * The view's own sort and limit pick the rows ("the ten largest"); a sort the
 * person clicks orders those rows and does not pick others.
 */
export function tableData(
  dataset: Dataset,
  rows: Cell[][],
  widget: TableWidget,
  clicked?: TableSort,
): TableData {
  const ids = widget.columns?.length ? widget.columns : dataset.columns.map((c) => c.id);
  const columns = ids
    .map((id) => columnIndex(dataset, id))
    .filter((index) => index >= 0)
    .map((index) => ({ index, column: dataset.columns[index] }));

  const by = (rows: Cell[][], sort: TableSort | undefined): Cell[][] => {
    const index = columnIndex(dataset, sort?.column);
    return sort && index >= 0 ? sorted(rows, index, sort.dir) : rows;
  };
  let out = by(rows, widget.sort);
  if (widget.limit !== undefined) out = out.slice(0, widget.limit);
  return { columns, rows: by(out, clicked) };
}

// ── forms ───────────────────────────────────────────────────────────────────

/** What the person put in a form, by field id. A checkbox is a boolean. */
export type FormValues = Record<string, string | boolean>;

/** The required fields the person left empty, by id. */
export function missingFields(widget: FormWidget, values: FormValues): string[] {
  return widget.fields
    .filter((f) => f.required && f.type !== "checkbox")
    .filter((f) => String(values[f.id] ?? "").trim() === "")
    .map((f) => f.id);
}

/**
 * A filled form as the message Borg gets: what the answers are for, then one
 * line per answer. A field left empty is left out.
 */
export function formMessage(widget: FormWidget, values: FormValues): string {
  const lines = widget.fields.flatMap((field) => {
    const value = values[field.id];
    if (field.type === "checkbox") return [`${field.label}: ${value === true ? "yes" : "no"}`];
    const text = String(value ?? "").trim();
    return text === "" ? [] : [`${field.label}: ${text}`];
  });
  const lead = widget.prompt?.trim() || widget.title?.trim();
  return [lead, lines.join("\n")].filter(Boolean).join("\n\n");
}
