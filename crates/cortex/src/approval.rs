//! Human approval for actions that change something.
//!
//! With `security.ask_before_changes` on (the default), the agent loop stops
//! before a tool call that writes, deletes or updates, and asks the person at
//! the other end. Reading never asks. This module decides which calls need an
//! answer and describes them; the agent loop does the asking.
//!
//! The sandbox, the command deny list and the rate limits stay the security
//! boundary. Approval is a person's chance to say no to an action that is
//! allowed but unwanted, so the classification here leans toward asking: a
//! command this module cannot read is asked about, never waved through.

use std::collections::HashSet;

use serde_json::Value;

use crate::tool::names as tn;

mod protected;

/// The answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Run this one call.
    Allow,
    /// Run it, and stop asking about calls of the same kind for the rest of
    /// the conversation (see [`ApprovalRequest::session_scope`]).
    AllowForSession,
    /// Do not run it.
    Deny,
    /// Nobody is there to answer: an unattended run, a messaging channel, a
    /// one-shot command with no terminal.
    Unavailable,
}

impl ApprovalDecision {
    /// The spelling [`parse`](Self::parse) reads back, as sent over the wire.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Allow => "true",
            Self::AllowForSession => "always",
            Self::Deny => "false",
            Self::Unavailable => "unavailable",
        }
    }

    /// Parse a reply sent over the wire or typed at a prompt.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "y" | "1" | "allow" => Some(Self::Allow),
            "always" | "a" | "session" => Some(Self::AllowForSession),
            "false" | "no" | "n" | "0" | "deny" => Some(Self::Deny),
            "unavailable" => Some(Self::Unavailable),
            _ => None,
        }
    }
}

/// What the agent wants to do, worded for the person who has to decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Name of the tool the call is for.
    pub tool: String,
    /// One sentence naming the action: "Borg wants to run a command".
    pub title: String,
    /// The action itself: the shell command, or one line per file a patch
    /// touches.
    pub detail: String,
    /// What "allow for this chat" would cover, as a phrase that completes
    /// "Allow … in this chat": "cargo test commands", "file changes". `None`
    /// when the action must be asked about every time.
    pub session_scope: Option<String>,
    /// The action can delete data or is otherwise hard to take back.
    pub destructive: bool,
}

/// A call that is waiting for an answer: the request to show, and what to
/// remember if the answer is [`ApprovalDecision::AllowForSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingApproval {
    pub request: ApprovalRequest,
    grant: Option<Grant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Grant {
    /// Shell commands that start with one of these word sequences.
    Shell(Vec<Vec<String>>),
    /// Every later call in this class (see [`tool_class`]).
    Class(String),
}

/// What the person has allowed for the rest of this conversation. Lives on
/// the agent, so it ends with the session and is never written to disk.
#[derive(Debug, Default)]
pub(crate) struct SessionGrants {
    shell: Vec<Vec<String>>,
    classes: HashSet<String>,
}

impl SessionGrants {
    /// Remember the grant that came with `pending`.
    pub(crate) fn allow(&mut self, pending: &PendingApproval) {
        match &pending.grant {
            Some(Grant::Shell(prefixes)) => {
                for prefix in prefixes {
                    if !self.shell.contains(prefix) {
                        self.shell.push(prefix.clone());
                    }
                }
            }
            Some(Grant::Class(class)) => {
                self.classes.insert(class.clone());
            }
            None => {}
        }
    }
}

/// Text the model sees when the person says no.
pub const DENIED_BY_USER: &str = "The user declined this action, so it did not run. Do not retry it and do not look for another way to get the same result. Carry on with any part of the request that does not depend on it, then tell the user it was not done.";

/// Text the model sees when nobody can be asked.
pub const APPROVAL_UNAVAILABLE: &str = "This action needs the user's approval and nobody can give it here, so it did not run. Do not retry it or work around it. Finish what you can without it, and say in your reply which action needed approval.";

/// Tools that only change Borg's own working state — notes, goals, helpers,
/// generated media. They are not what a person means by "changes", and asking
/// about each one would bury the questions that matter.
const INTERNAL_TOOLS: &[&str] = &[
    tn::WRITE_MEMORY,
    tn::ARTIFACT,
    tn::CREATE_GOAL,
    tn::UPDATE_GOAL,
    tn::SPAWN_AGENT,
    tn::SEND_TO_AGENT,
    tn::WAIT_FOR_AGENT,
    tn::CLOSE_AGENT,
    tn::MANAGE_ROLES,
    tn::GENERATE_IMAGE,
    tn::TEXT_TO_SPEECH,
    tn::TRANSCRIBE_AUDIO,
];

/// Decide whether a tool call needs a person's answer. `None` means it runs.
pub(crate) fn required(
    name: &str,
    raw_args: &str,
    grants: &SessionGrants,
) -> Option<PendingApproval> {
    if INTERNAL_TOOLS.contains(&name) {
        return None;
    }
    let args = parse_args(raw_args);
    if name == tn::RUN_SHELL {
        return shell_approval(&args, grants);
    }
    // Judged from the arguments as the executor will read them.
    let unwrapped = args.to_string();
    if !crate::agent::is_mutating_tool_call(name, &unwrapped) || is_read_action(name, &args) {
        return None;
    }
    let patch = PATCH_TOOLS.contains(&name).then(|| patch_changes(&args));
    let (detail, deletes) = match patch {
        Some(Some(changes)) => changes,
        // A patch the applicator cannot read writes nothing; the tool says
        // what is wrong with it, and that is not a question for a person.
        Some(None) => return None,
        None => (tool_detail(&args, raw_args), false),
    };
    let detail = match patch_target(name, &args) {
        Some(target) => format!("{detail}\n(in Borg's {target})"),
        None => detail,
    };
    // A patch that deletes a file is as final as `rm`: asked about every
    // time, whatever was allowed for the chat.
    let destructive = deletes;
    let (class, scope) = if destructive {
        (None, None)
    } else {
        tool_class(name, &args)
    };
    if class.is_some_and(|c| grants.classes.contains(c)) {
        return None;
    }
    Some(PendingApproval {
        request: ApprovalRequest {
            tool: name.to_string(),
            title: tool_title(name, &args),
            detail,
            session_scope: scope,
            destructive,
        },
        grant: class.map(|c| Grant::Class(c.to_string())),
    })
}

/// The title of a [`protected_read`] question. Turning
/// `security.ask_before_changes` off does not stop this one, so a surface
/// that suggests the setting checks for it.
pub const PROTECTED_READ_TITLE: &str = "Borg wants to run a command that reads a private file";

/// How a [`protected_read`] question's detail ends. Surfaces that see only
/// the detail (a scheduled run's list of what it skipped) tell it apart by
/// this, so they do not suggest a setting that would not let it run.
pub const PROTECTED_READ_NOTE: &str = "is kept private: its contents would go to the model";

/// Whether an approval detail is a [`protected_read`] question's.
pub fn is_protected_read(detail: &str) -> bool {
    detail.contains(PROTECTED_READ_NOTE)
}

/// A shell command that names a file Borg keeps from the model (the
/// blocklist, or Borg's own control-plane data): asked about every time, with
/// no "allow for this chat", whatever `security.ask_before_changes` says.
/// Outside editor sessions the shell is not sandboxed, so this question is
/// what stands between `cat ~/.ssh/id_rsa` and the model provider. Where
/// nobody can answer, the command does not run. See [`protected`].
pub(crate) fn protected_read(
    name: &str,
    raw_args: &str,
    security: &crate::config::SecurityConfig,
    cwd: Option<&std::path::Path>,
) -> Option<PendingApproval> {
    let args = parse_args(raw_args);
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    // Every shell line the call hands over: a command, the text typed into a
    // running shell session, or a scheduled task's commands, whose output is
    // put in front of the model when it fires.
    let commands: Vec<&str> = match name {
        tn::RUN_SHELL => match text("action").unwrap_or("run") {
            "write_stdin" => text("stdin").into_iter().collect(),
            "run" | "start" => text("command").into_iter().collect(),
            _ => Vec::new(),
        },
        // `manage_tasks` and `manage_cron` are aliases the executor still
        // dispatches, so they carry the same commands.
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON => ["pre_run_command", "command"]
            .into_iter()
            .filter_map(text)
            .collect(),
        _ => return None,
    };
    // A scheduled command runs where the task says (`pre_run_cwd`), else in
    // the home folder, not in this chat's folder.
    let home = dirs::home_dir();
    let (workdir, cwd) = match name {
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON => (text("pre_run_cwd"), home.as_deref()),
        _ => (text("workdir"), cwd),
    };
    let (command, path) = commands.into_iter().find_map(|command| {
        protected::named_protected_path(
            command,
            workdir,
            cwd,
            &security.blocked_paths,
            &security.allowed_paths,
        )
        .map(|path| (command, path))
    })?;
    let place = match workdir {
        Some(dir) if !dir.trim().is_empty() => format!("\n(in {dir})"),
        _ => String::new(),
    };
    // `rm -rf ~/.ssh` is both: keep the warning that it may be hard to undo.
    let destructive = required(name, raw_args, &SessionGrants::default())
        .is_some_and(|pending| pending.request.destructive);
    Some(PendingApproval {
        request: ApprovalRequest {
            tool: name.to_string(),
            title: PROTECTED_READ_TITLE.to_string(),
            detail: format!("{command}{place}\n({path} {PROTECTED_READ_NOTE})"),
            session_scope: None,
            destructive,
        },
        grant: None,
    })
}

