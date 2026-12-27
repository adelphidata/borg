import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { BorgError, GrpcStatus, type artifacts } from "@borg/client";
import { clearNotice, pendingNotice } from "../../lib/notice";
import { fakeDaemon, renderApp, type UnaryTable } from "../../test/harness";
import { ShareDialog, shareLine } from "./ShareDialog";

function reach(over: Partial<artifacts.ShareReach> = {}): artifacts.ShareReach {
  return {
    linksOffered: true,
    enabled: true,
    public: true,
    baseUrl: "https://borg.example",
    defaultExpiryDays: 7,
    canExport: true,
    maxExpiryDays: 365,
    ...over,
  };
}

function share(over: Partial<artifacts.Share> = {}): artifacts.Share {
  return {
    id: "shareaaaa",
    artifactId: "viewaaaa",
    version: 2,
    createdAt: 1_780_000_000,
    expiresAt: 0,
    revokedAt: 0,
    lastOpenedAt: 0,
    openCount: 0,
    live: true,
    ...over,
  };
}

const URL_MADE = "https://borg.example/a/abcdefgh";

function mount(table: UnaryTable = {}) {
  const daemon = fakeDaemon({
    GetShareReach: reach(),
    CheckShare: { findings: [] },
    ListShares: { shares: [] },
    CreateShare: { share: share(), url: URL_MADE },
    RevokeShare: {},
    ...table,
  });
  const onClose = vi.fn();
  const view = renderApp(
    <ShareDialog id="viewaaaa" title="Q1 sales" version={2} onClose={onClose} />,
    { daemon },
  );
  return { ...view, daemon, onClose };
}

const asked = (daemon: ReturnType<typeof fakeDaemon>, method: string) =>
  daemon.calls.filter((c) => c.method === method).map((c) => c.request);

afterEach(() => {
  clearNotice();
  vi.restoreAllMocks();
});

describe("shareLine", () => {
  it.each([
    [share(), "Version 2 · no end · not opened yet"],
    [share({ version: 0, openCount: 1 }), "Newest version · no end · opened 1 time"],
    [share({ openCount: 4 }), "Version 2 · no end · opened 4 times"],
  ])("says what a link shows and how often it was opened", (row, line) => {
    expect(shareLine(row)).toBe(line);
  });

  it("names the day a link ends", () => {
    const ends = new Date(2027, 2, 9, 12).getTime() / 1000;
    const day = new Date(ends * 1000).toLocaleDateString(undefined, {
      month: "short",
      day: "numeric",
    });
    expect(shareLine(share({ expiresAt: ends }))).toBe(`Version 2 · until ${day} · not opened yet`);
  });
});

