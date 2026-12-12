# Asking before changes

Borg asks before it does something that writes, deletes or updates. Reading
never asks. You answer in the conversation, and the turn waits for you.

This is on by default. Turn it off in **Settings → Before making changes →
Don't ask**, or:

```bash
borg settings set security.ask_before_changes false
```

With it off, Borg acts on its own, as it did before this setting existed. The
sandbox, the command deny list, the blocked paths and the rate limits apply
either way: asking is your chance to say no to an action that is allowed but
unwanted, not the thing that keeps a bad command from running.

## What you see

A card in the conversation names the action and shows it in full: the command
as it will run, or one line per file a patch adds, edits, deletes or moves.

| Answer | Desktop and web | Terminal | Effect |
|---|---|---|---|
| Allow | **Allow** | `y` | Runs this one action. |
| Allow in this chat | **Allow … in this chat** | `a` | Runs it, and stops asking about that kind of action until the conversation ends. |
| Deny | **Deny** | `n` or `Esc` | Does not run. Borg is told you said no and asks what you want instead. |

A new card takes no answer for its first half second, so a key or click meant
for something else cannot approve it. Stopping the turn while a card is open
also ends the wait, and nothing runs; the card then reads "Not answered".
A card that is waiting shows in every window that has the conversation open,
including one opened or reloaded after Borg asked, and an answer given in one
settles it in all of them. If two windows answer at once, the first answer
counts and both cards show it.

In the terminal:

- Questions are answered one at a time. When helper agents ask at the same
  moment, the next card opens once you answer the one on screen.
- An action too long for the window scrolls with `↑` and `↓`.
- You can still write to Borg while a question is open. A letter that is
  not an answer starts a message, and so does an answer key followed at once
  by another letter: "actually, wait" is a message, not "allow in this chat".
  An answer key on its own counts after a quarter of a second; `Enter` or
  the same key again skips the wait.
- While you have a message typed, your keys go to the message. Send or clear
  it, then answer. `Esc` still denies. Typing `yes`, `no` or `always` and
  pressing `Enter` answers too.

In an editor connected through `borg acp`, the question is the editor's own
permission prompt, with the same three choices.

"Allow in this chat" says what it covers: `cargo test commands`, `file
changes`, `browser actions`. It is remembered in memory only, for that
conversation only. A new conversation, or a restart of Borg, starts from
nothing.

Some actions are asked about every time and never offer it:

- Commands that are hard to undo: `rm`, `git push`, `git reset`, `git clean`,
  `dd`, `kill`, `chmod`, `find -delete`, `kubectl delete`,
  `terraform destroy`, `docker rm`, and anything run through `sudo`. The card
  marks these.
- A file change that deletes a file.
- Commands that write through a redirect (`> file`), and commands Borg cannot
  read with confidence: command substitution, here-documents, subshells.
- Shells, interpreters and remote commands (`bash -c`, `python`, `node`,
  `ssh`), where the first words say nothing about what will happen.
- Commands that set a variable first (`PATH=… make`, `export …`) or pass
  their input to another command (`xargs`): what runs is not what is written.
- Phone calls, new channels and changes to skills.

## What asks and what does not

| Never asks | Asks |
|---|---|
| Reading files, listing folders, searching | Creating, editing, deleting or moving files |
| Web search and fetching a page | Browser clicks, typing, form fills, uploads |
| Read-only commands: `ls`, `cat`, `rg`, `git status`, `git diff`, `git log` … | Every other command |
| Commands that report on the machine: `lsof`, `fdesetup status`, `softwareupdate --list`, `launchctl list`, `systemctl status` … | The same programs when they change it: `launchctl unload`, `systemctl stop` … |
| Listing schedules, subscriptions and meetings | Creating or changing a schedule or subscription |
| Looking at the screen | Clicking and typing on this computer |
| Borg's own notes, goals and helper agents | Tools from connected MCP servers, unless you marked them read-only (`tools.read_only`) |

A command made of several parts (`cd app && npm test`) asks if any part does.
A `#` comment is not a part: it is skipped, and what follows it is judged.
A read-only program asks when it is told to write or run something:
`sed -i`, `sort -o out.txt`, `awk -f script`, `git grep -O`.
Helper agents ask through the conversation that started them, so their
questions arrive in the same place.

Plan mode still comes first: an action Plan mode blocks is refused without a
question.

## When nobody is there to answer

A question needs a person at the conversation. Where there is none, the action
does not run:

- **Scheduled tasks** skip the action and finish the rest. The run's result
  ends with the list of what was not run, so a report that only needed to
  read still arrives. Run the skipped steps from a chat, or turn the setting
  off to let scheduled work make changes.
- **Heartbeat check-ins and subscription runs** stop there. A subscription
  run is recorded as failed, with the reason.
- **Messaging channels, webhooks and the HTTP API** have no buttons. Borg
  skips the action and says in its reply which one needed approval.
- **`borg ask` and `borg send`** print the action that was not run and how
  to approve it. They are run by scripts as much as by people, so they never
  wait for an answer.

If a window has that conversation open when the question comes up, for
example a scheduled task's conversation in the desktop app, the card appears
there and the run waits for the answer instead.

## For developers

The classifier is `crates/cortex/src/approval.rs`; the agent loop asks from
`approval_gate` in `crates/cortex/src/agent/tool_execution.rs`, after the
hook, Plan-mode, repeat, budget and rate checks, on both the one-at-a-time and
the parallel path. The request travels as `AgentEvent::ApprovalRequest` and,
over gRPC, as `AgentEvent.approval_request`; the answer comes back through
`Session.RespondToPrompt` as `true`, `always` or `false`, and every subscriber
then gets `AgentEvent.prompt_resolved`. `Session.Stream` sends a request that
still waits again to a client whose cursor is already past it, so clients
match on `prompt_id`. A reply to a question that is already settled is
refused with `FAILED_PRECONDITION`; the `prompt_resolved` value is the answer
that was applied, and a client shows that one.

The terminal client keeps the questions it is showing in `OpenPrompts`
(`crates/interface/src/daemon_client/event_stream.rs`): a question is handed
to the renderer once however many streams carry it, and another window's
answer closes the renderer's end of it. `borg acp` turns the request into
`session/request_permission` (`ask_permission` in
`crates/interface/src/commands/acp/transport.rs`); an editor that cannot ask
counts as nobody being there.

A question does not outlive the turn that carried it: when the turn ends, the
daemon closes any still open, which is what settles a helper agent's question
that its parent's turn did not wait for.

Turns started inside the daemon (channels, webhooks, scheduled runs) reach
their caller through `bridge_turn` in `crates/borgd/src/session/executor.rs`.
It answers an approval `unavailable` when its own subscription is the only
one on the conversation; the caller still receives a
`prompt_request:approval` notice saying what was asked.

A `PreToolUse` hook ([hooks](hooks.md)) runs before the question and can still
refuse or rewrite a call on its own.
