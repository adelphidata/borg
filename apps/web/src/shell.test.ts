import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

/**
 * A page the agent built is shown in a frame (`PageFrame` in @borg/ui) that
 * must not be able to go to an address: the address could carry what the page
 * holds. The frame's own sandbox and policy cannot stop that; only the policy
 * of the document around it can. Both shells mount the same app, so both
 * documents carry it. No type can say this, so the files are read.
 */
describe("the document each shell mounts the app in", () => {
  it.each([
    ["web", "../index.html"],
    ["desktop", "../../desktop/index.html"],
  ])("lets no frame in the %s app load an address", (_, file) => {
    const html = readFileSync(fileURLToPath(new URL(file, import.meta.url)), "utf8");
    const head = new DOMParser().parseFromString(html, "text/html").head;
    const policies = [...head.querySelectorAll('meta[http-equiv="Content-Security-Policy"]')].map(
      (meta) => meta.getAttribute("content") ?? "",
    );
    const frames = policies
      .flatMap((policy) => policy.split(";"))
      .map((directive) => directive.trim().split(/\s+/))
      .filter(([name]) => name === "frame-src" || name === "child-src" || name === "default-src");
    expect(frames).toEqual([["frame-src", "'none'"]]);
    // The policy counts for the scripts that follow it, so it comes first.
    const firstScript = head.querySelector("script");
    const meta = head.querySelector('meta[http-equiv="Content-Security-Policy"]')!;
    if (firstScript) {
      expect(meta.compareDocumentPosition(firstScript) & Node.DOCUMENT_POSITION_FOLLOWING).not.toBe(
        0,
      );
    }
  });
});
