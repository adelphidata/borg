import { describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { BorgError, GrpcStatus } from "@borg/client";
import { ThemeProvider } from "@borg/ui";
import { SettingsProvider } from "../../lib/settings";
import { fakeDaemon, renderApp, type UnaryTable } from "../../test/harness";
import { entry } from "../../test/meetings";
import { ViewsSettingsPage } from "./ViewsSettingsPage";

/** A provider of decision models as the daemon lists one. */
function decisionProvider(id: string, label: string, extra: Record<string, unknown> = {}) {
  return {
    id,
    label,
    needsKey: true,
    keyUrl: "",
    defaultModel: "",
    hasKey: false,
    keyLabel: `${label} API key`,
    keyId: id,
    needsBaseUrl: false,
    ...extra,
  };
}

const PROVIDERS = [
  decisionProvider("typesafe", "TypeSafe", {
    keyUrl: "https://keys.example",
    defaultModel: "jev-1.16.0",
  }),
  decisionProvider("custom", "Custom", { keyId: "decision-custom", needsBaseUrl: true }),
];

function mount(entries: ReturnType<typeof entry>[], table: UnaryTable = {}) {
  const daemon = fakeDaemon({
    GetSettings: { entries },
    SetSetting: {},
    GetDecisionCatalog: { providers: PROVIDERS, ready: false, problem: "" },
    ...table,
  });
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

  describe("sharing by link", () => {
    const sharing = () => screen.findByRole("switch", { name: "Let me share views by link" });

    it("is on until it is turned off, and turns off with the daemon's own key", async () => {
      const { daemon } = mount([]);
      expect((await sharing()).getAttribute("aria-checked")).toBe("true");
      fireEvent.click(await sharing());
      await waitFor(() =>
        expect(writes(daemon)).toEqual([{ key: "artifacts.sharing_enabled", value: "false" }]),
      );
    });

    it("turns back on", async () => {
      const { daemon } = mount([entry("artifacts.sharing_enabled", "false")]);
      expect((await sharing()).getAttribute("aria-checked")).toBe("false");
      fireEvent.click(await sharing());
      await waitFor(() =>
        expect(writes(daemon)).toEqual([{ key: "artifacts.sharing_enabled", value: "true" }]),
      );
    });

    it("keeps how long a new link lasts one step deeper, and saves the pick", async () => {
      const { daemon } = mount([]);
      await toggle();
      expect(screen.queryByLabelText("A new link lasts")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      const lasts = screen.getByLabelText("A new link lasts") as HTMLSelectElement;
      // What the daemon does when it was never told.
      expect(lasts.value).toBe("7");
      expect([...lasts.options].map((o) => o.textContent)).toEqual([
        "1 day",
        "7 days",
        "30 days",
        "Until I take it back",
      ]);
      fireEvent.change(lasts, { target: { value: "0" } });
      await waitFor(() =>
        expect(writes(daemon)).toEqual([
          { key: "artifacts.share_default_expiry_days", value: "0" },
        ]),
      );
    });

    const REQUESTS = "Let people I share with ask for other layouts";

    it("keeps requests off, one step deeper, and turns them on with the daemon's own key", async () => {
      const { daemon } = mount([], {
        GetShareReach: { linksOffered: true, enabled: true, requestsPossible: true },
      });
      await toggle();
      expect(screen.queryByRole("switch", { name: REQUESTS })).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      const requests = screen.getByRole("switch", { name: REQUESTS });
      expect(requests.getAttribute("aria-checked")).toBe("false");
      fireEvent.click(requests);
      await waitFor(() =>
        expect(writes(daemon)).toEqual([
          { key: "artifacts.viewer_requests_enabled", value: "true" },
        ]),
      );
    });

    it("says what requests need when they are on and no decision model is set", async () => {
      mount([entry("artifacts.viewer_requests_enabled", "true")], {
        GetShareReach: { linksOffered: true, enabled: true, requestsPossible: false },
      });
      await toggle();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      expect(await screen.findByText("This needs a decision model.")).toBeTruthy();
    });

    it("says nothing of a decision model while requests are off, or when one is set", async () => {
      const off = mount([], {
        GetShareReach: { linksOffered: true, enabled: true, requestsPossible: false },
      });
      await toggle();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      await screen.findByRole("switch", { name: REQUESTS });
      expect(screen.queryByText("This needs a decision model.")).toBeNull();
      off.unmount();

      mount([entry("artifacts.viewer_requests_enabled", "true")], {
        GetShareReach: { linksOffered: true, enabled: true, requestsPossible: true },
      });
      await toggle();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      const requests = await screen.findByRole("switch", { name: REQUESTS });
      expect(requests.getAttribute("aria-checked")).toBe("true");
      expect(screen.queryByText("This needs a decision model.")).toBeNull();
    });

    it("shows neither control on a hosted Borg, which makes no links", async () => {
      mount([], {
        GetShareReach: { linksOffered: false, enabled: false, canExport: true },
      });
      await toggle();
      await waitFor(() =>
        expect(screen.queryByRole("switch", { name: "Let me share views by link" })).toBeNull(),
      );
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      expect(screen.queryByLabelText("A new link lasts")).toBeNull();
      expect(screen.queryByRole("switch", { name: REQUESTS })).toBeNull();
      // What is not about links stays.
      expect(screen.getByLabelText("Sites a page may use")).toBeTruthy();
    });

    it("shows a number of days set elsewhere that is not one of its own", async () => {
      mount([entry("artifacts.share_default_expiry_days", "90")]);
      await toggle();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      const lasts = screen.getByLabelText("A new link lasts") as HTMLSelectElement;
      expect(lasts.value).toBe("90");
      expect(lasts.selectedOptions[0]?.textContent).toBe("90 days");
    });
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

  describe("the decision model that plans a layout", () => {
    const open = async () => {
      await toggle();
      fireEvent.click(screen.getByRole("button", { name: /More options/ }));
      return (await screen.findByLabelText("Decision model")) as HTMLSelectElement;
    };

    it("is off, one step deeper, and lists the providers the daemon has", async () => {
      const { daemon } = mount([entry("decision.provider", "none")]);
      await toggle();
      expect(screen.queryByLabelText("Decision model")).toBeNull();
      const picker = await open();
      expect(picker.value).toBe("none");
      expect([...picker.options].map((o) => o.textContent)).toEqual(["Off", "TypeSafe", "Custom"]);
      // Off asks for nothing more.
      expect(screen.queryByLabelText("Model")).toBeNull();
      expect(screen.queryByRole("status")).toBeNull();

      fireEvent.change(picker, { target: { value: "typesafe" } });
      await waitFor(() =>
        expect(writes(daemon)).toEqual([{ key: "decision.provider", value: "typesafe" }]),
      );
    });

    it("asks a hosted provider for its key and offers its own model", async () => {
      const { daemon } = mount([entry("decision.provider", "typesafe")], {
        GetDecisionCatalog: {
          providers: PROVIDERS,
          ready: false,
          problem: "the decision model needs an API key",
        },
        SetApiKey: {},
      });
      await open();
      // What is missing, in the daemon's words.
      expect(screen.getByRole("status").textContent).toBe("The decision model needs an API key");
      expect(screen.queryByLabelText("Address")).toBeNull();
      expect((screen.getByLabelText("Model") as HTMLInputElement).placeholder).toBe("jev-1.16.0");

      const before = daemon.calls.filter((c) => c.method === "GetDecisionCatalog").length;
      fireEvent.change(screen.getByLabelText("TypeSafe API key"), { target: { value: " dk-1 " } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      await waitFor(() =>
        expect(daemon.calls.find((c) => c.method === "SetApiKey")?.request).toMatchObject({
          provider: "typesafe",
          literal: "dk-1",
        }),
      );
      // A key is no setting: the page asks again whether the model is ready.
      await waitFor(() =>
        expect(
          daemon.calls.filter((c) => c.method === "GetDecisionCatalog").length,
        ).toBeGreaterThan(before),
      );
    });

    it("asks a model of your own for its address and files its key apart from chat's", async () => {
      const { daemon } = mount(
        [
          entry("decision.provider", "custom"),
          entry("decision.base_url", "http://127.0.0.1:8080"),
          entry("decision.model", "local-1"),
        ],
        {
          GetDecisionCatalog: { providers: PROVIDERS, ready: true, problem: "" },
          SetApiKey: {},
        },
      );
      await open();
      expect(screen.getByRole("status").textContent).toBe("Ready");
      const address = screen.getByLabelText("Address") as HTMLInputElement;
      expect(address.value).toBe("http://127.0.0.1:8080");
      expect((screen.getByLabelText("Model") as HTMLInputElement).value).toBe("local-1");

      fireEvent.change(address, { target: { value: "http://127.0.0.1:9000" } });
      fireEvent.blur(address);
      await waitFor(() =>
        expect(writes(daemon)).toEqual([
          { key: "decision.base_url", value: "http://127.0.0.1:9000" },
        ]),
      );

      fireEvent.change(screen.getByLabelText("Custom API key"), { target: { value: "dk-2" } });
      fireEvent.click(screen.getByRole("button", { name: "Save" }));
      // `custom` is also a chat provider; its saved key must not be this one.
      await waitFor(() =>
        expect(daemon.calls.find((c) => c.method === "SetApiKey")?.request).toMatchObject({
          provider: "decision-custom",
        }),
      );
    });
  });
});
