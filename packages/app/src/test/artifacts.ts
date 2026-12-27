import type { artifacts } from "@borg/client";

/** What the `artifact` tool answers when it saved a version. */
export function savedOutput(
  ref: { id?: string; version?: number; kind?: string; title?: string } = {},
): string {
  return JSON.stringify({
    artifact: { id: "viewaaaa", version: 1, kind: "view", title: "Q1 sales", ...ref },
    note: "The Borg app shows this beside the conversation. Do not repeat its content in your reply.",
  });
}

export function summary(over: Partial<artifacts.ArtifactSummary> = {}): artifacts.ArtifactSummary {
  return {
    id: "viewaaaa",
    sessionId: "agent-1",
    kind: "view",
    title: "Q1 sales",
    version: 1,
    createdAt: 1_780_000_000,
    updatedAt: 1_780_000_000,
    ...over,
  };
}

export function version(n: number, title = "Q1 sales"): artifacts.ArtifactVersion {
  return { version: n, title, bytes: 100, createdAt: 1_780_000_000 + n };
}

/** A small view: one headline number, named by `label`, and a form. */
export function viewJson(label = "Revenue"): string {
  return JSON.stringify({
    datasets: {
      sales: {
        columns: [{ id: "revenue", label, type: "number", unit: "$" }],
        rows: [[1200], [800]],
      },
    },
    widgets: [
      {
        id: "w1",
        type: "stat",
        size: "small",
        title: label,
        dataset: "sales",
        value: { column: "revenue", agg: "sum" },
      },
      {
        id: "w2",
        type: "form",
        size: "half",
        prompt: "Set the target.",
        submit: "Save",
        fields: [{ id: "target", label: "Target", type: "number", required: true }],
      },
    ],
  });
}

export function content(over: Partial<artifacts.ArtifactContent> = {}): artifacts.ArtifactContent {
  return {
    id: "viewaaaa",
    version: 1,
    kind: "view",
    title: "Q1 sales",
    content: viewJson(),
    policy: "",
    ...over,
  };
}
