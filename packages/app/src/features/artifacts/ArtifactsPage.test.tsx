import { afterEach, describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { BorgError, GrpcStatus } from "@borg/client";
import { installMatchMedia } from "@borg/ui/test/matchMedia";
import { Route, Routes, useLocation } from "react-router-dom";
import { fakeDaemon, renderApp, type UnaryTable } from "../../test/harness";
import { content, summary, version, viewJson } from "../../test/artifacts";
import { clearNotice, pendingNotice } from "../../lib/notice";
import { ArtifactDetailPage } from "./ArtifactDetailPage";
import { ArtifactsPage, rowSubtitle } from "./ArtifactsPage";

const media = installMatchMedia(() => false);
const phone = media.controller("(max-width: 700px)");

function Where() {
  const location = useLocation();
  return <span data-testid="path">{location.pathname + location.search}</span>;
}

function mount(route: string, table: UnaryTable = {}) {
  const daemon = fakeDaemon({
    ListArtifacts: {
      artifacts: [
        summary({ id: "viewbbbb", title: "Pipeline", version: 3, updatedAt: 1_790_000_000 }),
        summary({ title: "" }),
      ],
    },
    GetArtifact: { summary: summary({ version: 2 }), versions: [version(2), version(1, "Draft")] },
    GetArtifactContent: (request: unknown) => {
      const { version: asked } = request as { version: number };
      return content({
        version: asked,
        content: viewJson(asked === 1 ? "Old revenue" : "Revenue"),
      });
    },
    DeleteArtifact: {},
    ...table,
  });
  const view = renderApp(
    <>
      <Routes>
        <Route path="/views" element={<ArtifactsPage />} />
        <Route path="/views/:id" element={<ArtifactDetailPage />} />
        <Route path="*" element={<span>elsewhere</span>} />
      </Routes>
      <Where />
    </>,
    { daemon, route },
  );
  return { ...view, daemon };
}

afterEach(() => {
  phone.set(false);
  clearNotice();
});

describe("ArtifactsPage", () => {
  it("lists every view and opens one", async () => {
    const { daemon } = mount("/views");
    fireEvent.click(await screen.findByRole("button", { name: /Pipeline/ }));
    expect(screen.getByTestId("path").textContent).toBe("/views/viewbbbb");
    expect(daemon.calls.find((c) => c.method === "ListArtifacts")?.request).toEqual({
      sessionId: "",
      limit: 200,
    });
  });

  it("names a view that has no title", async () => {
    mount("/views");
    expect(await screen.findByRole("button", { name: /Untitled/ })).toBeTruthy();
  });

  it("shows nothing for no views, and the failure when the list cannot be read", async () => {
    const empty = mount("/views", { ListArtifacts: { artifacts: [] } });
    await waitFor(() =>
      expect(empty.daemon.calls.some((c) => c.method === "ListArtifacts")).toBe(true),
    );
    expect(screen.queryByRole("button", { name: /Untitled|Pipeline/ })).toBeNull();
    empty.unmount();

    mount("/views", { ListArtifacts: new BorgError(GrpcStatus.Internal, "boom") });
    expect(await screen.findByText("Could not load your views.")).toBeTruthy();
  });

  it("says when a view last changed, and how often once it has", () => {
    const day = new Date(1_790_000_000 * 1000).toLocaleDateString(undefined, {
      day: "numeric",
      month: "short",
      year: "numeric",
    });
    expect(rowSubtitle(summary({ updatedAt: 1_790_000_000 }))).toBe(day);
    expect(rowSubtitle(summary({ updatedAt: 1_790_000_000, version: 3 }))).toBe(
      `${day} · 3 versions`,
    );
  });
});

describe("ArtifactDetailPage", () => {
  it("shows the newest version, named in the header", async () => {
    const { daemon } = mount("/views/viewaaaa");
    expect(await screen.findByRole("heading", { name: "Revenue" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 1, name: "Q1 sales" })).toBeTruthy();
    // One read, of the version it shows: no first draw of another version.
    expect(
      daemon.calls.filter((c) => c.method === "GetArtifactContent").map((c) => c.request),
    ).toEqual([{ id: "viewaaaa", version: 2 }]);
  });

  it("shows the version the link names, and the newest for one that is gone", async () => {
    const old = mount("/views/viewaaaa?v=1");
    expect(await screen.findByRole("heading", { name: "Old revenue" })).toBeTruthy();
    expect(screen.getByRole("heading", { level: 1, name: "Draft" })).toBeTruthy();
    // The newest version is never read on the way to the one that was asked for.
    expect(
      old.daemon.calls.filter((c) => c.method === "GetArtifactContent").map((c) => c.request),
    ).toEqual([{ id: "viewaaaa", version: 1 }]);
    old.unmount();

    mount("/views/viewaaaa?v=9");
    expect(await screen.findByRole("heading", { name: "Revenue" })).toBeTruthy();
  });

  it("puts the picked version in the address, so a reload keeps it", async () => {
    mount("/views/viewaaaa");
    fireEvent.change(await screen.findByLabelText("Version"), { target: { value: "1" } });
    expect(screen.getByTestId("path").textContent).toBe("/views/viewaaaa?v=1");
    expect(await screen.findByRole("heading", { name: "Old revenue" })).toBeTruthy();
  });

  it("shows a form that cannot be sent: there is no conversation here", async () => {
    mount("/views/viewaaaa");
    expect(((await screen.findByLabelText(/Target/)) as HTMLInputElement).disabled).toBe(true);
    // A grey form with no reason looks broken; the page says where it works.
    expect(screen.getByText("To fill this in, open it from the conversation.")).toBeTruthy();
  });

  it("goes back to the list, and to the conversation the view came from", async () => {
    mount("/views/viewaaaa");
    fireEvent.click(await screen.findByText("Conversation"));
    expect(screen.getByTestId("path").textContent).toBe("/c/agent-1");
  });

  it("shares the version the address names", async () => {
    const { daemon } = mount("/views/viewaaaa?v=1", {
      GetShareReach: { enabled: true, public: true, canExport: false, defaultExpiryDays: 7 },
      CheckShare: { findings: [] },
      ListShares: { shares: [] },
    });
    fireEvent.click(await screen.findByRole("button", { name: "View actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Share" }));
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

  it("deletes the view and returns to the list", async () => {
    const { daemon } = mount("/views/viewaaaa");
    fireEvent.click(await screen.findByRole("button", { name: "View actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    await waitFor(() => expect(screen.getByTestId("path").textContent).toBe("/views"));
    expect(daemon.calls.find((c) => c.method === "DeleteArtifact")?.request).toEqual({
      id: "viewaaaa",
    });
    expect(pendingNotice()?.message).toBe("Deleted the view");
  });

  it("stays on the view and says why when the delete fails", async () => {
    mount("/views/viewaaaa", {
      DeleteArtifact: new BorgError(GrpcStatus.Internal, "disk is read-only"),
    });
    fireEvent.click(await screen.findByRole("button", { name: "View actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    expect((await screen.findByRole("alert")).textContent).toBe("disk is read-only");
    expect(screen.getByTestId("path").textContent).toBe("/views/viewaaaa");
  });

  it("keeps the version picker and the menu on a phone, which has no header", async () => {
    phone.set(true);
    mount("/views/viewaaaa");
    expect(await screen.findByLabelText("Version")).toBeTruthy();
    expect(screen.getByRole("button", { name: "View actions" })).toBeTruthy();
  });

  it("reports a view that is gone", async () => {
    mount("/views/viewaaaa", {
      GetArtifact: new BorgError(GrpcStatus.NotFound, "no such artifact"),
      GetArtifactContent: new BorgError(GrpcStatus.NotFound, "no such artifact"),
    });
    expect(await screen.findByText("Could not load this view.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "View actions" })).toBeNull();
  });
});
