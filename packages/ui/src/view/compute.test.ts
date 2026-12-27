import { describe, expect, it } from "vitest";
import {
  BLANK,
  OTHER,
  aggregate,
  bucketKey,
  bucketLabel,
  cellText,
  chartData,
  donutData,
  filterChoices,
  filterKey,
  formMessage,
  formatDate,
  formatNumber,
  measureLabel,
  measureUnit,
  missingFields,
  tableData,
  visibleRows,
  tickLabels,
} from "./compute";
import type { Cell, ChartWidget, Dataset, FormWidget, TableWidget, ViewSpec } from "./spec";

const sales: Dataset = {
  columns: [
    { id: "region", label: "Region", type: "text" },
    { id: "day", label: "Day", type: "date" },
    { id: "revenue", label: "Revenue", type: "number", unit: "$" },
    { id: "units", label: "Units", type: "number" },
    { id: "online", label: "Online", type: "bool" },
  ],
  rows: [
    ["East", "2026-01-05", 1200, 3, true],
    ["West", "2026-01-20", 800, 2, false],
    ["East", "2026-02-10", 400, 1, true],
    ["North", "2026-04-02", null, 5, false],
    ["West", "2026-04-15", 1600, 4, true],
  ],
};

const chart = (over: Partial<ChartWidget>): ChartWidget => ({
  id: "w1",
  size: "half",
  type: "chart",
  chart: "bar",
  dataset: "sales",
  x: "region",
  y: { column: "revenue", agg: "sum" },
  sort: "x",
  ...over,
});

const labels = (data: { categories: { label: string }[] }) => data.categories.map((c) => c.label);

describe("formatNumber", () => {
  it.each([
    [1234.5, undefined, false, "1,234.5"],
    [0.126, undefined, false, "0.13"],
    [1200, "$", false, "$1,200"],
    [-40, "$", false, "-$40"],
    [12.5, "%", false, "12.5%"],
    [3, "kg", false, "3 kg"],
    [1_500_000, "$", true, "$1.5M"],
    [2400, undefined, true, "2.4K"],
  ])("writes %d (%s, short %s) as %s", (value, unit, short, text) => {
    expect(formatNumber(value, unit, short)).toBe(text);
  });
});

describe("tickLabels", () => {
  it.each([
    // Round lines need no decimals.
    [[0, 2000, 4000, 6000], "$", ["$0", "$2K", "$4K", "$6K"]],
    [[0, 50, 100], undefined, ["0", "50", "100"]],
    // Lines closer than the short form's usual rounding stay apart.
    [[1200, 1250, 1300], undefined, ["1.2K", "1.25K", "1.3K"]],
    [[0, 0.02, 0.04, 0.06, 0.08], undefined, ["0", "0.02", "0.04", "0.06", "0.08"]],
    // A label is the value of its line, not the nearest whole number.
    [[0, 2500, 5000], undefined, ["0", "2.5K", "5K"]],
    [[-1_500_000, 0, 1_500_000], "$", ["-$1.5M", "$0", "$1.5M"]],
    [[0, 25, 50], "%", ["0%", "25%", "50%"]],
  ] as const)("writes the lines %j in full", (ticks, unit, labels) => {
    expect(tickLabels([...ticks], unit)).toEqual(labels);
  });

  it("writes a line the short form cannot hold in full, in full", () => {
    // Four decimals of a thousand: no short form says this exactly.
    expect(tickLabels([0, 1234.5678])).toEqual(["0", "1,234.57"]);
  });
});

describe("cells as text", () => {
  it("writes a date for a person, with its time when it has one", () => {
    expect(formatDate("2026-01-05")).toBe("Jan 5, 2026");
    expect(formatDate("2026-01-05T14:30:00")).toBe("Jan 5, 2026, 14:30");
    expect(formatDate("soon")).toBe("soon");
  });

  it.each([
    [1200, 2, "$1,200"],
    ["2026-02-10", 1, "Feb 10, 2026"],
    [true, 4, "Yes"],
    [false, 4, "No"],
    ["East", 0, "East"],
    [null, 2, ""],
  ])("shows %s as its column means it", (cell, column, text) => {
    expect(cellText(cell as Cell, sales.columns[column])).toBe(text);
  });
});

