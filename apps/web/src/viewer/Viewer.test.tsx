import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import { installMatchMedia } from "@borg/ui/test/matchMedia";
import { DATA_ELEMENT, readCarried, Viewer, type Carried } from "./Viewer";

const DARK = "(prefers-color-scheme: dark)";
let media: ReturnType<typeof installMatchMedia>;

beforeEach(() => {
  media = installMatchMedia(() => false);
  delete document.documentElement.dataset.theme;
});

const VIEW = JSON.stringify({
  datasets: {
    sales: {
      columns: [{ id: "revenue", label: "Revenue", type: "number", unit: "$" }],
      rows: [[1200], [800]],
    },
  },
  widgets: [
    {
      id: "w1",
      type: "stat",
      size: "small",
      title: "Revenue",
      dataset: "sales",
      value: { column: "revenue", agg: "sum" },
    },
  ],
});

function carried(over: Partial<Carried> = {}): Carried {
  return { kind: "view", title: "Q1 sales", content: VIEW, policy: "", ...over };
}

/** A document that carries `text` the way a shared file does. */
function fileWith(text: string | null): Document {
  const doc = document.implementation.createHTMLDocument("file");
  if (text !== null) {
    const holder = doc.createElement("script");
    holder.type = "application/json";
    holder.id = DATA_ELEMENT;
    holder.textContent = text;
    doc.body.append(holder);
  }
  return doc;
}

describe("readCarried", () => {
  it("reads the artifact the file carries", () => {
    const whole = carried({ kind: "page", content: "<h1>Hi</h1>", policy: "default-src 'none'" });
    expect(readCarried(fileWith(JSON.stringify(whole)))).toEqual(whole);
  });

  it("reads one with no title and no policy", () => {
    expect(readCarried(fileWith(JSON.stringify({ kind: "view", content: VIEW })))).toEqual(
      carried({ title: "" }),
    );
  });

  it.each([
    ["no data element", null],
    ["an empty one", ""],
    ["text that is not JSON", "{kind"],
    ["JSON that is no object", "7"],
    ["null", "null"],
    ["no kind", JSON.stringify({ content: VIEW })],
    ["content that is no text", JSON.stringify({ kind: "view", content: { widgets: [] } })],
  ])("reads nothing from a file with %s", (_, text) => {
    expect(readCarried(fileWith(text))).toBeNull();
  });
});

describe("Viewer", () => {
  it("draws a view under its title", () => {
    render(<Viewer carried={carried()} />);
    expect(screen.getByRole("heading", { level: 1, name: "Q1 sales" })).toBeTruthy();
    expect(screen.getByText("$2,000")).toBeTruthy();
  });

  it("draws a view that has no title with no empty heading", () => {
    render(<Viewer carried={carried({ title: "  " })} />);
    expect(screen.queryByRole("heading", { level: 1 })).toBeNull();
    expect(screen.getByText("$2,000")).toBeTruthy();
  });

  it("frames a page under the policy the file carries", () => {
    render(
      <Viewer
        carried={carried({
          kind: "page",
          title: "Clock",
          content: "<h1>12:00</h1><script>tick()</script>",
          policy: "default-src 'none'",
        })}
      />,
    );
    const frame = screen.getByTitle("Clock");
    expect(frame.tagName).toBe("IFRAME");
    expect(frame.getAttribute("srcdoc")).toContain("default-src 'none'");
    expect((frame.getAttribute("sandbox") ?? "").split(" ")).not.toContain("allow-same-origin");
  });

  it("names the frame of a page that has no title", () => {
    render(
      <Viewer
        carried={carried({
          kind: "page",
          title: "",
          content: "<p>x</p>",
          policy: "default-src 'none'",
        })}
      />,
    );
    expect(screen.getByTitle("Page").tagName).toBe("IFRAME");
  });

  it.each([
    ["a page with no policy", carried({ kind: "page", content: "<script>tick()</script>" })],
    ["a view that does not read", carried({ content: "{not a view" })],
    ["a kind it does not know", carried({ kind: "deck" })],
    ["nothing", null],
  ])("does not show %s", (_, what) => {
    const { container } = render(<Viewer carried={what} />);
    expect(screen.getByRole("alert").textContent).toBe("This cannot be shown here.");
    // Without the policy a page would have the network.
    expect(container.querySelector("iframe")).toBeNull();
    expect(container.textContent).not.toContain("tick()");
  });

  it("says so when a view fails as it is drawn, and keeps the title", () => {
    // A chart with no measure: it reads as a view, and cannot be drawn.
    const broken = JSON.stringify({
      datasets: { d: { columns: [{ id: "a", label: "A", type: "text" }], rows: [["x"]] } },
      widgets: [
        { id: "w1", type: "chart", chart: "bar", size: "half", dataset: "d", x: "a", sort: "x" },
      ],
    });
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    render(<Viewer carried={carried({ content: broken })} />);
    logged.mockRestore();
    expect(screen.getByRole("alert").textContent).toBe("This cannot be shown here.");
    expect(screen.getByRole("heading", { level: 1, name: "Q1 sales" })).toBeTruthy();
  });

  it("follows the theme of the reader's system", () => {
    render(<Viewer carried={carried()} />);
    expect(document.documentElement.dataset.theme).toBe("light");
    act(() => media.controller(DARK).set(true));
    expect(document.documentElement.dataset.theme).toBe("dark");
  });

  it("starts dark on a dark system, and stops listening when it goes", () => {
    media = installMatchMedia((query) => query === DARK);
    const { unmount } = render(<Viewer carried={carried()} />);
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(media.controller(DARK).listenerCount()).toBe(1);
    unmount();
    expect(media.controller(DARK).listenerCount()).toBe(0);
  });
});
