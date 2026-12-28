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
- In a terminal the transcript names the view and the address a browser on
  this machine opens it at.

- For what charts and tables cannot show (a calculator, a small tool, a game)
  Borg writes a **page**. It opens in the same panel. A button in a page can
  put text in your message box; you send it.

Turn the feature off in Settings → Advanced → Views, or with
`borg settings set artifacts.enabled false`. Off, the agent has no tool for it
and answers in text.

A page cannot reach the internet. To let pages use a site (a script library,
your own API), name it under More options in the same settings page, or with
`borg settings set artifacts.page_allowed_hosts "cdn.example.com"`.

To give a view to someone who has no Borg, open Share on the view: make a
link, or save the view as one file (see "Sharing"). Turn links off in the same
settings page, or with `borg settings set artifacts.sharing_enabled false`.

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

- **A number that only names a thing is never asked about** (a column whose
  name has the word `id`, `key`, `code`, `zip`, `postcode` or `phone`). Asked
  "how many orders", a model takes the order number for the number of
  orders; the rule counts the rows.

The thresholds sit between the answers a real decision model gave to
requests that name a thing and to requests that do not. The requests, and
the content the checks before a share were tried on, are in
`crates/cortex/tests/live_decision.rs`. Run it before a threshold or the
wording of a question is changed:

```sh
BORG_ALLOW_LIVE_TESTS=1 cargo test -p cortex --features live-llm \
    --test live_decision -- --nocapture
```

It needs a key in `TYPESAFE_API_KEY` and is skipped without one. A layout
costs about 1,600 input tokens for a table of seven columns.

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

## Sharing

The owner shares a view; the agent cannot. There is no tool for it, and the
share RPCs are owner calls from the apps.

**What leaves.** One file that stands alone (`artifacts/document.rs`): the
view's data or the page's HTML, the viewer script and its style sheet, and a
policy in a `<meta>` before all of it. The share link serves that file, and
"Save as a file" hands the owner the same file. It asks the daemon for nothing
after it has loaded, so the file works offline and the link shows no more than
the file holds.

- A **view** is drawn by the viewer (`apps/web/src/viewer`, built by
  `vite.viewer.config.ts` into `dist/viewer/` and embedded in `borgd`). Its
  policy is `default-src 'none'` with the viewer script named by its SHA-256
  hash, so no other script in the file runs. A form in it is shown and cannot
  be sent: there is no conversation behind a link. Code in a view's text is
  shown plain: the viewer loads no grammar.
- A **page** goes in the same sandboxed frame the apps use. A `srcdoc` frame
  takes the policy of the document that holds it, so the file carries
  `artifacts::page::policy` and the sites in `artifacts.page_allowed_hosts`,
  with one difference: the file sets its own base address to `about:srcdoc`
  (`page::holder_policy`). A frame with no address reads the base address of
  the document around it, and behind a link that address is the link. With
  the base set, the page reads `about:srcdoc` and no more. A base inside the
  frame would not do: the page could remove it.

**The link.** `GET /a/<token>` on the gateway (`crates/gateway/src/artifacts.rs`).
The token is 32 random bytes, shown once when the link is made; only its
SHA-256 is stored. Nothing else is asked of whoever opens it, so:

- every link that opens nothing gets one answer (404), whatever the reason:
  never made, taken back, run out, the view deleted, or sharing switched off;
- one client address may open 60 links a minute. A request from this machine
  that names no proxy is free, but only while nobody else can reach this
  Borg: a tunnel makes a request from outside come from this machine too;
- the response carries a `sandbox` rule with no `allow-same-origin`. The
  link is served from the address of the web app, and with that rule the
  file has no origin there: it cannot read what the app keeps. The file
  itself may open a link in a new tab; the frame of a page may not;
- the response carries `frame-ancestors 'none'`, `no-store`, `no-referrer` and
  `X-Robots-Tag: noindex`.

A link shows the version that was on screen when it was made. "Show later
versions too" makes one that follows the newest. A link lasts
`artifacts.share_default_expiry_days` (7; `0` is until it is taken back; at
most 365) unless the owner picks otherwise, and a view has at most 20 links
that open. Take a link back in the Share dialog; it stops at once. A link
shows the title its version was saved under, not a later one. A link to a
version that is no longer kept (only the newest 30 are) opens nothing, is not
listed and takes none of the 20 places.

**Where a link starts.** `gateway.public_url`, else the address of a live
tunnel, else this machine (`artifacts::share::reach`). In the last case the
dialog says the link opens on this computer only and offers the file.

**The owner's own address.** `GET /a/o/<id>` opens a view in a browser with no
link made. It answers this machine only. It refuses a peer that is not
loopback, a request with `X-Forwarded-For`, `X-Real-IP` or `Forwarded`, and a
request whose `Host` is not this machine's own name (a page on another site
can point a name of its own at this machine). Not every tunnel marks what it
passes on, so the address answers nobody while this Borg can be reached from
outside (`gateway.public_url` is set or a tunnel is up): make a share link
then. The TUI shows this address under a view the agent built, unless
`gateway.public_url` is set.

