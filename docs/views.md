# Views

Ask Borg for a dashboard, a chart, a table or a small form and it builds a
**view**: an interactive panel beside the conversation in the web and desktop
apps. Ask for a change and the view changes; each change is a new version and
the older ones stay.

## Using it

- Ask in plain words: "chart the sales in `q1_sales.csv` by month".
- The view opens beside the conversation. Its card stays in the transcript.
- Filters, sort and the chart/table switch work in the view itself.
- A form in a view sends what you filled in as your next message.
- **Views** in the navigation lists every view. It shows once there is one.
- In a terminal the transcript names the view; open the app to see it.

- For what charts and tables cannot show (a calculator, a small tool, a game)
  Borg writes a **page**. It opens in the same panel. A button in a page can
  put text in your message box; you send it.

Turn the feature off in Settings → Advanced → Views, or with
`borg settings set artifacts.enabled false`. Off, the agent has no tool for it
and answers in text.

A page cannot reach the internet. To let pages use a site (a script library,
your own API), name it under More options in the same settings page, or with
`borg settings set artifacts.page_allowed_hosts "cdn.example.com"`.

A decision model can plan the layout of a view (see "Layout planning"). Pick
one under More options in the same settings page, or in the TUI under
`/settings` → Decision model. None is set by default, and nothing needs one.

## How it works

A view is data and a layout, never code. The agent calls the `artifact` tool
with data sets (rows, or the `path` of a CSV, TSV or JSON file) and a list of
widgets from a closed catalog: `stat`, `chart` (bar, line, area, donut),
`table`, `text`, `form`, `section`. The daemon checks the whole spec and tells
the model every fault with its path, so a bad spec is never saved. The apps
draw a saved spec with their own components.

| Part | Lives in |
|---|---|
| Spec, catalog, checks, limits | `crates/cortex/src/artifacts/spec.rs` |
| Page rules: size, allowed hosts, policy, edits | `crates/cortex/src/artifacts/page.rs` |
| Content on disk (`~/.borg/artifacts/<id>/v<n>.json.pub`) | `crates/cortex/src/artifacts/store.rs` |
| Rows (`artifacts`, `artifact_versions`, `artifact_shares`) | `crates/cortex/src/db/artifacts.rs` |
| The tool | `crates/cortex/src/tool/artifact.rs` |
| When and how to use it (the model's instructions) | `crates/cortex/skills/generative-ui/SKILL.md` |
| List, read, delete for the apps | `crates/borgd/src/grpc/artifacts.rs` (`artifacts.proto`) |
| Drawing: filters, sums, charts, tables, forms | `packages/ui/src/view/` |
| Card, panel, list and page | `packages/app/src/features/artifacts/` |

Rules that hold the parts together:

- **The catalog exists once, in Rust.** `packages/ui/src/view/catalog.json` is
  a copy that a daemon test and an app test keep equal to it. Add a widget
  type in `spec.rs` first, then the copy, the renderer and the skill.
- **The apps learn of a view from the tool's answer.** The answer is JSON
  text, `{"artifact": {"id", "version", "kind", "title"}, "note": …}`. A live
  turn and a conversation read back from history both parse that text, so the
  shape of `saved_reply` is a contract with the apps.
- **All arithmetic is done where the view is drawn.** The daemon stores rows;
  the browser filters, sums and sorts them. A view therefore needs no daemon
  once its content is loaded.
- **A file is read through the same gate as `read_file`.** A blocked path is
  refused, and a column's type is inferred: digits with a leading zero (a
  postal code) stay text. `columns` beside `path` sets a label, type or unit.
  A CSV line with more values than the header has names is refused: it is
  most often a number with a comma and no quotes.
- **A view asks nothing of the network.** A picture in a `text` widget is
  shown as its words, and raw HTML is dropped.
- **A view that fails to draw costs the view, not the page.** The apps draw
  it inside a guard and say that a newer app is needed.
- **The panel opens by itself only for a result that arrived live.** A view in
  a conversation read back from history waits for a click on its card.
- **A version is never changed.** `update` adds one; the newest 30 are kept.
  The same content again adds nothing.
- **The tool asks no approval.** It changes no file of the user's and nothing
  outside Borg's own store.

Limits: 5,000 rows and 50 columns per data set, 12 data sets, 40 widgets,
8 filters, 2 MB per version.

## Layout planning

A view the agent gives no `widgets` for is laid out by code
(`crates/cortex/src/artifacts/planner.rs`): headline numbers, a chart over
time, charts by category, the table. Code owns the order, the widths, the
titles and the limits. What it cannot read off the data is what the person
asked to see, and that comes from one of two places:

| Who decides which numbers and splits | When |
|---|---|
| The agent, by writing `widgets` | Always accepted; nothing is planned |
| Fixed rules over the shape of the data | No `widgets`, no decision model |
| A decision model, then the same code | No `widgets`, `decision.provider` set |
| Fixed rules, and the tool's answer says why | The decision model failed, timed out or is not ready |

A decision model (`crates/cortex/src/decision/`) answers small typed
questions with numbers, not prose: a probability, one of a set, a place on a
scale. The planner asks one request of independent questions: how much the
request is about each number column, whether it splits by each other column,
how each number aggregates, and which kind of chart it names. The answers
move the same signals the rules set, and thresholds in the planner decide
what they are worth. No answer can make a view fail: the layout goes through
the same check as one the agent wrote.

Rules:

- **The model sees the request and the shape of the data**: column names,
  types, units and how many values, and three sample values of each column
  a question is about. A column that is a list of names (more than 30
  values) or holds one value is there by its name only. Never the rows.
  Every text value sent is masked for secrets first, a sample before it is
  cut to length. Column names are sent as they are.
- **The request is `intent`, else the title the call gave**, cut at 500
  characters. A call that brings neither is laid out by the rules and
  nothing is sent.
- **It is asked once per request and data shape.** The answers are kept in
  memory (64 plans), so the same request over the same data costs one call.
- **It has its own short time limit** (`decision.timeout_ms`, 3 s, at most
  20 s). A busy provider is retried once, and only when it names a wait of
  2 s or less.
- **What a provider says when it refuses a request goes to the log**, not to
  the agent: the agent is told the status only.
- **`providers.outbound_allowed` off** leaves only a decision model on this
  machine or network. A plain-`http` address is taken only there.
- **Its cost is in the usage log**, under its provider and model.
- **With a decision model set up, the tool's description changes**: the
  agent is told to leave `widgets` out and give `intent`. Without one, or
  with one that lacks its key or its address, it is told to write `widgets`,
  which it does better than the rules.

Providers are rows in `cortex::decision` (`typesafe`, and `custom` for the
same wire format at an address of your own). The apps read them through
`Artifacts.GetDecisionCatalog` and name none themselves. A key is saved by
the apps under the provider's `key_id`, by the TUI in `decision.api_key`, or
read from the provider's environment variable. `custom` is also the name of
a chat provider, so its key is filed as `decision-custom`. `decision.api_key`
is used before the other two and goes to whichever provider is set, so a
change of `decision.provider` clears it; the keys the apps save are filed by
provider and stay.

The thresholds were set by hand against the rules. They have not been tuned
against a real decision model yet.

## Pages

A page is one HTML file the model wrote (`kind: "page"`, stored as
`v<n>.html.pub`). It is code nobody has read, so every surface shows it as
untrusted content. Four things together keep it in:

| What | Where | What it stops |
|---|---|---|
| A frame with no origin: `sandbox` without `allow-same-origin`, popups, top navigation or downloads | `PageFrame` in `packages/ui/src/view/PageFrame.tsx` | Reading the app, its storage and cookies; opening a window; replacing the app; saving a file with no click |
| A content security policy in front of the page | made by `artifacts::page::policy`, sent as `ArtifactContent.policy`, placed by `framedPage` | Every load and every request (script, style, image, font, `fetch`, socket, form post), but for the allowed hosts |
| `frame-src 'none'` on the app's own document | `apps/web/index.html`, `apps/desktop/index.html` | The frame going to an address, which could carry what the page holds |
| A `will-frame-navigate` rule | `apps/desktop/electron/harden.ts` | The same, in the desktop app, where a policy cannot be argued with |

Rules:

- **The policy is made once, in Rust, from the settings of the moment.** The
  apps place it and never write one. A page that arrives with no policy is not
  shown.
- **The policy stands before anything the page wrote**, so no script of the
  page runs ahead of it.
- **A host reaches the policy only if it is a host name.** `parse_hosts`
  refuses anything else when the setting is written, and `policy` drops it
  again when it reads what is stored.
- **A stopped navigation is told to the person.** The browser empties a frame
  whose navigation was refused. The frame then loads a second time, and the
  app says what happened and offers the page again. So that one click does not
  cost the page, the script in front of the page keeps a link click and a
  form post from navigating, and scrolls to a `#place` in the page.
- **A page talks to the app in one way.** `window.borg.send(text)` posts text
  to the frame's parent. The app takes it only from that frame and only while
  the frame holds the keyboard focus, cuts it at 4,000 characters, drops it
  when it starts with `/`, and adds it to the message box. The focus stays in
  the page: with the box in focus, the Enter a person meant for the page
  would send what the page wrote. The same offer twice is one, and a box that
  holds 8,000 characters takes no more. Nothing sends it but the person.
- **A page gets no peer connection and no frame of its own.** The script in
  front of the page takes away the WebRTC objects and takes out each frame
  the page makes before it loads (a frame is a new window with all of those
  objects). See the limits below.
- **The model is told what a page cannot load.** `blocked_loads` names the
  hosts a saved page asks for and the policy refuses, so the model can put
  the code in the page.
- **`edits` change a page in place.** Each `old` must be in the page once;
  otherwise nothing is saved and the fault names the edit.

### Known limits

The policy stops a page from reading anything off the network. It does not
make a page fully silent. Each of these was seen in Chrome on 2026-12-26:

- **Resource hints.** `<link rel="preconnect">` opens a connection to a host
  the page names, and `dns-prefetch` looks the name up. No request and no
  bytes of the page go out, but the page chooses the name, so a name can
  carry a few characters to a name server the writer of the page controls.
  No policy a page can be given stops this.
- **WebRTC.** Chrome does not apply the policy's `webrtc 'block'` rule and
  sends packets to a server the page names. The script in front of the page
  removes the objects and the frames that would bring them back. That stops
  the plain route and the ones tested (a frame in the markup, made by script,
  in a shadow tree made by script, through `innerHTML` and `document.write`).
  It is script against script, so treat it as a barrier with gaps, not as
  the wall the frame and the policy are.

A page holds only what the model wrote into it and what the person types in
it. Do not let a page hold a secret on the strength of "no network".