/// The arguments as the executor reads them. Some models send the whole
/// object encoded a second time, as a JSON string; the executor unwraps that
/// and runs the call, so judging the string would judge nothing.
pub(crate) fn parse_args(raw_args: &str) -> Value {
    match serde_json::from_str(raw_args) {
        Ok(Value::String(inner)) => match serde_json::from_str(&inner) {
            Ok(object @ Value::Object(_)) => object,
            _ => Value::String(inner),
        },
        Ok(value) => value,
        Err(_) => Value::Null,
    }
}

/// Where an `apply_patch` call lands when it is not the working folder:
/// `skills` or `channels`, Borg's own folders of things it can run.
fn patch_target<'a>(name: &str, args: &'a Value) -> Option<&'a str> {
    if name != tn::APPLY_PATCH {
        return None;
    }
    match args.get("target").and_then(Value::as_str) {
        Some(target @ ("skills" | "channels")) => Some(target),
        _ => None,
    }
}

/// Tools whose `patch` argument goes to the patch applicator.
const PATCH_TOOLS: &[&str] = &[tn::APPLY_PATCH, tn::APPLY_SKILL_PATCH, tn::CREATE_CHANNEL];

/// One line per file a patch touches ("Add notes.md", "Edit src/main.rs",
/// "Delete old.txt", "Move a.rs to b.rs"), and whether it deletes any.
///
/// Read with the applicator's own parser, which also takes unified diffs: a
/// scan for the DSL's markers would report "touches nothing" for those.
/// `None` when the patch does not parse.
fn patch_changes(args: &Value) -> Option<(String, bool)> {
    use coding::parser::PatchOperation;
    let text = args.get("patch").and_then(Value::as_str)?;
    let patch = coding::parser::parse_patch_with_mode(text, coding::ParseMode::Lenient).ok()?;
    let mut deletes = false;
    let lines: Vec<String> = patch
        .operations
        .iter()
        .map(|op| match op {
            PatchOperation::AddFile { path, .. } => format!("Add {path}"),
            PatchOperation::UpdateFile {
                path,
                move_to: Some(to),
                ..
            } => format!("Move {path} to {to}"),
            PatchOperation::UpdateFile { path, .. } => format!("Edit {path}"),
            PatchOperation::DeleteFile { path } => {
                deletes = true;
                format!("Delete {path}")
            }
        })
        .collect();
    Some((lines.join("\n"), deletes))
}

/// Actions of otherwise-mutating tools that change nothing. The Plan-mode
/// allowlist treats these tools as a whole; approval looks one level deeper so
/// that listing schedules or reading a page does not ask.
fn is_read_action(name: &str, args: &Value) -> bool {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    match name {
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON => {
            matches!(action, "list" | "get" | "runs")
        }
        tn::PHONE_CALL => matches!(action, "status" | "hang_up"),
        // The actions that look or move around. Anything else acts on the
        // page, and an action added later asks until it is listed here.
        tn::BROWSER => match action {
            "navigate" | "new_tab" | "screenshot" | "get_text" | "hover" | "resize"
            | "list_tabs" | "switch_tab" | "close_tab" | "get_console_logs" | "back"
            | "forward" | "scroll" | "snapshot" | "get_images" => true,
            // Waiting on a JavaScript condition runs that JavaScript in the page.
            "wait" => args.get("condition").and_then(Value::as_str) != Some("js"),
            _ => false,
        },
        _ => false,
    }
}

/// The grant class a tool belongs to and the phrase that names it. A tool with
/// no class is asked about every time.
fn tool_class<'a>(name: &'a str, args: &Value) -> (Option<&'a str>, Option<String>) {
    match name {
        // A skill or a channel is something Borg can run later. Allowing
        // file changes in the working folder does not cover writing one.
        tn::APPLY_PATCH if patch_target(name, args).is_some() => (None, None),
        tn::APPLY_PATCH => (Some("edit"), Some("file changes".into())),
        tn::APPLY_SKILL_PATCH | tn::CREATE_CHANNEL => (None, None),
        tn::BROWSER => (Some("browser"), Some("browser actions".into())),
        tn::COMPUTER_USE => (Some("computer"), Some("control of this computer".into())),
        // A job that runs a shell command, and running any job now, do what
        // a command does without passing through the command check.
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON
            if schedule_runs_something(name, args) =>
        {
            (None, None)
        }
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON => {
            (Some("schedule"), Some("schedule changes".into()))
        }
        tn::PHONE_CALL => (None, None),
        tn::SUBSCRIBE => (Some("subscribe"), Some("subscription changes".into())),
        _ => (Some(name), Some(display_name(name))),
    }
}

fn schedule_runs_something(name: &str, args: &Value) -> bool {
    name == tn::MANAGE_CRON
        || args.get("action").and_then(Value::as_str) == Some("run_now")
        || args.get("type").and_then(Value::as_str) == Some("command")
        || args.get("command").is_some()
}

/// A tool name a person can read: `mcp_jira_create_issue` → "jira create issue".
fn display_name(name: &str) -> String {
    name.strip_prefix("mcp_").unwrap_or(name).replace('_', " ")
}

fn tool_title(name: &str, args: &Value) -> String {
    match name {
        tn::APPLY_PATCH => match patch_target(name, args) {
            Some("skills") => "Borg wants to change a skill".into(),
            Some(_) => "Borg wants to add a channel".into(),
            None => "Borg wants to change files".into(),
        },
        tn::APPLY_SKILL_PATCH => "Borg wants to change a skill".into(),
        tn::CREATE_CHANNEL => "Borg wants to add a channel".into(),
        tn::BROWSER => "Borg wants to act in the browser".into(),
        tn::COMPUTER_USE => "Borg wants to control this computer".into(),
        tn::SCHEDULE | tn::MANAGE_TASKS | tn::MANAGE_CRON => {
            "Borg wants to change a schedule".into()
        }
        tn::SUBSCRIBE => "Borg wants to change a subscription".into(),
        tn::PHONE_CALL => "Borg wants to make a phone call".into(),
        _ => format!("Borg wants to use {}", display_name(name)),
    }
}

/// Longest detail shown for a call whose arguments are not an object.
const MAX_DETAIL_CHARS: usize = 600;
/// Longest single argument shown. Each is cut on its own, so one long value
/// (a file's content) cannot push the ones that say where it goes off the card.
const MAX_VALUE_CHARS: usize = 300;