describe("filters", () => {
  const spec: ViewSpec = {
    datasets: { sales, other: { columns: sales.columns, rows: sales.rows } },
    filters: [
      { dataset: "sales", column: "region" },
      { dataset: "sales", column: "online" },
      { dataset: "sales", column: "day" },
    ],
    widgets: [],
  };
  const regions = (rows: Cell[][]) => rows.map((r) => r[0]);
  const key = (column: string) => filterKey({ dataset: "sales", column });

  it("offers each value once, in reading order", () => {
    expect(filterChoices(sales, "region")).toEqual(["East", "North", "West"]);
    expect(filterChoices(sales, "online")).toEqual(["No", "Yes"]);
    expect(filterChoices(sales, "nope")).toEqual([]);
  });

  it("gives back the same rows when nothing is set", () => {
    expect(visibleRows(spec, {}).sales).toBe(sales.rows);
  });

  it("narrows by a text value and by a yes/no value together", () => {
    expect(regions(visibleRows(spec, { [key("region")]: { is: "West" } }).sales)).toEqual([
      "West",
      "West",
    ]);
    const both = { [key("region")]: { is: "West" }, [key("online")]: { is: "Yes" } };
    expect(visibleRows(spec, both).sales).toEqual([sales.rows[4]]);
  });

  it("keeps the days from the first to the last, both included", () => {
    const range = { [key("day")]: { from: "2026-01-20", to: "2026-04-02" } };
    expect(regions(visibleRows(spec, range).sales)).toEqual(["West", "East", "North"]);
    const open = { [key("day")]: { from: "2026-04-01" } };
    expect(regions(visibleRows(spec, open).sales)).toEqual(["North", "West"]);
  });

  it("leaves a row with no date out of a date range", () => {
    const holes: ViewSpec = {
      datasets: {
        sales: { columns: sales.columns, rows: [...sales.rows, ["South", null, 1, 1, true]] },
      },
      filters: spec.filters,
      widgets: [],
    };
    expect(regions(visibleRows(holes, { [key("day")]: { to: "2026-12-31" } }).sales)).not.toContain(
      "South",
    );
  });

  it("narrows only the data set the filter names", () => {
    const out = visibleRows(spec, { [key("region")]: { is: "West" } });
    expect(out.other).toHaveLength(5);
  });
});

describe("aggregate", () => {
  const revenue = 2;
  it.each([
    ["sum", 4000],
    ["avg", 1000],
    ["min", 400],
    ["max", 1600],
    ["count", 4],
  ] as const)("%s over the cells that hold a number is %d", (agg, value) => {
    expect(aggregate(sales.rows, revenue, agg)).toBe(value);
  });

  it("counts rows when no column is named", () => {
    expect(aggregate(sales.rows, -1, "count")).toBe(5);
  });

  it("has no average, lowest or highest of nothing, and a sum of zero", () => {
    expect(aggregate([], revenue, "avg")).toBeNull();
    expect(aggregate([sales.rows[3]], revenue, "min")).toBeNull();
    expect(aggregate([sales.rows[3]], revenue, "max")).toBeNull();
    expect(aggregate([sales.rows[3]], revenue, "sum")).toBe(0);
  });

  it("names a measure and gives it its column's unit; a count has none", () => {
    expect(measureLabel(sales, { column: "revenue", agg: "sum" })).toBe("Revenue");
    expect(measureLabel(sales, { column: "revenue", agg: "avg" })).toBe("Average revenue");
    expect(measureLabel(sales, { agg: "count" })).toBe("Count");
    expect(measureUnit(sales, { column: "revenue", agg: "max" })).toBe("$");
    expect(measureUnit(sales, { column: "revenue", agg: "count" })).toBeUndefined();
  });
});

