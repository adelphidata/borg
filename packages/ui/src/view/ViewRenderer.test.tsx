import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { ViewRenderer } from "./ViewRenderer";
import type { Cell, Dataset, ViewSpec, Widget } from "./spec";

const sales: Dataset = {
  columns: [
    { id: "region", label: "Region", type: "text" },
    { id: "day", label: "Day", type: "date" },
    { id: "revenue", label: "Revenue", type: "number", unit: "$" },
    { id: "online", label: "Online", type: "bool" },
  ],
  rows: [
    ["East", "2026-01-05", 1200, true],
    ["West", "2026-01-20", 800, false],
    ["East", "2026-02-10", 400, true],
    ["West", "2026-04-15", 1600, true],
  ],
};

const view = (widgets: Widget[], over: Partial<ViewSpec> = {}): ViewSpec => ({
  datasets: { sales },
  widgets,
  ...over,
});

const stat: Widget = {
  id: "w1",
  type: "stat",
  size: "small",
  title: "Total revenue",
  dataset: "sales",
  value: { column: "revenue", agg: "sum" },
};
const table: Widget = { id: "w2", type: "table", size: "full", title: "Orders", dataset: "sales" };
const byRegion: Widget = {
  id: "w3",
  type: "chart",
  size: "half",
  chart: "bar",
  dataset: "sales",
  x: "region",
  y: { column: "revenue", agg: "sum" },
  sort: "-value",
};

/** The text of one column of the first table on screen. */
const column = (index: number) =>
  within(screen.getAllByRole("table")[0])
    .getAllByRole("row")
    .slice(1)
    .map((row) => row.children[index].textContent);

/** The number under a headline's title. */
const headline = (title: string) =>
  screen.getByRole("heading", { name: title }).nextElementSibling?.textContent;

const pick = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });

describe("ViewRenderer", () => {
  it("shows a headline number under its title, in its unit", () => {
    render(<ViewRenderer spec={view([stat])} />);
    expect(screen.getByRole("heading", { name: "Total revenue" })).toBeTruthy();
    expect(screen.getByText("$4,000")).toBeTruthy();
  });

  it("names a headline by its measure when the view gives no title", () => {
    render(<ViewRenderer spec={view([{ ...stat, title: undefined } as Widget])} />);
    expect(screen.getByRole("heading", { name: "Revenue" })).toBeTruthy();
  });

  it("rounds a headline past a million and keeps the exact figure on hover", () => {
    const big: Dataset = {
      columns: sales.columns,
      rows: [["East", "2026-01-05", 12_345_678, true]],
    };
    render(<ViewRenderer spec={{ datasets: { sales: big }, widgets: [stat] }} />);
    const shown = screen.getByText("$12.3M");
    expect(shown.getAttribute("title")).toBe("$12,345,678");
  });

  it("shows a dash for a headline with nothing to work from", () => {
    const avg = { ...stat, value: { column: "revenue", agg: "avg" } } as Widget;
    render(<ViewRenderer spec={{ datasets: { sales: { ...sales, rows: [] } }, widgets: [avg] }} />);
    expect(screen.getByText("—")).toBeTruthy();
  });

  it("narrows every widget of the data set with a filter, and clears it", () => {
    const spec = view([stat, byRegion, table], {
      filters: [{ dataset: "sales", column: "region" }],
    });
    render(<ViewRenderer spec={spec} />);
    expect(screen.queryByRole("button", { name: "Clear" })).toBeNull();
    expect(
      within(screen.getByLabelText("Region"))
        .getAllByRole("option")
        .map((o) => o.textContent),
    ).toEqual(["All", "East", "West"]);

    pick("Region", "West");
    expect(headline("Total revenue")).toBe("$2,400");
    expect(column(0)).toEqual(["West", "West"]);
    expect(screen.getByRole("list", { name: /Revenue by Region/ }).textContent).toBe("West$2,400");

    fireEvent.click(screen.getByRole("button", { name: "Clear" }));
    expect(headline("Total revenue")).toBe("$4,000");
    expect(column(0)).toHaveLength(4);
  });

  it("filters a date column from a day to a day", () => {
    const spec = view([table], { filters: [{ dataset: "sales", column: "day" }] });
    render(<ViewRenderer spec={spec} />);
    pick("Day from", "2026-01-20");
    pick("Day to", "2026-02-28");
    expect(column(1)).toEqual(["Jan 20, 2026", "Feb 10, 2026"]);
    pick("Day from", "");
    expect(column(1)).toHaveLength(3);
  });

  it("says so when the filters leave nothing, in place of an empty chart or table", () => {
    const spec = view([stat, byRegion, table], {
      filters: [
        { dataset: "sales", column: "region" },
        { dataset: "sales", column: "online" },
      ],
    });
    render(<ViewRenderer spec={spec} />);
    pick("Region", "West");
    pick("Online", "No");
    expect(headline("Total revenue")).toBe("$800");
    pick("Region", "East");
    expect(screen.getAllByText("Nothing matches the filters")).toHaveLength(2);
    expect(headline("Total revenue")).toBe("$0");
  });

  it("says a data set with no rows has none", () => {
    render(
      <ViewRenderer spec={{ datasets: { sales: { ...sales, rows: [] } }, widgets: [table] }} />,
    );
    expect(screen.getByText("No rows")).toBeTruthy();
  });

  it("skips a filter on a data set or a column that is not there", () => {
    const spec = view([table], {
      filters: [
        { dataset: "gone", column: "region" },
        { dataset: "sales", column: "gone" },
      ],
    });
    render(<ViewRenderer spec={spec} />);
    expect(screen.queryByRole("combobox")).toBeNull();
    expect(column(0)).toHaveLength(4);
  });

  it("sorts a table by the heading that is pressed, up and then down", () => {
    render(<ViewRenderer spec={view([table])} />);
    const heading = () => screen.getByRole("columnheader", { name: /Revenue/ });
    expect(heading().getAttribute("aria-sort")).toBeNull();
    fireEvent.click(within(heading()).getByRole("button"));
    expect(column(2)).toEqual(["$400", "$800", "$1,200", "$1,600"]);
    expect(heading().getAttribute("aria-sort")).toBe("ascending");
    fireEvent.click(within(heading()).getByRole("button"));
    expect(column(2)).toEqual(["$1,600", "$1,200", "$800", "$400"]);
    expect(heading().getAttribute("aria-sort")).toBe("descending");
  });

  it("starts from the view's own sort, and the first press on that column turns it", () => {
    const sortedTable = { ...table, sort: { column: "revenue", dir: "asc" } } as Widget;
    render(<ViewRenderer spec={view([sortedTable])} />);
    const heading = screen.getByRole("columnheader", { name: /Revenue/ });
    expect(heading.getAttribute("aria-sort")).toBe("ascending");
    fireEvent.click(within(heading).getByRole("button"));
    expect(column(2)[0]).toBe("$1,600");
  });

  it("puts a long table on screen a hundred rows at a time", () => {
    const rows: Cell[][] = Array.from({ length: 230 }, (_, i) => ["East", "2026-01-05", i, true]);
    render(<ViewRenderer spec={{ datasets: { sales: { ...sales, rows } }, widgets: [table] }} />);
    expect(column(0)).toHaveLength(100);
    fireEvent.click(screen.getByRole("button", { name: "Show more (130 left)" }));
    expect(column(0)).toHaveLength(200);
    fireEvent.click(screen.getByRole("button", { name: "Show more (30 left)" }));
    expect(column(0)).toHaveLength(230);
    expect(screen.queryByRole("button", { name: /Show more/ })).toBeNull();
  });

  it("draws a ranking of named things as rows, and time along an axis", () => {
    const byMonth = { ...byRegion, id: "w4", chart: "line", x: "day", bucket: "month", sort: "x" };
    render(<ViewRenderer spec={view([byRegion, byMonth as Widget])} />);
    expect(screen.getByRole("list", { name: "Bar chart: Revenue by Region" })).toBeTruthy();
    expect(screen.getByRole("group", { name: "Line chart: Revenue by Day" })).toBeTruthy();
  });

  it("draws bars with parts, or with a value under zero, along an axis", () => {
    const parts = { ...byRegion, series: "online" } as Widget;
    const { unmount } = render(<ViewRenderer spec={view([parts])} />);
    expect(screen.getByRole("group", { name: /Bar chart/ })).toBeTruthy();
    unmount();
    const loss: Dataset = { ...sales, rows: [...sales.rows, ["North", "2026-01-01", -50, true]] };
    render(<ViewRenderer spec={{ datasets: { sales: loss }, widgets: [byRegion] }} />);
    expect(screen.getByRole("group", { name: /Bar chart/ })).toBeTruthy();
  });

  it("shows a chart's numbers as a table, and the chart again", () => {
    render(<ViewRenderer spec={view([{ ...byRegion, title: "Revenue by region" } as Widget])} />);
    fireEvent.click(screen.getByRole("button", { name: "Table" }));
    expect(screen.getAllByRole("columnheader").map((h) => h.textContent)).toEqual([
      "Region",
      "Revenue",
    ]);
    expect(column(0)).toEqual(["West", "East"]);
    expect(column(1)).toEqual(["$2,400", "$1,600"]);
    fireEvent.click(screen.getByRole("button", { name: "Chart" }));
    expect(screen.queryByRole("table")).toBeNull();
  });

  it("shows a donut's table with each share", () => {
    const donut = { ...byRegion, chart: "donut" } as Widget;
    render(<ViewRenderer spec={view([donut])} />);
    expect(screen.getByRole("list", { name: "Donut chart: Revenue by Region" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Table" }));
    expect(column(2)).toEqual(["60%", "40%"]);
  });

  it("leaves a gap in a chart's table where the chart has one", () => {
    const avgByMonth = {
      ...byRegion,
      chart: "line",
      x: "day",
      bucket: "month",
      sort: "x",
      y: { column: "revenue", agg: "avg" },
    } as Widget;
    render(<ViewRenderer spec={view([avgByMonth])} />);
    fireEvent.click(screen.getByRole("button", { name: "Table" }));
    expect(column(1)).toEqual(["$1,000", "$400", "", "$1,600"]);
  });

  it("shows prose as Markdown, and raw HTML in it as nothing a browser runs", () => {
    const text: Widget = {
      id: "w5",
      type: "text",
      size: "full",
      title: "Note",
      markdown: "East **leads**.\n\n<img src=x onerror=alert(1)>",
    };
    const { container } = render(<ViewRenderer spec={view([text])} />);
    expect(screen.getByText("leads").tagName).toBe("STRONG");
    expect(container.querySelector("img")).toBeNull();
  });

  it("loads no picture from another host: an image in prose is its words", () => {
    // A view asks nothing of the network. A picture would, on every open,
    // and its address could carry the view's own numbers out with it.
    const text: Widget = {
      id: "w5",
      type: "text",
      size: "full",
      markdown: "Totals ![the chart](https://example.com/p.png?q=14600) by region.",
    };
    const { container } = render(<ViewRenderer spec={view([text])} />);
    expect(container.querySelector("img")).toBeNull();
    expect(container.innerHTML).not.toContain("example.com");
    expect(container.textContent).toContain("Totals the chart by region.");
  });

  it("starts a new row with a section heading", () => {
    const section: Widget = { id: "w6", type: "section", size: "full", title: "By region" };
    render(<ViewRenderer spec={view([section, stat])} />);
    expect(screen.getAllByRole("heading").map((h) => h.textContent)).toEqual([
      "By region",
      "Total revenue",
    ]);
  });

  it("leaves out a widget it cannot draw and still draws the others", () => {
    const unknown = { id: "w7", type: "map", size: "full", title: "Where" } as unknown as Widget;
    const orphan = { ...stat, id: "w8", title: "Orphan", dataset: "gone" } as Widget;
    render(<ViewRenderer spec={view([unknown, orphan, stat])} />);
    expect(screen.queryByText("Where")).toBeNull();
    expect(screen.queryByText("Orphan")).toBeNull();
    expect(screen.getByText("$4,000")).toBeTruthy();
  });
});

describe("a form in a view", () => {
  const form: Widget = {
    id: "f1",
    type: "form",
    size: "half",
    title: "Trip details",
    prompt: "Plan the trip with these answers.",
    submit: "Plan it",
    fields: [
      {
        id: "destination",
        label: "Destination",
        type: "text",
        required: true,
        placeholder: "City",
      },
      { id: "nights", label: "Nights", type: "number" },
      { id: "style", label: "Style", type: "select", options: ["Budget", "Comfort"] },
      { id: "notes", label: "Notes", type: "textarea" },
      { id: "pets", label: "Bring pets", type: "checkbox" },
    ],
  };
  const type = (label: string | RegExp, value: string) =>
    fireEvent.change(screen.getByLabelText(label), { target: { value } });

  it("sends the answers as one message, once", () => {
    const onSubmit = vi.fn();
    render(<ViewRenderer spec={view([form])} onSubmit={onSubmit} />);
    const send = screen.getByRole("button", { name: "Plan it" }) as HTMLButtonElement;
    // The required field is empty: nothing to send yet.
    expect(send.disabled).toBe(true);

    type(/Destination/, "Lisbon");
    type("Nights", "4");
    type("Style", "Comfort");
    type("Notes", "Near the river");
    fireEvent.click(screen.getByLabelText("Bring pets"));
    expect(send.disabled).toBe(false);
    fireEvent.click(send);

    expect(onSubmit).toHaveBeenCalledTimes(1);
    expect(onSubmit).toHaveBeenCalledWith(
      "Plan the trip with these answers.\n\nDestination: Lisbon\nNights: 4\nStyle: Comfort\nNotes: Near the river\nBring pets: yes",
    );
    // Sent: the button rests, so a second press is not a second message.
    const sent = screen.getByRole("button", { name: "Sent" }) as HTMLButtonElement;
    expect(sent.disabled).toBe(true);
    fireEvent.submit(sent.closest("form")!);
    expect(onSubmit).toHaveBeenCalledTimes(1);
  });

  it("can be sent again after an answer changes", () => {
    const onSubmit = vi.fn();
    render(<ViewRenderer spec={view([form])} onSubmit={onSubmit} />);
    type(/Destination/, "Lisbon");
    fireEvent.click(screen.getByRole("button", { name: "Plan it" }));
    type(/Destination/, "Porto");
    fireEvent.click(screen.getByRole("button", { name: "Plan it" }));
    expect(onSubmit).toHaveBeenLastCalledWith(
      "Plan the trip with these answers.\n\nDestination: Porto\nBring pets: no",
    );
  });

  it("does not send with a required answer missing, also by the Enter key", () => {
    const onSubmit = vi.fn();
    render(<ViewRenderer spec={view([form])} onSubmit={onSubmit} />);
    type("Nights", "4");
    fireEvent.submit(screen.getByRole("button", { name: "Plan it" }).closest("form")!);
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("says where a form can be sent when it cannot be sent here, and only then", () => {
    const hint = "Fill this in from the conversation.";
    const here = render(<ViewRenderer spec={view([form])} sendHint={hint} />);
    expect(screen.getByText(hint)).toBeTruthy();
    here.unmount();
    render(<ViewRenderer spec={view([form])} sendHint={hint} onSubmit={vi.fn()} />);
    expect(screen.queryByText(hint)).toBeNull();
  });

  it("is shown and cannot be filled where there is nobody to send to", () => {
    render(<ViewRenderer spec={view([form])} />);
    expect((screen.getByLabelText(/Destination/) as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByLabelText("Bring pets") as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByRole("button", { name: "Plan it" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
  });
});
