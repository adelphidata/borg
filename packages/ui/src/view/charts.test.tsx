import { describe, expect, it } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { BAR_LIST_ROWS, BarList, CartesianChart, DonutChart, Legend, percent } from "./charts";
import type { ChartData, DonutData } from "./compute";

const months = ["Jan 2026", "Feb 2026", "Mar 2026"].map((label, i) => ({ key: `m${i}`, label }));

const one: ChartData = {
  categories: months,
  series: [{ key: "", label: "Revenue", slot: 0, values: [2650, 4520, 5040] }],
  additive: true,
  unit: "$",
};

const two: ChartData = {
  categories: months,
  series: [
    { key: "Online", label: "Online", slot: 0, values: [1850, 3400, 3080] },
    { key: "Retail", label: "Retail", slot: 1, values: [800, 400, 860] },
  ],
  additive: true,
  unit: "$",
};

/** The drawing, to hover: jsdom lays nothing out, so the left edge is 0. */
const plot = (container: HTMLElement) => container.querySelector("svg")!;
const hover = (container: HTMLElement, clientX: number) =>
  fireEvent.mouseMove(plot(container), { clientX });

describe("Legend", () => {
  it("names each series beside its colour", () => {
    render(<Legend items={two.series} />);
    expect(screen.getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      "Online",
      "Retail",
    ]);
  });
});