describe("ShareDialog", () => {
  it("makes a link to the version on screen that lasts as long as the setting says", async () => {
    const { daemon } = mount();
    const lasts = (await screen.findByLabelText("Link lasts")) as HTMLSelectElement;
    expect(lasts.value).toBe("7");
    fireEvent.click(screen.getByRole("button", { name: "Create link" }));
    const link = (await screen.findByLabelText("Link")) as HTMLInputElement;
    expect(link.value).toBe(URL_MADE);
    expect(asked(daemon, "CreateShare")).toEqual([
      { artifactId: "viewaaaa", version: 2, expiresInDays: 7 },
    ]);
    // The address is given once: the form that made it is gone.
    expect(screen.queryByRole("button", { name: "Create link" })).toBeNull();
  });

  it("makes a link that follows the newest version and has no end when asked", async () => {
    const { daemon } = mount();
    fireEvent.change(await screen.findByLabelText("Link lasts"), { target: { value: "0" } });
    fireEvent.click(screen.getByLabelText("Show later versions too"));
    fireEvent.click(screen.getByRole("button", { name: "Create link" }));
    await screen.findByLabelText("Link");
    expect(asked(daemon, "CreateShare")).toEqual([
      { artifactId: "viewaaaa", version: 0, expiresInDays: 0 },
    ]);
  });

  it("offers a default the owner set that is not one of the usual spans", async () => {
    mount({ GetShareReach: reach({ defaultExpiryDays: 14 }) });
    const lasts = (await screen.findByLabelText("Link lasts")) as HTMLSelectElement;
    expect(lasts.value).toBe("14");
    expect([...lasts.options].map((o) => o.textContent)).toEqual([
      "No end",
      "1 day",
      "7 days",
      "14 days",
      "30 days",
    ]);
  });

  it("shows what to look at before the view leaves, for the version on screen", async () => {
    const { daemon } = mount({
      CheckShare: {
        findings: [
          { kind: "secret", text: "This looks like it holds a key or a password." },
          { kind: "loads", text: "This page loads from cdn.example.com." },
        ],
      },
    });
    const warning = await screen.findByRole("alert");
    expect(within(warning).getByText("Look at this before you share")).toBeTruthy();
    expect(
      within(warning)
        .getAllByRole("listitem")
        .map((li) => li.textContent),
    ).toEqual([
      "This looks like it holds a key or a password.",
      "This page loads from cdn.example.com.",
    ]);
    expect(asked(daemon, "CheckShare")).toEqual([{ id: "viewaaaa", version: 2 }]);
  });

  it("shows no warning when the checks find nothing", async () => {
    mount();
    const make = await screen.findByRole("button", { name: "Create link" });
    await waitFor(() => expect((make as HTMLButtonElement).disabled).toBe(false));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("says so when the checks could not run, and still lets the owner share", async () => {
    mount({ CheckShare: new BorgError(GrpcStatus.Unavailable, "daemon down") });
    expect((await screen.findByRole("alert")).textContent).toContain(
      "Borg could not check this for passwords or private data.",
    );
    expect(
      (screen.getByRole("button", { name: "Create link" }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it("lets nothing leave while the checks still run", async () => {
    let answer: (value: unknown) => void = () => {};
    const { daemon } = mount({
      CheckShare: new Promise((resolve) => {
        answer = resolve;
      }),
    });
    const make = (await screen.findByRole("button", { name: "Create link" })) as HTMLButtonElement;
    const file = screen.getByRole("button", { name: "Save as a file" }) as HTMLButtonElement;
    expect(make.disabled).toBe(true);
    expect(file.disabled).toBe(true);
    fireEvent.click(make);
    fireEvent.click(file);
    expect(asked(daemon, "CreateShare")).toEqual([]);
    expect(asked(daemon, "ExportArtifact")).toEqual([]);

    answer({ findings: [{ kind: "secret", text: "This may hold a password or a key." }] });
    expect((await screen.findByRole("alert")).textContent).toContain("password or a key");
    expect(make.disabled).toBe(false);
    expect(file.disabled).toBe(false);
  });

  it("offers a file and no link on a hosted Borg, with no word about a setting", async () => {
    mount({ GetShareReach: reach({ linksOffered: false, enabled: false }) });
    expect(await screen.findByRole("button", { name: "Save as a file" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Create link" })).toBeNull();
    expect(screen.queryByText(/Turn it on in Settings/)).toBeNull();
  });

  it("offers no link while sharing is off, and says where to turn it on", async () => {
    mount({ GetShareReach: reach({ enabled: false }) });
    expect(
      await screen.findByText("Sharing by link is off. Turn it on in Settings, under Views."),
    ).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Create link" })).toBeNull();
    // A file needs no link.
    expect(screen.getByRole("button", { name: "Save as a file" })).toBeTruthy();
  });

  it("says a link reaches this computer only when nothing else can open it", async () => {
    mount({ GetShareReach: reach({ public: false, baseUrl: "http://127.0.0.1:7990" }) });
    expect(await screen.findByText(/opens on this computer only/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Create link" })).toBeTruthy();
  });

  it("says nothing about reach for a Borg that others can open", async () => {
    mount();
    await screen.findByRole("button", { name: "Create link" });
    expect(screen.queryByText(/opens on this computer only/)).toBeNull();
  });

  it("lists the links that still open, and takes one back", async () => {
    const standing = [share(), share({ id: "sharebbbb", version: 0, openCount: 3 })];
    const { daemon } = mount({
      ListShares: { shares: [...standing, share({ id: "sharecccc", live: false })] },
    });
    const list = await screen.findByRole("list", { name: "Links" });
    // A link that was taken back or ran out is not a link any more.
    expect(within(list).getAllByRole("listitem")).toHaveLength(2);
    daemon.answer("ListShares", { shares: [standing[1]] });
    fireEvent.click(within(list).getAllByRole("button", { name: "Take back" })[0]!);
    await waitFor(() =>
      expect(
        within(screen.getByRole("list", { name: "Links" })).getAllByRole("listitem"),
      ).toHaveLength(1),
    );
    expect(asked(daemon, "RevokeShare")).toEqual([{ id: "shareaaaa" }]);
    expect(screen.getByText("Newest version · no end · opened 3 times")).toBeTruthy();
  });

  it("stops offering the address of a new link that is taken back", async () => {
    const { daemon } = mount();
    await screen.findByRole("button", { name: "Create link" });
    daemon.answer("ListShares", { shares: [share(), share({ id: "sharebbbb", version: 0 })] });
    fireEvent.click(screen.getByRole("button", { name: "Create link" }));
    await screen.findByLabelText("Link");
    const rows = await screen.findAllByRole("button", { name: "Take back" });

    // Another link goes: the new one still opens, and its address stays.
    daemon.answer("ListShares", { shares: [share()] });
    fireEvent.click(rows[1]!);
    await waitFor(() =>
      expect(screen.getAllByRole("button", { name: "Take back" })).toHaveLength(1),
    );
    expect(screen.getByLabelText("Link")).toBeTruthy();

    // The new link itself goes: its address opens nothing now.
    daemon.answer("ListShares", { shares: [] });
    fireEvent.click(screen.getByRole("button", { name: "Take back" }));
    expect(await screen.findByRole("button", { name: "Create link" })).toBeTruthy();
    expect(screen.queryByLabelText("Link")).toBeNull();
  });

  it("lists a new link at once", async () => {
    const { daemon } = mount();
    await screen.findByRole("button", { name: "Create link" });
    expect(screen.queryByRole("list", { name: "Links" })).toBeNull();
    daemon.answer("ListShares", { shares: [share()] });
    fireEvent.click(screen.getByRole("button", { name: "Create link" }));
    expect(await screen.findByRole("list", { name: "Links" })).toBeTruthy();
  });

  it("says why in the daemon's words when a link cannot be made", async () => {
    mount({
      // "Resource exhausted" (8), which the client's table does not name.
      CreateShare: new BorgError(8, "This view has 20 links. Take one back first."),
    });
    fireEvent.click(await screen.findByRole("button", { name: "Create link" }));
    expect((await screen.findByRole("alert")).textContent).toBe(
      "This view has 20 links. Take one back first.",
    );
    expect(screen.queryByLabelText("Link")).toBeNull();
  });

  it("saves the version on screen as a file under the name the daemon gives", async () => {
    const made: Blob[] = [];
    URL.createObjectURL = vi.fn((blob: Blob) => {
      made.push(blob);
      return "blob:made";
    });
    URL.revokeObjectURL = vi.fn();
    const clicked: HTMLAnchorElement[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (
      this: HTMLAnchorElement,
    ) {
      clicked.push(this);
    });
    const { daemon } = mount({
      ExportArtifact: { fileName: "q1-sales.html", html: "<!doctype html><title>Q1 sales</title>" },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Save as a file" }));
    await waitFor(() => expect(pendingNotice()?.message).toBe("Saved q1-sales.html"));
    expect(asked(daemon, "ExportArtifact")).toEqual([{ id: "viewaaaa", version: 2 }]);
    expect(clicked).toHaveLength(1);
    expect(clicked[0]!.download).toBe("q1-sales.html");
    expect(clicked[0]!.getAttribute("href")).toBe("blob:made");
    expect(made[0]!.type).toBe("text/html");
    expect(await made[0]!.text()).toBe("<!doctype html><title>Q1 sales</title>");
  });

  it("offers no file where the daemon cannot make one", async () => {
    mount({ GetShareReach: reach({ canExport: false }) });
    await screen.findByRole("button", { name: "Create link" });
    expect(screen.queryByRole("button", { name: "Save as a file" })).toBeNull();
  });

  it("takes the keyboard while it is open and gives it back when it closes", async () => {
    const opener = document.createElement("button");
    document.body.append(opener);
    opener.focus();
    const { unmount } = mount();
    const dialog = await screen.findByRole("dialog", { name: "Share Q1 sales" });
    expect(document.activeElement).toBe(dialog);

    // Tab goes round the dialog, both ways, and never to the page under it.
    await waitFor(() =>
      expect(
        (screen.getByRole("button", { name: "Create link" }) as HTMLButtonElement).disabled,
      ).toBe(false),
    );
    const close = screen.getByRole("button", { name: "Close" });
    const last = screen.getByRole("button", { name: "Save as a file" });
    fireEvent.keyDown(dialog, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(close);
    fireEvent.keyDown(close, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
    // In the middle Tab is the browser's own.
    close.focus();
    expect(fireEvent.keyDown(close, { key: "Tab" })).toBe(true);
    expect(fireEvent.keyDown(close, { key: "a" })).toBe(true);

    unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });

  it("closes on Escape, on the backdrop and on its button, and not on a click inside", async () => {
    const { onClose } = mount();
    const dialog = await screen.findByRole("dialog", { name: "Share Q1 sales" });
    fireEvent.click(dialog);
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Enter" });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.click(dialog.parentElement!);
    expect(onClose).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledTimes(3);
  });
});
