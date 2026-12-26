/**
 * A stand-in model for the scratch daemon: an OpenAI-compatible endpoint on
 * loopback that streams canned replies, so a run reaches the transcript, tool
 * calls, approval cards, queued turns and failures without spending a token.
 *
 * Replies rotate in a fixed order. Every tool call is one written here, so an
 * approval a run clicks can only ever start one of these commands.
 *
 *   bun stub-llm.ts <port>
 */
const port = Number(process.argv[2] ?? 7998);

interface Turn {
  /** Streamed a few words at a time, `pace` ms apart. */
  text?: string;
  tool?: { name: string; args: unknown };
  /** An HTTP error instead of a reply. */
  status?: number;
  pace?: number;
}

const MARKDOWN = `# Build report

## What I found

The build has **three** parts, and \`cargo build\` runs them in order:

1. The proto step
2. The web step
3. The link step

| Part | Time | Note |
| --- | ---: | --- |
| Proto | 4 s | cached |
| Web | 11 s | needs bun, and a much longer note that has to wrap somewhere sensible |
| Link | 92 s | fat LTO |

\`\`\`rust
fn main() -> Result<(), Box<dyn std::error::Error>> { println!("a line long enough to scroll sideways inside its own block, never the page"); Ok(()) }
\`\`\`

> Quoted text, then a [link](https://example.com/a/very/long/path/that/has/no/spaces/in/it/at/all/and/keeps/going).

- [x] Done
- [ ] Not done
`;

const TURNS: Turn[] = [
  { text: "Done. Nothing else needs a change." },
  { text: MARKDOWN, pace: 15 },
  { tool: { name: "run_shell", args: { command: "echo hello from the stub" } } },
  {
    text: Array.from({ length: 80 }, (_, i) => `Step ${i + 1} is in progress.`).join(" "),
    pace: 90,
  },
  { tool: { name: "read_file", args: { path: "notes.md" } } },
  { text: `One unbroken word: ${"supercalifragilistic".repeat(20)}` },
  {
    tool: {
      name: "apply_patch",
      args: {
        patch:
          "*** Begin Patch\n*** Add File: from-the-stub.md\n+# A file\n+Written by a canned tool call.\n*** End Patch",
      },
    },
  },
  { status: 400 },
  { text: "日本語のテキスト, العربية, and an emoji 👩‍👩‍👧‍👦 in one reply." },
  { tool: { name: "run_shell", args: { command: "sh -c 'echo to stderr >&2; exit 3'" } } },
];

let turn = 0;

function lastRole(body: { messages?: { role: string }[] }): string | undefined {
  return body.messages?.at(-1)?.role;
}

function pick(body: {
  messages?: { role: string }[];
  tools?: { function?: { name?: string } }[];
}): Turn {
  // After a tool result, always a plain reply: no endless tool loops.
  if (lastRole(body) === "tool") return { text: "The command ran. That is the whole result." };
  // Side calls (titles, summaries) offer no tools and must not use up a turn.
  const offered = new Set((body.tools ?? []).map((t) => t.function?.name));
  if (offered.size === 0) return { text: "A short title" };
  const next = TURNS[turn++ % TURNS.length];
  return next.tool && !offered.has(next.tool.name) ? { text: "That tool is not on." } : next;
}

function chunk(delta: unknown, finish: string | null = null, usage?: unknown): string {
  return `data: ${JSON.stringify({
    id: `chatcmpl-stub-${turn}`,
    object: "chat.completion.chunk",
    created: Math.floor(Date.now() / 1000),
    model: "pbt-stub",
    choices: [{ index: 0, delta, finish_reason: finish }],
    ...(usage ? { usage } : {}),
  })}\n\n`;
}

const USAGE = { prompt_tokens: 1200, completion_tokens: 80, total_tokens: 1280 };

function message(reply: Turn): Record<string, unknown> {
  if (!reply.tool) return { role: "assistant", content: reply.text ?? "" };
  return {
    role: "assistant",
    content: null,
    tool_calls: [
      {
        index: 0,
        id: `call_stub_${turn}`,
        type: "function",
        function: { name: reply.tool.name, arguments: JSON.stringify(reply.tool.args) },
      },
    ],
  };
}

function stream(reply: Turn): ReadableStream {
  const encoder = new TextEncoder();
  let open = true;
  return new ReadableStream({
    async start(controller) {
      const send = (line: string) => {
        if (open) controller.enqueue(encoder.encode(line));
      };
      const finish = reply.tool ? "tool_calls" : "stop";
      if (reply.tool) {
        send(chunk(message(reply)));
      } else {
        send(chunk({ role: "assistant", content: "" }));
        for (const piece of (reply.text ?? "").match(/\S+\s*|\s+/g) ?? []) {
          if (!open) return;
          send(chunk({ content: piece }));
          await Bun.sleep(reply.pace ?? 5);
        }
      }
      send(chunk({}, finish, USAGE));
      send("data: [DONE]\n\n");
      if (open) controller.close();
    },
    cancel() {
      open = false;
    },
  });
}

Bun.serve({
  hostname: "127.0.0.1",
  port,
  idleTimeout: 0,
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname.endsWith("/models")) {
      return Response.json({ object: "list", data: [{ id: "pbt-stub", object: "model" }] });
    }
    if (!pathname.endsWith("/chat/completions")) return new Response("not found", { status: 404 });
    const body = await request.json();
    const reply = pick(body);
    if (reply.status) {
      return Response.json(
        { error: { message: "The stub refuses this one.", type: "invalid_request_error" } },
        { status: reply.status },
      );
    }
    if (body.stream) {
      return new Response(stream(reply), { headers: { "content-type": "text/event-stream" } });
    }
    return Response.json({
      id: `chatcmpl-stub-${turn}`,
      object: "chat.completion",
      created: Math.floor(Date.now() / 1000),
      model: "pbt-stub",
      choices: [
        { index: 0, message: message(reply), finish_reason: reply.tool ? "tool_calls" : "stop" },
      ],
      usage: USAGE,
    });
  },
});

console.log(`stub model on http://127.0.0.1:${port}/v1`);
