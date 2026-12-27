/**
 * What the `artifact` tool says it saved.
 *
 * The tool answers with a line of JSON that names the artifact. The transcript
 * reads the name from there, live and when a conversation is rebuilt from
 * history, so there is one way to know that a tool call made a view.
 */
export interface ArtifactRef {
  id: string;
  /** The version this call saved. */
  version: number;
  kind: string;
  title: string;
}

/** The tool a view is made with. */
export const ARTIFACT_TOOL = "artifact";

/**
 * The artifact a finished tool call saved, or `null`: another tool, a call
 * still running, a refusal, or a `read` (which names no saved version).
 */
export function artifactRefOf(tool: {
  name: string;
  output: string;
  done: boolean;
}): ArtifactRef | null {
  if (tool.name !== ARTIFACT_TOOL || !tool.done) return null;
  const text = tool.output.trim();
  if (!text.startsWith("{")) return null;
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return null;
  }
  const saved = (value as { artifact?: Partial<ArtifactRef> } | null)?.artifact;
  if (!saved || typeof saved.id !== "string" || saved.id === "") return null;
  if (typeof saved.version !== "number" || !Number.isInteger(saved.version)) return null;
  return {
    id: saved.id,
    version: saved.version,
    kind: typeof saved.kind === "string" ? saved.kind : "view",
    title: typeof saved.title === "string" ? saved.title : "",
  };
}

/** A saved artifact in a transcript, with the tool call that saved it. */
export interface SavedArtifact {
  ref: ArtifactRef;
  /** The id of the tool call, as the daemon's events name it. */
  callId: string;
}

/** The newest saved artifact among these cells, or `null`. */
export function lastArtifact(cells: readonly { kind: string }[]): SavedArtifact | null {
  for (let i = cells.length - 1; i >= 0; i -= 1) {
    const cell = cells[i] as {
      kind: string;
      id?: unknown;
      name?: unknown;
      output?: unknown;
      done?: unknown;
    };
    if (cell.kind !== "tool" || typeof cell.name !== "string") continue;
    if (typeof cell.output !== "string") continue;
    const ref = artifactRefOf({ name: cell.name, output: cell.output, done: cell.done === true });
    if (ref) return { ref, callId: typeof cell.id === "string" ? cell.id : "" };
  }
  return null;
}

/** The route of an artifact's own page. */
export function artifactPath(id: string, version?: number): string {
  return version === undefined ? `/views/${id}` : `/views/${id}?v=${version}`;
}
