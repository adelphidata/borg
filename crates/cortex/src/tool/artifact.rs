//! `artifact` tool: make a view for the person, change it, or read it back.
//!
//! The view is shown beside the conversation, so the answer the model gets
//! is short: which artifact, which version. The content never travels in a
//! tool result, which is cut and redacted on its way to the model.
//!
//! A layout the model gets wrong is not an error of the tool: the answer
//! lists each fault with its place, and the model calls again.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::artifacts::spec::{ColumnNotes, Dataset, Faults, ViewSpec, MAX_SPEC_BYTES};
use crate::artifacts::{self, Kind};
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
    #[serde(default)]
    pub title: Option<String>,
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

/// What the model is told when its view does not hold together.
fn faults_reply(faults: Faults) -> String {
    format!(
        "Error: the view was not saved. Fix these and call again:\n{}",
        faults
            .into_lines()
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// What the model is told when a view was made or changed. The clients read
/// `artifact` out of this to show the card and open the view.
fn saved_reply(row: &ArtifactRow) -> String {
    json!({
        "artifact": { "id": row.id, "version": row.version, "kind": row.kind, "title": row.title },
        "note": "The Borg app shows this beside the conversation. Do not repeat its content in your reply.",
    })
    .to_string()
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

async fn create(
    args: &ArtifactArgs,
    db: &Database,
    root: &Path,
    session_id: &str,
    files: &DataFiles<'_>,
) -> Result<String> {
    let mut faults = Faults::default();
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
    let title = artifacts::clean_title(args.title.as_deref().unwrap_or_default());
    let row = artifacts::create(db, root, session_id, Kind::View, &title, &bytes).await?;
    Ok(saved_reply(&row))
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
    let current: ViewSpec = match serde_json::from_slice(&stored) {
        Ok(spec) => spec,
        Err(e) => {
            return Ok(refusal(&format!(
                "artifact {id} cannot be read ({e}); create a new one"
            )))
        }
    };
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
    let bytes = match finish(datasets, Some(&widgets), Some(&filters), faults) {
        Ok((_, bytes)) => bytes,
        Err(reply) => return Ok(reply),
    };
    let title = match args.title.as_deref() {
        Some(title) if !title.trim().is_empty() => artifacts::clean_title(title),
        _ => row.title.clone(),
    };
    if bytes == stored && title == row.title {
        return Ok(json!({
            "unchanged": { "id": row.id, "version": row.version },
            "note": "This is what the artifact already holds, so no version was added.",
        })
        .to_string());
    }
    match artifacts::add_version(db, root, &row, &title, &bytes).await? {
        Some(row) => Ok(saved_reply(&row)),
        None => Ok(refusal(&format!("artifact {id} was deleted"))),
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
    let spec: ViewSpec = match serde_json::from_slice(&stored) {
        Ok(spec) => spec,
        Err(e) => return Ok(refusal(&format!("artifact {id} cannot be read: {e}"))),
    };
    let mut out = spec.outline();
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
        assert!(
            reply.starts_with("Error: the view was not saved."),
            "{reply}"
        );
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
}
