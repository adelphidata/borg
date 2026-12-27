import { describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { BorgError, GrpcStatus } from "@borg/client";
import { Route, Routes, useLocation } from "react-router-dom";
import { ThemeProvider } from "@borg/ui";
import { fakeDaemon, renderApp, type UnaryTable } from "../../test/harness";
import { content, summary, version, viewJson } from "../../test/artifacts";
import { ArtifactPanel } from "./ArtifactPanel";

const artifact = { id: "viewaaaa", version: 2, kind: "view", title: "Q1 sales" };

function Where() {
  const location = useLocation();
  return <span data-testid="path">{location.pathname + location.search}</span>;
}

function mount(table: UnaryTable = {}, props: Partial<Parameters<typeof ArtifactPanel>[0]> = {}) {
  const daemon = fakeDaemon({
    GetArtifact: { summary: summary({ version: 2 }), versions: [version(2), version(1, "Draft")] },
    GetArtifactContent: (request: unknown) => {
      const { version: asked } = request as { version: number };
      return content({
        version: asked,
        content: viewJson(asked === 1 ? "Old revenue" : "Revenue"),
      });
    },
    ...table,
  });
  const onClose = vi.fn();
  const view = renderApp(
    <Routes>
      <Route
        path="/"
        element={<ArtifactPanel artifact={artifact} onClose={onClose} {...props} />}
      />
      <Route path="*" element={<Where />} />
    </Routes>,
    { daemon },
  );
  return { ...view, daemon, onClose };
}

describe("ArtifactPanel", () => {
  it("draws the version the conversation opened", async () => {
    const { daemon } = mount();
    expect(await screen.findByRole("heading", { name: "Revenue" })).toBeTruthy();
    expect(screen.getByText("$2,000")).toBeTruthy();
    expect(daemon.calls.find((c) => c.method === "GetArtifactContent")?.request).toEqual({
      id: "viewaaaa",
      version: 2,
    });
    expect(screen.getByRole("complementary", { name: "Q1 sales" })).toBeTruthy();
  });

  it("steps back to an older version, with the title it had then", async () => {
    mount();
    const picker = (await screen.findByLabelText("Version")) as HTMLSelectElement;
    expect(picker.value).toBe("2");
    fireEvent.change(picker, { target: { value: "1" } });
    expect(await screen.findByRole("heading", { name: "Old revenue" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 2, name: "Draft" })).toBeTruthy();
  });

  it("offers no version to pick when there is one", async () => {
    mount({ GetArtifact: { summary: summary(), versions: [version(1)] } });
    await screen.findByRole("heading", { name: "Revenue" });
    expect(screen.queryByLabelText("Version")).toBeNull();
  });

  it("sends a filled form to the conversation", async () => {
    const onSubmit = vi.fn();
    mount({}, { onSubmit });
    fireEvent.change(await screen.findByLabelText(/Target/), { target: { value: "5000" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(onSubmit).toHaveBeenCalledWith("Set the target.\n\nTarget: 5000");
  });

  it("starts each version clean: what was typed and sent in one is not in the next", async () => {
    const onSubmit = vi.fn();
    mount({}, { onSubmit });
    fireEvent.change(await screen.findByLabelText(/Target/), { target: { value: "15000" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(screen.getByRole("button", { name: "Sent" })).toBeTruthy();

    fireEvent.change(screen.getByLabelText("Version"), { target: { value: "1" } });
    expect(await screen.findByRole("heading", { name: "Old revenue" })).toBeTruthy();
    // Another version is another view: its form was not filled and not sent.
    expect((screen.getByLabelText(/Target/) as HTMLInputElement).value).toBe("");
    expect(screen.getByRole("button", { name: "Save" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Sent" })).toBeNull();
  });

  it("opens the version on screen on a page of its own", async () => {
    mount();
    fireEvent.change(await screen.findByLabelText("Version"), { target: { value: "1" } });
    fireEvent.click(screen.getByRole("link", { name: "Full page" }));
    expect(screen.getByTestId("path").textContent).toBe("/views/viewaaaa?v=1");
  });

  it("shares the version on screen, and not the one the conversation opened", async () => {
    const { daemon } = mount({
      GetShareReach: { enabled: true, public: true, canExport: false, defaultExpiryDays: 7 },
      CheckShare: { findings: [] },
      ListShares: { shares: [] },
    });
    fireEvent.change(await screen.findByLabelText("Version"), { target: { value: "1" } });
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Share" }));
    expect(await screen.findByRole("dialog", { name: "Share Draft" })).toBeTruthy();
    await waitFor(() =>
      expect(daemon.calls.find((c) => c.method === "CheckShare")?.request).toEqual({
        id: "viewaaaa",
        version: 1,
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("closes from its own button", async () => {
    const { onClose } = mount();
    fireEvent.click(screen.getByRole("button", { name: "Close view" }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("says what to do about a kind this app cannot draw", async () => {
    mount({ GetArtifactContent: content({ kind: "hologram", content: "…" }) });
    expect((await screen.findByRole("alert")).textContent).toBe(
      "This app cannot show this yet. Update Borg to open it.",
    );
  });

  it("says the same for a view it cannot read", async () => {
    mount({ GetArtifactContent: content({ content: "not json" }) });
    expect(await screen.findByRole("alert")).toBeTruthy();
  });

  it("says the same for a view that fails as it is drawn, and keeps the panel", async () => {
    // A chart with no measure: it reads as a view, and cannot be drawn.
    const broken = JSON.stringify({
      datasets: { d: { columns: [{ id: "a", label: "A", type: "text" }], rows: [["x"]] } },
      widgets: [
        { id: "w1", type: "chart", chart: "bar", size: "half", dataset: "d", x: "a", sort: "x" },
      ],
    });
    const logged = vi.spyOn(console, "error").mockImplementation(() => {});
    const { onClose } = mount({
      GetArtifactContent: (request: unknown) => {
        const { version: asked } = request as { version: number };
        return content({ version: asked, content: asked === 2 ? broken : viewJson("Old revenue") });
      },
    });
    expect((await screen.findByRole("alert")).textContent).toBe(
      "This app cannot show this yet. Update Borg to open it.",
    );
    expect(logged).toHaveBeenCalled();
    // The panel around it still works: another version draws, and it closes.
    fireEvent.change(screen.getByLabelText("Version"), { target: { value: "1" } });
    expect(await screen.findByRole("heading", { name: "Old revenue" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Close view" }));
    expect(onClose).toHaveBeenCalled();
    logged.mockRestore();
  });

  it("still shows the view when its list of versions cannot be read", async () => {
    mount({ GetArtifact: new BorgError(GrpcStatus.Unavailable, "daemon down") });
    expect(await screen.findByRole("heading", { name: "Revenue" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 2, name: "Q1 sales" })).toBeTruthy();
  });

  it("reports a view that is gone", async () => {
    mount({ GetArtifactContent: new BorgError(GrpcStatus.NotFound, "no such artifact") });
    await waitFor(() => expect(screen.getByText("Could not load this view.")).toBeTruthy());
  });
});

describe("ArtifactPanel with a page", () => {
  const page = { id: "viewaaaa", version: 1, kind: "page", title: "Clock" };

  function mountPage(policy: string) {
    const daemon = fakeDaemon({
      GetArtifact: { summary: summary({ kind: "page", title: "Clock" }), versions: [version(1)] },
      GetArtifactContent: content({
        kind: "page",
        title: "Clock",
        content: "<h1>Clock</h1><script>tick()</script>",
        policy,
      }),
    });
    return renderApp(<ArtifactPanel artifact={page} onClose={vi.fn()} />, {
      daemon,
      wrapper: (children) => <ThemeProvider>{children}</ThemeProvider>,
    });
  }

  it("frames the page under its policy", async () => {
    mountPage("default-src 'none'");
    const frame = await screen.findByTitle("Clock");
    expect(frame.tagName).toBe("IFRAME");
    expect(frame.getAttribute("srcdoc")).toContain("default-src 'none'");
  });

  it("does not show a page that comes with no policy", async () => {
    // Without the policy the page would have the network.
    const { container } = mountPage("  ");
    expect((await screen.findByRole("alert")).textContent).toContain("cannot show this yet");
    expect(container.querySelector("iframe")).toBeNull();
    expect(container.textContent).not.toContain("tick()");
  });
});
