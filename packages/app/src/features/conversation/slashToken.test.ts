import { describe, expect, it } from "vitest";
import { phraseNames, slashPhrase, slashQuery } from "./slashToken";

describe("slashQuery", () => {
  it("opens on a bare slash, with everything on offer", () => {
    expect(slashQuery("/")).toBe("");
  });

  it("narrows to what has been typed after the slash", () => {
    expect(slashQuery("/sett")).toBe("sett");
  });

  it("closes at the first space, because that is prose again", () => {
    // "/goal ship the thing" is a sentence, not a query.
    expect(slashQuery("/goal ship")).toBeNull();
    expect(slashQuery("/goal ")).toBeNull();
  });

  it("ignores a slash that is not leading", () => {
    // The cases a mid-text trigger would break: a URL, a path, a fraction.
    expect(slashQuery("see https://example.com/x")).toBeNull();
    expect(slashQuery("read src/lib/mod.rs")).toBeNull();
    expect(slashQuery("and/or")).toBeNull();
  });

  it("stays shut on an empty box and on ordinary text", () => {
    expect(slashQuery("")).toBeNull();
    expect(slashQuery("what can you do")).toBeNull();
  });

  it("does not treat leading whitespace as leading position", () => {
    // Otherwise a pasted block starting with an indented slash pops a menu.
    expect(slashQuery(" /new")).toBeNull();
  });
});

describe("slashPhrase", () => {
  it("takes several words after a leading slash, on one line", () => {
    expect(slashPhrase("/plan mode")).toBe("plan mode");
    expect(slashPhrase("/undo file ")).toBe("undo file");
  });

  it("leaves single tokens, other lines and mid-text slashes alone", () => {
    expect(slashPhrase("/plan")).toBeNull();
    expect(slashPhrase("/plan\nmode")).toBeNull();
    expect(slashPhrase("see /plan mode")).toBeNull();
    expect(slashPhrase(" /plan mode")).toBeNull();
  });
});

describe("phraseNames", () => {
  it("is how the label begins, word for word", () => {
    expect(phraseNames("Undo file changes", "undo file")).toBe(true);
    expect(phraseNames("Plan mode", "Plan  mode")).toBe(true);
    expect(phraseNames("Go to Settings", "go to sett")).toBe(true);
    expect(phraseNames("tts.timeout_ms", "tts timeout")).toBe(true);
  });

  it("is not a sentence that only shares letters or runs past the label", () => {
    expect(phraseNames("Show tool details", "tmp is full")).toBe(false);
    expect(phraseNames("New conversation", "new conversation about cats")).toBe(false);
    expect(phraseNames("Plan mode", "")).toBe(false);
  });
});
