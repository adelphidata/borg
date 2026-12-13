import { describe, expect, it } from "vitest";
import { isSilentReply } from "./silence";

describe("isSilentReply", () => {
  it.each(["[SILENT]", "  <SILENT>\n", "<silent>", "HEARTBEAT_OK", "[SILENT].", "[​SILENT]"])(
    "hides %j",
    (text) => {
      expect(isSilentReply(text)).toBe(true);
    },
  );

  it.each([
    "",
    "All good",
    "heartbeat_ok",
    "Deploy failed.\n\nHEARTBEAT_OK",
    "[SILENT] but the deploy failed",
    "status=[SILENT]",
  ])("shows %j", (text) => {
    expect(isSilentReply(text)).toBe(false);
  });
});