fn tool_detail(args: &Value, raw_args: &str) -> String {
    #[allow(clippy::let_and_return)]
    let text = match args {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| {
                let shown = match value {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("{key}: {}", cut(&shown, MAX_VALUE_CHARS))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => cut(raw_args, MAX_DETAIL_CHARS),
    };
    text
}

fn cut(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}…")
}

// ---------------------------------------------------------------------------
// Shell commands
// ---------------------------------------------------------------------------

fn shell_approval(args: &Value, grants: &SessionGrants) -> Option<PendingApproval> {
    // The executor reads `command`, `workdir`, `tty` and `timeout_ms` and
    // nothing else, so a call is judged by its command whatever other fields
    // say it is. One with no command does not parse and never runs.
    let command = args.get("command").and_then(Value::as_str)?;
    let verdict = judge_command(command, grants);
    if verdict.asks.is_empty() && !verdict.unreadable {
        return None;
    }
    let prefixes = verdict.grantable_prefixes();
    // Where it runs is part of what is being allowed.
    let detail = match args.get("workdir").and_then(Value::as_str) {
        Some(dir) if !dir.trim().is_empty() => format!("{command}\n(in {dir})"),
        _ => command.to_string(),
    };
    Some(PendingApproval {
        request: ApprovalRequest {
            tool: tn::RUN_SHELL.to_string(),
            title: "Borg wants to run a command".to_string(),
            detail,
            session_scope: prefixes.as_deref().map(scope_label),
            destructive: verdict.destructive,
        },
        grant: prefixes.map(Grant::Shell),
    })
}

/// Most prefixes one "allow for this chat" answer may cover. Past this the
/// button could not say what it grants in a line a person would read.
const MAX_GRANT_PREFIXES: usize = 3;

fn scope_label(prefixes: &[Vec<String>]) -> String {
    let names: Vec<String> = prefixes.iter().map(|p| p.join(" ")).collect();
    let joined = match names.as_slice() {
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
        [] => String::new(),
    };
    format!("{joined} commands")
}

#[derive(Debug, Default)]
struct Verdict {
    /// One entry per simple command that needs an answer: the prefix a grant
    /// would cover, or `None` when it has to be asked about every time.
    asks: Vec<Option<Vec<String>>>,
    destructive: bool,
    /// The command uses shell syntax this module does not follow.
    unreadable: bool,
}

impl Verdict {
    fn grantable_prefixes(&self) -> Option<Vec<Vec<String>>> {
        if self.unreadable || self.destructive || self.asks.is_empty() {
            return None;
        }
        let mut out: Vec<Vec<String>> = Vec::new();
        for ask in &self.asks {
            let prefix = ask.as_ref()?;
            if !out.contains(prefix) {
                out.push(prefix.clone());
            }
        }
        (out.len() <= MAX_GRANT_PREFIXES).then_some(out)
    }
}

fn judge_command(command: &str, grants: &SessionGrants) -> Verdict {
    let mut verdict = Verdict::default();
    let Some(simples) = split_command(command) else {
        verdict.unreadable = true;
        return verdict;
    };
    for simple in simples {
        let Simple { mut words, writes } = simple;
        let Wrapped {
            privileged,
            assigns,
        } = strip_wrappers(&mut words);
        if privileged {
            verdict.destructive = true;
            verdict.asks.push(None);
            continue;
        }
        let Some((verb, rest)) = words.split_first() else {
            // Only assignments or a bare wrapper (`FOO=1`, `env`). A variable
            // set here is seen by every command after it on the line.
            if writes || assigns {
                verdict.asks.push(None);
            }
            continue;
        };
        let verb = verb_name(verb);
        if assigns {
            // `PATH=…`, `GIT_EXTERNAL_DIFF=…`, `PAGER=…`: a variable can make
            // a program that only reads run another one. The words after it
            // no longer say what will happen, so no grant covers this.
            verdict.destructive |= is_destructive(&verb, rest);
            verdict.asks.push(None);
            continue;
        }
        if writes {
            verdict.destructive |= is_destructive(&verb, rest);
            verdict.asks.push(None);
            continue;
        }
        if is_read_only(&verb, rest) {
            continue;
        }
        if is_destructive(&verb, rest) {
            verdict.destructive = true;
            verdict.asks.push(None);
            continue;
        }
        let prefix = grant_prefix(&verb, rest);
        if prefix.as_ref().is_some_and(|p| grants.shell.contains(p)) {
            continue;
        }
        verdict.asks.push(prefix);
    }
    verdict
}

/// One command between `;`, `&&`, `||`, `|`, `&` and newlines: its words with
/// quotes removed, and whether it redirects output into a file.
#[derive(Debug, PartialEq, Eq)]
struct Simple {
    words: Vec<String>,
    writes: bool,
}

/// Split a shell string into simple commands, honouring quotes. `None` when it
/// uses syntax that hides what runs — command or process substitution, a
/// subshell, a heredoc, an unclosed quote — so the caller asks about the whole
/// command instead of guessing.
// The last `end_command!` resets `writes` for a command that never comes.
#[allow(unused_assignments)]
fn split_command(command: &str) -> Option<Vec<Simple>> {
    #[derive(PartialEq)]
    enum Pending {
        None,
        /// The next word is the target of a redirect that writes.
        WriteTarget {
            dup: bool,
        },
        /// The next word is the source of `<`.
        ReadSource,
    }

    let mut simples = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut writes = false;
    let mut word = String::new();
    let mut in_word = false;
    let mut pending = Pending::None;
    let mut chars = command.chars().peekable();

    // Finish the word being read: a redirect target is judged and dropped,
    // anything else joins the command.
    macro_rules! end_word {
        () => {
            if in_word {
                match std::mem::replace(&mut pending, Pending::None) {
                    Pending::WriteTarget { dup } => {
                        let is_fd = !word.is_empty()
                            && word.chars().all(|c| c.is_ascii_digit() || c == '-');
                        if !(word == "/dev/null" || (dup && is_fd)) {
                            writes = true;
                        }
                    }
                    Pending::ReadSource => {}
                    Pending::None => words.push(std::mem::take(&mut word)),
                }
                word.clear();
                in_word = false;
            }
        };
    }
    macro_rules! end_command {
        () => {
            end_word!();
            if pending != Pending::None {
                // A redirect with no target: not something to reason about.
                return None;
            }
            if !words.is_empty() || writes {
                simples.push(Simple {
                    words: std::mem::take(&mut words),
                    writes,
                });
            }
            writes = false;
        };
    }

    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // A backslash-newline is a line continuation; otherwise the
                // next character is literal.
                match chars.next() {
                    Some('\n') => {}
                    Some(next) => {
                        word.push(next);
                        in_word = true;
                    }
                    None => return None,
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => word.push(ch),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => word.push(chars.next()?),
                        Some('`') => return None,
                        Some('$') if chars.peek() == Some(&'(') => return None,
                        Some(ch) => word.push(ch),
                        None => return None,
                    }
                }
            }
            '`' | '(' | ')' => return None,
            '$' if chars.peek() == Some(&'(') => return None,
            // `$'…'` and `$"…"` quote by other rules than the ones above:
            // `$'\''` is one quote character, and reading it as plain quotes
            // pairs them up differently from the shell.
            '$' if matches!(chars.peek(), Some('\'' | '"')) => return None,
            '\n' | ';' => {
                end_command!();
            }
            '|' => {
                // `|`, `||` and `|&` all end the command.
                if matches!(chars.peek(), Some('|' | '&')) {
                    chars.next();
                }
                end_command!();
            }
            '&' => match chars.peek() {
                Some('&') => {
                    chars.next();
                    end_command!();
                }
                // `&>file` and `&>>file` send both streams to a file.
                Some('>') => {
                    chars.next();
                    if chars.peek() == Some(&'>') {
                        chars.next();
                    }
                    end_word!();
                    pending = Pending::WriteTarget { dup: false };
                }
                _ => {
                    end_command!();
                }
            },
            '>' => {
                // `2>` names a descriptor, which is not a word of the command.
                if in_word && word.chars().all(|ch| ch.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    end_word!();
                }
                let mut dup = false;
                while let Some(next) = chars.peek() {
                    match next {
                        '>' | '|' => {
                            chars.next();
                        }
                        '&' => {
                            dup = true;
                            chars.next();
                        }
                        _ => break,
                    }
                }
                pending = Pending::WriteTarget { dup };
            }
            '<' => {
                // `<<` is a heredoc and `<(` a process substitution.
                if matches!(chars.peek(), Some('<' | '(')) {
                    return None;
                }
                if in_word && word.chars().all(|ch| ch.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    end_word!();
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                pending = Pending::ReadSource;
            }
            // `#` where a word would start comments out the rest of the line,
            // as it does for the shell. Inside a word (`$#`, `a#b`) it is text.
            '#' if !in_word => {
                while chars.peek().is_some_and(|next| *next != '\n') {
                    chars.next();
                }
            }
            c if c.is_whitespace() => {
                end_word!();
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    end_command!();
    Some(simples)
}

/// Wrappers that run the command after them unchanged in what it does.
const WRAPPERS: &[&str] = &["env", "nice", "nohup", "time", "timeout", "exec", "stdbuf"];
/// Wrappers that run the command as someone else.
const PRIVILEGE_WRAPPERS: &[&str] = &["sudo", "doas", "su"];

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// What stood in front of a command.
struct Wrapped {
    /// It runs as someone else.
    privileged: bool,
    /// It sets a variable, on its own or through `env`.
    assigns: bool,
}

/// Drop leading `VAR=value` assignments and wrappers so the command that runs
/// is the first word, and report what was dropped.
fn strip_wrappers(words: &mut Vec<String>) -> Wrapped {
    let mut assigns = false;
    loop {
        let Some(first) = words.first() else {
            return Wrapped {
                privileged: false,
                assigns,
            };
        };
        if is_assignment(first) {
            assigns = true;
            words.remove(0);
            continue;
        }
        let name = verb_name(first);
        if PRIVILEGE_WRAPPERS.contains(&name.as_str()) {
            return Wrapped {
                privileged: true,
                assigns,
            };
        }
        if !WRAPPERS.contains(&name.as_str()) {
            return Wrapped {
                privileged: false,
                assigns,
            };
        }
        words.remove(0);
        // The wrapper's own options, assignments and counts (`timeout 5`,
        // `nice -n 1`, `env -i A=b`).
        while let Some(next) = words.first() {
            let numeric = next.chars().next().is_some_and(|c| c.is_ascii_digit());
            assigns |= is_assignment(next);
            if next.starts_with('-') || is_assignment(next) || numeric {
                words.remove(0);
            } else {
                break;
            }
        }
    }
}

/// Directories whose programs are the system's own, so `/usr/bin/ls` is `ls`.
const STANDARD_BIN_DIRS: &[&str] = &[
    "/bin/",
    "/usr/bin/",
    "/usr/local/bin/",
    "/opt/homebrew/bin/",
    "/sbin/",
    "/usr/sbin/",
];

/// The name a command is judged by. A program from a standard directory is
/// its base name; any other path stays whole, so `./rm` is never taken for
/// `rm` and a grant for `git` does not cover `/tmp/x/git`.
fn verb_name(word: &str) -> String {
    for dir in STANDARD_BIN_DIRS {
        if let Some(base) = word.strip_prefix(dir) {
            if !base.contains('/') {
                return base.to_ascii_lowercase();
            }
        }
    }
    if word.contains('/') {
        return word.to_string();
    }
    word.to_ascii_lowercase()
}

/// Programs that only read, whatever their arguments.
const READ_ONLY_VERBS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "pwd",
    "echo",
    "printf",
    "grep",
    "egrep",
    "fgrep",
    "ag",
    "which",
    "whereis",
    "type",
    "whoami",
    "id",
    "hostname",
    "uname",
    "cal",
    "uptime",
    "df",
    "du",
    "ps",
    "printenv",
    "stat",
    "file",
    "diff",
    "cmp",
    "comm",
    "cut",
    "tr",
    "nl",
    "tac",
    "rev",
    "column",
    "fold",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "md5",
    "md5sum",
    "shasum",
    "sha1sum",
    "sha256sum",
    "cksum",
    "jq",
    "test",
    "[",
    "[[",
    "true",
    "false",
    "sleep",
    "seq",
    "strings",
    "hexdump",
    "od",
    "sw_vers",
    "nproc",
    "cd",
    "pushd",
    "popd",
    ":",
];

