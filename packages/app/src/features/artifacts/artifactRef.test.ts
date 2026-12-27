import { describe, expect, it } from "vitest";
import { savedOutput } from "../../test/artifacts";
import { artifactPath, artifactRefOf, lastArtifact } from "./artifactRef";

const call = (output: string, over: { name?: string; done?: boolean } = {}) => ({
  name: "artifact",
  output,
  done: true,
  ...over,
});

describe("artifactRefOf", () => {
  it("reads the artifact a finished call saved", () => {
    expect(artifactRefOf(call(savedOutput({ id: "abc", version: 3, title: "Q1 sales" })))).toEqual({
      id: "abc",
      version: 3,
      kind: "view",
      title: "Q1 sales",
    });
  });

  it("reads it through the white space a transport may add", () => {
    expect(artifactRefOf(call(`\n ${savedOutput({ id: "abc" })}\n`))?.id).toBe("abc");
  });

  it.each([
    ["another tool that prints the same shape", call(savedOutput(), { name: "run_shell" })],
    ["a call still running", call(savedOutput(), { done: false })],
    ["a refusal", call("Error: the view was not saved. Fix these and call again:\n- widgets[0]")],
    ["an update that changed nothing", call(JSON.stringify({ unchanged: "viewaaaa" }))],
    ["a read, which saves nothing", call(JSON.stringify({ id: "viewaaaa", widgets: [] }))],
    ["JSON cut off part way", call('{"artifact":{"id":"abc"')],
    ["no id", call(JSON.stringify({ artifact: { version: 1 } }))],
    ["an empty id", call(JSON.stringify({ artifact: { id: "", version: 1 } }))],
    ["no version", call(JSON.stringify({ artifact: { id: "abc" } }))],
    [
      "a version that is not a whole number",
      call(JSON.stringify({ artifact: { id: "abc", version: 1.5 } })),
    ],
    ["a list", call("[1, 2]")],
    ["null", call("null")],
  ])("finds none in %s", (_, tool) => {
    expect(artifactRefOf(tool)).toBeNull();
  });

  it("calls a saved artifact with no kind or title a view with no title", () => {
    const bare = JSON.stringify({ artifact: { id: "abc", version: 2 } });
    expect(artifactRefOf(call(bare))).toEqual({ id: "abc", version: 2, kind: "view", title: "" });
  });
});

describe("lastArtifact", () => {
  const tool = (output: string, name = "artifact", id = "c1") => ({
    kind: "tool",
    id,
    name,
    output,
    done: true,
  });

  it("is the newest saved artifact, past the cells after it", () => {
    const cells = [
      tool(savedOutput({ id: "old", version: 1 })),
      { kind: "assistant", text: "done" },
      tool(savedOutput({ id: "new", version: 2 }), "artifact", "c7"),
      tool("ok", "run_shell", "c8"),
      { kind: "usage", output: 12 },
      { kind: "tool" },
    ];
    // With the call that saved it, which is how a live result is told from
    // one read back from history.
    expect(lastArtifact(cells)).toMatchObject({ ref: { id: "new", version: 2 }, callId: "c7" });
  });

  it("is null for a conversation that made none", () => {
    expect(lastArtifact([{ kind: "user" }, tool("ok", "run_shell")])).toBeNull();
  });
});

describe("artifactPath", () => {
  it("names the artifact, and the version when one is asked for", () => {
    expect(artifactPath("abc")).toBe("/views/abc");
    expect(artifactPath("abc", 2)).toBe("/views/abc?v=2");
  });
});
