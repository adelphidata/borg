//! `artifact` tool: make a view or a page for the person, change it, or read
//! it back.
//!
//! What is made is shown beside the conversation, so the answer the model
//! gets is short: which artifact, which version. A view's data never travels
//! in a tool result, which is cut and redacted on its way to the model.
//!
//! A layout or an edit the model gets wrong is not an error of the tool: the
//! answer lists each fault with its place, and the model calls again.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::artifacts::spec::{ColumnNotes, Dataset, Faults, ViewSpec, MAX_SPEC_BYTES};
use crate::artifacts::{self, page, Kind};
use crate::config::Config;
use crate::db::{ArtifactRow, Database};
use crate::execution_context::ExecutionContext;
use crate::tool_handlers::filesystem::{is_read_denied, read_bounded, special_file_note};

/// What a data file may weigh. It is read whole and then held to the row cap.
const MAX_DATA_FILE_BYTES: usize = 8 * 1024 * 1024;
/// How many artifacts `read` lists when it is given no id.
const LISTED: u32 = 20;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ArtifactArgs {
    /// `create`, `update` or `read`.
    pub action: String,
    /// The artifact, for `update` and `read`.
    #[serde(default)]
    pub id: Option<String>,
    /// `view` or `page`, for `create`. An artifact keeps its kind.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// A page: the whole HTML file.
    #[serde(default)]
    pub html: Option<String>,
    /// A page, for `update`: `[{"old": …, "new": …}]` in place of `html`.
    #[serde(default)]
    pub edits: Option<Value>,
    /// Data sets by name: inline rows, or the path of a CSV or JSON file.
    #[serde(default)]
    pub datasets: Option<Value>,
    /// The layout.
    #[serde(default)]
    pub widgets: Option<Value>,
    #[serde(default)]
    pub filters: Option<Value>,
}

/// What reads a data file a view names: the same gates `read_file` has.
pub(crate) struct DataFiles<'a> {
    pub config: &'a Config,
    pub ctx: &'a ExecutionContext,
}

impl DataFiles<'_> {
    async fn read(&self, raw: &str, notes: Option<ColumnNotes>) -> Result<Dataset, String> {
        let bytes = match crate::remote_sandbox::current() {
            Some(sandbox) => sandbox
                .read_file(raw)
                .await
                .map_err(|e| format!("could not read {raw}: {e}"))?,
            None => self.read_local(raw)?,
        };
        if bytes.len() > MAX_DATA_FILE_BYTES {
            return Err(too_large(raw));
        }
        let text = String::from_utf8(bytes).map_err(|_| format!("{raw} is not a text file"))?;
        let extension = Path::new(raw)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "json" => Dataset::from_json_text(&text, notes),
            "tsv" => Dataset::from_csv(&text, b'\t', notes),
            "csv" => Dataset::from_csv(&text, b',', notes),
            // No telling name: JSON starts with a bracket, a table does not.
            _ if text.trim_start().starts_with(['[', '{']) => Dataset::from_json_text(&text, notes),
            _ => Dataset::from_csv(&text, b',', notes),
        }
        .map_err(|why| format!("{raw}: {why}"))
    }

    fn read_local(&self, raw: &str) -> Result<Vec<u8>, String> {
        let path = self
            .ctx
            .resolve_existing_path(raw)
            .map_err(|_| format!("no file at {raw}"))?;
        if path.is_dir() {
            return Err(format!("{raw} is a folder, not a file"));
        }
        let security = &self.config.security;
        if is_read_denied(&path, &security.blocked_paths, &security.allowed_paths) {
            return Err(format!("access denied: {raw} is in a blocked path"));
        }
        if let Some(note) = special_file_note(&path) {
            return Err(note);
        }
        match read_bounded(&path, MAX_DATA_FILE_BYTES) {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(too_large(raw)),
            Err(e) => Err(format!("could not read {raw}: {e}")),
        }
    }
}

fn too_large(raw: &str) -> String {
    format!(
        "{raw} is larger than {} MB; aggregate or filter the data first",
        MAX_DATA_FILE_BYTES / (1024 * 1024)
    )
}

pub(crate) async fn handle(
    args: &ArtifactArgs,
    db: &Database,
    root: &Path,
    session_id: &str,
    files: &DataFiles<'_>,
) -> Result<String> {
    let id = args
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty());
    match args.action.as_str() {
        "create" => create(args, db, root, session_id, files).await,
        "update" => match id {
            Some(id) => update(args, id, db, root, files).await,
            None => Ok(refusal("'update' needs the artifact 'id'")),
        },
        "read" => read(id, db, root).await,
        other => Ok(refusal(&format!(
            "unknown action '{other}'; use create, update or read"
        ))),
    }
}