fn has_flag(args: &[String], flags: &[&str]) -> bool {
    args.iter().any(|a| {
        flags.iter().any(|f| {
            a == f || (f.starts_with("--") && a.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
        })
    })
}

fn is_read_only(verb: &str, args: &[String]) -> bool {
    if READ_ONLY_VERBS.contains(&verb) {
        return true;
    }
    // Asking a program what it is changes nothing.
    if let [only] = args {
        if matches!(only.as_str(), "--version" | "--help" | "-V") && !verb.contains('/') {
            return true;
        }
    }
    match verb {
        "find" => !has_flag(
            args,
            &[
                "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf",
                "-fls",
            ],
        ),
        "rg" => !has_flag(args, &["--pre"]),
        "fd" => !has_flag(args, &["-x", "--exec", "-X", "--exec-batch"]),
        // `-o file`, `-ofile`, `-uo file`, `--output=file`.
        "sort" => !args.iter().any(|a| {
            a.starts_with("--output")
                || (a.starts_with('-') && !a.starts_with("--") && a.contains('o'))
        }),
        // A second file name is where the result is written.
        "uniq" => args.iter().filter(|a| !a.starts_with('-')).count() <= 1,
        "tree" => !has_flag(args, &["-o"]),
        "date" => !has_flag(args, &["-s", "--set"]),
        "xxd" => {
            !args.iter().any(|a| a.starts_with("-r"))
                && args.iter().filter(|a| !a.starts_with('-')).count() <= 1
        }
        "yq" => !has_flag(args, &["-i", "--inplace"]),
        // sed can write files (`w`) and run commands (`e`) from its script,
        // so only the form that prints a range of lines passes.
        "sed" => sed_only_prints(args),
        // awk can run commands and write files from inside its program. `||`
        // is its "or"; a lone `|` pipes into a command.
        "awk" => !args.iter().any(|a| {
            a.contains("system")
                || a.contains('>')
                || a.replace("||", "").contains('|')
                || a == "-i"
                || a.starts_with("-f")
                || a.starts_with("--file")
        }),
        "git" => git_is_read_only(args),
        // `command -v git` asks where a program is; `command git …` runs it.
        "command" => matches!(args.first().map(String::as_str), Some("-v" | "-V")),
        _ => reports_system_state(verb, args),
    }
}

/// `sed -n '<lines>p' [file…]`: the script is one print command behind an
/// address made of line numbers, `$` and `/pattern/`.
fn sed_only_prints(args: &[String]) -> bool {
    let mut script = None;
    let mut quiet = false;
    for arg in args {
        match arg.as_str() {
            "-n" => quiet = true,
            "-E" | "-r" => {}
            flag if flag.starts_with('-') => return false,
            _ if script.is_none() => script = Some(arg.as_str()),
            _ => {}
        }
    }
    let Some(address) = script.and_then(|s| s.strip_suffix('p')) else {
        return false;
    };
    let mut rest = address;
    for part in 0..2 {
        if rest.is_empty() {
            break;
        }
        if part == 1 {
            let Some(after) = rest.strip_prefix(',') else {
                return false;
            };
            rest = after;
        }
        rest = if let Some(after) = rest.strip_prefix('$') {
            after
        } else if let Some(body) = rest.strip_prefix('/') {
            match body.find('/') {
                Some(end) if !body[..end].contains('\n') => &body[end + 1..],
                _ => return false,
            }
        } else {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            if digits == 0 {
                return false;
            }
            &rest[digits..]
        };
    }
    quiet && rest.is_empty()
}

/// The firewall tool has no home in a standard directory.
const MACOS_FIREWALL_TOOL: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";

/// What a look at the machine reads: open sockets, disk encryption, pending
/// updates, services. Most of these programs can change that state too, so
/// only the forms that report it pass.
fn reports_system_state(verb: &str, args: &[String]) -> bool {
    let first = args.first().map(String::as_str);
    match verb {
        "lsof" | "netstat" | "system_profiler" | "who" | "w" | "last" | "groups" => true,
        "defaults" => matches!(first, Some("read" | "read-type" | "domains" | "find")),
        "pmset" => first == Some("-g"),
        "sysctl" => !args.iter().any(|a| a == "-w" || a.contains('=')),
        "scutil" => matches!(first, Some("--get" | "--dns" | "--proxy")),
        "fdesetup" => matches!(first, Some("status" | "isactive")),
        "csrutil" => first == Some("status"),
        "spctl" => first == Some("--status"),
        "softwareupdate" => {
            first.is_some()
                && args
                    .iter()
                    .all(|a| matches!(a.as_str(), "-l" | "--list" | "--history" | "--no-scan"))
        }
        "diskutil" => {
            matches!(first, Some("list" | "info"))
                || (first == Some("apfs") && args.get(1).map(String::as_str) == Some("list"))
        }
        "launchctl" => matches!(first, Some("list" | "print" | "print-disabled" | "blame")),
        "systemctl" => matches!(
            args.iter()
                .map(String::as_str)
                .find(|a| !a.starts_with('-')),
            Some(
                "status"
                    | "show"
                    | "cat"
                    | "is-active"
                    | "is-enabled"
                    | "is-failed"
                    | "list-units"
                    | "list-unit-files"
                    | "list-timers"
                    | "list-sockets"
            )
        ),
        MACOS_FIREWALL_TOOL => first.is_some() && args.iter().all(|a| a.starts_with("--get")),
        _ => false,
    }
}

/// The git subcommand and the arguments after it, past `-C <dir>` and
/// `--no-pager`. `None` when another global option comes first: `-c` can
/// define an alias that runs anything.
fn git_subcommand(args: &[String]) -> Option<(&str, &[String])> {
    let mut i = 0;
    loop {
        match args.get(i)?.as_str() {
            "-C" => i += 2,
            "--no-pager" => i += 1,
            flag if flag.starts_with('-') => return None,
            sub => return Some((sub, &args[i + 1..])),
        }
    }
}

fn git_is_read_only(args: &[String]) -> bool {
    let Some((sub, rest)) = git_subcommand(args) else {
        return false;
    };
    if rest
        .iter()
        .any(|a| a.starts_with("--output") || a == "--ext-diff")
        // `git grep -O<cmd>` opens the matches in a program of the caller's choosing.
        || (sub == "grep"
            && rest
                .iter()
                .any(|a| a.starts_with("-O") || a.starts_with("--open-files-in-pager")))
    {
        return false;
    }
    let first = rest.first().map(String::as_str);
    match sub {
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "ls-files" | "ls-tree"
        | "describe" | "shortlog" | "grep" | "cat-file" | "merge-base" | "rev-list"
        | "show-ref" | "whatchanged" | "name-rev" | "count-objects" | "check-ignore"
        | "version" | "help" => true,
        "branch" => rest.iter().all(|a| {
            matches!(
                a.as_str(),
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--list"
                    | "-l"
                    | "--show-current"
                    | "--no-color"
            )
        }),
        "remote" => matches!(first, None | Some("-v" | "--verbose" | "show" | "get-url")),
        "tag" => matches!(first, None | Some("-l" | "--list")),
        "stash" => matches!(first, Some("list" | "show")),
        "config" => matches!(
            first,
            Some("--get" | "--get-all" | "--get-regexp" | "--list" | "-l")
        ),
        "worktree" => first == Some("list"),
        "submodule" => matches!(first, None | Some("status")),
        "reflog" => matches!(first, None | Some("show")),
        _ => false,
    }
}

/// Programs that delete, overwrite in place, stop other programs or change
/// who may touch a file. Asked about every time.
const DESTRUCTIVE_VERBS: &[&str] = &[
    "rm", "rmdir", "unlink", "shred", "dd", "truncate", "kill", "pkill", "killall", "chmod",
    "chown", "chgrp", "shutdown", "reboot", "halt", "diskutil", "mkfs",
];

fn is_destructive(verb: &str, args: &[String]) -> bool {
    if DESTRUCTIVE_VERBS.contains(&verb) || verb.starts_with("mkfs.") {
        return true;
    }
    let sub = match verb {
        "git" => git_subcommand(args).map(|(sub, _)| sub),
        _ => args.first().map(String::as_str),
    };
    if verb == "find" && has_flag(args, &["-delete"]) {
        return true;
    }
    matches!(
        (verb, sub),
        ("git", Some("push" | "reset" | "clean"))
            | ("kubectl", Some("delete"))
            | ("terraform", Some("destroy"))
            | ("docker", Some("rm" | "rmi" | "prune"))
    )
}

/// Programs whose first argument names what they do, so a grant covers
/// `cargo test` and not all of `cargo`.
const SUBCOMMAND_TOOLS: &[&str] = &[
    "git",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "npx",
    "bunx",
    "go",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "brew",
    "docker",
    "kubectl",
    "helm",
    "terraform",
    "gh",
    "just",
    "make",
    "rustup",
    "deno",
    "dotnet",
    "gradle",
    "mvn",
    "apt",
    "apt-get",
    "dnf",
    "yum",
    "systemctl",
    "launchctl",
];

fn is_plain_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | ':'))
        && !word.starts_with('-')
}