**Checks before a view leaves** (`artifacts/checks.rs`). The Share dialog
shows them as a warning; the owner decides. Rules always run: the redactor's
detectors over the content, and for a page the sites it loads from and the
ones the policy will block, every one of them however many the page names. With
a decision model set, three yes/no questions
are added (credentials, personal data, confidential business data). The model
is sent the title and, for a view, the shape of the data (column names, types
and three sample values of a column a question is about) or, for a page, the
first 2,000 characters of its text. Nothing leaves while the checks run, and
the dialog says so when they could not run. The checks warn. The policy is
what holds.

**Hosted.** A hosted Borg serves neither route and refuses the link RPCs:
who may open what there is the front's question. The apps show no link and no
switch for one (`ShareReach.links_offered`). Saving as a file works, with the
same checks before it.

**A password.** The owner can give a link a password in the share dialog. It
is a second thing to know, for a link that may be passed on further than the
owner meant. The dialog shows it once, beside the link; Borg keeps only a
stretched hash (`scrypt`, with its own salt), so it cannot be shown again.

- `GET /a/<token>` on such a link answers a form of ours. It has no script,
  loads nothing and does not name the view. To look at the form is not an
  opening.
- The form sends the password back to the same address (`POST`). The right
  password gets the file, with the same headers as a link with no password.
  Nothing is kept in the browser: no cookie, no session. A new visit asks
  again; a reload offers to send the form again, as a browser does for any
  form.
- One link lets 10 wrong passwords be tried in 10 minutes, whatever number of
  addresses they come from. After that it refuses the right one too, until
  the time has passed. So whoever has the link gets at most 1,440 guesses a
  day, and can keep the link shut to the others who have it. A password
  that is a word is still weak: use a few words.
- The count is kept in memory. A restart of the daemon starts it again.
- "Save as a file" has no password: the file is the content.

**Requests.** The owner can make a link that lets whoever opens it ask for
another layout: a line above the view, "What do you want to see?". It is off
until the owner turns on `artifacts.viewer_requests_enabled`, and it needs a
decision model: fixed rules do not read words. The share dialog then shows
"Let people ask for other layouts" for a view. A page has no layout to plan.

- The viewer sends the words to `POST /a/<token>/plan`
  (`artifacts/requests.rs`). The decision model judges the columns against
  them and the planner composes a layout, as it does for the owner. No chat
  model reads the words and no tool runs. The model is sent the words, the
  column names and three sample values of each column, never the rows.
- The answer is a list of widgets and filters over the data the file
  already holds. The viewer shows it in place of the first layout, with
  "First layout" to go back. Nothing is saved: no version is made.
- The file of such a link differs from every other file in two things. Its
  policy has `connect-src 'self'`, so the viewer (the one script that runs)
  may send to the address the file came from. And it carries a ticket: the
  time it ends (12 hours) and a keyed hash over the link, the version and
  that time. The route wants the ticket back, so a request comes from a file
  this Borg served, of the version the link shows now. A link with a
  password serves that file only after the password. The key is made when
  the daemon starts; a restart ends every ticket, and so does a new version
  behind a link that follows the view. The viewer then says to open the link
  again.
- The ticket is checked first. A request with no good ticket gets the same
  answer from every link that opens, so whoever has a link and not its file
  learns nothing of what the link is.
- A view with no data, or with more than 40 columns, gets no request line:
  the decision model is not asked about it.
- One link takes 20 requests in 10 minutes, whoever sends them, on top of
  the limit for each address, and all links together take 500 a day. That is
  the most a day of strangers can cost in calls to the decision model. The
  counts are kept in memory. A request has at most 200 characters. The same
  words over the same data ask the model once.
- Each request that reaches the model is the owner's cost. It goes in the
  usage log with no conversation.
- A request that gets no layout says so in one line and keeps the view.
  Why the model gave none goes to the daemon's log, not to the stranger.
- A file saved to disk has no request line: it has nobody to ask.
- The answers of the route may be read by any site (the viewer has no
  origin, so the browser treats it as one). They hold a refusal, or a layout
  that a good ticket was shown for.

### Known limits of a shared page

- A page behind a link has what a page in the apps has, and the same gaps
  ("Known limits" above). A page that can name a host for a name lookup can
  pass a few characters that way.
- The base address above keeps the link's address from the page in Chrome
  (tested 2026-12-27). It rests on how the browser gives a frame its base
  address. A browser that does it another way would let a page read the link
  it was opened by, and with a site allowed in `artifacts.page_allowed_hosts`
  send it there. A link can be taken back, shows one version unless it was
  made to follow, and runs out.
- The count of 60 openings a minute is held against the address a proxy
  names. A tunnel that passes raw connections names none, so all its
  visitors share one count.

| Setting | Default | Meaning |
|---|---|---|
| `artifacts.sharing_enabled` | on | Off: no link can be made, and every link made before stops opening until it is on again |
| `artifacts.share_default_expiry_days` | 7 | Days a new link lasts; `0` is until it is taken back |
| `artifacts.viewer_requests_enabled` | off | On: the owner can make a link that lets whoever opens it ask for another layout. Needs a decision model. Off: no link takes a request, also one made before |
