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

Turn the feature off in Settings → Advanced → Views, or with
`borg settings set artifacts.enabled false`. Off, the agent has no tool for it
and answers in text.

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