describe("CartesianChart", () => {
  it.each(["bar", "line"] as const)(
    "drops the tip when a filter takes the pointed-at group away (%s)",
    (kind) => {
      // The pointer rests on March; a filter set from the keyboard leaves
      // January only. The chart has no group under the pointer any more.
      const view = render(<CartesianChart data={one} kind={kind} label="Revenue by month" />);
      const chart = screen.getByRole("group");
      fireEvent.keyDown(chart, { key: "ArrowLeft" });
      expect(screen.getByRole("status").textContent).toContain("Mar 2026");

      const january: ChartData = {
        ...one,
        categories: months.slice(0, 1),
        series: [{ ...one.series[0]!, values: [2650] }],
      };
      view.rerender(<CartesianChart data={january} kind={kind} label="Revenue by month" />);
      expect(screen.queryByRole("status")).toBeNull();
      // And the keyboard starts again from the groups that are there.
      fireEvent.keyDown(screen.getByRole("group"), { key: "ArrowRight" });
      expect(screen.getByRole("status").textContent).toContain("Jan 2026");
    },
  );

  it("has a legend from two series, and none for one", () => {
    const { unmount } = render(<CartesianChart data={two} kind="bar" label="Bar chart: Revenue" />);
    expect(screen.getByRole("list")).toBeTruthy();
    unmount();
    render(<CartesianChart data={one} kind="bar" label="Bar chart: Revenue" />);
    expect(screen.queryByRole("list")).toBeNull();
  });

  it("is a named group a keyboard can reach", () => {
    render(<CartesianChart data={one} kind="line" label="Line chart: Revenue by month" />);
    const chart = screen.getByRole("group", { name: "Line chart: Revenue by month" });
    expect(chart.getAttribute("tabindex")).toBe("0");
  });

  it("shows what the group under the pointer holds, and hides it when the pointer leaves", () => {
    const { container } = render(<CartesianChart data={one} kind="line" label="chart" />);
    expect(screen.queryByRole("status")).toBeNull();
    // Anywhere left of the plot is the first group; far right is the last.
    hover(container, 0);
    expect(screen.getByRole("status").textContent).toBe("Jan 2026Revenue$2,650");
    hover(container, 5000);
    expect(screen.getByRole("status").textContent).toBe("Mar 2026Revenue$5,040");
    fireEvent.mouseLeave(plot(container));
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("adds a total to the tip when the series stack", () => {
    const { container } = render(<CartesianChart data={two} kind="bar" label="chart" />);
    hover(container, 0);
    const tip = screen.getByRole("status");
    expect(tip.textContent).toBe("Jan 2026Online$1,850Retail$800Total$2,650");
  });

  it("has no total for lines, or for parts that do not add up", () => {
    const { container, unmount } = render(<CartesianChart data={two} kind="line" label="chart" />);
    hover(container, 0);
    expect(screen.getByRole("status").textContent).not.toContain("Total");
    unmount();
    const averages = { ...two, additive: false };
    const again = render(<CartesianChart data={averages} kind="bar" label="chart" />);
    hover(again.container, 0);
    expect(screen.getByRole("status").textContent).not.toContain("Total");
  });

  it("steps through the groups with the arrow keys and lets go on Escape and on blur", () => {
    render(<CartesianChart data={one} kind="bar" label="chart" />);
    const chart = screen.getByRole("group");
    const title = () => screen.getByRole("status").firstChild?.textContent;
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    expect(title()).toBe("Jan 2026");
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    fireEvent.keyDown(chart, { key: "ArrowRight" });
    expect(title()).toBe("Mar 2026");
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    expect(title()).toBe("Feb 2026");
    fireEvent.keyDown(chart, { key: "Escape" });
    expect(screen.queryByRole("status")).toBeNull();
    // From nothing, left starts at the end.
    fireEvent.keyDown(chart, { key: "ArrowLeft" });
    expect(title()).toBe("Mar 2026");
    fireEvent.keyDown(chart, { key: "a" });
    expect(title()).toBe("Mar 2026");
    fireEvent.blur(chart);
    expect(screen.queryByRole("status")).toBeNull();
  });

  it("draws one bar for each value and none for a zero or a gap", () => {
    const sparse: ChartData = {
      ...two,
      series: [
        { ...two.series[0], values: [1850, 0, 3080] },
        { ...two.series[1], values: [800, null, 860] },
      ],
    };
    const { container } = render(<CartesianChart data={sparse} kind="bar" label="chart" />);
    expect(container.querySelectorAll("svg path")).toHaveLength(4);
  });

  it("rounds only the outer end of a stack, and every bar that stands alone", () => {
    const rounded = (c: HTMLElement) =>
      [...c.querySelectorAll("svg path")].filter((p) => p.getAttribute("d")!.includes("Q")).length;
    const stack = render(<CartesianChart data={two} kind="bar" label="chart" />);
    expect(rounded(stack.container)).toBe(3);
    stack.unmount();
    const side = render(
      <CartesianChart data={{ ...two, additive: false }} kind="bar" label="chart" />,
    );
    expect(rounded(side.container)).toBe(6);
  });

  it("draws bars under zero downward from the baseline", () => {
    const loss: ChartData = { ...one, series: [{ ...one.series[0], values: [400, -200, 100] }] };
    const { container } = render(<CartesianChart data={loss} kind="bar" label="chart" />);
    const ys = [...container.querySelectorAll("svg path")].map((p) =>
      Number(/^M[\d.]+,([\d.]+)/.exec(p.getAttribute("d")!)![1]),
    );
    // A bar's path starts on the baseline: all three start at the same height.
    expect(new Set(ys.map((y) => y.toFixed(3))).size).toBe(1);
    expect(container.textContent).toContain("-$200");
  });

  it("breaks a line where a value is missing, and marks a point that stands alone", () => {
    const gap: ChartData = {
      ...one,
      categories: [...months, { key: "m3", label: "Apr 2026" }, { key: "m4", label: "May 2026" }],
      series: [{ ...one.series[0], values: [10, 20, null, 30, null] }],
    };
    const { container } = render(<CartesianChart data={gap} kind="line" label="chart" />);
    const line = container.querySelector('path[fill="none"]')!.getAttribute("d")!;
    expect(line.match(/M/g)).toHaveLength(2);
    // April has no neighbour on either side.
    expect(container.querySelectorAll("circle")).toHaveLength(1);
    hover(container, 5000);
    expect(screen.getByRole("status").textContent).toBe("May 2026");
  });

  it("fills an area down to the baseline, and stacks areas on each other", () => {
    const single = render(<CartesianChart data={one} kind="area" label="chart" />);
    const fills = (c: HTMLElement) => c.querySelectorAll("svg path[opacity]");
    expect(fills(single.container)).toHaveLength(1);
    single.unmount();
    const stacked = render(<CartesianChart data={two} kind="area" label="chart" />);
    expect(fills(stacked.container)).toHaveLength(2);
    hover(stacked.container, 0);
    expect(screen.getByRole("status").textContent).toContain("Total$2,650");
  });

  it("thins the labels under the axis when they would run into each other", () => {
    const many: ChartData = {
      categories: Array.from({ length: 60 }, (_, i) => ({
        key: `d${i}`,
        label: `Day number ${i}`,
      })),
      series: [
        { key: "", label: "Units", slot: 0, values: Array.from({ length: 60 }, (_, i) => i) },
      ],
      additive: true,
    };
    const { container } = render(<CartesianChart data={many} kind="line" label="chart" />);
    const shown = [...container.querySelectorAll("text")].filter((t) =>
      t.textContent!.startsWith("Day"),
    );
    expect(shown.length).toBeGreaterThan(1);
    expect(shown.length).toBeLessThan(10);
    expect(shown[0].textContent).toBe("Day number 0");
  });

  it("draws an empty frame for no data, and takes no pointer", () => {
    const empty: ChartData = { categories: [], series: [], additive: true };
    const { container } = render(<CartesianChart data={empty} kind="bar" label="chart" />);
    hover(container, 10);
    fireEvent.keyDown(screen.getByRole("group"), { key: "ArrowRight" });
    expect(screen.queryByRole("status")).toBeNull();
  });
});

describe("BarList", () => {
  const ranking: ChartData = {
    categories: ["East", "West", "North"].map((label) => ({ key: label, label })),
    series: [{ key: "", label: "Revenue", slot: 0, values: [5200, 2600, null] }],
    additive: false,
    unit: "$",
  };

  it("writes each number at the end of its bar, and a dash where there is none", () => {
    render(<BarList data={ranking} label="Bar chart: Revenue by region" />);
    const rows = within(screen.getByRole("list", { name: "Bar chart: Revenue by region" }))
      .getAllByRole("listitem")
      .map((li) => li.textContent);
    expect(rows).toEqual(["East$5,200", "West$2,600", "North—"]);
  });

  it("makes the longest bar the full width and the others in proportion", () => {
    const { container } = render(<BarList data={ranking} label="chart" />);
    const widths = [...container.querySelectorAll<HTMLElement>("li span[style]")].map(
      (bar) => bar.style.width,
    );
    expect(widths).toEqual(["100%", "50%"]);
  });

  it("draws a limited number of rows and says how many are left", () => {
    const count = BAR_LIST_ROWS + 12;
    const long: ChartData = {
      categories: Array.from({ length: count }, (_, i) => ({ key: `c${i}`, label: `C${i}` })),
      series: [
        { key: "", label: "Units", slot: 0, values: Array.from({ length: count }, () => 1) },
      ],
      additive: true,
    };
    render(<BarList data={long} label="chart" />);
    expect(screen.getAllByRole("listitem")).toHaveLength(BAR_LIST_ROWS);
    expect(screen.getByText("12 more")).toBeTruthy();
  });
});

describe("DonutChart", () => {
  const shares: DonutData = {
    slices: [
      { key: "Online", label: "Online", slot: 0, value: 8330, share: 8330 / 12210 },
      { key: "Retail", label: "Retail", slot: 1, value: 2060, share: 2060 / 12210 },
      { key: "Partner", label: "Partner", slot: 2, value: 1820, share: 1820 / 12210 },
    ],
    total: 12210,
    unit: "$",
  };

  it("lists each slice with its number and share, and the total in the middle", () => {
    const { container } = render(
      <DonutChart data={shares} label="Donut chart: Share by channel" />,
    );
    const rows = within(screen.getByRole("list", { name: "Donut chart: Share by channel" }))
      .getAllByRole("listitem")
      .map((li) => li.textContent);
    expect(rows).toEqual(["Online$8,33068%", "Retail$2,06017%", "Partner$1,82015%"]);
    expect([...container.querySelectorAll("text")].map((t) => t.textContent)).toEqual([
      "$12.2K",
      "Total",
    ]);
    expect(container.querySelectorAll("svg path")).toHaveLength(3);
  });

  it("puts the slice under the pointer in the middle, from the ring or from the list", () => {
    const { container } = render(<DonutChart data={shares} label="chart" />);
    const middle = () => [...container.querySelectorAll("text")].map((t) => t.textContent);
    fireEvent.mouseEnter(screen.getAllByRole("listitem")[1]);
    expect(middle()).toEqual(["$2.1K", "Retail"]);
    fireEvent.mouseLeave(screen.getAllByRole("listitem")[1]);
    expect(middle()).toEqual(["$12.2K", "Total"]);

    const paths = container.querySelectorAll("svg path");
    fireEvent.mouseEnter(paths[2]);
    expect(middle()).toEqual(["$1.8K", "Partner"]);
    // The others step back so the chosen one reads.
    expect(paths[0].getAttribute("opacity")).toBe("0.35");
    expect(paths[2].getAttribute("opacity")).toBe("1");
    fireEvent.mouseLeave(paths[2]);
    expect(paths[0].getAttribute("opacity")).toBe("1");
  });

  it("draws one slice as a whole ring", () => {
    const whole: DonutData = {
      slices: [{ ...shares.slices[0], share: 1 }],
      total: 8330,
      unit: "$",
    };
    const { container } = render(<DonutChart data={whole} label="chart" />);
    expect(container.querySelectorAll("svg path")).toHaveLength(0);
    expect(container.querySelectorAll("svg circle")).toHaveLength(1);
  });

  it.each([
    [0.256, "26%"],
    [0.004, "<1%"],
    [0, "0%"],
    [1, "100%"],
  ])("writes a share of %d as %s", (share, text) => {
    expect(percent(share)).toBe(text);
  });
});