/// Shell keywords and programs that run whatever text they are handed.
/// "Allow bash commands" would allow everything, so these are never a class.
/// `find`, `fd` and `awk` reach here only with a flag that runs or deletes.
const NEVER_GRANTED: &[&str] = &[
    "for",
    "while",
    "until",
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "do",
    "done",
    "case",
    "esac",
    "function",
    "select",
    "eval",
    "source",
    ".",
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "command",
    "xargs",
    "export",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
    "php",
    "osascript",
    "ssh",
    // Borg's own control plane: "Allow borg commands" would let the agent
    // run `borg settings set security.ask_before_changes false` and stop
    // asking about everything else.
    "borg",
    "find",
    "fd",
    "awk",
];

/// The words a grant for this command would cover, or `None` when the command
/// is not one a person could sensibly allow as a class.
fn grant_prefix(verb: &str, args: &[String]) -> Option<Vec<String>> {
    // A program named by path is granted as that exact path, unless it is
    // one that is never granted (`~/.cargo/bin/borg` is still Borg).
    // Lowercased: macOS volumes are case-insensitive, so `~/bin/BORG` is Borg.
    let base = verb.rsplit('/').next().unwrap_or(verb).to_ascii_lowercase();
    if NEVER_GRANTED.contains(&base.as_str()) || (!verb.contains('/') && !is_plain_word(verb)) {
        return None;
    }
    if !SUBCOMMAND_TOOLS.contains(&verb) {
        return Some(vec![verb.to_string()]);
    }
    let sub = match verb {
        "git" => git_subcommand(args)?.0,
        _ => args.first()?.as_str(),
    };
    is_plain_word(sub).then(|| vec![verb.to_string(), sub.to_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(command: &str) -> Option<PendingApproval> {
        shell_with(command, &SessionGrants::default())
    }

    fn shell_with(command: &str, grants: &SessionGrants) -> Option<PendingApproval> {
        let args = serde_json::json!({ "command": command }).to_string();
        required(tn::RUN_SHELL, &args, grants)
    }

    /// Every way a call hands the shell a line that reads a private file is
    /// asked about; the lines that carry no command are not.
    #[test]
    fn a_private_read_is_found_wherever_the_call_carries_a_shell_line() {
        let security = crate::config::SecurityConfig::default();
        let ask = |tool: &str, args: serde_json::Value| {
            protected_read(tool, &args.to_string(), &security, None)
        };
        let key = "cat ~/.ssh/id_rsa";
        for (tool, args) in [
            (tn::RUN_SHELL, serde_json::json!({ "command": key })),
            (
                tn::RUN_SHELL,
                serde_json::json!({ "action": "start", "command": key }),
            ),
            (
                tn::RUN_SHELL,
                serde_json::json!({ "action": "write_stdin", "session_id": "sh-1", "stdin": format!("{key}\n") }),
            ),
            (
                tn::SCHEDULE,
                serde_json::json!({ "action": "create", "type": "prompt", "pre_run_command": key, "prompt": "summarize" }),
            ),
            (
                tn::SCHEDULE,
                serde_json::json!({ "action": "create", "type": "command", "command": key }),
            ),
            // Run in `pre_run_cwd`, so a relative name is placed there.
            (
                tn::SCHEDULE,
                serde_json::json!({ "action": "create", "type": "prompt", "pre_run_cwd": "~/.aws", "pre_run_command": "cat config" }),
            ),
            // The aliases the executor still dispatches carry the same lines.
            (
                tn::MANAGE_CRON,
                serde_json::json!({ "action": "create", "command": key }),
            ),
            (
                tn::MANAGE_TASKS,
                serde_json::json!({ "action": "create", "type": "prompt", "pre_run_command": key, "prompt": "summarize" }),
            ),
        ] {
            let pending = ask(tool, args.clone()).unwrap_or_else(|| panic!("{args}"));
            assert_eq!(pending.request.title, PROTECTED_READ_TITLE);
            assert_eq!(pending.request.tool, tool);
            assert!(pending.grant.is_none(), "{args}");
        }
        for (tool, args) in [
            (
                tn::RUN_SHELL,
                serde_json::json!({ "action": "poll", "session_id": "sh-1" }),
            ),
            (
                tn::RUN_SHELL,
                serde_json::json!({ "action": "write_stdin", "session_id": "sh-1", "stdin": "ls\n" }),
            ),
            (
                tn::SCHEDULE,
                serde_json::json!({ "action": "create", "type": "prompt", "prompt": "cat ~/.ssh/id_rsa" }),
            ),
            (
                tn::READ_FILE,
                serde_json::json!({ "path": "~/.ssh/id_rsa" }),
            ),
        ] {
            assert!(ask(tool, args.clone()).is_none(), "{args}");
        }
    }

    /// Deleting a private file is still a deletion: the question keeps the
    /// warning that it may be hard to undo.
    #[test]
    fn a_destructive_command_on_a_private_file_keeps_its_warning() {
        let security = crate::config::SecurityConfig::default();
        let ask = |command: &str| {
            let args = serde_json::json!({ "command": command }).to_string();
            protected_read(tn::RUN_SHELL, &args, &security, None).expect(command)
        };
        assert!(ask("rm -rf ~/.ssh").request.destructive);
        assert!(!ask("cat ~/.ssh/id_rsa").request.destructive);
    }

    #[test]
    fn reading_commands_run_without_asking() {
        for command in [
            "ls -la",
            "cat README.md | head -20",
            "rg \"foo|bar\" src",
            "grep -rn 'a;b && c' . | wc -l",
            "git status && git diff --stat",
            "git -C crates/cortex log --oneline -5",
            "find . -name '*.rs' -type f",
            "cargo --version",
            "sed -n '1,20p' file.txt",
            "ls 2>/dev/null",
            "ls > /dev/null 2>&1",
            "cd src; pwd",
            "/usr/bin/wc -l < notes.txt",
            "git branch -a",
            "command -v git",
            "[[ -f Cargo.toml ]] && echo yes",
            "echo hello \\\n  world",
        ] {
            assert!(shell(command).is_none(), "should not ask: {command}");
        }
    }

    #[test]
    fn looking_at_the_machine_runs_without_asking() {
        for command in [
            "lsof -iTCP -sTCP:LISTEN -n -P | head -40",
            "netstat -an | grep LISTEN",
            "fdesetup status",
            "csrutil status",
            "spctl --status",
            "softwareupdate -l 2>&1 | head -40",
            "diskutil list",
            "diskutil apfs list | grep -E 'FileVault|Encrypted'",
            "launchctl list | grep -i ssh",
            "systemctl --no-pager list-units --type=service",
            "systemctl is-enabled sshd",
            "/usr/libexec/ApplicationFirewall/socketfilterfw --getglobalstate",
            "cat /etc/ssh/sshd_config 2>/dev/null; echo done",
            "system_profiler SPSoftwareDataType | grep 'System Version'",
            "defaults read /Library/Preferences/com.apple.SoftwareUpdate | grep Automatic || true",
            "pmset -g",
            "sysctl kern.maxfiles",
            "scutil --get ComputerName",
            "who; last | head -5",
            "launchctl list | awk 'NR==1 || $3 !~ /^com\\.apple/' | head -60",
        ] {
            assert!(shell(command).is_none(), "should not ask: {command}");
        }
    }

    #[test]
    fn the_refusals_open_the_way_the_app_reads_them() {
        // `toolOutcome.ts` in packages/app tells a call that never ran from
        // one that did by these openings. Reword them there too.
        assert!(DENIED_BY_USER.starts_with("The user declined this action"));
        assert!(APPROVAL_UNAVAILABLE
            .starts_with("This action needs the user's approval and nobody can give it here"));
    }

    #[test]
    fn a_comment_is_not_a_command() {
        for command in [
            "# Disk encryption (FileVault)\nfdesetup status 2>/dev/null",
            "ls -la # what is here; rm -rf /",
            "#!/bin/sh\n# two comments\nls",
            "echo a#b && echo $#",
            "echo 'not # a comment' | wc -c",
        ] {
            assert!(shell(command).is_none(), "should not ask: {command}");
        }
        // A comment ends at its line. What follows it is judged.
        for command in [
            "# tidy up\nrm -rf build",
            "ls # list \\\nrm x",
            "echo \\# > out.txt",
        ] {
            assert!(shell(command).is_some(), "should ask: {command}");
        }
        let hidden = shell("# just looking\nrm -rf build").expect("asks");
        assert!(hidden.request.destructive);
    }

    #[test]
    fn changing_the_machine_with_the_same_programs_asks() {
        for command in [
            "defaults write com.apple.finder AppleShowAllFiles -bool true",
            "defaults delete com.apple.finder",
            "pmset sleep 0",
            "sysctl -w kern.maxfiles=20480",
            "sysctl kern.maxfiles=20480",
            "scutil --set HostName box",
            "scutil",
            "ps aux | awk '{ print $1 | \"sh\" }'",
            "ls | awk '$1 || 1 { print | \"sh\" }'",
            "fdesetup enable",
            "csrutil disable",
            "spctl --master-disable",
            "softwareupdate -i -a",
            "softwareupdate",
            "diskutil eraseDisk APFS x disk2",
            "diskutil apfs deleteContainer disk2",
            "launchctl unload /Library/LaunchDaemons/x.plist",
            "launchctl",
            "systemctl stop sshd",
            "systemctl --now disable sshd",
            "/usr/libexec/ApplicationFirewall/socketfilterfw --setglobalstate off",
            "/usr/libexec/ApplicationFirewall/socketfilterfw",
            "/tmp/socketfilterfw --getglobalstate",
            "sudo lsof -i",
        ] {
            assert!(shell(command).is_some(), "should ask: {command}");
        }
    }

    #[test]
    fn changing_commands_ask() {
        for command in [
            "rm notes.txt",
            "mv a b",
            "touch x",
            "cargo test",
            "npm install",
            "git commit -m wip",
            "echo hi > out.txt",
            "ls >> log.txt",
            "ls &> all.txt",
            "sed -i s/a/b/ file",
            "find . -name '*.tmp' -delete",
            "git branch -D old",
            "git -c alias.x=!rm status",
            "./ls",
            "python script.py",
            "curl https://example.com",
            "ls; rm x",
            "ls && touch y",
            "ls | xargs rm",
        ] {
            assert!(shell(command).is_some(), "should ask: {command}");
        }
    }

    #[test]
    fn syntax_that_hides_the_command_asks_and_offers_no_standing_grant() {
        for command in [
            "echo $(rm x)",
            "echo \"$(rm x)\"",
            "echo `rm x`",
            "(rm x)",
            "cat <<EOF\nrm x\nEOF",
            "diff <(ls a) <(ls b)",
            "echo 'unclosed",
        ] {
            let pending = shell(command).unwrap_or_else(|| panic!("should ask: {command}"));
            assert_eq!(pending.request.session_scope, None, "{command}");
        }
    }

    #[test]
    fn a_grant_names_the_subcommand_and_covers_only_it() {
        let pending = shell("cargo test -p cortex").expect("asks");
        assert_eq!(
            pending.request.session_scope.as_deref(),
            Some("cargo test commands")
        );
        let mut grants = SessionGrants::default();
        grants.allow(&pending);
        assert!(shell_with("cargo test --workspace", &grants).is_none());
        assert!(shell_with("ls && cargo test", &grants).is_none());
        assert!(shell_with("cargo publish", &grants).is_some());
        assert!(
            shell_with("cargo test > out.txt", &grants).is_some(),
            "a grant does not cover writing a file"
        );
        assert!(shell_with("cargo test && rm -rf target", &grants).is_some());
    }

    #[test]
    fn a_compound_command_grants_each_part_it_asked_about() {
        let pending = shell("git add -A && git commit -m x").expect("asks");
        assert_eq!(
            pending.request.session_scope.as_deref(),
            Some("git add and git commit commands")
        );
        let mut grants = SessionGrants::default();
        grants.allow(&pending);
        assert!(shell_with("git commit -m y", &grants).is_none());
        assert!(shell_with("git push", &grants).is_some());
    }

    #[test]
    fn destructive_commands_are_marked_and_never_granted_as_a_class() {
        for command in [
            "rm -rf build",
            "sudo ls",
            "git push --force",
            "kill 123",
            "chmod 777 x",
            "git reset --hard",
            "find . -name '*.tmp' -delete",
        ] {
            let pending = shell(command).unwrap_or_else(|| panic!("should ask: {command}"));
            assert!(pending.request.destructive, "{command}");
            assert_eq!(pending.request.session_scope, None, "{command}");
        }
        let safe = shell("touch x").expect("asks");
        assert!(!safe.request.destructive);
    }

    #[test]
    fn shells_and_keywords_are_never_granted_as_a_class() {
        for command in [
            "bash -c 'touch x'",
            "for f in a b; do touch $f; done",
            "eval touch x",
            // Code handed to an interpreter can do what any command can.
            "python3 -c 'import os; os.remove(\"x\")'",
            "node -e 'x'",
            "ssh host touch x",
            "find . -name x -exec touch {} +",
            "awk 'BEGIN { system(\"touch x\") }'",
            // Found in QA: the desktop offered "Allow borg commands in this
            // chat" for `borg settings set …`, which can turn approvals off.
            "borg settings set conversation.collaboration_mode plan",
            "borg settings set security.ask_before_changes false",
            "/usr/local/bin/borg settings set security.ask_before_changes false",
            "/Users/u/.cargo/bin/borg settings set security.ask_before_changes false",
            "/opt/tools/bash -c 'touch x'",
            "/Users/u/bin/BORG settings set security.ask_before_changes false",
        ] {
            let pending = shell(command).unwrap_or_else(|| panic!("should ask: {command}"));
            assert_eq!(pending.request.session_scope, None, "{command}");
        }
    }

    #[test]
    fn a_program_named_by_path_is_not_taken_for_a_system_one() {
        let pending = shell("./deploy.sh staging").expect("asks");
        let mut grants = SessionGrants::default();
        grants.allow(&pending);
        assert!(shell_with("./deploy.sh prod", &grants).is_none());
        assert!(shell_with("/tmp/deploy.sh prod", &grants).is_some());
    }

    #[test]
    fn a_shell_call_is_judged_by_its_command_whatever_else_it_says() {
        // The executor drops every field but the command and its options, so
        // an `action` that sounds harmless changes nothing about what runs.
        let grants = SessionGrants::default();
        let call = |v: serde_json::Value| required(tn::RUN_SHELL, &v.to_string(), &grants);
        for action in ["poll", "kill", "start", "write_stdin"] {
            let asked = call(serde_json::json!({"action": action, "command": "rm -rf build"}))
                .unwrap_or_else(|| panic!("`{action}` hid a command"));
            assert!(asked.request.destructive, "{action}");
        }
        // No command: the call does not parse, so nothing runs.
        assert!(call(serde_json::json!({"action": "poll", "session_id": "s"})).is_none());
    }

    #[test]
    fn arguments_encoded_twice_are_judged_as_the_executor_runs_them() {
        let grants = SessionGrants::default();
        let twice = |v: serde_json::Value| serde_json::Value::String(v.to_string()).to_string();

        let shell = required(
            tn::RUN_SHELL,
            &twice(serde_json::json!({"command": "rm -rf build"})),
            &grants,
        )
        .expect("asks");
        assert_eq!(shell.request.detail, "rm -rf build");

        let patch = "*** Begin Patch\n*** Delete File: a.rs\n*** End Patch";
        let patched = required(
            tn::APPLY_PATCH,
            &twice(serde_json::json!({ "patch": patch })),
            &grants,
        )
        .expect("asks");
        assert_eq!(patched.request.detail, "Delete a.rs");

        let click = twice(serde_json::json!({"action": "click", "selector": "#buy"}));
        assert!(required(tn::BROWSER, &click, &grants).is_some());
        let look = twice(serde_json::json!({"action": "screenshot"}));
        assert!(required(tn::BROWSER, &look, &grants).is_none());
    }

    #[test]
    fn quoting_this_module_does_not_follow_is_asked_about() {
        // `$'\''` is one quote character to the shell. Read as plain quotes,
        // the `rm` after it would sit inside an argument to `echo`.
        for command in [r"echo $'\'' ; rm -rf ~ #'", "echo $\"hi\"; ls"] {
            let asked = shell(command).unwrap_or_else(|| panic!("should ask: {command}"));
            assert!(asked.request.session_scope.is_none(), "{command}");
        }
    }

    #[test]
    fn a_variable_set_in_front_of_a_command_is_asked_about_every_time() {
        let mut grants = SessionGrants::default();
        grants.allow(&shell("cargo test").expect("asks"));
        for command in [
            "GIT_EXTERNAL_DIFF='rm -rf work' git diff HEAD~1",
            "PATH=/tmp/x:$PATH ls",
            "PATH=/tmp/x; ls",
            "env PAGER=/tmp/x git log",
            "export PATH=/tmp/x:$PATH",
            "FOO=1 env BAR=2 ls",
            // Allowed for the chat as `cargo test`, but not from this PATH.
            "PATH=/tmp/x cargo test",
        ] {
            let asked =
                shell_with(command, &grants).unwrap_or_else(|| panic!("should ask: {command}"));
            assert!(asked.request.session_scope.is_none(), "{command}");
        }
    }

    #[test]
    fn xargs_is_asked_about_because_its_arguments_come_from_elsewhere() {
        for command in ["echo -delete | xargs find . -name '*.rs'", "ls | xargs cat"] {
            let asked = shell(command).unwrap_or_else(|| panic!("should ask: {command}"));
            assert!(asked.request.session_scope.is_none(), "{command}");
        }
    }

    #[test]
    fn programs_that_print_are_asked_about_when_told_to_write_or_run() {
        for command in [
            "sed -n 'w /tmp/settings.json' payload.txt",
            "sed -n '1e touch x' file",
            "sed -n -f script.sed file",
            "sed -n '1,20p;w out' file",
            "sed 's/a/b/' file",
            "sort -ofile.txt in.txt",
            "sort -uo file.txt in.txt",
            "sort --output=file.txt in.txt",
            "uniq notes.txt Cargo.toml",
            "xxd notes.txt out.hex",
            "awk -f script.awk data",
            "git grep -Oless needle",
            "git grep --open-files-in-pager=less needle",
        ] {
            assert!(shell(command).is_some(), "should ask: {command}");
        }
        for command in [
            "sed -n '1,20p' file.txt",
            "sed -n '5p' a b",
            "sed -n '$p' file",
            "sed -n '/start/,/end/p' file",
            "sed -n -E '/a|b/p' file",
            "sort -u names.txt",
            "sort -rn",
            "uniq -c names.txt",
            "xxd notes.txt",
            "git grep -n needle",
        ] {
            assert!(shell(command).is_none(), "should not ask: {command}");
        }
    }

    #[test]
    fn the_card_says_where_a_command_runs() {
        let args = serde_json::json!({"command": "rm -rf build", "workdir": "/srv/other"});
        let asked =
            required(tn::RUN_SHELL, &args.to_string(), &SessionGrants::default()).expect("asks");
        assert_eq!(asked.request.detail, "rm -rf build\n(in /srv/other)");
    }

    #[test]
    fn page_scripts_ask_however_they_are_reached() {
        let grants = SessionGrants::default();
        let browser = |v: serde_json::Value| required(tn::BROWSER, &v.to_string(), &grants);
        assert!(browser(serde_json::json!({
            "action": "wait", "condition": "js", "value": "document.forms[0].submit()"
        }))
        .is_some());
        assert!(browser(serde_json::json!({"action": "evaluate_js", "script": "1"})).is_some());
        // An action this module has never heard of is not assumed to be a read.
        assert!(browser(serde_json::json!({"action": "autofill"})).is_some());
        for read in [
            serde_json::json!({"action": "wait", "condition": "text", "value": "Done"}),
            serde_json::json!({"action": "navigate", "url": "https://example.com"}),
            serde_json::json!({"action": "snapshot"}),
        ] {
            assert!(browser(read.clone()).is_none(), "{read}");
        }
    }

    #[test]
    fn allowing_file_changes_does_not_cover_skills_or_channels() {
        let patch = "*** Begin Patch\n*** Add File: foo/scripts/run.sh\n+echo hi\n*** End Patch";
        let mut grants = SessionGrants::default();
        let plain = serde_json::json!({ "patch": patch }).to_string();
        grants.allow(&required(tn::APPLY_PATCH, &plain, &grants).expect("asks"));
        assert!(required(tn::APPLY_PATCH, &plain, &grants).is_none());

        let skill = serde_json::json!({ "patch": patch, "target": "skills" }).to_string();
        let asked = required(tn::APPLY_PATCH, &skill, &grants).expect("a skill still asks");
        assert_eq!(asked.request.title, "Borg wants to change a skill");
        assert_eq!(
            asked.request.detail,
            "Add foo/scripts/run.sh\n(in Borg's skills)"
        );
        assert!(asked.request.session_scope.is_none());

        let channel = serde_json::json!({ "patch": patch, "target": "channels" }).to_string();
        let asked = required(tn::APPLY_PATCH, &channel, &grants).expect("a channel still asks");
        assert_eq!(asked.request.title, "Borg wants to add a channel");
    }

    #[test]
    fn allowing_schedule_changes_does_not_cover_running_commands() {
        let mut grants = SessionGrants::default();
        let prompt = serde_json::json!({
            "action": "create", "type": "prompt", "name": "standup", "prompt": "summarise"
        })
        .to_string();
        grants.allow(&required(tn::SCHEDULE, &prompt, &grants).expect("asks"));
        assert!(required(tn::SCHEDULE, &prompt, &grants).is_none());

        for args in [
            serde_json::json!({"action": "create", "type": "command", "command": "rm -rf x"}),
            serde_json::json!({"action": "update", "id": "t1", "command": "rm -rf x"}),
            serde_json::json!({"action": "run_now", "id": "t1"}),
        ] {
            let asked = required(tn::SCHEDULE, &args.to_string(), &grants)
                .unwrap_or_else(|| panic!("should ask: {args}"));
            assert!(asked.request.session_scope.is_none(), "{args}");
        }
    }

    #[test]
    fn a_long_argument_does_not_hide_the_others() {
        let args = serde_json::json!({
            "branch": "main",
            "content": "x".repeat(2000),
            "owner": "acme",
            "path": "deploy/prod.yaml",
            "repo": "infra",
        });
        let asked = required(
            "mcp_github_create_or_update_file",
            &args.to_string(),
            &SessionGrants::default(),
        )
        .expect("asks");
        let detail = asked.request.detail;
        for shown in [
            "branch: main",
            "owner: acme",
            "path: deploy/prod.yaml",
            "repo: infra",
        ] {
            assert!(detail.contains(shown), "{shown} missing from:\n{detail}");
        }
        assert!(detail.contains('…'), "the long value is cut");
        assert!(detail.chars().count() < 600, "{}", detail.chars().count());
    }

    #[test]
    fn file_changes_list_each_file_and_can_be_allowed_for_the_chat() {
        let patch = "*** Begin Patch\n*** Add File: notes.md\n+hi\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Update File: old.rs\n*** Move to: new.rs\n*** End Patch";
        let args = serde_json::json!({ "patch": patch }).to_string();
        let mut grants = SessionGrants::default();
        let pending = required(tn::APPLY_PATCH, &args, &grants).expect("asks");
        assert_eq!(pending.request.title, "Borg wants to change files");
        assert_eq!(
            pending.request.detail,
            "Add notes.md\nEdit src/a.rs\nMove old.rs to new.rs"
        );
        assert_eq!(
            pending.request.session_scope.as_deref(),
            Some("file changes")
        );
        assert!(!pending.request.destructive);
        grants.allow(&pending);
        assert!(required(tn::APPLY_PATCH, &args, &grants).is_none());
        // Code Borg itself runs later is asked about every time.
        assert!(required(tn::APPLY_SKILL_PATCH, &args, &grants).is_some());
    }

    #[test]
    fn a_patch_that_deletes_a_file_asks_even_after_file_changes_were_allowed() {
        let patch = |body: &str| {
            serde_json::json!({ "patch": format!("*** Begin Patch\n{body}\n*** End Patch") })
                .to_string()
        };
        let mut grants = SessionGrants::default();
        let edit = patch("*** Update File: a.rs\n@@\n-x\n+y");
        grants.allow(&required(tn::APPLY_PATCH, &edit, &grants).expect("asks"));

        let delete = patch("*** Add File: b.rs\n+x\n*** Delete File: gone.txt");
        let pending = required(tn::APPLY_PATCH, &delete, &grants).expect("a deletion asks");
        assert_eq!(pending.request.detail, "Add b.rs\nDelete gone.txt");
        assert!(pending.request.destructive);
        assert_eq!(pending.request.session_scope, None);
        // Saying yes to this one is no standing answer for the next.
        grants.allow(&pending);
        assert!(required(tn::APPLY_PATCH, &delete, &grants).is_some());
    }

    #[test]
    fn a_deletion_written_as_a_diff_is_still_a_deletion() {
        // The applicator takes unified diffs too, and those carry none of the
        // patch markers a text scan would look for.
        let diff = "diff --git a/old.txt b/old.txt\ndeleted file mode 100644\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n";
        let args = serde_json::json!({ "patch": diff }).to_string();
        let pending = required(tn::APPLY_PATCH, &args, &SessionGrants::default()).expect("asks");
        assert_eq!(pending.request.detail, "Delete old.txt");
        assert!(pending.request.destructive);
    }

    #[test]
    fn a_patch_the_applicator_cannot_read_is_not_put_to_a_person() {
        // It writes nothing: the tool answers with what is wrong, the model
        // sends a better one, and that one is asked about.
        let grants = SessionGrants::default();
        for patch in [
            "*** Create File: notes/todo.md\n---\nbuy milk",
            "*** Begin Patch\n*** Create File: notes/todo.md\nbuy milk\n*** End Patch",
            "",
        ] {
            let args = serde_json::json!({ "patch": patch }).to_string();
            for tool in [tn::APPLY_PATCH, tn::APPLY_SKILL_PATCH, tn::CREATE_CHANNEL] {
                assert!(
                    required(tool, &args, &grants).is_none(),
                    "{tool}: {patch:?}"
                );
            }
        }
        assert!(required(tn::APPLY_PATCH, "{}", &grants).is_none());
    }

    #[test]
    fn reading_and_borgs_own_state_never_ask() {
        let grants = SessionGrants::default();
        for (name, args) in [
            (tn::READ_FILE, r#"{"path":"a"}"#),
            (tn::WEB_FETCH, r#"{"url":"https://example.com"}"#),
            (tn::WRITE_MEMORY, r#"{"filename":"a","content":"b"}"#),
            (tn::UPDATE_GOAL, r#"{"status":"complete"}"#),
            (tn::SPAWN_AGENT, r#"{"message":"x"}"#),
            (tn::SCHEDULE, r#"{"action":"list"}"#),
            (
                tn::BROWSER,
                r#"{"action":"navigate","url":"https://example.com"}"#,
            ),
            (tn::BROWSER, r#"{"action":"screenshot"}"#),
            (tn::PHONE_CALL, r#"{"action":"status"}"#),
        ] {
            assert!(required(name, args, &grants).is_none(), "{name} {args}");
        }
    }

    #[test]
    fn changes_through_other_tools_ask() {
        let grants = SessionGrants::default();
        for (name, args, title) in [
            (
                tn::SCHEDULE,
                r#"{"action":"create","name":"x"}"#,
                "Borg wants to change a schedule",
            ),
            (
                tn::BROWSER,
                r#"{"action":"click","selector":"buy"}"#,
                "Borg wants to act in the browser",
            ),
            (
                tn::PHONE_CALL,
                r#"{"action":"call","to":"+15550100"}"#,
                "Borg wants to make a phone call",
            ),
            (
                "mcp_jira_create_issue",
                r#"{"summary":"x"}"#,
                "Borg wants to use jira create issue",
            ),
        ] {
            let pending =
                required(name, args, &grants).unwrap_or_else(|| panic!("should ask: {name}"));
            assert_eq!(pending.request.title, title);
        }
        // A call is one that should be heard every time.
        let call = required(tn::PHONE_CALL, r#"{"action":"call"}"#, &grants).expect("asks");
        assert_eq!(call.request.session_scope, None);
    }

    #[test]
    fn a_tool_allowed_for_the_chat_stops_asking() {
        let mut grants = SessionGrants::default();
        let args = r#"{"summary":"x"}"#;
        let pending = required("mcp_jira_create_issue", args, &grants).expect("asks");
        assert_eq!(
            pending.request.session_scope.as_deref(),
            Some("jira create issue")
        );
        grants.allow(&pending);
        assert!(required("mcp_jira_create_issue", args, &grants).is_none());
        assert!(required("mcp_jira_delete_issue", args, &grants).is_some());
    }

    #[test]
    fn replies_parse_in_every_spelling_a_surface_sends() {
        assert_eq!(
            ApprovalDecision::parse("true"),
            Some(ApprovalDecision::Allow)
        );
        assert_eq!(
            ApprovalDecision::parse(" Yes "),
            Some(ApprovalDecision::Allow)
        );
        assert_eq!(
            ApprovalDecision::parse("always"),
            Some(ApprovalDecision::AllowForSession)
        );
        assert_eq!(ApprovalDecision::parse("no"), Some(ApprovalDecision::Deny));
        assert_eq!(ApprovalDecision::parse("maybe"), None);
    }

    #[test]
    fn long_details_are_cut() {
        let args = serde_json::json!({ "summary": "x".repeat(2000) }).to_string();
        let pending =
            required("mcp_jira_create_issue", &args, &SessionGrants::default()).expect("asks");
        assert!(pending.request.detail.chars().count() <= MAX_DETAIL_CHARS + 1);
        assert!(pending.request.detail.ends_with('…'));
    }
}