fn refusal(why: &str) -> String {
    format!("Error: {why}")
}

/// What the model is told when what it sent does not hold together.
fn faults_reply(faults: Faults) -> String {
    format!(
        "Error: nothing was saved. Fix these and call again:\n{}",
        faults
            .into_lines()
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// What the model is told when an artifact was made or changed. The clients
/// read `artifact` out of this to show the card and open it.
fn saved_reply(row: &ArtifactRow, more: Option<String>) -> String {
    let mut note =
        "The Borg app shows this beside the conversation. Do not repeat its content in your reply."
            .to_owned();
    if let Some(more) = more {
        note.push(' ');
        note.push_str(&more);
    }
    json!({
        "artifact": { "id": row.id, "version": row.version, "kind": row.kind, "title": row.title },
        "note": note,
    })
    .to_string()
}

/// What the model is told when a call changes nothing.
fn unchanged_reply(row: &ArtifactRow) -> String {
    json!({
        "unchanged": { "id": row.id, "version": row.version },
        "note": "This is what the artifact already holds, so no version was added.",
    })
    .to_string()
}

/// The page a call carries. A model fills in a field it has no use for with
/// an empty text, so a blank `html` is no page.
fn given_html(args: &ArtifactArgs) -> Option<&str> {
    args.html.as_deref().filter(|html| !html.trim().is_empty())
}

/// The edits a call carries. An empty list is no edit, for the same reason.
fn given_edits(args: &ArtifactArgs) -> Option<&Value> {
    args.edits
        .as_ref()
        .filter(|edits| !edits.is_null() && edits.as_array().is_none_or(|list| !list.is_empty()))
}

/// The arguments of the other kind that a call carries, by name.
fn strangers(args: &ArtifactArgs, kind: Kind) -> Vec<&'static str> {
    let given = |name, there: bool| there.then_some(name);
    match kind {
        Kind::View => [
            given("html", given_html(args).is_some()),
            given("edits", given_edits(args).is_some()),
        ]
        .into_iter()
        .flatten()
        .collect(),
        Kind::Page => [
            given("datasets", args.datasets.is_some()),
            given("widgets", args.widgets.is_some()),
            given("filters", args.filters.is_some()),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

/// A refusal when a call mixes the two kinds, or `None`.
fn mixed_kinds(args: &ArtifactArgs, kind: Kind) -> Option<String> {
    let strangers = strangers(args, kind);
    if strangers.is_empty() {
        return None;
    }
    Some(refusal(&match kind {
        Kind::View => format!(
            "a view takes `datasets`, `widgets` and `filters`, not {}; a page is its own artifact (kind='page')",
            strangers.join(" or ")
        ),
        Kind::Page => format!(
            "a page takes `html` (or `edits`), not {}; a view is its own artifact (kind='view')",
            strangers.join(" or ")
        ),
    }))
}

/// What to tell the model about a page that asks for what it cannot load.
fn blocked_note(html: &str, config: &Config) -> Option<String> {
    let blocked = page::blocked_loads(html, &config.artifacts.page_allowed_hosts);
    (!blocked.is_empty()).then(|| {
        format!(
            "A page has no network access, so nothing loads from {}. Put what the page needs in the page itself and update it.",
            blocked.join(", ")
        )
    })
}

fn dataset_name_fits(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Read `datasets` as the model wrote it into `into`. A name given as `null`
/// takes that data set away.
async fn read_datasets(
    input: Option<&Value>,
    files: &DataFiles<'_>,
    into: &mut BTreeMap<String, Dataset>,
    faults: &mut Faults,
) {
    let map = match input {
        None | Some(Value::Null) => return,
        Some(Value::Object(map)) => map,
        Some(_) => {
            faults.note("datasets", "must be an object of data sets by name");
            return;
        }
    };
    for (name, value) in map {
        let at = format!("datasets.{name}");
        if !dataset_name_fits(name) {
            faults.note(
                &at,
                "name a data set with up to 40 letters, digits, `_` or `-`",
            );
            continue;
        }
        if value.is_null() {
            into.remove(name);
            continue;
        }
        // A file brings its own columns. `columns` beside `path` only says
        // how some of them read (label, type, unit).
        let from_file = value
            .as_object()
            .is_some_and(|o| o.keys().all(|key| key == "path" || key == "columns"));
        let data = match value.get("path") {
            Some(Value::String(path)) if from_file => {
                let notes = match value.get("columns").filter(|c| !c.is_null()) {
                    Some(columns) => {
                        match ColumnNotes::parse(columns, &format!("{at}.columns"), faults) {
                            Some(notes) => Some(notes),
                            None => continue,
                        }
                    }
                    None => None,
                };
                match files.read(path, notes).await {
                    Ok(data) => Some(data),
                    Err(why) => {
                        faults.note(&format!("{at}.path"), why);
                        None
                    }
                }
            }
            Some(_) => {
                faults.note(
                    &at,
                    "give `path` as text (with `columns` to set a label, type or unit), or give `rows`",
                );
                None
            }
            None => Dataset::from_input(value, &at, faults),
        };
        if let Some(data) = data {
            into.insert(name.clone(), data);
        }
    }
}

/// The checked view as stored, or what to tell the model.
fn finish(
    datasets: BTreeMap<String, Dataset>,
    widgets: Option<&Value>,
    filters: Option<&Value>,
    mut faults: Faults,
) -> Result<(ViewSpec, Vec<u8>), String> {
    let spec = match widgets.filter(|widgets| !widgets.is_null()) {
        Some(widgets) => match ViewSpec::check(datasets, widgets, filters) {
            Ok(spec) => Some(spec),
            Err(more) => {
                faults.extend(more);
                None
            }
        },
        None if datasets.is_empty() => {
            faults.note(
                "widgets",
                "a view needs `widgets`, or `datasets` to show as tables",
            );
            None
        }
        None => Some(ViewSpec::tables_of(datasets)),
    };
    let Some(spec) = spec.filter(|_| faults.is_empty()) else {
        return Err(faults_reply(faults));
    };
    let bytes = serde_json::to_vec(&spec)
        .map_err(|e| refusal(&format!("could not store the view: {e}")))?;
    if bytes.len() > MAX_SPEC_BYTES {
        return Err(refusal(&format!(
            "the view is {} KB and one may hold {} KB; aggregate the data or drop columns no widget uses",
            bytes.len() / 1024,
            MAX_SPEC_BYTES / 1024
        )));
    }
    Ok((spec, bytes))
}

/// The kind a `create` asks for: named, or told by what the call carries.
fn asked_kind(args: &ArtifactArgs) -> Result<Kind, String> {
    match args.kind.as_deref().map(str::trim) {
        None | Some("") if given_html(args).is_some() => Ok(Kind::Page),
        None | Some("") => Ok(Kind::View),
        Some(word) => Kind::parse(word)
            .ok_or_else(|| refusal(&format!("unknown kind '{word}'; use view or page"))),
    }
}

async fn create(
    args: &ArtifactArgs,
    db: &Database,
    root: &Path,
    session_id: &str,
    files: &DataFiles<'_>,
) -> Result<String> {
    let kind = match asked_kind(args) {
        Ok(kind) => kind,
        Err(reply) => return Ok(reply),
    };
    if let Some(reply) = mixed_kinds(args, kind) {
        return Ok(reply);
    }
    let title = artifacts::clean_title(args.title.as_deref().unwrap_or_default());
    let mut faults = Faults::default();
    match kind {
        Kind::View => {
            let mut datasets = BTreeMap::new();
            read_datasets(args.datasets.as_ref(), files, &mut datasets, &mut faults).await;
            let bytes = match finish(
                datasets,
                args.widgets.as_ref(),
                args.filters.as_ref(),
                faults,
            ) {
                Ok((_, bytes)) => bytes,
                Err(reply) => return Ok(reply),
            };
            let row = artifacts::create(db, root, session_id, kind, &title, &bytes).await?;
            Ok(saved_reply(&row, None))
        }
        Kind::Page => {
            let html = given_html(args).unwrap_or_default();
            page::check(html, &mut faults);
            if !faults.is_empty() {
                return Ok(faults_reply(faults));
            }
            let row =
                artifacts::create(db, root, session_id, kind, &title, html.as_bytes()).await?;
            Ok(saved_reply(&row, blocked_note(html, files.config)))
        }
    }
}

async fn update(
    args: &ArtifactArgs,
    id: &str,
    db: &Database,
    root: &Path,
    files: &DataFiles<'_>,
) -> Result<String> {
    let Some((row, _, stored)) = artifacts::content(db, root, id, None).await? else {
        return Ok(refusal(&format!(
            "no artifact with id {id}; use action 'read' without an id to list them"
        )));
    };
    let Some(kind) = Kind::parse(&row.kind) else {
        return Ok(refusal(&format!(
            "artifact {id} is a {} and cannot be changed here",
            row.kind
        )));
    };
    if let Some(reply) = mixed_kinds(args, kind) {
        return Ok(reply);
    }
    let title = match args.title.as_deref() {
        Some(title) if !title.trim().is_empty() => artifacts::clean_title(title),
        _ => row.title.clone(),
    };
    let (bytes, more) = match kind {
        Kind::View => match changed_view(args, id, &stored, files).await {
            Ok(bytes) => (bytes, None),
            Err(reply) => return Ok(reply),
        },
        Kind::Page => match changed_page(args, id, &stored) {
            Ok(html) => {
                let more = blocked_note(&html, files.config);
                (html.into_bytes(), more)
            }
            Err(reply) => return Ok(reply),
        },
    };
    if bytes == stored && title == row.title {
        return Ok(unchanged_reply(&row));
    }
    match artifacts::add_version(db, root, &row, &title, &bytes).await? {
        Some(row) => Ok(saved_reply(&row, more)),
        None => Ok(refusal(&format!("artifact {id} was deleted"))),
    }
}

/// A view after the call's changes, or what to tell the model.
async fn changed_view(
    args: &ArtifactArgs,
    id: &str,
    stored: &[u8],
    files: &DataFiles<'_>,
) -> Result<Vec<u8>, String> {
    let current: ViewSpec = serde_json::from_slice(stored).map_err(|e| {
        refusal(&format!(
            "artifact {id} cannot be read ({e}); create a new one"
        ))
    })?;
    // What the call leaves out stays as it is. The layout is checked again
    // either way: a widget must not outlive the column it draws.
    let widgets = match &args.widgets {
        Some(widgets) if !widgets.is_null() => widgets.clone(),
        _ => json!(current.widgets),
    };
    let filters = match &args.filters {
        Some(filters) if !filters.is_null() => filters.clone(),
        _ => json!(current.filters),
    };
    let mut faults = Faults::default();
    let mut datasets = current.datasets;
    read_datasets(args.datasets.as_ref(), files, &mut datasets, &mut faults).await;
    finish(datasets, Some(&widgets), Some(&filters), faults).map(|(_, bytes)| bytes)
}

/// A page after the call's changes, or what to tell the model. `html`
/// replaces the page; `edits` change it in place; a call with neither keeps
/// it (and may still name a new title).
fn changed_page(args: &ArtifactArgs, id: &str, stored: &[u8]) -> Result<String, String> {
    let current = std::str::from_utf8(stored).map_err(|e| {
        refusal(&format!(
            "artifact {id} cannot be read ({e}); create a new one"
        ))
    })?;
    let mut faults = Faults::default();
    let html = match (given_html(args), given_edits(args)) {
        (Some(_), Some(_)) => {
            return Err(refusal(
                "give `html` for the whole page or `edits` for a change in place, not both",
            ))
        }
        (Some(html), None) => Some(html.to_owned()),
        (None, Some(edits)) => page::apply_edits(current, edits, &mut faults),
        (None, None) => Some(current.to_owned()),
    };
    if let Some(html) = &html {
        page::check(html, &mut faults);
    }
    match html {
        Some(html) if faults.is_empty() => Ok(html),
        _ => Err(faults_reply(faults)),
    }
}

async fn read(id: Option<&str>, db: &Database, root: &Path) -> Result<String> {
    let Some(id) = id else {
        let rows = db.list_artifacts(None, LISTED).await?;
        return Ok(json!({
            "artifacts": rows.iter().map(|row| json!({
                "id": row.id,
                "title": row.title,
                "kind": row.kind,
                "version": row.version,
            })).collect::<Vec<_>>(),
        })
        .to_string());
    };
    let Some((row, version, stored)) = artifacts::content(db, root, id, None).await? else {
        return Ok(refusal(&format!(
            "no artifact with id {id}; use action 'read' without an id to list them"
        )));
    };
    let mut out = match Kind::parse(&row.kind) {
        Some(Kind::View) => match serde_json::from_slice::<ViewSpec>(&stored) {
            Ok(spec) => spec.outline(),
            Err(e) => return Ok(refusal(&format!("artifact {id} cannot be read: {e}"))),
        },
        // The page itself: an edit names text as the page has it.
        Some(Kind::Page) => json!({ "html": String::from_utf8_lossy(&stored) }),
        None => json!({}),
    };
    out["id"] = json!(row.id);
    out["title"] = json!(row.title);
    out["kind"] = json!(row.kind);
    out["version"] = json!(version);
    Ok(out.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bench {
        db: Database,
        root: tempfile::TempDir,
        work: tempfile::TempDir,
        config: Config,
        ctx: ExecutionContext,
    }

    impl Bench {
        async fn new() -> Self {
            let work = tempfile::tempdir().unwrap();
            let ctx = ExecutionContext::unrestricted_in(work.path()).unwrap();
            Self {
                db: Database::test_db().await,
                root: tempfile::tempdir().unwrap(),
                work,
                config: Config::default(),
                ctx,
            }
        }

        async fn call(&self, args: Value) -> String {
            let args: ArtifactArgs = serde_json::from_value(args).unwrap();
            let files = DataFiles {
                config: &self.config,
                ctx: &self.ctx,
            };
            handle(&args, &self.db, self.root.path(), "s1", &files)
                .await
                .unwrap()
        }

        /// The id of the artifact a `create` or `update` answered with.
        async fn saved(&self, args: Value) -> (String, i64) {
            let reply = self.call(args).await;
            let value: Value = serde_json::from_str(&reply)
                .unwrap_or_else(|_| panic!("the view was saved: {reply}"));
            (
                value["artifact"]["id"].as_str().unwrap().to_owned(),
                value["artifact"]["version"].as_i64().unwrap(),
            )
        }

        async fn stored(&self, id: &str) -> ViewSpec {
            let (_, _, bytes) = artifacts::content(&self.db, self.root.path(), id, None)
                .await
                .unwrap()
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
    }

    fn sales() -> Value {
        json!({ "sales": { "rows": [
            { "region": "East", "revenue": 120 },
            { "region": "West", "revenue": 80 },
        ]}})
    }

    #[tokio::test]
    async fn a_view_is_saved_under_the_conversation_that_made_it() {
        let bench = Bench::new().await;
        let (id, version) = bench
            .saved(json!({
                "action": "create",
                "title": "  Sales \n by region ",
                "datasets": sales(),
                "widgets": [{ "type": "chart", "chart": "bar", "x": "region", "y": { "column": "revenue" } }],
            }))
            .await;
        assert_eq!(version, 1);
        let row = bench.db.get_artifact(&id).await.unwrap().unwrap();
        assert_eq!((row.session_id.as_str(), row.kind.as_str()), ("s1", "view"));
        assert_eq!(row.title, "Sales by region");
        assert_eq!(bench.stored(&id).await.datasets["sales"].rows.len(), 2);
    }

    #[tokio::test]
    async fn data_with_no_layout_is_shown_as_tables() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "datasets": sales() }))
            .await;
        let outline = bench.stored(&id).await.outline();
        assert_eq!(outline["widgets"][0]["type"], json!("table"));
        assert_eq!(outline["widgets"][0]["dataset"], json!("sales"));
    }

    #[tokio::test]
    async fn a_csv_file_in_the_workspace_becomes_a_data_set() {
        let bench = Bench::new().await;
        std::fs::write(
            bench.work.path().join("orders.csv"),
            "day,total\n2026-01-02,$40\n2026-01-03,$55\n",
        )
        .unwrap();
        let (id, _) = bench
            .saved(json!({
                "action": "create",
                "datasets": { "orders": { "path": "orders.csv" } },
                "widgets": [{ "type": "chart", "chart": "line", "x": "day", "y": { "column": "total" } }],
            }))
            .await;
        let data = &bench.stored(&id).await.datasets["orders"];
        assert_eq!(
            data.rows,
            vec![
                vec![json!("2026-01-02"), json!(40.0)],
                vec![json!("2026-01-03"), json!(55.0)],
            ]
        );
    }

    #[tokio::test]
    async fn a_file_takes_a_unit_from_columns_beside_its_path_and_no_other_key() {
        let bench = Bench::new().await;
        std::fs::write(
            bench.work.path().join("orders.csv"),
            "day,total\n2026-01-02,40\n",
        )
        .unwrap();
        let (id, _) = bench
            .saved(json!({
                "action": "create",
                "datasets": { "orders": {
                    "path": "orders.csv",
                    "columns": [{ "id": "total", "label": "Order total", "unit": "$" }],
                } },
            }))
            .await;
        let total = &bench.stored(&id).await.datasets["orders"].columns[1];
        assert_eq!(
            (total.label.as_str(), total.unit.as_deref()),
            ("Order total", Some("$"))
        );

        // Rows and a file at once has no one meaning: which rows are the data?
        let reply = bench
            .call(json!({
                "action": "create",
                "datasets": { "orders": { "path": "orders.csv", "rows": [{ "day": "2026-01-02" }] } },
            }))
            .await;
        assert!(
            reply.contains("datasets.orders: give `path` as text (with `columns`"),
            "{reply}"
        );
    }

    #[tokio::test]
    async fn a_file_the_read_gate_blocks_is_not_read_into_a_view() {
        let mut bench = Bench::new().await;
        let secret = bench.work.path().join("secret.csv");
        std::fs::write(&secret, "k\n1\n").unwrap();
        bench.config.security.blocked_paths = vec![secret.to_string_lossy().into_owned()];
        let reply = bench
            .call(json!({ "action": "create", "datasets": { "d": { "path": "secret.csv" } } }))
            .await;
        assert!(reply.contains("datasets.d.path: access denied"), "{reply}");
        assert!(bench.db.list_artifacts(None, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn every_fault_is_listed_and_nothing_is_saved() {
        let bench = Bench::new().await;
        let reply = bench
            .call(json!({
                "action": "create",
                "datasets": { "sales": { "rows": [{ "region": "East" }] }, "bad name": { "rows": [] } },
                "widgets": [
                    { "type": "stat", "value": { "column": "revenue" } },
                    { "type": "gauge" },
                ],
            }))
            .await;
        assert!(reply.starts_with("Error: nothing was saved."), "{reply}");
        for fault in [
            "- datasets.bad name: name a data set",
            "- widgets[0].value.column: no column \"revenue\" in data set \"sales\" (columns: region)",
            "- widgets[1].type: no widget type `gauge`",
        ] {
            assert!(reply.contains(fault), "{fault} is missing from:\n{reply}");
        }
        assert!(bench.db.list_artifacts(None, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_update_keeps_what_it_does_not_name() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "title": "Sales", "datasets": sales() }))
            .await;
        let (_, version) = bench
            .saved(json!({
                "action": "update",
                "id": id,
                "widgets": [{ "type": "stat", "title": "Total", "value": { "column": "revenue" } }],
            }))
            .await;
        assert_eq!(version, 2);
        let spec = bench.stored(&id).await;
        assert_eq!(
            spec.datasets["sales"].rows.len(),
            2,
            "the data was not sent again"
        );
        assert_eq!(spec.widgets[0].title.as_deref(), Some("Total"));
        let row = bench.db.get_artifact(&id).await.unwrap().unwrap();
        assert_eq!(row.title, "Sales");
    }

    #[tokio::test]
    async fn new_data_that_drops_a_column_a_widget_draws_is_refused() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({
                "action": "create",
                "datasets": sales(),
                "widgets": [{ "type": "stat", "value": { "column": "revenue" } }],
            }))
            .await;
        let reply = bench
            .call(json!({
                "action": "update",
                "id": id,
                "datasets": { "sales": { "rows": [{ "region": "East", "units": 3 }] } },
            }))
            .await;
        assert!(
            reply.contains("widgets[0].value.column: no column \"revenue\""),
            "{reply}"
        );
        assert_eq!(
            bench.db.get_artifact(&id).await.unwrap().unwrap().version,
            1
        );
    }

    #[tokio::test]
    async fn the_same_view_again_adds_no_version() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "title": "Sales", "datasets": sales() }))
            .await;
        let reply = bench
            .call(json!({ "action": "update", "id": id, "datasets": sales() }))
            .await;
        assert!(reply.contains("\"unchanged\""), "{reply}");
        assert_eq!(bench.db.list_artifact_versions(&id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reading_gives_the_layout_and_the_columns_and_never_the_rows() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "title": "Sales", "datasets": sales() }))
            .await;
        let one: Value =
            serde_json::from_str(&bench.call(json!({ "action": "read", "id": id })).await).unwrap();
        assert_eq!(one["title"], json!("Sales"));
        assert_eq!(one["datasets"]["sales"]["rows"], json!(2));
        assert!(!one.to_string().contains("East"), "{one}");

        let all: Value =
            serde_json::from_str(&bench.call(json!({ "action": "read" })).await).unwrap();
        assert_eq!(all["artifacts"][0]["id"], json!(id));
    }

    #[tokio::test]
    async fn an_id_that_names_nothing_says_how_to_find_one() {
        let bench = Bench::new().await;
        for action in ["update", "read"] {
            let reply = bench
                .call(json!({ "action": action, "id": "nope", "datasets": sales() }))
                .await;
            assert!(reply.contains("no artifact with id nope"), "{reply}");
        }
    }

    // ── pages ───────────────────────────────────────────────────────────────

    impl Bench {
        async fn page(&self, id: &str, version: Option<i64>) -> String {
            let (_, _, bytes) = artifacts::content(&self.db, self.root.path(), id, version)
                .await
                .unwrap()
                .unwrap();
            String::from_utf8(bytes).unwrap()
        }
    }

    const CLOCK: &str = "<!doctype html><title>Clock</title><h1 id=\"t\">12:00</h1><p>now</p>";

    #[tokio::test]
    async fn a_page_is_saved_as_the_html_it_was_given() {
        let bench = Bench::new().await;
        // `html` alone says the kind.
        for args in [
            json!({ "action": "create", "kind": "page", "title": "Clock", "html": CLOCK }),
            json!({ "action": "create", "title": "Clock", "html": CLOCK }),
        ] {
            let reply = bench.call(args).await;
            let value: Value = serde_json::from_str(&reply).unwrap();
            let id = value["artifact"]["id"].as_str().unwrap();
            assert_eq!(value["artifact"]["kind"], json!("page"));
            assert_eq!(bench.page(id, None).await, CLOCK);
            let row = bench.db.get_artifact(id).await.unwrap().unwrap();
            assert_eq!((row.kind.as_str(), row.title.as_str()), ("page", "Clock"));
            // Nothing to warn of in a page that carries all it needs.
            assert!(
                !value["note"].as_str().unwrap().contains("network"),
                "{reply}"
            );
        }
    }

    #[tokio::test]
    async fn the_writer_of_a_page_is_told_what_it_cannot_load() {
        let mut bench = Bench::new().await;
        let html = r#"<script src="https://cdn.example.com/chart.js"></script><canvas></canvas>"#;
        let create = json!({ "action": "create", "kind": "page", "html": html });

        let reply = bench.call(create.clone()).await;
        let value: Value = serde_json::from_str(&reply).unwrap();
        // Saved all the same: the person sees it and the model can mend it.
        assert_eq!(value["artifact"]["version"], json!(1));
        let note = value["note"].as_str().unwrap();
        assert!(
            note.contains("nothing loads from cdn.example.com"),
            "{note}"
        );

        bench.config.artifacts.page_allowed_hosts = vec!["cdn.example.com".to_owned()];
        let reply = bench.call(create).await;
        assert!(!reply.contains("nothing loads from"), "{reply}");
    }

    #[tokio::test]
    async fn edits_change_a_page_in_place_as_a_new_version() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "kind": "page", "title": "Clock", "html": CLOCK }))
            .await;
        let (_, version) = bench
            .saved(json!({ "action": "update", "id": id, "edits": [
                { "old": "12:00", "new": "13:00" },
                { "old": "<p>now</p>", "new": "" },
            ]}))
            .await;
        assert_eq!(version, 2);
        assert_eq!(
            bench.page(&id, None).await,
            "<!doctype html><title>Clock</title><h1 id=\"t\">13:00</h1>"
        );
        assert_eq!(bench.page(&id, Some(1)).await, CLOCK);
        // The title stays when the call names none.
        assert_eq!(
            bench.db.get_artifact(&id).await.unwrap().unwrap().title,
            "Clock"
        );

        // `html` replaces the whole page.
        let (_, version) = bench
            .saved(json!({ "action": "update", "id": id, "html": "<p>new page</p>" }))
            .await;
        assert_eq!(version, 3);
        assert_eq!(bench.page(&id, None).await, "<p>new page</p>");
    }

    #[tokio::test]
    async fn a_call_that_changes_nothing_in_a_page_adds_no_version() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "kind": "page", "title": "Clock", "html": CLOCK }))
            .await;
        let reply = bench
            .call(json!({ "action": "update", "id": id, "html": CLOCK }))
            .await;
        assert!(reply.contains("\"unchanged\""), "{reply}");
        // A new title alone is a change, and keeps the page.
        let (_, version) = bench
            .saved(json!({ "action": "update", "id": id, "title": "Wall clock" }))
            .await;
        assert_eq!(version, 2);
        assert_eq!(bench.page(&id, None).await, CLOCK);
    }

    #[tokio::test]
    async fn a_page_or_an_edit_that_does_not_hold_saves_nothing() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "kind": "page", "html": CLOCK }))
            .await;
        for (args, said) in [
            (
                json!({ "action": "update", "id": id, "edits": [{ "old": "14:00", "new": "x" }] }),
                "- edits[0].old: is not in the page",
            ),
            (
                json!({ "action": "create", "kind": "page", "html": "  " }),
                "- html: a page needs its HTML",
            ),
            (
                json!({ "action": "update", "id": id, "edits": [{ "old": "12:00", "new": "x".repeat(page::MAX_PAGE_BYTES) }] }),
                "- html: the page is",
            ),
            (
                json!({ "action": "create", "kind": "page" }),
                "- html: a page needs its HTML",
            ),
        ] {
            let reply = bench.call(args).await;
            assert!(reply.starts_with("Error: nothing was saved."), "{reply}");
            assert!(reply.contains(said), "{said}: {reply}");
        }
        assert_eq!(
            bench.db.get_artifact(&id).await.unwrap().unwrap().version,
            1
        );
        assert_eq!(bench.db.list_artifacts(None, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_field_filled_in_with_nothing_is_no_field() {
        // A model fills in every field of the schema, the ones it has no use
        // for with an empty text or list. That must not turn a view into a
        // page, or be refused as a mix of the two.
        let bench = Bench::new().await;
        let (view_id, _) = bench
            .saved(json!({ "action": "create", "datasets": sales(), "html": "", "edits": [] }))
            .await;
        let view = bench.db.get_artifact(&view_id).await.unwrap().unwrap();
        assert_eq!(view.kind, "view");
        let (_, version) = bench
            .saved(json!({ "action": "update", "id": view_id, "title": "Sales", "html": " ", "edits": [] }))
            .await;
        assert_eq!(version, 2);

        let (page_id, _) = bench
            .saved(json!({ "action": "create", "html": CLOCK, "datasets": null }))
            .await;
        let (_, version) = bench
            .saved(json!({ "action": "update", "id": page_id, "title": "Wall clock", "html": "", "edits": [] }))
            .await;
        assert_eq!(version, 2);
        assert_eq!(bench.page(&page_id, None).await, CLOCK);
    }

    #[tokio::test]
    async fn a_view_and_a_page_do_not_mix() {
        let bench = Bench::new().await;
        let (page_id, _) = bench
            .saved(json!({ "action": "create", "kind": "page", "html": CLOCK }))
            .await;
        let (view_id, _) = bench
            .saved(json!({ "action": "create", "datasets": sales() }))
            .await;
        for (args, said) in [
            (
                json!({ "action": "create", "kind": "page", "html": CLOCK, "widgets": [] }),
                "a page takes `html` (or `edits`), not widgets",
            ),
            (
                json!({ "action": "create", "kind": "view", "html": CLOCK, "datasets": sales() }),
                "a view takes `datasets`, `widgets` and `filters`, not html",
            ),
            (
                json!({ "action": "update", "id": view_id, "edits": [{ "old": "a", "new": "b" }] }),
                "not edits",
            ),
            (
                json!({ "action": "update", "id": page_id, "datasets": sales() }),
                "not datasets",
            ),
            (
                json!({ "action": "update", "id": page_id, "html": "<p>x</p>", "edits": [{ "old": "a", "new": "b" }] }),
                "not both",
            ),
            (
                json!({ "action": "create", "kind": "app", "html": CLOCK }),
                "unknown kind 'app'; use view or page",
            ),
        ] {
            let reply = bench.call(args).await;
            assert!(reply.starts_with("Error: "), "{reply}");
            assert!(reply.contains(said), "{said}: {reply}");
        }
        // Nothing above made or changed anything.
        for id in [&page_id, &view_id] {
            assert_eq!(bench.db.get_artifact(id).await.unwrap().unwrap().version, 1);
        }
        assert_eq!(bench.db.list_artifacts(None, 10).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reading_a_page_returns_the_text_an_edit_must_name() {
        let bench = Bench::new().await;
        let (id, _) = bench
            .saved(json!({ "action": "create", "kind": "page", "title": "Clock", "html": CLOCK }))
            .await;
        let read: Value =
            serde_json::from_str(&bench.call(json!({ "action": "read", "id": id })).await).unwrap();
        assert_eq!(read["html"], json!(CLOCK));
        assert_eq!(read["kind"], json!("page"));
        assert_eq!(read["version"], json!(1));
        assert_eq!(read["title"], json!("Clock"));
    }
}