describe("date buckets", () => {
  it.each([
    ["2026-01-05", "day", "2026-01-05"],
    ["2026-01-05T09:00:00", "day", "2026-01-05"],
    // 5 January 2026 is a Monday; the Sunday after it is still that week.
    ["2026-01-05", "week", "2026-01-05"],
    ["2026-01-11", "week", "2026-01-05"],
    ["2026-01-12", "week", "2026-01-12"],
    // A week that starts in the year before.
    ["2026-01-01", "week", "2025-12-29"],
    ["2026-03-31", "month", "2026-03"],
    ["2026-03-31", "quarter", "2026-Q1"],
    ["2026-04-01", "quarter", "2026-Q2"],
    ["2026-12-31", "quarter", "2026-Q4"],
    ["2026-07-04", "year", "2026"],
  ] as const)("puts %s in the %s %s", (text, bucket, key) => {
    expect(bucketKey(text, bucket)).toBe(key);
  });

  it("has no bucket for text that is not a date", () => {
    expect(bucketKey("next week", "month")).toBeNull();
  });

  it.each([
    ["2026", "year", false, "2026"],
    ["2026-Q3", "quarter", false, "Q3 2026"],
    ["2026-02", "month", false, "Feb 2026"],
    ["2026-01-05", "day", false, "Jan 5"],
    ["2026-01-05", "week", true, "Jan 5, 2026"],
  ] as const)("names %s (%s)", (key, bucket, withYear, label) => {
    expect(bucketLabel(key, bucket, withYear)).toBe(label);
  });
});

