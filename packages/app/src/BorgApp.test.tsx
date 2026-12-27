import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { installMatchMedia } from "@borg/ui/test/matchMedia";
import { BorgError, GrpcStatus } from "@borg/client";
import { BorgApp } from "./BorgApp";
import { MEETING_DETECTED_HASH, MEETING_PANEL_HASH, QUICK_ENTRY_HASH } from "./lib/chords";
import { dispatchKeybind } from "./lib/keybinds";
import { clearNotice } from "./lib/notice";
import { sessionsChanged } from "./features/sessions/sessionsVersion";
import { STORAGE_KEYS } from "@borg/ui";
import { fakeDaemon, fakeNative } from "./test/harness";
import { setupStatus } from "./test/setupStatus";
import { subscription } from "./test/subscriptions";
import { entry, fullMeeting, status as meetingsStatus } from "./test/meetings";
import { content, summary, version } from "./test/artifacts";
import { setHasViews } from "./features/artifacts/viewsStore";
import type { Platform } from "./lib/platform";

const media = installMatchMedia(() => false);
const mobile = media.controller("(max-width: 700px)");

const session = (over: Record<string, unknown> = {}) => ({
  id: "s1",
  title: "Ship the daemon",
  messageCount: 4,
  updatedUnixTs: Math.floor(Date.now() / 1000),
  archived: false,
  lastMessagePreview: "",
  lastMessageRole: "",
  ...over,
});

const BASE = {
  GetOnboardingState: { onboarded: true },
  GetSetupStatus: setupStatus(),
  ListSessions: { sessions: [session()] },
  GetPersistentWarnings: { warnings: [] },
  ListPairingRequests: { requests: [] },
  ListSubscriptions: { subscriptions: [] },
  GetSettings: { entries: [] },
  ListSkills: { skills: [] },
  // The conversation page opens as soon as the shell routes to "/".
  Open: { sessionId: "live-1", lastEventSeq: 0 },
  GetState: { title: "Ship it", llmModel: "opus", agentSessionId: "s1", turnInFlight: false },
  GetSession: { messages: [] },
  GetContextBreakdown: { components: [], contextWindow: 200_000 },
  ListAgents: { agents: [] },
  GetGoal: { present: false },
};

function mount(daemon = fakeDaemon(BASE), over: Partial<Platform> = {}) {
  const native = fakeNative();
  const platform: Platform = {
    kind: "desktop",
    transport: daemon.transport,
    titleBarDrag: false,
    native,
    ...over,
  };
  const view = render(<BorgApp platform={platform} />);
  return { ...view, daemon, native };
}

beforeEach(() => {
  localStorage.clear();
  window.location.hash = "";
  // The undo slot is module state shared by the whole shell; a leftover offer
  // from the previous test would put an Undo button on a fresh mount.
  clearNotice();
  // Whether a view exists is module state too.
  setHasViews(false);
});

afterEach(() => {
  mobile.set(false);
  window.location.hash = "";
});

/** The toast: the one status region without a name (the conversation page names its own). */
const toast = () => screen.getAllByRole("status").find((el) => !el.getAttribute("aria-label"))!;

