import { describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { BorgError, GrpcStatus } from "@borg/client";
import { ThemeProvider } from "@borg/ui";
import { SettingsProvider } from "../../lib/settings";
import { fakeDaemon, renderApp, type UnaryTable } from "../../test/harness";
import { entry } from "../../test/meetings";
import { ViewsSettingsPage } from "./ViewsSettingsPage";

function mount(entries: ReturnType<typeof entry>[], table: UnaryTable = {}) {
  const daemon = fakeDaemon({ GetSettings: { entries }, SetSetting: {}, ...table });
  const view = renderApp(<ViewsSettingsPage />, {
    daemon,
    wrapper: (children) => (
      <ThemeProvider>
        <SettingsProvider>{children}</SettingsProvider>
      </ThemeProvider>
    ),
  });
  return { ...view, daemon };
}

const writes = (daemon: ReturnType<typeof fakeDaemon>) =>
  daemon.calls
    .filter((c) => c.method === "SetSetting")
    .map((c) => c.request as { key: string; value: string });

const toggle = () => screen.findByRole("switch", { name: "Let Borg build views" });

describe("ViewsSettingsPage", () => {
  it("is on until it is turned off, as the daemon is", async () => {
    // A daemon that was never told has no row for the key, and builds views.
    const fresh = mount([]);
    expect((await toggle()).getAttribute("aria-checked")).toBe("true");
    fresh.unmount();

    mount([entry("artifacts.enabled", "false")]);
    expect((await toggle()).getAttribute("aria-checked")).toBe("false");
  });

  it.each([
    ["off", [entry("artifacts.enabled", "true")], "false"],
    ["on", [entry("artifacts.enabled", "false")], "true"],
  ])("turns views %s with the daemon's own key", async (_, entries, value) => {
    const { daemon } = mount(entries);
    fireEvent.click(await toggle());
    await waitFor(() => expect(writes(daemon)).toEqual([{ key: "artifacts.enabled", value }]));
  });

  it("says why when the change was not saved", async () => {
    mount([], { SetSetting: new BorgError(GrpcStatus.Unavailable, "daemon down") });
    fireEvent.click(await toggle());
    expect((await screen.findByRole("alert")).textContent).toContain("daemon down");
  });
});
