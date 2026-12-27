import catalog from "./catalog.json";

/**
 * The shape of a view, as the daemon stores it.
 *
 * The daemon checks a view when the agent saves it, so a client reads a view
 * that is already whole: every widget has an id and a size, every column a
 * type. `catalog.json` is the daemon's catalog; a test there and one here hold
 * the two copies together.
 */
export const CATALOG = catalog;

export const COLUMN_TYPES = ["text", "number", "date", "bool"] as const;
export const AGGS = ["sum", "avg", "min", "max", "count"] as const;
export const CHART_KINDS = ["bar", "line", "area", "donut"] as const;
export const SIZES = ["small", "half", "full"] as const;
export const BUCKETS = ["day", "week", "month", "quarter", "year"] as const;
export const CHART_SORTS = ["x", "value", "-value"] as const;
export const SORT_DIRS = ["asc", "desc"] as const;
export const FIELD_TYPES = ["text", "textarea", "number", "date", "select", "checkbox"] as const;

// The types come from the lists, and the lists are tested against the
// catalog: a word the daemon adds fails a test here, and once it is in a list
// the compiler names every place that must learn to draw it.
export type ColumnType = (typeof COLUMN_TYPES)[number];
export type Agg = (typeof AGGS)[number];
export type ChartKind = (typeof CHART_KINDS)[number];
export type Size = (typeof SIZES)[number];
export type Bucket = (typeof BUCKETS)[number];
export type ChartSort = (typeof CHART_SORTS)[number];
export type SortDir = (typeof SORT_DIRS)[number];
export type FieldType = (typeof FIELD_TYPES)[number];

export type Cell = string | number | boolean | null;

export interface Column {
  id: string;
  label: string;
  type: ColumnType;
  /** Shown with each number: a currency sign goes in front, anything else behind. */
  unit?: string;
}

export interface Dataset {
  columns: Column[];
  /** One cell per column, in column order. */
  rows: Cell[][];
}

export interface ViewFilter {
  dataset: string;
  column: string;
}

/** One number from many rows. Without a column it counts rows. */
export interface Measure {
  column?: string;
  agg: Agg;
}

export interface TableSort {
  column: string;
  dir: SortDir;
}

export interface FormField {
  id: string;
  label: string;
  type: FieldType;
  options?: string[];
  required?: boolean;
  placeholder?: string;
}

interface WidgetBase {
  id: string;
  title?: string;
  size: Size;
}

export interface StatWidget extends WidgetBase {
  type: "stat";
  dataset: string;
  value: Measure;
}

export interface ChartWidget extends WidgetBase {
  type: "chart";
  chart: ChartKind;
  dataset: string;
  x: string;
  y: Measure;
  series?: string;
  bucket?: Bucket;
  sort: ChartSort;
  limit?: number;
}

export interface TableWidget extends WidgetBase {
  type: "table";
  dataset: string;
  /** Absent means every column. */
  columns?: string[];
  sort?: TableSort;
  limit?: number;
}

export interface TextWidget extends WidgetBase {
  type: "text";
  markdown: string;
}

export interface FormWidget extends WidgetBase {
  type: "form";
  fields: FormField[];
  submit: string;
  /** Said to Borg ahead of the answers, so it knows what they are for. */
  prompt?: string;
}

export interface SectionWidget extends WidgetBase {
  type: "section";
}

export type Widget =
  StatWidget | ChartWidget | TableWidget | TextWidget | FormWidget | SectionWidget;

/** Every widget type, in the catalog's order. */
export const WIDGET_TYPES = [
  "stat",
  "chart",
  "table",
  "text",
  "form",
  "section",
] as const satisfies readonly Widget["type"][];

export interface ViewSpec {
  datasets: Record<string, Dataset>;
  filters?: ViewFilter[];
  widgets: Widget[];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isDataset(value: unknown): value is Dataset {
  return (
    isRecord(value) &&
    Array.isArray(value.columns) &&
    value.columns.every((c) => isRecord(c) && typeof c.id === "string") &&
    Array.isArray(value.rows) &&
    value.rows.every(Array.isArray)
  );
}

/**
 * Read a stored view. `null` when the text is not a view at all.
 *
 * This checks only what the renderer cannot work without. A widget of a type
 * this client does not know (a newer daemon) stays in the list and the
 * renderer leaves it out, so one new widget does not blank the whole view.
 */
export function parseView(text: string): ViewSpec | null {
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return null;
  }
  if (!isRecord(value) || !isRecord(value.datasets) || !Array.isArray(value.widgets)) return null;
  if (!Object.values(value.datasets).every(isDataset)) return null;
  if (!value.widgets.every((w) => isRecord(w) && typeof w.type === "string")) return null;
  if (value.filters !== undefined && !Array.isArray(value.filters)) return null;
  return value as unknown as ViewSpec;
}