describe("BorgApp shell", () => {
  it("opens on the conversation with the navigation around it", async () => {
    mount();
    await waitFor(() => expect(screen.getByRole("link", { name: "Chats" })).toBeTruthy());
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
  });

  it("keeps sessions that hold nothing out of the sidebar", async () => {
    mount(
      fakeDaemon({
        ...BASE,
        ListSessions: {
          sessions: [session({ id: "blank", title: "", messageCount: 0 }), session()],
        },
      }),
    );
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(screen.queryByText("Untitled")).toBeNull();
  });

  it("renames a sidebar row as soon as its first turn settles", async () => {
    // The daemon titles a session when a turn finishes; the sidebar used to
    // keep saying "Untitled" until the next navigation.
    let title = "";
    const { daemon } = mount(
      fakeDaemon({
        ...BASE,
        ListSessions: () => ({ sessions: [session({ title })] }),
      }),
    );
    await waitFor(() => expect(screen.getByText("Untitled")).toBeTruthy());

    title = "Plan the offsite";
    const feed = daemon.streams.find((s) => s.method === "SubscribeSessionActivity")!;
    act(() => feed.handlers.onMessage({ sessionId: "s1", turnActive: false } as never));
    await waitFor(() => expect(screen.getByText("Plan the offsite")).toBeTruthy());
  });

  it("lists recent conversations in the sidebar and opens one", async () => {
    mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    act(() => screen.getByText("Ship the daemon").click());
    await waitFor(() => expect(screen.getByText("Ship it")).toBeTruthy());
  });

  it("starts another new conversation from one that already began at new", async () => {
    const { daemon } = mount();
    await waitFor(() => expect(screen.getByText("Ship it")).toBeTruthy());
    const opens = () => daemon.calls.filter((c) => c.method === "Open").length;
    act(() => screen.getByRole("button", { name: "New conversation" }).click());
    await waitFor(() => expect(opens()).toBe(2));
    // The route is the same as the one on screen; it must still open afresh.
    act(() => screen.getByRole("button", { name: "New conversation" }).click());
    await waitFor(() => expect(opens()).toBe(3));
  });

  it("archives a conversation from the sidebar", async () => {
    const daemon = fakeDaemon({ ...BASE, SetSessionArchived: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    await waitFor(() =>
      expect(daemon.calls.find((c) => c.method === "SetSessionArchived")?.request).toEqual({
        id: "s1",
        archived: true,
      }),
    );
  });

  it("pins a conversation from the sidebar and lists it first", async () => {
    let pinned = false;
    const daemon = fakeDaemon({
      ...BASE,
      ListSessions: () => ({
        sessions: [
          session({ id: "s2", title: "Newer chat" }),
          session({ updatedUnixTs: 1, pinned }),
        ],
      }),
      SetSessionPinned: (req: { pinned: boolean }) => {
        pinned = req.pinned;
        return {};
      },
    });
    mount(daemon);
    const rows = () =>
      screen
        .getAllByRole("button", { name: /^(Newer chat|Ship the daemon)/ })
        .map((b) => b.textContent);
    await waitFor(() => expect(rows()).toEqual(["Newer chat", "Ship the daemon"]));

    await act(async () => screen.getByRole("button", { name: "Pin Ship the daemon" }).click());
    await waitFor(() =>
      expect(daemon.calls.find((c) => c.method === "SetSessionPinned")?.request).toEqual({
        id: "s1",
        pinned: true,
      }),
    );
    // The refetch carries the flag back, and the pinned row moves to the top.
    await waitFor(() => expect(rows()).toEqual(["Ship the daemon", "Newer chat"]));
    expect(screen.getByRole("button", { name: "Unpin Ship the daemon" })).toBeTruthy();
  });

  it("offers pinning from a right-click on a sidebar row", async () => {
    const daemon = fakeDaemon({ ...BASE, SetSessionPinned: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    fireEvent.contextMenu(screen.getByText("Ship the daemon"), { clientX: 20, clientY: 30 });
    await act(async () => screen.getByRole("menuitem", { name: /^Pin/ }).click());
    await waitFor(() =>
      expect(daemon.calls.find((c) => c.method === "SetSessionPinned")?.request).toEqual({
        id: "s1",
        pinned: true,
      }),
    );
  });

  it("offers archiving from a right-click on a sidebar row", async () => {
    const daemon = fakeDaemon({ ...BASE, SetSessionArchived: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    fireEvent.contextMenu(screen.getByText("Ship the daemon"), { clientX: 20, clientY: 30 });
    const menu = screen.getByRole("menu", { name: "Conversation actions" });
    await act(async () => screen.getByRole("menuitem", { name: /Archive/ }).click());
    expect(menu).toBeTruthy();
    await waitFor(() =>
      expect(daemon.calls.some((c) => c.method === "SetSessionArchived")).toBe(true),
    );
  });

  it("renames a sidebar row by right-click and typing", async () => {
    const daemon = fakeDaemon({ ...BASE, SetSessionTitle: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    fireEvent.contextMenu(screen.getByText("Ship the daemon"), { clientX: 20, clientY: 30 });
    await act(async () => screen.getByRole("menuitem", { name: /Rename/ }).click());
    const box = screen.getByRole("textbox", { name: "Rename Ship the daemon" });
    fireEvent.change(box, { target: { value: "  Ship borgd  " } });
    fireEvent.keyDown(box, { key: "Enter" });

    await waitFor(() =>
      expect(daemon.calls.find((c) => c.method === "SetSessionTitle")?.request).toEqual({
        id: "s1",
        title: "Ship borgd",
      }),
    );
    await waitFor(() => expect(toast().textContent).toContain("Renamed to “Ship borgd”"));
    expect(screen.queryByRole("textbox", { name: "Rename Ship the daemon" })).toBeNull();
  });

  it("leaves the title alone when a sidebar rename is abandoned", async () => {
    const daemon = fakeDaemon({ ...BASE, SetSessionTitle: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    fireEvent.contextMenu(screen.getByText("Ship the daemon"), { clientX: 20, clientY: 30 });
    await act(async () => screen.getByRole("menuitem", { name: /Rename/ }).click());
    const box = screen.getByRole("textbox", { name: "Rename Ship the daemon" });
    fireEvent.change(box, { target: { value: "never mind" } });
    fireEvent.keyDown(box, { key: "Escape" });

    expect(screen.getByText("Ship the daemon")).toBeTruthy();
    expect(daemon.calls.some((c) => c.method === "SetSessionTitle")).toBe(false);
  });

  it("hands an archived conversation back without a confirmation dialog", async () => {
    // The archive goes through immediately — Borg does not put a dialog in
    // front of a reversible act — so the way back has to be on screen after it.
    const daemon = fakeDaemon({ ...BASE, SetSessionArchived: {} });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    // Named, so two archives in a row are told apart.
    await waitFor(() => expect(toast().textContent).toContain("Ship the daemon"));

    await act(async () => screen.getByRole("button", { name: "Undo" }).click());
    await waitFor(() =>
      expect(
        daemon.calls.filter((c) => c.method === "SetSessionArchived").map((c) => c.request),
      ).toEqual([
        { id: "s1", archived: true },
        { id: "s1", archived: false },
      ]),
    );
    // The offer is spent; leaving it up would invite a second restore.
    expect(screen.queryByRole("button", { name: "Undo" })).toBeNull();
  });

  it("puts the row back on the conversations page, not just in the daemon", async () => {
    // The shell owns the toast, so the shell performs the restore — but the
    // page runs its own listing query. Without a shared invalidation the RPC
    // lands and the user, standing on /sessions, sees nothing change at all.
    // On a phone there is no sidebar, so that would be the whole outcome.
    const archived = new Set<string>();
    const daemon = fakeDaemon({
      ...BASE,
      ListSessions: (request: unknown) => ({
        sessions: [session()].filter(
          (s) =>
            !archived.has(s.id) ||
            (request as { includeArchived?: boolean }).includeArchived === true,
        ),
      }),
      SetSessionArchived: (request: unknown) => {
        const { id, archived: want } = request as { id: string; archived: boolean };
        if (want) archived.add(id);
        else archived.delete(id);
        return {};
      },
    });
    window.location.hash = "#/sessions";
    mount(daemon);

    // One row in the sidebar, one on the page. Counting both is what makes the
    // assertions discriminating: a count of 1 after archiving means exactly one
    // surface refreshed, which is the bug.
    const shown = () => screen.queryAllByText("Ship the daemon").length;
    await waitFor(() => expect(shown()).toBe(2));

    // Archived from the sidebar, so both directions of the cross-surface
    // refresh are under test: the page must drop the row, then take it back.
    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    await waitFor(() => expect(shown()).toBe(0));

    await act(async () => screen.getByRole("button", { name: "Undo" }).click());
    await waitFor(() => expect(shown()).toBe(2));
  });

  it("says so when the way back fails instead of letting it pass for success", async () => {
    // The row is already gone from the list. A silent failure here leaves the
    // user believing the conversation came back when it did not.
    const daemon = fakeDaemon({
      ...BASE,
      // The archive lands; only the restore behind Undo fails.
      SetSessionArchived: (request: unknown) =>
        (request as { archived: boolean }).archived
          ? {}
          : new BorgError(GrpcStatus.Internal, "database is locked"),
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    await waitFor(() => expect(screen.getByRole("button", { name: "Undo" })).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Undo" }).click());
    await waitFor(() => expect(toast().textContent).toContain("database is locked"));
    // Nothing left to press — the offer was spent and the restore failed.
    expect(screen.queryByRole("button", { name: "Undo" })).toBeNull();
  });

  it("offers no way back when the archive never happened", async () => {
    const daemon = fakeDaemon({
      ...BASE,
      SetSessionArchived: new BorgError(GrpcStatus.Internal, "database is locked"),
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    expect(screen.queryByRole("button", { name: "Undo" })).toBeNull();
  });

  it("says why an archive failed rather than leaving a dead control", async () => {
    const daemon = fakeDaemon({
      ...BASE,
      SetSessionArchived: new BorgError(GrpcStatus.Internal, "database is locked"),
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    await act(async () => screen.getByRole("button", { name: "Archive Ship the daemon" }).click());
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain("database is locked"),
    );
  });

  it("keeps the sidebar rows through a refresh that fails", async () => {
    // A daemon restart drops one listing. The rows it had are still the best
    // answer; emptying the sidebar and zeroing the unread badge over one
    // transient failure reads as every conversation having vanished.
    let down = false;
    let failed = 0;
    const daemon = fakeDaemon({
      ...BASE,
      ListSessions: () => {
        if (!down) return { sessions: [session()] };
        failed += 1;
        return new BorgError(GrpcStatus.Unavailable, "daemon restarting");
      },
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    down = true;
    act(() => sessionsChanged());
    await waitFor(() => expect(failed).toBeGreaterThan(0));
    // Let the rejection land before asserting the row is still there.
    await act(async () => {});
    expect(screen.getByText("Ship the daemon")).toBeTruthy();
  });

  it("drops the old daemon's rows when the client changes", async () => {
    // The kept rows are a fallback for one daemon's dropped call, not a
    // stand-in for a different daemon whose first listing failed.
    const { rerender } = mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    let failed = 0;
    const next = fakeDaemon({
      ...BASE,
      ListSessions: () => {
        failed += 1;
        return new BorgError(GrpcStatus.Unavailable, "not ready");
      },
    });
    rerender(
      <BorgApp
        platform={{
          kind: "desktop",
          transport: next.transport,
          titleBarDrag: false,
          native: fakeNative(),
        }}
      />,
    );
    await waitFor(() => expect(failed).toBeGreaterThan(0));
    await act(async () => {});
    expect(screen.queryByText("Ship the daemon")).toBeNull();
  });

  it("renews the sidebar on its own when a turn ends elsewhere", async () => {
    // The listing is what carries the figures the unread dot reads from.
    let title = "Ship the daemon";
    const daemon = fakeDaemon({
      ...BASE,
      ListSessions: () => ({ sessions: [session({ title })] }),
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    title = "Ship the daemon (done)";

    const feed = daemon.streams.find((s) => s.method === "SubscribeSessionActivity");
    act(() => {
      feed?.handlers.onMessage({ sessionId: "s1", turnActive: false, emittedAtUnix: 0 } as never);
    });
    await waitFor(() => expect(screen.getByText("Ship the daemon (done)")).toBeTruthy());
  });

  it("names the user in the sidebar from their setting, and opens it from there", async () => {
    mount(
      fakeDaemon({
        ...BASE,
        GetSettings: {
          entries: [
            {
              key: "user.agent_name",
              value: "",
              category: "default",
              label: "",
              kind: "",
              group: "",
            },
            {
              key: "user.name",
              value: "Ada Lovelace",
              category: "db",
              label: "",
              kind: "",
              group: "",
            },
          ],
        },
      }),
    );
    const footer = await screen.findByRole("button", { name: "Ada Lovelace" });
    expect(footer.textContent).toContain("AL");
    act(() => footer.click());
    await waitFor(() => expect(screen.getByLabelText("Your name")).toBeTruthy());
  });

  it("offers to add a name it does not know yet", async () => {
    mount();
    await waitFor(() => expect(screen.getByRole("button", { name: "Add your name" })).toBeTruthy());
  });

  it("lights the nav for a health warning and a waiting pairing", async () => {
    const daemon = fakeDaemon({
      ...BASE,
      GetPersistentWarnings: { warnings: ["Sandbox: profile missing"] },
      ListPairingRequests: {
        requests: [
          { id: "p1", channelName: "telegram", senderId: "1", status: "pending", code: "" },
        ],
      },
    });
    mount(daemon);
    // The dots ride the nav rows, so their presence is what the shell renders.
    await waitFor(() => expect(screen.getByText("Health")).toBeTruthy());
    expect(screen.getByText("Connections")).toBeTruthy();
  });

  it("lights Connections for a subscription that paused itself, and not for a quiet one", async () => {
    const connectionsDot = () =>
      screen.getByRole("link", { name: /Connections/ }).querySelector(".bg-alert");

    const quiet = mount(
      fakeDaemon({ ...BASE, ListSubscriptions: { subscriptions: [subscription()] } }),
    );
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(connectionsDot()).toBeNull();
    quiet.unmount();

    mount(
      fakeDaemon({
        ...BASE,
        ListSubscriptions: { subscriptions: [subscription({ status: "storm" })] },
      }),
    );
    await waitFor(() => expect(connectionsDot()).not.toBeNull());
  });

  it("routes a subscription link to its own page, not the channel page", async () => {
    window.location.hash = "#/connections/subscriptions/sub_1";
    mount(
      fakeDaemon({
        ...BASE,
        GetSubscription: {
          subscription: subscription(),
          events: [],
          senderSteps: [],
          runsToday: 0,
        },
        ListSubscriptionPresets: { presets: [] },
      }),
    );
    await waitFor(() => expect(screen.getByText("Recent events")).toBeTruthy());
  });

  it("keeps the other dots when the daemon has no subscriptions call", async () => {
    const { ListSubscriptions: _gone, ...older } = BASE;
    mount(fakeDaemon({ ...older, GetPersistentWarnings: { warnings: ["Sandbox: missing"] } }));
    await waitFor(() =>
      expect(
        screen.getByRole("link", { name: /Health/ }).querySelector(".bg-alert"),
      ).not.toBeNull(),
    );
  });

  it("remembers a collapsed sidebar across a restart", async () => {
    const { unmount } = mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    act(() => screen.getByLabelText("Collapse sidebar").click());
    expect(screen.queryByText("Ship the daemon")).toBeNull();
    unmount();

    mount();
    await waitFor(() => expect(screen.getByLabelText("Expand sidebar")).toBeTruthy());
    expect(localStorage.getItem(STORAGE_KEYS.sidebarCollapsed)).toBe("true");
  });

  it("collapses the sidebar from the keyboard too", async () => {
    mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    act(() => void dispatchKeybind("toggle-sidebar"));
    await waitFor(() => expect(screen.getByLabelText("Expand sidebar")).toBeTruthy());
  });

  it("swaps the sidebar for tabs at phone width", async () => {
    mobile.set(true);
    mount();
    await waitFor(() => expect(screen.getByText("Chat")).toBeTruthy());
    expect(screen.queryByLabelText("Collapse sidebar")).toBeNull();
  });

  it("navigates from the keyboard layer", async () => {
    mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    act(() => void dispatchKeybind("open-settings"));
    await waitFor(() => expect(screen.getByText("Advanced")).toBeTruthy());

    act(() => void dispatchKeybind("search-sessions"));
    await waitFor(() => expect(screen.getByPlaceholderText("Search conversations")).toBeTruthy());
  });

  it("lets the native shell drive the same keyboard layer", async () => {
    // ⌘N from the File menu and ⌘N from the keyboard are one implementation.
    const { native } = mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    act(() => native.emitMenuCommand("open-settings"));
    await waitFor(() => expect(screen.getByText("Advanced")).toBeTruthy());
  });

  it("opens the conversation a clicked notification names", async () => {
    const { native } = mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());

    act(() => native.emitActivateSession("s1"));
    await waitFor(() => expect(screen.getByText("Ship it")).toBeTruthy());
  });

  it("sends an unknown route back to the conversation", async () => {
    window.location.hash = "#/nowhere";
    mount();
    await waitFor(() => expect(screen.getByRole("link", { name: "Chats" })).toBeTruthy());
  });

  it("reserves a drag strip only where the window has no title bar", async () => {
    const { container, unmount } = mount(fakeDaemon(BASE), { titleBarDrag: true });
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(container.querySelector("[class*='app-region:drag']")).not.toBeNull();
    unmount();

    const plain = mount(fakeDaemon(BASE), { titleBarDrag: false });
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(plain.container.querySelector("[class*='app-region:drag']")).toBeNull();
  });
});

describe("BorgApp gates", () => {
  it("shows onboarding when the daemon says it has not run", async () => {
    const daemon = fakeDaemon({ ...BASE, GetOnboardingState: { onboarded: false } });
    mount(daemon);
    await waitFor(() => expect(screen.queryByText("Ship the daemon")).toBeNull());
    // The wizard owns the screen; the shell is not mounted behind it.
    expect(screen.queryByText("Chats")).toBeNull();
  });

  it("renders the shell when the daemon cannot answer, so its pages explain", async () => {
    // Only a positive "not onboarded" shows the wizard.
    const daemon = fakeDaemon({
      ...BASE,
      GetOnboardingState: new BorgError(GrpcStatus.Unavailable, "daemon down"),
    });
    mount(daemon);
    await waitFor(() => expect(screen.getByRole("link", { name: "Chats" })).toBeTruthy());
  });

  it("is the quick-entry panel and nothing else at the quick-entry route", async () => {
    // No router, no onboarding gate, no settings fetch.
    window.location.hash = QUICK_ENTRY_HASH;
    const daemon = fakeDaemon(BASE);
    mount(daemon);
    expect(screen.getByPlaceholderText("Ask Borg anything")).toBeTruthy();
    expect(screen.queryByText("Chats")).toBeNull();
    expect(daemon.calls.some((c) => c.method === "GetOnboardingState")).toBe(false);
  });

  it("is the meeting pop-up and nothing else at the meeting-detected route", async () => {
    window.location.hash = MEETING_DETECTED_HASH;
    const daemon = fakeDaemon({ ...BASE, GetMeetingsStatus: meetingsStatus() });
    const { native } = mount(daemon);
    act(() => native.emitDetection({ sourceApp: "Zoom" }));
    expect(screen.getByText("Meeting detected")).toBeTruthy();
    expect(screen.queryByText("Chats")).toBeNull();
    expect(daemon.calls.some((c) => c.method === "GetOnboardingState")).toBe(false);
  });

  it("is a meeting's notes panel at the meeting-panel route", async () => {
    window.location.hash = `${MEETING_PANEL_HASH}m1`;
    const daemon = fakeDaemon({
      ...BASE,
      GetMeeting: fullMeeting({ id: "m1", title: "Board prep", state: "done" }),
    });
    mount(daemon);
    expect(await screen.findByText("Board prep")).toBeTruthy();
    expect(daemon.calls.find((c) => c.method === "GetMeeting")!.request).toEqual({ id: "m1" });
    expect(screen.queryByText("Chats")).toBeNull();
  });
});

describe("BorgApp meetings", () => {
  const MEETINGS_ON = {
    ...BASE,
    GetSettings: { entries: [entry("meetings.enabled", "true")] },
    GetMeetingsStatus: meetingsStatus(),
    ListMeetings: { meetings: [] },
  };
  const navLabels = () =>
    screen
      .getAllByRole("link")
      .map((l) => l.textContent)
      .filter((t) => ["Chats", "Meetings", "Connections", "Scheduled"].includes(t ?? ""));
  const meetingsLink = () => screen.getByRole("link", { name: /Meetings/ });

  it("keeps Meetings out of the sidebar while the feature is off", async () => {
    mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(screen.queryByRole("link", { name: /Meetings/ })).toBeNull();
  });

  it("lists Meetings directly under Chats when it is on", async () => {
    mount(fakeDaemon(MEETINGS_ON));
    await waitFor(() => expect(meetingsLink()).toBeTruthy());
    expect(navLabels()).toEqual(["Chats", "Meetings", "Connections", "Scheduled"]);
  });

  it("marks Meetings with a green dot while a finished summary is unread, and only then", async () => {
    const quiet = mount(fakeDaemon(MEETINGS_ON));
    await waitFor(() => expect(meetingsLink()).toBeTruthy());
    await waitFor(() =>
      expect(quiet.daemon.calls.some((c) => c.method === "GetMeetingsStatus")).toBe(true),
    );
    expect(meetingsLink().querySelector(".bg-neon")).toBeNull();
    quiet.unmount();

    mount(fakeDaemon({ ...MEETINGS_ON, GetMeetingsStatus: meetingsStatus({ unreadCount: 2 }) }));
    await waitFor(() => expect(meetingsLink().querySelector(".bg-neon")).not.toBeNull());
    expect(meetingsLink().querySelector(".bg-alert")).toBeNull();
  });

  it("subscribes to meeting events only while the feature is on", async () => {
    const off = mount();
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    expect(off.daemon.streams.some((s) => s.method === "SubscribeMeetingEvents")).toBe(false);
    off.unmount();

    const on = mount(fakeDaemon(MEETINGS_ON));
    await waitFor(() =>
      expect(on.daemon.streams.some((s) => s.method === "SubscribeMeetingEvents")).toBe(true),
    );
  });

  it("re-reads the unread count when a summary lands", async () => {
    const { daemon } = mount(fakeDaemon(MEETINGS_ON));
    await waitFor(() =>
      expect(daemon.streams.some((s) => s.method === "SubscribeMeetingEvents")).toBe(true),
    );
    daemon.answer("GetMeetingsStatus", meetingsStatus({ unreadCount: 1 }));
    act(() =>
      daemon.streams
        .find((s) => s.method === "SubscribeMeetingEvents")!
        .handlers.onMessage({ summaryReady: { id: "m1" } } as never),
    );
    await waitFor(() => expect(meetingsLink().querySelector(".bg-neon")).not.toBeNull());
  });

  it("keeps the other dots on a daemon that has no meetings service", async () => {
    const { GetMeetingsStatus: _gone, ...older } = MEETINGS_ON;
    mount(fakeDaemon({ ...older, GetPersistentWarnings: { warnings: ["Sandbox: missing"] } }));
    await waitFor(() =>
      expect(
        screen.getByRole("link", { name: /Health/ }).querySelector(".bg-alert"),
      ).not.toBeNull(),
    );
  });

  it("goes where a meeting panel asks the main window to go", async () => {
    const { native } = mount(
      fakeDaemon({
        ...MEETINGS_ON,
        GetMeeting: fullMeeting({
          id: "m1",
          title: "Quarterly planning",
          startedAt: 1_700_000_000,
        }),
        MarkMeetingRead: {},
      }),
    );
    await waitFor(() => expect(screen.getByText("Ship the daemon")).toBeTruthy());
    act(() => native.emitOpenPath("/meetings/m1"));
    expect(await screen.findByPlaceholderText("Add your thoughts…")).toBeTruthy();
    expect(screen.getAllByText("Quarterly planning").length).toBeGreaterThan(0);
  });
});

describe("BorgApp views", () => {
  const WITH_VIEW = {
    ...BASE,
    ListArtifacts: { artifacts: [summary()] },
    GetArtifact: { summary: summary(), versions: [version(1)] },
    GetArtifactContent: content(),
  };
  const viewsLink = () => screen.queryByRole("link", { name: "Views" });

  it("keeps Views out of the navigation until Borg has made one", async () => {
    const { daemon } = mount(fakeDaemon({ ...BASE, ListArtifacts: { artifacts: [] } }));
    await waitFor(() => expect(daemon.calls.some((c) => c.method === "ListArtifacts")).toBe(true));
    await act(async () => {});
    expect(viewsLink()).toBeNull();
  });

  it("lists Views once there is one, and asks for one row only to find out", async () => {
    const { daemon } = mount(fakeDaemon(WITH_VIEW));
    await waitFor(() => expect(viewsLink()).not.toBeNull());
    expect(daemon.calls.find((c) => c.method === "ListArtifacts")?.request).toEqual({
      sessionId: "",
      limit: 1,
    });

    fireEvent.click(viewsLink()!);
    expect(await screen.findByRole("button", { name: /Q1 sales/ })).toBeTruthy();
  });

  it("keeps the other dots on a daemon that has no views service", async () => {
    mount(fakeDaemon({ ...BASE, GetPersistentWarnings: { warnings: ["Sandbox: missing"] } }));
    await waitFor(() =>
      expect(
        screen.getByRole("link", { name: /Health/ }).querySelector(".bg-alert"),
      ).not.toBeNull(),
    );
    expect(viewsLink()).toBeNull();
  });

  it("has the switch for views on a settings page of its own", async () => {
    window.location.hash = "#/settings/views";
    mount(fakeDaemon({ ...BASE, ListArtifacts: { artifacts: [] } }));
    const toggle = await screen.findByRole("switch", { name: "Let Borg build views" });
    expect(toggle.getAttribute("aria-checked")).toBe("true");
  });

  it("opens a view on a page of its own", async () => {
    window.location.hash = "#/views/viewaaaa?v=1";
    const { daemon } = mount(fakeDaemon(WITH_VIEW));
    expect(await screen.findByRole("heading", { name: "Revenue" })).toBeTruthy();
    expect(daemon.calls.find((c) => c.method === "GetArtifactContent")?.request).toEqual({
      id: "viewaaaa",
      version: 1,
    });
  });
});
