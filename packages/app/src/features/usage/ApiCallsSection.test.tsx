import { afterEach, describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { BorgError, GrpcStatus } from "@borg/client";
import { STORAGE_KEYS } from "@borg/ui";
import { fakeDaemon, renderApp } from "../../test/harness";
import { ApiCallsSection } from "./ApiCallsSection";

function call(overrides: Record<string, unknown> = {}) {
  return {
    id: 7,
    timestampUnix: 1_765_700_000,
    provider: "anthropic",
    model: "claude-sonnet-4-5",
    promptTokens: 12_400,
    completionTokens: 320,
    cachedInputTokens: 0,
    cacheCreationTokens: 0,
    costUsd: 0.0421,
    costPresent: true,
    sessionId: "",
    sessionTitle: "",
    responseId: "",
    requestId: "",
    durationMs: 2300,
    durationPresent: true,
    ...overrides,
  };
}

type Request = { query: string; beforeId: number; limit: number };

function openSection() {
  fireEvent.click(screen.getByRole("button", { name: "API calls" }));
}

afterEach(() => sessionStorage.clear());

describe("ApiCallsSection", () => {
  it("asks the daemon for nothing until it is opened", async () => {
    const daemon = fakeDaemon({ ListApiCalls: { calls: [call()], hasMore: false } });
    renderApp(<ApiCallsSection />, { daemon });

    const toggle = screen.getByRole("button", { name: "API calls" });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(daemon.calls.some((c) => c.method === "ListApiCalls")).toBe(false);

    openSection();
    await waitFor(() => expect(screen.getByText("claude-sonnet-4-5")).toBeTruthy());
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
  });

  it("stays open across a remount, so leaving the page does not fold it", async () => {
    const daemon = fakeDaemon({ ListApiCalls: { calls: [call()], hasMore: false } });
    const first = renderApp(<ApiCallsSection />, { daemon });
    openSection();
    first.unmount();
    expect(sessionStorage.getItem(STORAGE_KEYS.usageCalls)).toBe("open");

    renderApp(<ApiCallsSection />, { daemon });
    await waitFor(() => expect(screen.getByText("claude-sonnet-4-5")).toBeTruthy());
  });

  it("shows each call's provider, tokens, time and cost, and an unpriced one as unknown", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: {
        calls: [
          call(),
          call({ id: 6, provider: "openai", model: "gpt-5", costPresent: false, costUsd: 0 }),
        ],
        hasMore: false,
      },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();

    const rows = await screen.findAllByRole("listitem");
    expect(rows).toHaveLength(2);
    const priced = within(rows[0]!);
    expect(priced.getByText("anthropic")).toBeTruthy();
    expect(priced.getByText("12.4K in · 320 out")).toBeTruthy();
    expect(priced.getByText("2.3s")).toBeTruthy();
    expect(priced.getByText("$0.04")).toBeTruthy();
    // No price is not a free call.
    expect(within(rows[1]!).getByText("—")).toBeTruthy();
    expect(within(rows[1]!).queryByText("$0.00")).toBeNull();
  });

  it("opens a call to its ids, cache breakdown and conversation", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: {
        calls: [
          call({
            cachedInputTokens: 10_000,
            cacheCreationTokens: 1_200,
            sessionId: "s-1",
            sessionTitle: "Trip planning",
            requestId: "req_011CAbc",
            responseId: "msg_01XYZ",
          }),
        ],
        hasMore: false,
      },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();

    const row = await screen.findByRole("button", { name: /claude-sonnet-4-5/ });
    expect(screen.queryByText("req_011CAbc")).toBeNull();
    fireEvent.click(row);

    expect(row.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText("req_011CAbc")).toBeTruthy();
    expect(screen.getByText("msg_01XYZ")).toBeTruthy();
    expect(
      screen.getByText(
        `${(12_400).toLocaleString()} (${(10_000).toLocaleString()} from cache, ${(1_200).toLocaleString()} written to cache)`,
      ),
    ).toBeTruthy();
    const link = screen.getByRole("link", { name: "Trip planning" });
    expect(link.getAttribute("href")).toBe("/c/s-1");
  });

  it("searches on the daemon and says when nothing matches", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: (r: unknown) =>
        (r as Request).query === ""
          ? { calls: [call()], hasMore: false }
          : { calls: [], hasMore: false },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();
    await screen.findByText("claude-sonnet-4-5");

    fireEvent.change(screen.getByRole("searchbox", { name: "Search API calls" }), {
      target: { value: "  mistral  " },
    });

    await waitFor(() => expect(screen.getByText("Nothing matches “mistral”.")).toBeTruthy());
    const asked = daemon.calls.filter((c) => c.method === "ListApiCalls").map((c) => c.request);
    expect((asked.at(-1) as Request).query).toBe("mistral");
    expect(screen.queryByText("claude-sonnet-4-5")).toBeNull();
  });

  it("drops the answer to a search the user has already replaced", async () => {
    let releaseSlow: (v: unknown) => void = () => {};
    const daemon = fakeDaemon({
      ListApiCalls: (r: unknown) => {
        const q = (r as Request).query;
        if (q === "slow") return new Promise((resolve) => (releaseSlow = resolve));
        if (q === "fast") return { calls: [call({ id: 2, model: "gpt-5" })], hasMore: false };
        return { calls: [], hasMore: false };
      },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();
    const box = screen.getByRole("searchbox", { name: "Search API calls" });

    fireEvent.change(box, { target: { value: "slow" } });
    await waitFor(() =>
      expect(daemon.calls.some((c) => (c.request as Request).query === "slow")).toBe(true),
    );
    fireEvent.change(box, { target: { value: "fast" } });
    await screen.findByText("gpt-5");

    releaseSlow({ calls: [call({ id: 1, model: "stale-model" })], hasMore: false });
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByText("stale-model")).toBeNull();
    expect(screen.getByText("gpt-5")).toBeTruthy();
  });

  it("pages back from the oldest call shown and keeps the search", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: (r: unknown) =>
        (r as Request).beforeId === 0
          ? {
              calls: [call({ id: 9, model: "newer" }), call({ id: 8, model: "new" })],
              hasMore: true,
            }
          : { calls: [call({ id: 3, model: "older" })], hasMore: false },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();

    fireEvent.click(await screen.findByRole("button", { name: "Show older calls" }));
    await screen.findByText("older");

    expect(screen.getAllByRole("listitem")).toHaveLength(3);
    const more = daemon.calls.filter((c) => c.method === "ListApiCalls").at(-1)!.request as Request;
    expect(more.beforeId).toBe(8);
    expect(screen.queryByRole("button", { name: "Show older calls" })).toBeNull();
  });

  it("offers no older page of the last search while a new one is pending", async () => {
    // Paging the old list under the new query would splice rows that do not
    // match the new search onto its first page.
    const daemon = fakeDaemon({
      ListApiCalls: (r: unknown) =>
        (r as Request).query === "gpt"
          ? new Promise(() => {})
          : { calls: [call({ id: 9, model: "newer" })], hasMore: true },
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();
    await screen.findByRole("button", { name: "Show older calls" });

    fireEvent.change(screen.getByRole("searchbox", { name: "Search API calls" }), {
      target: { value: "gpt" },
    });

    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Show older calls" })).toBeNull(),
    );
  });

  it("does not leave the last search's calls under a failed one", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: (r: unknown) =>
        (r as Request).query === ""
          ? { calls: [call({ model: "earlier-search" })], hasMore: false }
          : new BorgError(GrpcStatus.Internal, "disk"),
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();
    await screen.findByText("earlier-search");

    fireEvent.change(screen.getByRole("searchbox", { name: "Search API calls" }), {
      target: { value: "gpt" },
    });

    await screen.findByRole("alert");
    expect(screen.queryByText("earlier-search")).toBeNull();
  });

  it("says the list could not be loaded instead of showing it empty", async () => {
    const daemon = fakeDaemon({
      ListApiCalls: new BorgError(GrpcStatus.Unavailable, "daemon down"),
    });
    renderApp(<ApiCallsSection />, { daemon });
    openSection();

    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain("Could not load API calls."),
    );
  });
});
