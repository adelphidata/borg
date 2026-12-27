import { describe, expect, it } from "vitest";
import {
  AGGS,
  BUCKETS,
  CATALOG,
  CHART_KINDS,
  CHART_SORTS,
  COLUMN_TYPES,
  FIELD_TYPES,
  SIZES,
  SORT_DIRS,
  WIDGET_TYPES,
  parseView,
} from "./spec";

describe("the catalog", () => {
  // `catalog.json` is the daemon's catalog (a daemon test holds the file to
  // the code). A word in one list and not the other is a widget the agent may
  // write and this client cannot draw, or the reverse.
  it("is the daemon's, word for word", () => {
    expect({
      widget_types: WIDGET_TYPES,
      chart_kinds: CHART_KINDS,
      aggs: AGGS,
      sizes: SIZES,
      buckets: BUCKETS,
      chart_sorts: CHART_SORTS,
      sort_dirs: SORT_DIRS,
      column_types: COLUMN_TYPES,
      field_types: FIELD_TYPES,
    }).toEqual({ ...CATALOG, limits: undefined });
  });
});

describe("parseView", () => {
  const view = {
    datasets: {
      sales: { columns: [{ id: "region", label: "Region", type: "text" }], rows: [["East"]] },
    },
    widgets: [{ id: "w1", type: "table", size: "full", dataset: "sales" }],
  };

  it("reads a stored view", () => {
    expect(parseView(JSON.stringify(view))).toEqual(view);
  });

  it("keeps a widget of a type it does not know, so the rest still shows", () => {
    const newer = { ...view, widgets: [...view.widgets, { id: "w2", type: "map", size: "full" }] };
    expect(parseView(JSON.stringify(newer))?.widgets).toHaveLength(2);
  });

  it.each([
    ["text that is not JSON", "<html>"],
    ["a list", "[]"],
    ["no data sets", JSON.stringify({ widgets: [] })],
    ["no widgets", JSON.stringify({ datasets: {} })],
    ["a data set with no rows", JSON.stringify({ datasets: { a: { columns: [] } }, widgets: [] })],
    [
      "a column with no id",
      JSON.stringify({ datasets: { a: { columns: [{ label: "A" }], rows: [] } }, widgets: [] }),
    ],
    [
      "a row that is not a list",
      JSON.stringify({ datasets: { a: { columns: [], rows: [1] } }, widgets: [] }),
    ],
    ["a widget with no type", JSON.stringify({ datasets: {}, widgets: [{ id: "w1" }] })],
    ["filters that are not a list", JSON.stringify({ datasets: {}, widgets: [], filters: {} })],
  ])("refuses %s", (_, text) => {
    expect(parseView(text)).toBeNull();
  });
});