describe("chartData", () => {
  it("groups by a text column and puts the largest first when asked", () => {
    const data = chartData(sales, sales.rows, sales.rows, chart({ sort: "-value" }));
    expect(labels(data)).toEqual(["West", "East", "North"]);
    expect(data.series).toHaveLength(1);
    expect(data.series[0].values).toEqual([2400, 1600, 0]);
    expect(data.series[0].label).toBe("Revenue");
    expect(data.unit).toBe("$");
  });

  it("orders by size upward with `value` and by name with `x`", () => {
    expect(labels(chartData(sales, sales.rows, sales.rows, chart({ sort: "value" })))).toEqual([
      "North",
      "East",
      "West",
    ]);
    expect(labels(chartData(sales, sales.rows, sales.rows, chart({ sort: "x" })))).toEqual([
      "East",
      "North",
      "West",
    ]);
  });

  it("keeps the first groups after the sort when there is a limit", () => {
    const data = chartData(sales, sales.rows, sales.rows, chart({ sort: "-value", limit: 2 }));
    expect(labels(data)).toEqual(["West", "East"]);
  });

  it("runs months in time order and keeps a month with no rows as zero", () => {
    const data = chartData(
      sales,
      sales.rows,
      sales.rows,
      chart({ chart: "line", x: "day", bucket: "month" }),
    );
    expect(labels(data)).toEqual(["Jan 2026", "Feb 2026", "Mar 2026", "Apr 2026"]);
    expect(data.series[0].values).toEqual([2000, 400, 0, 1600]);
  });

  it("leaves a gap, not a zero, where an average has nothing to average", () => {
    const data = chartData(
      sales,
      sales.rows,
      sales.rows,
      chart({ chart: "line", x: "day", bucket: "month", y: { column: "units", agg: "avg" } }),
    );
    expect(data.series[0].values).toEqual([2.5, 1, null, 4.5]);
    expect(data.additive).toBe(false);
  });

  it("groups a date with no bucket by day, and names the year only across years", () => {
    const one = chartData(
      sales,
      sales.rows,
      sales.rows.slice(0, 2),
      chart({ x: "day", sort: "value" }),
    );
    expect(labels(one)).toEqual(["Jan 20", "Jan 5"]);
    const rows: Cell[][] = [
      ["East", "2025-12-31", 1, 1, true],
      ["East", "2026-01-01", 2, 1, true],
    ];
    const two = chartData(sales, rows, rows, chart({ x: "day" }));
    expect(labels(two)).toEqual(["Dec 31, 2025", "Jan 1, 2026"]);
  });

  it("groups a time line by the rhythm of its data when no bucket is given", () => {
    // Five years of monthly numbers. By day that is 1,800 groups, of which
    // 60 hold a number: a chart of the first 500 days would end in May 2022,
    // and one by week would be dots with gaps between them.
    const months: Cell[][] = Array.from({ length: 60 }, (_, i) => [
      "East",
      `${2021 + Math.floor(i / 12)}-${String((i % 12) + 1).padStart(2, "0")}-01`,
      i + 1,
      1,
      true,
    ]);
    const data = chartData(sales, months, months, chart({ x: "day" }));
    expect(data.categories).toHaveLength(60);
    expect(data.categories[0]!.label).toBe("Jan 2021");
    expect(data.categories.at(-1)!.label).toBe("Dec 2025");
    // Every month's number is on the chart, and no group is empty.
    expect(data.series[0]!.values).toEqual(months.map((row) => row[2]));
  });

  it.each([
    ["every day", ["2026-01-05", "2026-01-06", "2026-01-07", "2026-01-08"], 4, "Jan 5"],
    // Work days leave the weekend out and are still days.
    ["work days", ["2026-01-08", "2026-01-09", "2026-01-12", "2026-01-13"], 6, "Jan 8"],
    ["every week", ["2026-01-05", "2026-01-12", "2026-01-19", "2026-01-26"], 4, "Jan 5"],
    ["every quarter", ["2025-01-01", "2025-04-01", "2025-07-01", "2025-10-01"], 4, "Q1 2025"],
    ["every year", ["2022-06-30", "2023-06-30", "2024-06-30", "2025-06-30"], 4, "2022"],
  ])("draws numbers that come %s in groups of that length", (_, days, groups, first) => {
    const rows: Cell[][] = days.map((day, i) => ["East", day, i + 1, 1, true]);
    const data = chartData(sales, rows, rows, chart({ x: "day" }));
    expect(data.categories).toHaveLength(groups);
    expect(data.categories[0]!.label).toBe(first);
  });

  it("keeps a bucket that was asked for, however thin the data is in it", () => {
    const rows: Cell[][] = [
      ["East", "2026-01-01", 1, 1, true],
      ["East", "2026-03-01", 2, 1, true],
    ];
    const data = chartData(sales, rows, rows, chart({ x: "day", bucket: "week" }));
    expect(data.categories).toHaveLength(9);
  });

  it("goes as coarse as the range needs, from the bucket that was asked for", () => {
    const rows: Cell[][] = [
      ["East", "1990-01-01", 1, 1, true],
      ["East", "2026-01-01", 2, 1, true],
    ];
    // 36 years: too many days and weeks, 433 months.
    const data = chartData(sales, rows, rows, chart({ x: "day", bucket: "day" }));
    expect(data.categories).toHaveLength(433);
    expect(data.categories[0]!.label).toBe("Jan 1990");
    expect(data.categories.at(-1)!.label).toBe("Jan 2026");
    // A bucket that fits is the one that is drawn.
    const byYear = chartData(sales, rows, rows, chart({ x: "day", bucket: "year" }));
    expect(byYear.categories).toHaveLength(37);
  });

  it("keeps the grain when a filter narrows the rows, and when the chart is a ranking", () => {
    const rows: Cell[][] = [
      ["East", "1990-01-01", 1, 1, true],
      ["West", "2026-01-01", 2, 1, true],
      ["West", "2026-01-02", 5, 1, true],
    ];
    // The filter leaves two days; the chart still speaks in months, so the
    // groups do not change meaning as a filter is set and cleared.
    const west = chartData(sales, rows, rows.slice(1), chart({ x: "day" }));
    expect(west.categories.map((c) => c.label)).toEqual(["Jan 2026"]);
    // A ranking fills no gaps, so it stays by day however long the range is.
    const top = chartData(sales, rows, rows, chart({ x: "day", sort: "-value", limit: 1 }));
    expect(top.categories.map((c) => c.label)).toEqual(["Jan 2"]);
  });

  it("orders a number axis by value, not as text", () => {
    const data = chartData(
      sales,
      sales.rows,
      sales.rows,
      chart({ x: "units", y: { agg: "count" } }),
    );
    expect(labels(data)).toEqual(["1", "2", "3", "4", "5"]);
    const big: Cell[][] = [
      ["a", null, 0, 10, true],
      ["a", null, 0, 9, true],
    ];
    expect(labels(chartData(sales, big, big, chart({ x: "units", y: { agg: "count" } })))).toEqual([
      "9",
      "10",
    ]);
  });

  it("splits each group by a series, and a part with no rows is zero of a sum", () => {
    const data = chartData(sales, sales.rows, sales.rows, chart({ series: "online" }));
    expect(labels(data)).toEqual(["East", "North", "West"]);
    expect(data.series.map((s) => [s.label, s.slot, s.values])).toEqual([
      ["Yes", 0, [1600, 0, 1600]],
      ["No", 1, [0, 0, 800]],
    ]);
    expect(data.additive).toBe(true);
  });

  it("keeps a series on its colour when a filter takes the others away", () => {
    const offline = sales.rows.filter((r) => r[4] === false);
    const data = chartData(sales, sales.rows, offline, chart({ series: "online" }));
    // `No` is the second series of the whole data set. Alone, it is still second.
    expect(data.series.map((s) => [s.label, s.slot])).toEqual([["No", 1]]);
  });

  it("folds the series past the palette into Other, on the last colour", () => {
    // Ten regions worth 10, 9 … 1: seven keep a colour, three share one.
    const rows: Cell[][] = Array.from({ length: 10 }, (_, i) => [
      `R${i}`,
      "2026-01-05",
      10 - i,
      1,
      true,
    ]);
    const data = chartData(sales, rows, rows, chart({ x: "online", series: "region" }));
    expect(data.series.map((s) => s.label)).toEqual([
      "R0",
      "R1",
      "R2",
      "R3",
      "R4",
      "R5",
      "R6",
      OTHER,
    ]);
    expect(data.series[7].slot).toBe(7);
    expect(data.series[7].values).toEqual([3 + 2 + 1]);
  });

  it("groups empty text under a name of its own and skips a row with no date", () => {
    const rows: Cell[][] = [
      [null, null, 5, 1, true],
      ["East", "2026-01-05", 7, 1, true],
    ];
    expect(labels(chartData(sales, rows, rows, chart({})))).toEqual([BLANK, "East"]);
    expect(labels(chartData(sales, rows, rows, chart({ x: "day" })))).toEqual(["Jan 5"]);
  });

  it("draws nothing for a column the data set does not have", () => {
    expect(chartData(sales, sales.rows, sales.rows, chart({ x: "nope" })).categories).toEqual([]);
  });
});

