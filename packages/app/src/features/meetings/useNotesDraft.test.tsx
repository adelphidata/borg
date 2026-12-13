import { describe, expect, it } from "vitest";
import type { ReactNode } from "react";
import { act, renderHook, waitFor } from "@testing-library/react";
import { PlatformProvider } from "../../lib/platform";
import { fakeDaemon } from "../../test/harness";
import { useNotesDraft } from "./useNotesDraft";

describe("useNotesDraft", () => {
  it("keeps what was typed before the saved notes arrived, and saves that", async () => {
    // Found flaking in CI: the saved notes landed a moment after the first
    // keystroke, replaced it on screen, and the blur saved the old text.
    const daemon = fakeDaemon({ UpdateNotes: {} });
    const wrapper = ({ children }: { children: ReactNode }) => (
      <PlatformProvider
        platform={{ kind: "desktop", transport: daemon.transport, titleBarDrag: false }}
      >
        {children}
      </PlatformProvider>
    );
    const draft = renderHook(({ saved }) => useNotesDraft("m1", saved), {
      wrapper,
      initialProps: { saved: undefined as string | undefined },
    });

    act(() => draft.result.current.change("decided: ship"));
    draft.rerender({ saved: "" });
    expect(draft.result.current.text).toBe("decided: ship");

    act(() => draft.result.current.flush());
    await waitFor(() =>
      expect(daemon.calls.filter((c) => c.method === "UpdateNotes").map((c) => c.request)).toEqual([
        { meetingId: "m1", notes: "decided: ship" },
      ]),
    );
  });
});
