import { describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { TranscriptCell } from "./index";
import { ARM_DELAY_MS } from "./ApprovalCell";
import { registerComposer } from "../composerFocus";
import type { Cell } from "../useConversation";
import { formatClock } from "../../../lib/format";
import { savedOutput } from "../../../test/artifacts";
import { OpenArtifactContext } from "../../artifacts/openArtifact";

function renderCell(
  cell: Cell,
  over: { ordinal?: number; editable?: boolean; usage?: string } = {},
) {
  const respond = vi.fn();
  const onEdit = vi.fn();
  const view = render(
    // FailureCard navigates to Settings for a credential failure, so the tree
    // needs a router.
    <MemoryRouter>
      <TranscriptCell
        cell={cell}
        respond={respond}
        ordinal={over.ordinal ?? -1}
        editable={over.editable ?? true}
        onEdit={onEdit}
        usage={over.usage}
      />
    </MemoryRouter>,
  );
  return { ...view, respond, onEdit };
}

describe("TranscriptCell — user turns", () => {
  it("shows the message the user sent", () => {
    renderCell({ kind: "user", text: "ship it" });
    expect(screen.getByText("ship it")).toBeTruthy();
  });

  const TICK =
    "*heartbeat tick*\n\n<proactive_nudges>\n- Application Firewall is off\n  - run: `sudo socketfilterfw --setglobalstate on`\n- One scheduled task failed\n</proactive_nudges>";

  it("draws a heartbeat tick as a check-in, not a bubble with tags in it", () => {
    const { container } = renderCell({ kind: "user", text: TICK, at: Date.now() });
    expect(screen.getByText("Heartbeat check-in")).toBeTruthy();
    expect(container.textContent).not.toContain("<proactive_nudges>");
    expect(container.textContent).not.toContain("*heartbeat tick*");
    // The user did not write it, so it offers no edit-and-resend.
    expect(screen.queryByLabelText("Edit and resend")).toBeNull();
  });

  it("folds the nudges behind their name and count, formatted when opened", () => {
    const { container } = renderCell({ kind: "user", text: TICK });
    const section = container.querySelector("details")!;
    expect(section.open).toBe(false);
    expect(section.querySelector("summary")!.textContent).toBe("Proactive nudges · 2");
    // Laid out as the nested list it is, with the command as code.
    expect(section.querySelectorAll("ul").length).toBe(2);
    expect(section.querySelector("code")!.textContent).toBe(
      "sudo socketfilterfw --setglobalstate on",
    );
  });

  it("draws a scheduled task's run as Borg's turn, its prompt formatted", () => {
    const { container } = renderCell({
      kind: "user",
      text: 'Scheduled task "Daily Summary" is running.\n\n## Format\n\n- **Done**: what shipped',
    });
    expect(screen.getByText("Scheduled task · Daily Summary")).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Format" })).toBeTruthy();
    expect(container.querySelector("li strong")!.textContent).toBe("Done");
    expect(container.textContent).not.toContain("**");
    expect(screen.queryByLabelText("Edit and resend")).toBeNull();
  });

  it("keeps a typed message with an attached block in the user's bubble", () => {
    const { container } = renderCell({
      kind: "user",
      text: "check this\n\n<preprocessed_context>\n- disk 91% full\n</preprocessed_context>",
    });
    expect(screen.getByText("check this")).toBeTruthy();
    expect(screen.getByLabelText("Edit and resend")).toBeTruthy();
    expect(container.querySelector("summary")!.textContent).toBe("Preprocessed context · 1");
  });

  it("counts images and names documents, none of whose bytes it still holds", () => {
    renderCell({
      kind: "user",
      text: "look at this",
      attachments: [
        { kind: "image", filename: "IMG_1.png" },
        { kind: "document", filename: "notes.md" },
        { kind: "image", filename: "IMG_2.png" },
      ],
    });
    expect(screen.getByText("2 images attached")).toBeTruthy();
    expect(screen.getByText("notes.md")).toBeTruthy();
    expect(screen.queryByText(/IMG_/)).toBeNull();
  });

  it("calls a long paste what the user did, not what the file was named", () => {
    renderCell({
      kind: "user",
      text: "",
      attachments: [
        { kind: "document", filename: "pasted-text.txt" },
        { kind: "document", filename: "pasted-text-2.txt" },
      ],
    });
    expect(screen.getAllByText("Pasted text")).toHaveLength(2);
  });

  it("singular for one image", () => {
    renderCell({ kind: "user", text: "", attachments: [{ kind: "image", filename: "a.png" }] });
    expect(screen.getByText("1 image attached")).toBeTruthy();
  });

  it("renders no empty text block for a turn that was only its attachments", () => {
    const { container } = renderCell({
      kind: "user",
      text: "",
      attachments: [{ kind: "document", filename: "notes.md" }],
    });
    const bubble = container.querySelector(".whitespace-pre-wrap")!;
    // Only the attachment line, so the bubble has no blank first line.
    expect(bubble.children).toHaveLength(1);
    expect(bubble.firstElementChild!.textContent).toBe("notes.md");
  });

  it("ignores an input method's Enter in the edit box, which would rewind mid-word", () => {
    const { onEdit } = renderCell({ kind: "user", text: "ship it" }, { ordinal: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    const box = screen.getByDisplayValue("ship it");
    fireEvent.keyDown(box, { key: "Enter", isComposing: true });
    fireEvent.keyDown(box, { key: "Enter", keyCode: 229 });
    expect(onEdit).not.toHaveBeenCalled();
    expect(screen.getByDisplayValue("ship it")).toBeTruthy();
  });

  it("opens the edit box at the height of the text, not of its line breaks", () => {
    Object.defineProperty(HTMLTextAreaElement.prototype, "scrollHeight", {
      configurable: true,
      get: () => 96,
    });
    try {
      renderCell({ kind: "user", text: "one long paragraph".repeat(20) }, { ordinal: 0 });
      fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
      const box = screen.getByRole("textbox") as HTMLTextAreaElement;
      expect(box.style.height).toBe("96px");
    } finally {
      delete (HTMLTextAreaElement.prototype as { scrollHeight?: unknown }).scrollHeight;
    }
  });

  it("rewrites a turn and re-runs from there", () => {
    const { onEdit } = renderCell({ kind: "user", text: "ship it" }, { ordinal: 3 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));

    const box = screen.getByDisplayValue("ship it");
    fireEvent.change(box, { target: { value: "  ship it properly  " } });
    fireEvent.click(screen.getByText("Resend"));
    // The daemon rewinds by ordinal among user cells.
    expect(onEdit).toHaveBeenCalledWith(3, "ship it properly");
  });

  it("says up front that editing discards what came after", () => {
    // The daemon cannot splice a turn into the middle of a history.
    renderCell({ kind: "user", text: "ship it" }, { ordinal: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    expect(screen.getByText("Replies after this are discarded")).toBeTruthy();
  });

  it("resends on Enter and abandons on Escape", () => {
    const { onEdit } = renderCell({ kind: "user", text: "ship it" }, { ordinal: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    fireEvent.keyDown(screen.getByDisplayValue("ship it"), { key: "Escape" });
    expect(screen.queryByDisplayValue("ship it")).toBeNull();
    expect(onEdit).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    fireEvent.keyDown(screen.getByDisplayValue("ship it"), { key: "Enter" });
    expect(onEdit).toHaveBeenCalledWith(0, "ship it");
  });

  it("refuses to resend an empty message", () => {
    const { onEdit } = renderCell({ kind: "user", text: "ship it" }, { ordinal: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    fireEvent.change(screen.getByDisplayValue("ship it"), { target: { value: "   " } });
    fireEvent.click(screen.getByText("Resend"));
    expect(onEdit).not.toHaveBeenCalled();
  });

  it("cancels an edit without sending", () => {
    const { onEdit } = renderCell({ kind: "user", text: "ship it" }, { ordinal: 0 });
    fireEvent.click(screen.getByRole("button", { name: "Edit and resend" }));
    fireEvent.click(screen.getByText("Cancel"));
    expect(onEdit).not.toHaveBeenCalled();
    expect(screen.getByText("ship it")).toBeTruthy();
  });

  it("offers no edit mid-turn, where a rewrite would race the running turn", () => {
    renderCell({ kind: "user", text: "ship it" }, { ordinal: 0, editable: false });
    expect(screen.queryByRole("button", { name: "Edit and resend" })).toBeNull();
  });
});

describe("TranscriptCell — other kinds", () => {
  it("renders an assistant reply as prose", () => {
    renderCell({ kind: "assistant", text: "**done**" });
    expect(screen.getByText("done").tagName).toBe("STRONG");
  });

  it("draws nothing for a reply that is only the agent's silence marker", () => {
    // A channel would not have delivered it; shown, "<SILENT>" reads as
    // Borg's answer.
    const { container } = renderCell({ kind: "assistant", text: "<SILENT>" });
    expect(container.textContent).toBe("");
    expect(screen.queryByText("Borg")).toBeNull();
  });

  /** Renders a question and waits out the pause before its buttons answer. */
  const renderArmed = (cell: Cell) => {
    vi.useFakeTimers();
    try {
      const view = renderCell(cell);
      act(() => void vi.advanceTimersByTime(ARM_DELAY_MS));
      return view;
    } finally {
      vi.useRealTimers();
    }
  };

  const approval = (over: Partial<Cell & { kind: "approval" }> = {}): Cell => ({
    kind: "approval",
    promptId: "p1",
    title: "Borg wants to run a command",
    detail: "cargo test -p cortex",
    sessionScope: "cargo test commands",
    destructive: false,
    answered: false,
    ...over,
  });

  it("ignores a click that lands before the question could be read", () => {
    // The next card appears where the last one was answered.
    vi.useFakeTimers();
    try {
      const { respond } = renderCell(approval({ detail: "rm -rf build", destructive: true }));
      fireEvent.click(screen.getByText("Allow"));
      fireEvent.click(screen.getByText("Deny"));
      expect(respond).not.toHaveBeenCalled();

      act(() => void vi.advanceTimersByTime(ARM_DELAY_MS));
      fireEvent.click(screen.getByText("Allow"));
      expect(respond).toHaveBeenCalledWith("p1", "true");
    } finally {
      vi.useRealTimers();
    }
  });

  it("asks before a change, naming the action, and sends each answer", () => {
    const { respond } = renderArmed(approval());
    expect(screen.getByText("Borg wants to run a command")).toBeTruthy();
    expect(screen.getByText("cargo test -p cortex")).toBeTruthy();

    fireEvent.click(screen.getByText("Allow"));
    expect(respond).toHaveBeenCalledWith("p1", "true");

    fireEvent.click(screen.getByText("Allow cargo test commands in this chat"));
    expect(respond).toHaveBeenCalledWith("p1", "always");

    fireEvent.click(screen.getByText("Deny"));
    expect(respond).toHaveBeenCalledWith("p1", "false");
  });

  it("offers no standing answer for an action that is asked about every time", () => {
    renderCell(approval({ detail: "rm -rf build", sessionScope: undefined, destructive: true }));
    expect(screen.queryByText(/in this chat/)).toBeNull();
    // The warning is what separates this card from an ordinary question.
    expect(screen.getByText(/hard to undo/)).toBeTruthy();
  });

  it("hands focus back to the composer after either answer", () => {
    for (const choice of ["Allow", "Deny"]) {
      const composer = document.createElement("textarea");
      document.body.appendChild(composer);
      const unregister = registerComposer(() => composer);
      try {
        renderArmed(approval());
        fireEvent.click(screen.getByText(choice));
        expect(document.activeElement).toBe(composer);
      } finally {
        unregister();
        composer.remove();
        cleanup();
      }
    }
  });

  it.each([
    { answer: "true", want: "Allowed" },
    { answer: "always", want: "Allowed, and cargo test commands for this chat" },
    { answer: "false", want: "Denied" },
  ])("replaces the buttons with the answer given: $want", ({ answer, want }) => {
    renderCell(approval({ answered: true, answer }));
    expect(screen.queryByText("Allow")).toBeNull();
    expect(screen.queryByText("Deny")).toBeNull();
    expect(screen.getByText(want)).toBeTruthy();
  });

  it("says a question retired with its turn was never answered", () => {
    renderCell(approval({ answered: true }));
    expect(screen.queryByText("Allow")).toBeNull();
    expect(screen.queryByText(/Allowed|Denied/)).toBeNull();
    expect(screen.getByText("Not answered")).toBeTruthy();
  });

  it("keeps a usage cell out of the transcript when its numbers sit on a reply", () => {
    const { container } = renderCell({
      kind: "usage",
      input: 1200,
      output: 340,
      cacheRead: 0,
      cacheWrite: 0,
      elapsedMs: 12_400,
    });
    expect(container.firstChild).toBeNull();
  });

  it("shows a reply-less turn's numbers behind the mark, not as a line", () => {
    const { container } = renderCell(
      { kind: "usage", input: 1200, output: 340, cacheRead: 0, cacheWrite: 0, elapsedMs: 12_400 },
      { usage: "12.4s · 1.2K in · 340 out" },
    );
    const tip = screen.getByRole("tooltip", { hidden: true });
    expect(tip.hidden).toBe(true);
    expect(tip.textContent).toBe("12.4s · 1.2K in · 340 out");
    // There is no reply to hover, so the mark itself is always there.
    expect(container.querySelector(".hover-reveal")).toBeNull();
  });

  it("reports a turn error as a card, with no retry of its own", () => {
    // The daemon has already written the failed turn into history.
    renderCell({ kind: "error", text: "provider refused the request" });
    expect(screen.getByText(/provider refused the request/)).toBeTruthy();
    expect(screen.queryByText("Retry")).toBeNull();
  });

  it("renders a system notice", () => {
    renderCell({ kind: "notice", text: "Older messages were compacted to save space." });
    expect(screen.getByText("Older messages were compacted to save space.")).toBeTruthy();
  });

  it("keeps the lines of a notice that has several", () => {
    // `/rollback list` answers with one undo point per line. Shown as one
    // paragraph, the numbers run into each other.
    renderCell({
      kind: "notice",
      text: 'Undo points, newest first:\n  1. before "tidy" · 2 files differ\n  2. before "sort" · same as now',
    });
    const second = screen.getByText('2. before "sort" · same as now');
    const first = screen.getByText('1. before "tidy" · 2 files differ');
    expect(second).not.toBe(first);
    expect(first.textContent).not.toContain("Undo points");
    expect(second.parentElement).toBe(first.parentElement);
  });

  it("shows a sub-agent's nickname and status", () => {
    renderCell({ kind: "sub-agent", agentId: "a1", nickname: "scout", status: "running" });
    expect(screen.getByText("scout")).toBeTruthy();
    expect(screen.getByText("running")).toBeTruthy();
  });

  it("falls back to the agent id when it has no nickname", () => {
    renderCell({ kind: "sub-agent", agentId: "a1", nickname: "", status: "done" });
    expect(screen.getByText("a1")).toBeTruthy();
  });
});

describe("TranscriptCell — timestamps", () => {
  it("shows the local send time under every message, the same for both sides", () => {
    const at = Date.UTC(2026, 7, 19, 14, 32, 7);
    const clock = formatClock(at);
    for (const cell of [
      { kind: "user", text: "hello", at },
      { kind: "assistant", text: "hi", at },
    ] satisfies Cell[]) {
      const { container, unmount } = renderCell(cell);
      const time = container.querySelector("time");
      expect(time?.textContent).toBe(clock);
      expect(time?.getAttribute("dateTime")).toBe(new Date(at).toISOString());
      // Below the message, not inside its header: the last thing in the row.
      expect(time?.nextElementSibling).toBeNull();
      unmount();
    }
  });

  it("offers the full wall-clock time of a row that has one, as a tip", () => {
    const at = Date.UTC(2026, 7, 19, 14, 32, 7);
    const { container } = renderCell({ kind: "assistant", text: "hi", at });
    const wrapper = container.firstElementChild as HTMLElement;
    expect(wrapper.title).toBe(
      new Date(at).toLocaleString(undefined, {
        day: "numeric",
        month: "short",
        year: "numeric",
        hour: "2-digit",
        minute: "2-digit",
        second: "2-digit",
      }),
    );
  });

  it("adds no wrapper for a row with no time of its own", () => {
    const { container } = renderCell(
      { kind: "usage", input: 1, output: 1, cacheRead: 0, cacheWrite: 0 },
      { usage: "1 in · 1 out" },
    );
    expect((container.firstElementChild as HTMLElement).title).toBe("");
    expect(container.querySelector("time")).toBeNull();
  });
});

describe("TranscriptCell — a turn's usage", () => {
  const at = Date.UTC(2026, 7, 19, 14, 32, 7);
  const reply = (usage?: string) =>
    renderCell({ kind: "assistant", text: "hi", at }, usage ? { usage } : {});
  const mark = () => screen.getByRole("button", { name: "Time and tokens" });
  const tip = () => screen.getByRole("tooltip", { hidden: true });

  it("puts the numbers behind a mark beside the time, revealed on hover", () => {
    const { container } = reply("4.3s · 15.8K in · 31 out · 14.8K cached");
    // In the tree for screen readers, but hidden until asked for.
    expect(tip().hidden).toBe(true);
    const time = container.querySelector("time")!;
    // The mark leads the time on the same row; the time stays the last thing.
    expect(mark().closest(".hover-reveal")?.nextElementSibling).toBe(time);
    expect(time.nextElementSibling).toBeNull();
    expect(mark().closest(".group")).toBeTruthy();
    expect(mark().getAttribute("aria-describedby")).toBe(tip().id);
    expect(tip().textContent).toBe("4.3s · 15.8K in · 31 out · 14.8K cached");
  });

  it("opens the tip on hover and on focus, and Escape or leaving puts it away", () => {
    reply("4.3s");
    const holder = mark().parentElement!;
    expect(tip().hidden).toBe(true);
    fireEvent.pointerEnter(holder);
    expect(tip().hidden).toBe(false);
    fireEvent.pointerLeave(holder);
    expect(tip().hidden).toBe(true);
    act(() => mark().focus());
    expect(tip().hidden).toBe(false);
    // Claimed while the tip is open, so the window's Escape binding cannot
    // also stop a running turn; let through once there is nothing to close.
    expect(fireEvent.keyDown(mark(), { key: "Escape" })).toBe(false);
    expect(tip().hidden).toBe(true);
    expect(fireEvent.keyDown(mark(), { key: "Escape" })).toBe(true);
  });

  it("keeps the row's date tip off the mark", () => {
    reply("4.3s");
    expect(mark().parentElement!.getAttribute("title")).toBe("");
  });

  it("has no mark on a reply that does not end its turn", () => {
    reply();
    expect(screen.queryByRole("button", { name: "Time and tokens" })).toBeNull();
  });
});

describe("TranscriptCell — tool rows", () => {
  const tool = (output: string, over: Partial<Cell & { kind: "tool" }> = {}): Cell => ({
    kind: "tool",
    id: "t1",
    name: "run_shell",
    args: '{"command":"make"}',
    output,
    done: true,
    stderr: false,
    ...over,
  });
  const dot = (container: HTMLElement) => container.querySelector("button > span")!;
  // The last <pre> is the output; an opened row shows the arguments above it.
  const output = (container: HTMLElement) => Array.from(container.querySelectorAll("pre")).at(-1)!;

  it("marks a command that exited non-zero as a failure, in red", () => {
    const { container } = renderCell(tool("Exit code: 2\n--- stdout ---\n--- stderr ---\nno rule"));
    fireEvent.click(screen.getByRole("button"));
    expect(dot(container).className).toContain("bg-alert");
    expect(output(container).className).toContain("text-alert");
  });

  it("keeps a clean exit green even when it wrote to stderr", () => {
    // Progress on stderr is what most build tools do; red here teaches the
    // user to ignore red.
    const { container } = renderCell(
      tool("Exit code: 0\n--- stdout ---\n--- stderr ---\nwarning: unused", { stderr: true }),
    );
    fireEvent.click(screen.getByRole("button"));
    expect(dot(container).className).toContain("bg-neon");
    expect(output(container).className).not.toContain("text-alert");
  });

  it("reads the same failure off a reloaded row, which carries no stderr flag", () => {
    const { container } = renderCell(tool("Shell command denied: matches a blocked pattern"));
    expect(dot(container).className).toContain("bg-alert");
  });

  it("shows a cancelled call as Stopped, neither green nor red", () => {
    const { container } = renderCell(tool("[tool call cancelled by user]"));
    fireEvent.click(screen.getByRole("button"));
    expect(screen.getByText("Stopped")).toBeTruthy();
    expect(screen.queryByText("[tool call cancelled by user]")).toBeNull();
    expect(dot(container).className).not.toContain("bg-alert");
    expect(dot(container).className).not.toContain("bg-neon");
  });

  it("shows a reloaded call that was not approved as not run, without the model's instructions", () => {
    const { container } = renderCell(
      tool(
        "This action needs the user's approval and nobody can give it here, so it did not run. Do not retry it or work around it.",
      ),
    );
    fireEvent.click(screen.getByRole("button"));
    expect(screen.getByText("Needed approval")).toBeTruthy();
    expect(screen.queryByText(/Do not retry/)).toBeNull();
    expect(dot(container).className).not.toContain("bg-alert");
    expect(dot(container).className).not.toContain("bg-neon");
  });
});

describe("TranscriptCell — a saved view", () => {
  const saved = (output: string, done = true): Cell => ({
    kind: "tool",
    id: "v1",
    name: "artifact",
    args: '{"action":"create"}',
    output,
    done,
    stderr: false,
  });

  it("shows the view by name in place of the tool row", () => {
    renderCell(saved(savedOutput({ title: "Pipeline", version: 3 })));
    expect(screen.getByText("Pipeline")).toBeTruthy();
    expect(screen.getByText("View · version 3")).toBeTruthy();
    expect(screen.queryByText(/artifact/)).toBeNull();
  });

  it("hands the page the exact version when the card is clicked", () => {
    const open = vi.fn();
    render(
      <MemoryRouter>
        <OpenArtifactContext.Provider value={open}>
          <TranscriptCell
            cell={saved(savedOutput({ version: 2 }))}
            respond={vi.fn()}
            ordinal={-1}
            editable
            onEdit={vi.fn()}
          />
        </OpenArtifactContext.Provider>
      </MemoryRouter>,
    );
    fireEvent.click(screen.getByRole("button", { name: /Q1 sales/ }));
    expect(open).toHaveBeenCalledWith({
      id: "viewaaaa",
      version: 2,
      kind: "view",
      title: "Q1 sales",
    });
  });

  it.each([
    ["still runs", saved("", false)],
    ["was refused", saved("widgets[0].dataset: no dataset `sale`")],
  ])("keeps the plain tool row for a call that %s", (_, cell) => {
    renderCell(cell);
    expect(screen.queryByText("View")).toBeNull();
    // The tool row is a disclosure button; a card with nothing to open is not.
    expect(screen.getByRole("button")).toBeTruthy();
  });
});