describe("donutData", () => {
  const donut = (over: Partial<ChartWidget>) => chart({ chart: "donut", sort: "-value", ...over });

  it("gives each group its share, and none to a group worth nothing", () => {
    const data = donutData(sales, sales.rows, sales.rows, donut({}));
    expect(data.slices.map((s) => [s.label, s.value, s.share])).toEqual([
      ["West", 2400, 0.6],
      ["East", 1600, 0.4],
    ]);
    expect(data.total).toBe(4000);
    expect(data.unit).toBe("$");
  });

  it("names as many slices as the limit and closes the ring with Other", () => {
    const data = donutData(sales, sales.rows, sales.rows, donut({ y: { agg: "count" }, limit: 1 }));
    // East and West both have two rows; the name breaks the tie.
    expect(data.slices.map((s) => [s.label, s.value, s.slot])).toEqual([
      ["East", 2, 0],
      [OTHER, 3, 1],
    ]);
    expect(data.slices.reduce((sum, s) => sum + s.share, 0)).toBeCloseTo(1);
  });

  it("orders by name with `x` and smallest first with `value`", () => {
    const count = { y: { agg: "count" } as const };
    expect(
      donutData(sales, sales.rows, sales.rows, donut({ ...count, sort: "x" })).slices.map(
        (s) => s.label,
      ),
    ).toEqual(["East", "North", "West"]);
    expect(
      donutData(sales, sales.rows, sales.rows, donut({ ...count, sort: "value" })).slices[0].label,
    ).toBe("North");
  });

  it("keeps a slice on its colour under a filter, and names a date slice as a date", () => {
    const west = sales.rows.filter((r) => r[0] === "West");
    expect(
      donutData(sales, sales.rows, west, donut({})).slices.map((s) => [s.label, s.slot]),
    ).toEqual([["West", 0]]);
    const byMonth = donutData(sales, sales.rows, sales.rows, donut({ x: "day", bucket: "month" }));
    expect(byMonth.slices.map((s) => s.label)).toEqual(["Jan 2026", "Apr 2026", "Feb 2026"]);
  });

  it("is empty for a column the data set does not have", () => {
    expect(donutData(sales, sales.rows, sales.rows, donut({ x: "nope" })).slices).toEqual([]);
  });
});

