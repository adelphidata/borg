import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { scrollFocus } from "./scrollFocus";

/** jsdom lays nothing out, so the box's sizes are given. */
function box(size: { scrollHeight: number; scrollWidth?: number }) {
  const el = document.createElement("pre");
  const sizes = { clientHeight: 100, clientWidth: 100, scrollWidth: 100, ...size };
  for (const key of Object.keys(sizes) as (keyof typeof sizes)[]) {
    Object.defineProperty(el, key, { get: () => sizes[key] });
  }
  return { el, sizes };
}

const disconnect = vi.fn();

beforeEach(() => {
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      disconnect = disconnect;
    },
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  disconnect.mockClear();
});

describe("scrollFocus", () => {
  it("makes a box that overflows in either direction a Tab stop", () => {
    const tall = box({ scrollHeight: 200 }).el;
    const wide = box({ scrollHeight: 100, scrollWidth: 200 }).el;
    scrollFocus(tall);
    scrollFocus(wide);
    expect(tall.tabIndex).toBe(0);
    expect(wide.tabIndex).toBe(0);
  });

  it("leaves a box that fits out of the Tab order", () => {
    const { el } = box({ scrollHeight: 100 });
    scrollFocus(el);
    expect(el.hasAttribute("tabindex")).toBe(false);
  });

  it("follows text added to the box and stops after cleanup", async () => {
    const { el, sizes } = box({ scrollHeight: 100 });
    const cleanup = scrollFocus(el);
    sizes.scrollHeight = 200;
    el.append("more");
    await vi.waitFor(() => expect(el.tabIndex).toBe(0));

    cleanup?.();
    expect(disconnect).toHaveBeenCalledOnce();
    sizes.scrollHeight = 100;
    el.append("less");
    await Promise.resolve();
    expect(el.tabIndex).toBe(0);
  });
});
