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

  it("keeps the sites a page may use one step deeper, and saves what is typed", async () => {
    const { daemon } = mount([entry("artifacts.page_allowed_hosts", "cdn.example.com")]);
    await toggle();
    expect(screen.queryByLabelText("Sites a page may use")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /More options/ }));
    const sites = screen.getByLabelText("Sites a page may use") as HTMLInputElement;
    expect(sites.value).toBe("cdn.example.com");
    fireEvent.change(sites, { target: { value: "cdn.example.com, fonts.example.com " } });
    fireEvent.blur(sites);
    await waitFor(() =>
      expect(writes(daemon)).toEqual([
        { key: "artifacts.page_allowed_hosts", value: "cdn.example.com, fonts.example.com" },
      ]),
    );
  });

  it("shows the daemon's own words when a site is refused", async () => {
    mount([], {
      // The daemon refuses with "invalid argument" (3), which the client's
      // table of statuses does not name.
      SetSetting: new BorgError(
        3,
        "artifacts.page_allowed_hosts: http://cdn.example.com is not secure; a page can load from https hosts only",
      ),
    });
    await toggle();
    fireEvent.click(screen.getByRole("button", { name: /More options/ }));
    const sites = screen.getByLabelText("Sites a page may use");
    fireEvent.change(sites, { target: { value: "http://cdn.example.com" } });
    fireEvent.blur(sites);
    // The reason as the daemon gave it, without the key in front of it.
    expect((await screen.findByRole("alert")).textContent).toBe(
      "http://cdn.example.com is not secure; a page can load from https hosts only",
    );
  });

  it("says why when the change was not saved", async () => {
    mount([], { SetSetting: new BorgError(GrpcStatus.Unavailable, "daemon down") });
    fireEvent.click(await toggle());
    expect((await screen.findByRole("alert")).textContent).toContain("daemon down");
  });
});