describe("tableData", () => {
  const table = (over: Partial<TableWidget>): TableWidget => ({
    id: "w1",
    size: "full",
    type: "table",
    dataset: "sales",
    ...over,
  });
  const column = (rows: Cell[][], index: number) => rows.map((r) => r[index]);

  it("shows every column in order, or the ones the view picks", () => {
    expect(tableData(sales, sales.rows, table({})).columns.map((c) => c.column.id)).toEqual([
      "region",
      "day",
      "revenue",
      "units",
      "online",
    ]);
    const picked = tableData(sales, sales.rows, table({ columns: ["revenue", "nope", "region"] }));
    expect(picked.columns.map((c) => [c.column.id, c.index])).toEqual([
      ["revenue", 2],
      ["region", 0],
    ]);
  });

  it("puts an empty cell last, whichever way the sort runs", () => {
    const up = tableData(sales, sales.rows, table({ sort: { column: "revenue", dir: "asc" } }));
    expect(column(up.rows, 2)).toEqual([400, 800, 1200, 1600, null]);
    const down = tableData(sales, sales.rows, table({ sort: { column: "revenue", dir: "desc" } }));
    expect(column(down.rows, 2)).toEqual([1600, 1200, 800, 400, null]);
  });

  it("sorts text, dates and yes/no as what they are", () => {
    const by = (id: string) =>
      tableData(sales, sales.rows, table({ sort: { column: id, dir: "asc" } })).rows;
    expect(column(by("region"), 0)).toEqual(["East", "East", "North", "West", "West"]);
    expect(column(by("day"), 1)[0]).toBe("2026-01-05");
    expect(column(by("online"), 4)).toEqual([false, false, true, true, true]);
  });

  it("lets a clicked sort order the rows the view picked, not pick others", () => {
    const top3 = table({ sort: { column: "revenue", dir: "desc" }, limit: 3 });
    const data = tableData(sales, sales.rows, top3, { column: "region", dir: "asc" });
    // Still the three largest; now by region, the larger West first as before.
    expect(column(data.rows, 0)).toEqual(["East", "West", "West"]);
    expect(column(data.rows, 2)).toEqual([1200, 1600, 800]);
  });

  it("ignores a sort on a column that is not there", () => {
    expect(tableData(sales, sales.rows, table({}), { column: "nope", dir: "asc" }).rows).toBe(
      sales.rows,
    );
  });
});

describe("forms", () => {
  const form: FormWidget = {
    id: "w1",
    size: "half",
    type: "form",
    title: "Trip details",
    prompt: "Plan the trip with these answers.",
    submit: "Plan it",
    fields: [
      { id: "destination", label: "Destination", type: "text", required: true },
      { id: "nights", label: "Nights", type: "number" },
      { id: "pets", label: "Bring pets", type: "checkbox", required: true },
    ],
  };

  it("names the required fields left empty; a checkbox is never empty", () => {
    expect(missingFields(form, {})).toEqual(["destination"]);
    expect(missingFields(form, { destination: "   " })).toEqual(["destination"]);
    expect(missingFields(form, { destination: "Lisbon" })).toEqual([]);
  });

  it("writes the message Borg gets: the purpose, then each answer on a line", () => {
    expect(formMessage(form, { destination: " Lisbon ", pets: true })).toBe(
      "Plan the trip with these answers.\n\nDestination: Lisbon\nBring pets: yes",
    );
  });

  it("leads with the title when the form has no prompt, and with nothing when it has neither", () => {
    expect(
      formMessage({ ...form, prompt: undefined }, { destination: "Lisbon", nights: "4" }),
    ).toBe("Trip details\n\nDestination: Lisbon\nNights: 4\nBring pets: no");
    expect(
      formMessage({ ...form, prompt: undefined, title: undefined }, { destination: "Lisbon" }),
    ).toBe("Destination: Lisbon\nBring pets: no");
  });
});
