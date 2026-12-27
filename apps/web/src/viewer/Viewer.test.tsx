import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { installMatchMedia } from "@borg/ui/test/matchMedia";
import { DATA_ELEMENT, planAddress, readCarried, Viewer, type Carried } from "./Viewer";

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

describe("planAddress", () => {
  it.each([
    ["https://borg.example/a/abcd", "https://borg.example/a/abcd/plan"],
    // What follows the path is not part of the link.
    ["http://127.0.0.1:7842/a/abcd/?x=1#top", "http://127.0.0.1:7842/a/abcd/plan"],
  ])("is the link a file was opened at, and /plan", (href, address) => {
    expect(planAddress(href)).toBe(address);
  });

  it.each(["file:///Users/me/Downloads/sales.html", "about:blank", "not an address"])(
    "is nothing for a file that came from no link",
    (href) => {
      expect(planAddress(href)).toBeNull();
    },
  );
});

describe("a view that takes requests", () => {
  const LINK = "https://borg.example/a/abcd";
  const BOX = "What do you want to see?";
  /** Another layout of the same data: the count of rows in place of the sum. */
  const ASKED = {
    widgets: [
      {
        id: "w1",
        type: "stat",
        size: "small",
        title: "Sales",
        dataset: "sales",
        value: { agg: "count" },
      },
    ],
    filters: [],
  };

  function answer(status: number, body: unknown) {
    return vi.fn(async () => new Response(JSON.stringify(body), { status }));
  }

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("reads the ticket the file carries, and none from a file with none", () => {
    const text = JSON.stringify({ ...carried(), requests: { ticket: "9.abc" } });
    expect(readCarried(fileWith(text))?.ticket).toBe("9.abc");
    for (const requests of [undefined, null, {}, { ticket: "" }, { ticket: 7 }, "9.abc"]) {
      const none = JSON.stringify({ ...carried(), requests });
      expect(readCarried(fileWith(none))?.ticket).toBeUndefined();
    }
  });

  it("has no box without a ticket, or in a copy saved to disk", () => {
    const plain = render(<Viewer carried={carried()} href={LINK} />);
    expect(screen.queryByLabelText(BOX)).toBeNull();
    plain.unmount();
    render(<Viewer carried={carried({ ticket: "9.abc" })} href="file:///tmp/sales.html" />);
    expect(screen.queryByLabelText(BOX)).toBeNull();
    expect(screen.getByText("$2,000")).toBeTruthy();
  });

  it("sends the words and the ticket to the link, and draws the layout that comes back", async () => {
    const fetched = answer(200, ASKED);
    vi.stubGlobal("fetch", fetched);
    render(<Viewer carried={carried({ ticket: "9.abc" })} href={LINK} />);
    // Nothing to send yet.
    expect((screen.getByRole("button", { name: "Show" }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.queryByRole("button", { name: "First layout" })).toBeNull();
    fireEvent.change(screen.getByLabelText(BOX), { target: { value: "  how many sales " } });
    fireEvent.click(screen.getByRole("button", { name: "Show" }));

    expect(await screen.findByText("Sales")).toBeTruthy();
    expect(screen.queryByText("$2,000")).toBeNull();
    const [address, sent] = fetched.mock.calls[0] as unknown as [string, RequestInit];
    expect(address).toBe(`${LINK}/plan`);
    expect(sent.method).toBe("POST");
    // No cookie of the site the file came from goes with it.
    expect(sent.credentials).toBe("omit");
    expect(JSON.parse(sent.body as string)).toEqual({ request: "how many sales", ticket: "9.abc" });

    // The first layout is one step back, and nothing was lost.
    fireEvent.click(screen.getByRole("button", { name: "First layout" }));
    expect(await screen.findByText("$2,000")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "First layout" })).toBeNull();
  });

  it("sends on Enter too", async () => {
    const fetched = answer(200, ASKED);
    vi.stubGlobal("fetch", fetched);
    render(<Viewer carried={carried({ ticket: "9.abc" })} href={LINK} />);
    const box = screen.getByLabelText(BOX);
    fireEvent.keyDown(box, { key: "Enter" });
    expect(fetched).not.toHaveBeenCalled();
    fireEvent.change(box, { target: { value: "how many sales" } });
    fireEvent.keyDown(box, { key: "a" });
    fireEvent.keyDown(box, { key: "Enter" });
    await waitFor(() => expect(fetched).toHaveBeenCalledTimes(1));
  });

  it("says why in the daemon's words when no layout comes back, and keeps the view", async () => {
    vi.stubGlobal("fetch", answer(429, { error: "This link has had many requests." }));
    render(<Viewer carried={carried({ ticket: "9.abc" })} href={LINK} />);
    fireEvent.change(screen.getByLabelText(BOX), { target: { value: "anything" } });
    fireEvent.click(screen.getByRole("button", { name: "Show" }));
    expect((await screen.findByRole("alert")).textContent).toBe("This link has had many requests.");
    expect(screen.getByText("$2,000")).toBeTruthy();
  });

  it.each([
    ["an answer that is no layout", () => answer(200, { widgets: "none" })],
    ["a widget that is no widget", () => answer(200, { widgets: [7] })],
    ["a refusal with no words", () => answer(503, {})],
    [
      "an answer that is not JSON",
      () => vi.fn(async () => new Response("<html>", { status: 200 })),
    ],
    [
      "no answer at all",
      () =>
        vi.fn(async () => {
          throw new TypeError("Failed to fetch");
        }),
    ],
  ])("keeps the view and says it cannot plan on %s", async (_, fetched) => {
    vi.stubGlobal("fetch", fetched());
    render(<Viewer carried={carried({ ticket: "9.abc" })} href={LINK} />);
    fireEvent.change(screen.getByLabelText(BOX), { target: { value: "anything" } });
    fireEvent.click(screen.getByRole("button", { name: "Show" }));
    expect((await screen.findByRole("alert")).textContent).toBe(
      "This cannot be planned right now. Try again later.",
    );
    expect(screen.getByText("$2,000")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "First layout" })).toBeNull();
  });
});
