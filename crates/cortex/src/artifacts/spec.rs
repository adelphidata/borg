//! What a view is made of: named data sets, and the widgets drawn from them.
//!
//! A view is data, never code. The model gives rows and a layout picked from
//! a closed catalog; the clients draw it with their own components. So a view
//! cannot run a script, cannot reach the network, and looks like the rest of
//! the app.
//!
//! Everything a model writes is read here by hand rather than through serde,
//! because the answer goes back to the model: `widgets[2].y.column: no column
//! "revnue" in data set "sales" (columns: region, revenue)` is something it
//! can fix on the next call, and "invalid type at line 1" is not. What is
//! stored is the checked form, and that does go through serde.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Rows one data set may hold. A view aggregates in the client, so this is
/// what a browser sorts and groups without the person noticing.
pub const MAX_ROWS: usize = 5_000;
pub const MAX_COLUMNS: usize = 50;
pub const MAX_DATASETS: usize = 12;
pub const MAX_WIDGETS: usize = 40;
pub const MAX_FILTERS: usize = 8;
pub const MAX_FORM_FIELDS: usize = 20;
pub const MAX_SELECT_OPTIONS: usize = 50;
pub const MAX_MARKDOWN_CHARS: usize = 20_000;
pub const MAX_TITLE_CHARS: usize = 120;
/// What one version of a view may weigh once checked and written out.
pub const MAX_SPEC_BYTES: usize = 2 * 1024 * 1024;
/// How many faults one answer lists. A model fixes a handful at a time; past
/// that the list is noise.
const MAX_ERRORS: usize = 12;

/// An enum that is one word on the wire, with the table of its words kept
/// beside it: the validator names the choices, and the catalog lists them.
macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name {
            $(#[serde(rename = $wire)] $variant),+
        }

        impl $name {
            pub const WORDS: &'static [&'static str] = &[$($wire),+];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }

            pub(crate) fn from_word(word: &str) -> Option<Self> {
                match word { $($wire => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

wire_enum! {
    /// What a column holds. It decides how a cell is shown and what a widget
    /// may do with the column: only numbers are summed, only dates are
    /// grouped by month.
    ColumnType { Text => "text", Number => "number", Date => "date", Bool => "bool" }
}

wire_enum! {
    /// How the rows of a group become one number.
    Agg { Sum => "sum", Avg => "avg", Min => "min", Max => "max", Count => "count" }
}

wire_enum! {
    ChartKind { Bar => "bar", Line => "line", Area => "area", Donut => "donut" }
}

wire_enum! {
    /// How much of the row a widget takes: a quarter, a half, or all of it.
    Size { Small => "small", Half => "half", Full => "full" }
}

wire_enum! {
    /// The span of time one point of a chart over dates stands for.
    Bucket { Day => "day", Week => "week", Month => "month", Quarter => "quarter", Year => "year" }
}

wire_enum! {
    /// The order of a chart's groups: along the axis, or by size.
    ChartSort { X => "x", Value => "value", ValueDesc => "-value" }
}

wire_enum! {
    SortDir { Asc => "asc", Desc => "desc" }
}

wire_enum! {
    FieldType {
        Text => "text",
        Textarea => "textarea",
        Number => "number",
        Date => "date",
        Select => "select",
        Checkbox => "checkbox",
    }
}

/// The checked form of a view, as stored and as sent to a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewSpec {
    pub datasets: BTreeMap<String, Dataset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    pub widgets: Vec<Widget>,
}

/// A table of rows. Every row has one cell per column, in column order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dataset {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Column {
    /// What widgets call the column.
    pub id: String,
    /// What the person reads.
    pub label: String,
    #[serde(rename = "type")]
    pub kind: ColumnType,
    /// Shown with each number: a currency sign goes in front, anything else behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// A control above the widgets that narrows every widget of one data set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    pub dataset: String,
    pub column: String,
}

/// One number from many rows. Without a column it counts rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Measure {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub agg: Agg,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSort {
    pub column: String,
    pub dir: SortDir,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FormField {
    pub id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: FieldType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Widget {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub size: Size,
    #[serde(flatten)]
    pub body: WidgetBody,
}

/// The catalog. A widget is one of these and nothing else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WidgetBody {
    /// One headline number.
    Stat { dataset: String, value: Measure },
    /// Groups of rows along an axis.
    Chart {
        chart: ChartKind,
        dataset: String,
        x: String,
        y: Measure,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        series: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bucket: Option<Bucket>,
        sort: ChartSort,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// The rows themselves.
    Table {
        dataset: String,
        /// Empty means every column.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        columns: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sort: Option<TableSort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Prose, as Markdown. Raw HTML in it is shown as text.
    Text { markdown: String },
    /// Questions for the person. What they answer goes back as a message.
    Form {
        fields: Vec<FormField>,
        submit: String,
        /// Said to Borg ahead of the answers, so it knows what they are for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    /// A heading that starts a new row.
    Section,
}

impl WidgetBody {
    pub const TYPES: &'static [&'static str] =
        &["stat", "chart", "table", "text", "form", "section"];

    /// The width a widget takes when the layout does not say.
    const fn default_size(&self) -> Size {
        match self {
            Self::Stat { .. } => Size::Small,
            Self::Chart { .. } | Self::Form { .. } => Size::Half,
            Self::Table { .. } | Self::Text { .. } | Self::Section => Size::Full,
        }
    }
}

/// The catalog as data: what the skill documents and what the clients draw.
/// A test on each side holds its copy to this.
pub fn catalog() -> Value {
    json!({
        "widget_types": WidgetBody::TYPES,
        "chart_kinds": ChartKind::WORDS,
        "aggs": Agg::WORDS,
        "sizes": Size::WORDS,
        "buckets": Bucket::WORDS,
        "chart_sorts": ChartSort::WORDS,
        "sort_dirs": SortDir::WORDS,
        "column_types": ColumnType::WORDS,
        "field_types": FieldType::WORDS,
        "limits": {
            "rows": MAX_ROWS,
            "columns": MAX_COLUMNS,
            "datasets": MAX_DATASETS,
            "widgets": MAX_WIDGETS,
            "filters": MAX_FILTERS,
            "form_fields": MAX_FORM_FIELDS,
        },
    })
}

/// The faults found in what a model wrote, each with the place it is at.
#[derive(Debug, Default)]
pub struct Faults(Vec<String>);

impl Faults {
    fn add(&mut self, path: &str, what: impl std::fmt::Display) {
        if self.0.len() < MAX_ERRORS {
            self.0.push(format!("{path}: {what}"));
        }
    }

    /// A fault found outside this module, in the same list.
    pub fn note(&mut self, path: &str, what: impl std::fmt::Display) {
        self.add(path, what);
    }

    /// Take over the faults of another check.
    pub fn extend(&mut self, more: Self) {
        for line in more.0 {
            if self.0.len() < MAX_ERRORS {
                self.0.push(line);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn into_lines(self) -> Vec<String> {
        self.0
    }
}

impl std::fmt::Display for Faults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

// ── data sets ───────────────────────────────────────────────────────────────

/// A column as the caller named it, before its cells are read.
struct Heading {
    id: Option<String>,
    label: String,
    /// The caller wrote the label for a person to read, so it stays as written.
    labelled: bool,
    kind: Option<ColumnType>,
    unit: Option<String>,
}

impl Heading {
    fn named(label: &str) -> Self {
        Self {
            id: None,
            label: label.to_owned(),
            labelled: false,
            kind: None,
            unit: None,
        }
    }
}

/// A column name as a person reads it. A name written for a program
/// (`monthly_revenue`, all lowercase, no spaces) becomes `Monthly revenue`;
/// a name that already has a capital or a space was written for a person.
pub(crate) fn readable(name: &str) -> String {
    let name = name.trim();
    if name.chars().any(|c| c.is_uppercase() || c.is_whitespace()) {
        return name.to_owned();
    }
    let spaced = name
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => name.to_owned(),
    }
}

impl Dataset {
    /// A data set as a model gives it inline: `rows` as objects, or `rows`
    /// as arrays with `columns` to say what each cell is.
    pub fn from_input(input: &Value, path: &str, faults: &mut Faults) -> Option<Self> {
        Self::read(input, None, path, faults)
    }

    fn read(
        input: &Value,
        notes: Option<ColumnNotes>,
        path: &str,
        faults: &mut Faults,
    ) -> Option<Self> {
        let Some(map) = input.as_object() else {
            faults.add(path, "must be an object with `rows` (or `path`)");
            return None;
        };
        unknown_keys(map, &["columns", "rows"], path, faults);
        let Some(rows) = map.get("rows").and_then(Value::as_array) else {
            faults.add(path, "needs `rows`: a list of objects, one per row");
            return None;
        };
        let declared = match map.get("columns") {
            None | Some(Value::Null) => None,
            Some(columns) => Some(headings(columns, &format!("{path}.columns"), faults)?),
        };
        let rows_path = format!("{path}.rows");
        let (headings, cells) = match (declared, rows.first()) {
            (Some(headings), Some(Value::Array(_))) => {
                let cells = array_rows(rows, headings.len(), &rows_path, faults)?;
                (headings, cells)
            }
            (None, Some(Value::Array(_))) => {
                faults.add(
                    &rows_path,
                    "rows are lists, so `columns` must name each cell",
                );
                return None;
            }
            (declared, _) => object_rows(rows, declared, &rows_path, faults)?,
        };
        let headings = annotate(headings, notes, faults)?;
        build(headings, cells, path, faults)
    }

    /// A data set from a CSV file, or a TSV one when `delimiter` is a tab:
    /// the first line names the columns.
    ///
    /// `notes` say how some columns read. They are applied before a cell is
    /// read, so an order number the model calls text is kept as written.
    pub fn from_csv(text: &str, delimiter: u8, notes: Option<ColumnNotes>) -> Result<Self, String> {
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .flexible(true)
            .trim(csv::Trim::All)
            .from_reader(text.as_bytes());
        let headings: Vec<Heading> = reader
            .headers()
            .map_err(|e| format!("not a CSV file: {e}"))?
            .iter()
            .map(Heading::named)
            .collect();
        if headings.is_empty() {
            return Err("the CSV file has no header line".to_owned());
        }
        let mut cells = Vec::new();
        for record in reader.records() {
            let record = record.map_err(|e| format!("not a CSV file: {e}"))?;
            // A line that stops early has empty cells at its end. A line
            // with a value too many is most often a number with a comma and
            // no quotes; to drop its tail would save a wrong number.
            if record.len() > headings.len() {
                let line = record
                    .position()
                    .map_or_else(|| "a line".to_owned(), |at| format!("line {}", at.line()));
                return Err(format!(
                    "{line} has {} values and the header names {} columns; \
                     put a value that holds a comma in quotes",
                    record.len(),
                    headings.len()
                ));
            }
            let mut row: Vec<Value> = record.iter().map(|cell| json!(cell)).collect();
            row.resize(headings.len(), Value::Null);
            cells.push(row);
        }
        let mut faults = Faults::default();
        annotate(headings, notes, &mut faults)
            .and_then(|headings| build(headings, cells, "file", &mut faults))
            .ok_or_else(|| faults.to_string())
    }

    /// A data set from a JSON file: a list of row objects, or the inline form.
    pub fn from_json_text(text: &str, notes: Option<ColumnNotes>) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
        let input = match value {
            Value::Array(_) => json!({ "rows": value }),
            other => other,
        };
        let mut faults = Faults::default();
        Self::read(&input, notes, "file", &mut faults).ok_or_else(|| faults.to_string())
    }

    fn column(&self, id: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.id == id)
    }

    fn column_ids(&self) -> String {
        self.columns
            .iter()
            .map(|column| column.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// What a model says about some columns of a file: a label, a type, a unit.
/// The file names the columns and holds the rows; these only say how to read
/// the ones they name, so the rows do not pass through the model.
pub struct ColumnNotes(Vec<Heading>);

impl ColumnNotes {
    /// `columns` beside a `path`, as the model wrote it.
    pub fn parse(input: &Value, path: &str, faults: &mut Faults) -> Option<Self> {
        headings(input, path, faults).map(Self)
    }
}

/// Put the notes on the columns they name, by the name in the file or by the
/// id that name becomes. A note on a column the file does not have is a fault.
fn annotate(
    mut headings: Vec<Heading>,
    notes: Option<ColumnNotes>,
    faults: &mut Faults,
) -> Option<Vec<Heading>> {
    let own = |h: &Heading| h.id.clone().unwrap_or_else(|| h.label.clone());
    // The id each column gets, as the data set will have it: a second
    // `Total` is `total_2` here too.
    let mut taken = BTreeSet::new();
    let ids: Vec<String> = headings
        .iter()
        .map(|h| unique_id(&own(h), &mut taken))
        .collect();
    let mut fits = true;
    for note in notes.map(|notes| notes.0).unwrap_or_default() {
        let name = note.id.as_deref().unwrap_or(&note.label);
        // The name as the file has it, then the id, then the name written
        // another way (`Zip Code` for `zip_code`): the nearest reading first,
        // so of two columns that read alike the one that was named is taken.
        let at = headings
            .iter()
            .position(|h| own(h) == name)
            .or_else(|| ids.iter().position(|id| id == name))
            .or_else(|| {
                let plain = unique_id(name, &mut BTreeSet::new());
                ids.iter().position(|id| *id == plain)
            });
        let Some(heading) = at.and_then(|at| headings.get_mut(at)) else {
            faults.add(
                "columns",
                format!("no column `{name}`; the columns are {}", ids.join(", ")),
            );
            fits = false;
            continue;
        };
        if note.labelled {
            heading.label = note.label;
            heading.labelled = true;
        }
        heading.kind = note.kind.or(heading.kind);
        heading.unit = note.unit.or(heading.unit.take());
    }
    fits.then_some(headings)
}

/// `columns` as a model wrote it: names, or objects with `id` and maybe
/// `label`, `type` and `unit`.
fn headings(input: &Value, path: &str, faults: &mut Faults) -> Option<Vec<Heading>> {
    let Some(list) = input.as_array() else {
        faults.add(path, "must be a list");
        return None;
    };
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let at = format!("{path}[{i}]");
        match item {
            Value::String(name) => out.push(Heading {
                id: Some(name.clone()),
                ..Heading::named(name)
            }),
            Value::Object(map) => {
                unknown_keys(map, &["id", "label", "type", "unit"], &at, faults);
                let Some(id) = req_str(map, "id", &at, faults) else {
                    continue;
                };
                let kind = opt_str(map, "type", &at, faults).and_then(|word| {
                    word_of(
                        word,
                        ColumnType::from_word,
                        ColumnType::WORDS,
                        &format!("{at}.type"),
                        faults,
                    )
                });
                let unit = opt_str(map, "unit", &at, faults)
                    .map(|unit| unit.chars().take(8).collect::<String>())
                    .filter(|unit| !unit.is_empty());
                let label = opt_str(map, "label", &at, faults);
                out.push(Heading {
                    id: Some(id.to_owned()),
                    label: label.unwrap_or(id).to_owned(),
                    labelled: label.is_some(),
                    kind,
                    unit,
                });
            }
            _ => faults.add(&at, "must be a column name or an object with `id`"),
        }
    }
    Some(out)
}

fn array_rows(
    rows: &[Value],
    width: usize,
    path: &str,
    faults: &mut Faults,
) -> Option<Vec<Vec<Value>>> {
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let Some(cells) = row.as_array() else {
            faults.add(
                &format!("{path}[{i}]"),
                "every row must be a list, as the first is",
            );
            return None;
        };
        if cells.len() != width {
            faults.add(
                &format!("{path}[{i}]"),
                format!("has {} cells and there are {width} columns", cells.len()),
            );
            return None;
        }
        out.push(cells.clone());
    }
    Some(out)
}

/// Rows given as objects. Without declared columns, the columns are every
/// key any row has, in the order JSON gives them.
fn object_rows(
    rows: &[Value],
    declared: Option<Vec<Heading>>,
    path: &str,
    faults: &mut Faults,
) -> Option<(Vec<Heading>, Vec<Vec<Value>>)> {
    let mut maps = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let Some(map) = row.as_object() else {
            faults.add(&format!("{path}[{i}]"), "every row must be an object");
            return None;
        };
        maps.push(map);
    }
    let headings = declared.unwrap_or_else(|| {
        let mut seen = BTreeSet::new();
        let mut keys = Vec::new();
        for map in &maps {
            for key in map.keys() {
                if seen.insert(key.as_str()) {
                    keys.push(key.as_str());
                }
            }
        }
        keys.into_iter()
            .map(|key| Heading {
                id: None,
                ..Heading::named(key)
            })
            .collect()
    });
    // A declared column is looked up by the id the model gave it; a found
    // one by the key itself, which is its label.
    let cells = maps
        .iter()
        .map(|map| {
            headings
                .iter()
                .map(|h| {
                    let key = h.id.as_deref().unwrap_or(&h.label);
                    map.get(key).cloned().unwrap_or(Value::Null)
                })
                .collect()
        })
        .collect();
    Some((headings, cells))
}

/// Give every column an id and a type, and bring every cell to that type.
fn build(
    headings: Vec<Heading>,
    mut rows: Vec<Vec<Value>>,
    path: &str,
    faults: &mut Faults,
) -> Option<Dataset> {
    if headings.is_empty() {
        faults.add(path, "has no columns");
        return None;
    }
    if headings.len() > MAX_COLUMNS {
        faults.add(
            path,
            format!(
                "has {} columns; a data set holds at most {MAX_COLUMNS}",
                headings.len()
            ),
        );
        return None;
    }
    if rows.len() > MAX_ROWS {
        faults.add(
            path,
            format!(
                "has {} rows; a data set holds at most {MAX_ROWS}. Aggregate or filter the data first.",
                rows.len()
            ),
        );
        return None;
    }

    let mut taken = BTreeSet::new();
    let mut columns = Vec::with_capacity(headings.len());
    let mut fits = true;
    for (index, heading) in headings.into_iter().enumerate() {
        let id = unique_id(heading.id.as_deref().unwrap_or(&heading.label), &mut taken);
        let kind = heading
            .kind
            .unwrap_or_else(|| infer(rows.iter().map(|row| &row[index])));
        for (r, row) in rows.iter_mut().enumerate() {
            match coerce(&row[index], kind) {
                Ok(cell) => row[index] = cell,
                Err(why) => {
                    faults.add(&format!("{path}.rows[{r}].{id}"), why);
                    fits = false;
                    break;
                }
            }
        }
        columns.push(Column {
            id,
            label: if heading.labelled {
                heading.label.trim().to_owned()
            } else {
                readable(&heading.label)
            },
            kind,
            unit: heading.unit,
        });
    }
    fits.then_some(Dataset { columns, rows })
}

/// An id made of `raw`: lowercase letters, digits and `_`, not taken yet.
fn unique_id(raw: &str, taken: &mut BTreeSet<String>) -> String {
    let mut id = String::new();
    for c in raw.trim().chars() {
        if c.is_ascii_alphanumeric() {
            id.push(c.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('_') {
            id.push('_');
        }
    }
    let id = id.trim_end_matches('_');
    let mut id = if id.is_empty() {
        "column".to_owned()
    } else {
        id.to_owned()
    };
    if id.starts_with(|c: char| c.is_ascii_digit()) {
        id.insert(0, '_');
    }
    let base = id.clone();
    let mut n = 2;
    while !taken.insert(id.clone()) {
        id = format!("{base}_{n}");
        n += 1;
    }
    id
}

fn is_blank(cell: &Value) -> bool {
    match cell {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

/// The type every filled cell of a column agrees on, or text.
fn infer<'a>(cells: impl Iterator<Item = &'a Value>) -> ColumnType {
    let mut kind = None;
    for cell in cells.filter(|cell| !is_blank(cell)) {
        let this = match cell {
            Value::Number(_) => ColumnType::Number,
            Value::Bool(_) => ColumnType::Bool,
            Value::String(text) if is_code(text) => return ColumnType::Text,
            Value::String(text) if number_of(text).is_some() => ColumnType::Number,
            Value::String(text) if bool_of(text).is_some() => ColumnType::Bool,
            Value::String(text) if is_date(text) => ColumnType::Date,
            _ => return ColumnType::Text,
        };
        match kind {
            None => kind = Some(this),
            Some(seen) if seen == this => {}
            Some(_) => return ColumnType::Text,
        }
    }
    kind.unwrap_or(ColumnType::Text)
}

fn coerce(cell: &Value, kind: ColumnType) -> Result<Value, String> {
    if is_blank(cell) {
        return Ok(Value::Null);
    }
    let mismatch = || format!("`{cell}` is not a {} value", kind.as_str());
    match (kind, cell) {
        (ColumnType::Text, Value::String(text)) => Ok(json!(text)),
        (ColumnType::Text, Value::Number(_) | Value::Bool(_)) => Ok(json!(cell.to_string())),
        (ColumnType::Number, Value::Number(n)) => n
            .as_f64()
            .filter(|n| n.is_finite())
            .map(|_| cell.clone())
            .ok_or_else(mismatch),
        (ColumnType::Number, Value::String(text)) => {
            number_of(text).map(|n| json!(n)).ok_or_else(mismatch)
        }
        (ColumnType::Bool, Value::Bool(_)) => Ok(cell.clone()),
        (ColumnType::Bool, Value::String(text)) => {
            bool_of(text).map(|b| json!(b)).ok_or_else(mismatch)
        }
        (ColumnType::Date, Value::String(text)) if is_date(text) => Ok(json!(text.trim())),
        (ColumnType::Date, _) => Err(format!("`{cell}` is not a date; write dates as YYYY-MM-DD")),
        _ if cell.is_array() || cell.is_object() => {
            Err("a cell must be text, a number, true/false or empty".to_owned())
        }
        _ => Err(mismatch()),
    }
}

/// Digits that name a thing and count nothing: a postal code, a phone
/// number, an account id. The leading zero tells them from a number, which
/// is never written with one; read as a number, `02139` would lose it.
fn is_code(text: &str) -> bool {
    let mut digits = text.trim().chars();
    digits.next() == Some('0') && digits.next().is_some_and(|c| c.is_ascii_digit())
}

/// A number as a spreadsheet writes it: `1,234.5`, `$40`, `12%`.
fn number_of(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text.strip_suffix('%').unwrap_or(text).trim_end();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let text = text.trim_start_matches(['$', '€', '£', '¥']);
    if !text.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let plain = if text.contains(',') {
        without_thousands_commas(text)?
    } else {
        text.to_owned()
    };
    let n: f64 = plain.parse().ok()?;
    n.is_finite().then_some(if negative { -n } else { n })
}

/// `1,234,567.5` as `1234567.5`. Commas anywhere else make it a list or a
/// decimal comma, and neither is a number this reads.
fn without_thousands_commas(text: &str) -> Option<String> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.contains(',') {
        return None;
    }
    let mut groups = whole.split(',');
    let first = groups.next()?;
    let digits = |group: &str| group.bytes().all(|b| b.is_ascii_digit());
    if !(1..=3).contains(&first.len()) || !digits(first) {
        return None;
    }
    let mut plain = first.to_owned();
    for group in groups {
        if group.len() != 3 || !digits(group) {
            return None;
        }
        plain.push_str(group);
    }
    if text.contains('.') {
        plain.push('.');
        plain.push_str(fraction);
    }
    Some(plain)
}

fn bool_of(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// `YYYY-MM-DD`, alone or leading a time.
fn is_date(text: &str) -> bool {
    let text = text.trim();
    let Some(day) = text.get(..10) else {
        return false;
    };
    let rest = &text[10..];
    (rest.is_empty() || rest.starts_with(['T', ' ']))
        && chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok()
}

// ── the layout ──────────────────────────────────────────────────────────────

impl ViewSpec {
    /// Check a layout against its data. `widgets` and `filters` are what the
    /// model wrote; `datasets` were read already.
    pub fn check(
        datasets: BTreeMap<String, Dataset>,
        widgets: &Value,
        filters: Option<&Value>,
    ) -> Result<Self, Faults> {
        let mut faults = Faults::default();
        if datasets.len() > MAX_DATASETS {
            faults.add(
                "datasets",
                format!(
                    "{} data sets; a view holds at most {MAX_DATASETS}",
                    datasets.len()
                ),
            );
        }
        let widgets = check_widgets(widgets, &datasets, &mut faults);
        let filters = filters
            .filter(|filters| !filters.is_null())
            .map(|filters| check_filters(filters, &datasets, &mut faults))
            .unwrap_or_default();
        if faults.is_empty() {
            Ok(Self {
                datasets,
                filters,
                widgets,
            })
        } else {
            Err(faults)
        }
    }

    /// The layout a view gets when none was asked for: every data set as a
    /// table, so the data is at least on screen.
    pub fn tables_of(datasets: BTreeMap<String, Dataset>) -> Self {
        let widgets = datasets
            .keys()
            .enumerate()
            .map(|(i, name)| Widget {
                id: format!("w{}", i + 1),
                title: Some(name.clone()),
                size: Size::Full,
                body: WidgetBody::Table {
                    dataset: name.clone(),
                    columns: Vec::new(),
                    sort: None,
                    limit: None,
                },
            })
            .collect();
        Self {
            datasets,
            filters: Vec::new(),
            widgets,
        }
    }

    /// The view without its rows: what a model needs to change it.
    pub fn outline(&self) -> Value {
        json!({
            "datasets": self.datasets.iter().map(|(name, data)| {
                (name.clone(), json!({ "columns": data.columns, "rows": data.rows.len() }))
            }).collect::<Map<String, Value>>(),
            "filters": self.filters,
            "widgets": self.widgets,
        })
    }
}

fn check_filters(
    input: &Value,
    datasets: &BTreeMap<String, Dataset>,
    faults: &mut Faults,
) -> Vec<Filter> {
    let Some(list) = input.as_array() else {
        faults.add("filters", "must be a list");
        return Vec::new();
    };
    if list.len() > MAX_FILTERS {
        faults.add(
            "filters",
            format!("{} filters; a view holds at most {MAX_FILTERS}", list.len()),
        );
    }
    let mut out: Vec<Filter> = Vec::new();
    for (i, item) in list.iter().enumerate() {
        let at = format!("filters[{i}]");
        let Some(map) = item.as_object() else {
            faults.add(&at, "must be an object with `dataset` and `column`");
            continue;
        };
        unknown_keys(map, &["dataset", "column"], &at, faults);
        let Some((name, data)) = dataset_of(map, datasets, &at, faults) else {
            continue;
        };
        let Some(column) = column_of(map, "column", data, name, &at, faults) else {
            continue;
        };
        if column.kind == ColumnType::Number {
            faults.add(
                &format!("{at}.column"),
                format!(
                    "`{}` is a number column; a filter works on text, bool and date columns",
                    column.id
                ),
            );
            continue;
        }
        let filter = Filter {
            dataset: name.to_owned(),
            column: column.id.clone(),
        };
        if out.contains(&filter) {
            faults.add(&at, "the same filter is listed twice");
        } else {
            out.push(filter);
        }
    }
    out
}

fn check_widgets(
    input: &Value,
    datasets: &BTreeMap<String, Dataset>,
    faults: &mut Faults,
) -> Vec<Widget> {
    let Some(list) = input.as_array() else {
        faults.add("widgets", "must be a list");
        return Vec::new();
    };
    if list.is_empty() {
        faults.add("widgets", "a view needs at least one widget");
    }
    if list.len() > MAX_WIDGETS {
        faults.add(
            "widgets",
            format!("{} widgets; a view holds at most {MAX_WIDGETS}", list.len()),
        );
    }
    let mut taken: BTreeSet<String> = list
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let at = format!("widgets[{i}]");
        let Some(map) = item.as_object() else {
            faults.add(&at, "must be an object with a `type`");
            continue;
        };
        let Some(kind) = req_str(map, "type", &at, faults) else {
            continue;
        };
        let Some(body) = check_body(kind, map, datasets, &at, faults) else {
            continue;
        };
        let id = match opt_str(map, "id", &at, faults) {
            Some(id) => {
                let fits = (1..=40).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if !fits {
                    faults.add(
                        &format!("{at}.id"),
                        "use up to 40 letters, digits, `_` or `-`",
                    );
                } else if !seen.insert(id.to_owned()) {
                    faults.add(
                        &format!("{at}.id"),
                        format!("`{id}` is used by an earlier widget"),
                    );
                }
                id.to_owned()
            }
            None => {
                let mut n = i + 1;
                while !taken.insert(format!("w{n}")) {
                    n += 1;
                }
                format!("w{n}")
            }
        };
        let title = opt_str(map, "title", &at, faults)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(|title| title.chars().take(MAX_TITLE_CHARS).collect::<String>());
        if matches!(body, WidgetBody::Section) && title.is_none() {
            faults.add(&at, "a section needs a `title`");
        }
        let size = match opt_str(map, "size", &at, faults) {
            // A heading always takes the row.
            _ if matches!(body, WidgetBody::Section) => Size::Full,
            Some(word) => word_of(
                word,
                Size::from_word,
                Size::WORDS,
                &format!("{at}.size"),
                faults,
            )
            .unwrap_or(Size::Full),
            None => body.default_size(),
        };
        out.push(Widget {
            id,
            title,
            size,
            body,
        });
    }
    out
}

/// Keys every widget may carry, whatever its type.
const COMMON_KEYS: [&str; 4] = ["id", "type", "title", "size"];

fn check_body(
    kind: &str,
    map: &Map<String, Value>,
    datasets: &BTreeMap<String, Dataset>,
    at: &str,
    faults: &mut Faults,
) -> Option<WidgetBody> {
    let keys = |own: &[&'static str]| -> Vec<&'static str> {
        COMMON_KEYS
            .iter()
            .copied()
            .chain(own.iter().copied())
            .collect()
    };
    match kind {
        "stat" => {
            unknown_keys(map, &keys(&["dataset", "value"]), at, faults);
            let (name, data) = dataset_of(map, datasets, at, faults)?;
            let value = measure_of(map, "value", data, name, at, faults)?;
            Some(WidgetBody::Stat {
                dataset: name.to_owned(),
                value,
            })
        }
        "chart" => {
            unknown_keys(
                map,
                &keys(&[
                    "chart", "dataset", "x", "y", "series", "bucket", "sort", "limit",
                ]),
                at,
                faults,
            );
            let chart = req_str(map, "chart", at, faults).and_then(|word| {
                word_of(
                    word,
                    ChartKind::from_word,
                    ChartKind::WORDS,
                    &format!("{at}.chart"),
                    faults,
                )
            });
            let (name, data) = dataset_of(map, datasets, at, faults)?;
            let x = column_of(map, "x", data, name, at, faults);
            let y = measure_of(map, "y", data, name, at, faults);
            let series = match map.get("series") {
                None | Some(Value::Null) => None,
                Some(_) => {
                    let column = column_of(map, "series", data, name, at, faults)?;
                    if column.kind == ColumnType::Number {
                        faults.add(
                            &format!("{at}.series"),
                            format!(
                                "`{}` is a number column; a series splits by a text or bool column",
                                column.id
                            ),
                        );
                    }
                    Some(column.id.clone())
                }
            };
            let (chart, x, y) = (chart?, x?, y?);
            if chart == ChartKind::Donut && series.is_some() {
                faults.add(
                    &format!("{at}.series"),
                    "a donut has one ring; leave `series` out",
                );
            }
            let bucket = opt_str(map, "bucket", at, faults).and_then(|word| {
                word_of(
                    word,
                    Bucket::from_word,
                    Bucket::WORDS,
                    &format!("{at}.bucket"),
                    faults,
                )
            });
            if bucket.is_some() && x.kind != ColumnType::Date {
                faults.add(
                    &format!("{at}.bucket"),
                    format!(
                        "`{}` is not a date column, so it has no day, month or year to group by",
                        x.id
                    ),
                );
            }
            let sort = match opt_str(map, "sort", at, faults) {
                Some(word) => word_of(
                    word,
                    ChartSort::from_word,
                    ChartSort::WORDS,
                    &format!("{at}.sort"),
                    faults,
                )?,
                // Time and lines read along the axis; bars and slices by size.
                None if x.kind == ColumnType::Date
                    || matches!(chart, ChartKind::Line | ChartKind::Area) =>
                {
                    ChartSort::X
                }
                None => ChartSort::ValueDesc,
            };
            Some(WidgetBody::Chart {
                chart,
                dataset: name.to_owned(),
                x: x.id.clone(),
                y,
                series,
                bucket,
                sort,
                limit: limit_of(map, 100, at, faults),
            })
        }
        "table" => {
            unknown_keys(
                map,
                &keys(&["dataset", "columns", "sort", "limit"]),
                at,
                faults,
            );
            let (name, data) = dataset_of(map, datasets, at, faults)?;
            let mut columns = Vec::new();
            match map.get("columns") {
                None | Some(Value::Null) => {}
                Some(Value::Array(list)) => {
                    for (i, item) in list.iter().enumerate() {
                        let place = format!("{at}.columns[{i}]");
                        match item.as_str().map(|id| (id, data.column(id))) {
                            Some((_, Some(column))) => columns.push(column.id.clone()),
                            Some((id, None)) => faults.add(&place, no_column(id, name, data)),
                            None => faults.add(&place, "must be a column id"),
                        }
                    }
                }
                Some(_) => faults.add(&format!("{at}.columns"), "must be a list of column ids"),
            }
            let sort = match map.get("sort") {
                None | Some(Value::Null) => None,
                Some(Value::Object(sort)) => {
                    let place = format!("{at}.sort");
                    unknown_keys(sort, &["column", "dir"], &place, faults);
                    let column = column_of(sort, "column", data, name, &place, faults)?;
                    let dir = match opt_str(sort, "dir", &place, faults) {
                        Some(word) => word_of(
                            word,
                            SortDir::from_word,
                            SortDir::WORDS,
                            &format!("{place}.dir"),
                            faults,
                        )?,
                        None => SortDir::Asc,
                    };
                    Some(TableSort {
                        column: column.id.clone(),
                        dir,
                    })
                }
                Some(_) => {
                    faults.add(
                        &format!("{at}.sort"),
                        "must be an object with `column` and `dir`",
                    );
                    None
                }
            };
            Some(WidgetBody::Table {
                dataset: name.to_owned(),
                columns,
                sort,
                limit: limit_of(map, 500, at, faults),
            })
        }
        "text" => {
            unknown_keys(map, &keys(&["markdown"]), at, faults);
            let markdown = req_str(map, "markdown", at, faults)?;
            if markdown.trim().is_empty() {
                faults.add(&format!("{at}.markdown"), "is empty");
            }
            if markdown.chars().count() > MAX_MARKDOWN_CHARS {
                faults.add(
                    &format!("{at}.markdown"),
                    format!("is longer than {MAX_MARKDOWN_CHARS} characters"),
                );
            }
            Some(WidgetBody::Text {
                markdown: markdown.to_owned(),
            })
        }
        "form" => {
            unknown_keys(map, &keys(&["fields", "submit", "prompt"]), at, faults);
            let fields = check_fields(map.get("fields"), &format!("{at}.fields"), faults);
            Some(WidgetBody::Form {
                fields,
                submit: opt_str(map, "submit", at, faults)
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .unwrap_or("Submit")
                    .to_owned(),
                prompt: opt_str(map, "prompt", at, faults)
                    .map(str::trim)
                    .filter(|prompt| !prompt.is_empty())
                    .map(str::to_owned),
            })
        }
        "section" => {
            unknown_keys(map, &keys(&[]), at, faults);
            Some(WidgetBody::Section)
        }
        other => {
            faults.add(
                &format!("{at}.type"),
                format!(
                    "no widget type `{other}`; use one of: {}",
                    WidgetBody::TYPES.join(", ")
                ),
            );
            None
        }
    }
}

fn check_fields(input: Option<&Value>, at: &str, faults: &mut Faults) -> Vec<FormField> {
    let Some(list) = input
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
    else {
        faults.add(at, "a form needs a list of fields");
        return Vec::new();
    };
    if list.len() > MAX_FORM_FIELDS {
        faults.add(
            at,
            format!(
                "{} fields; a form holds at most {MAX_FORM_FIELDS}",
                list.len()
            ),
        );
    }
    let mut taken = BTreeSet::new();
    let mut out = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let place = format!("{at}[{i}]");
        let Some(map) = item.as_object() else {
            faults.add(&place, "must be an object with `label`");
            continue;
        };
        unknown_keys(
            map,
            &["id", "label", "type", "options", "required", "placeholder"],
            &place,
            faults,
        );
        let Some(label) = req_str(map, "label", &place, faults) else {
            continue;
        };
        let kind = match opt_str(map, "type", &place, faults) {
            Some(word) => {
                match word_of(
                    word,
                    FieldType::from_word,
                    FieldType::WORDS,
                    &format!("{place}.type"),
                    faults,
                ) {
                    Some(kind) => kind,
                    None => continue,
                }
            }
            None => FieldType::Text,
        };
        let mut options = Vec::new();
        match map.get("options") {
            None | Some(Value::Null) => {}
            Some(Value::Array(list)) if list.len() <= MAX_SELECT_OPTIONS => {
                for (o, option) in list.iter().enumerate() {
                    match option
                        .as_str()
                        .map(str::trim)
                        .filter(|option| !option.is_empty())
                    {
                        Some(option) => options.push(option.to_owned()),
                        None => faults.add(&format!("{place}.options[{o}]"), "must be text"),
                    }
                }
            }
            Some(_) => faults.add(
                &format!("{place}.options"),
                format!("must be a list of at most {MAX_SELECT_OPTIONS} choices"),
            ),
        }
        match (kind, options.is_empty()) {
            (FieldType::Select, true) => {
                faults.add(&place, "a select field needs `options`");
            }
            (FieldType::Select, false) | (_, true) => {}
            (_, false) => faults.add(
                &format!("{place}.options"),
                "only a select field has options",
            ),
        }
        let required = match map.get("required") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(required)) => *required,
            Some(_) => {
                faults.add(&format!("{place}.required"), "must be true or false");
                false
            }
        };
        out.push(FormField {
            id: unique_id(
                opt_str(map, "id", &place, faults).unwrap_or(label),
                &mut taken,
            ),
            label: label.trim().to_owned(),
            kind,
            options,
            required,
            placeholder: opt_str(map, "placeholder", &place, faults).map(str::to_owned),
        });
    }
    out
}

// ── reading what a model wrote ──────────────────────────────────────────────

fn unknown_keys(map: &Map<String, Value>, allowed: &[&str], at: &str, faults: &mut Faults) {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            faults.add(
                at,
                format!("unknown key `{key}`; it takes: {}", allowed.join(", ")),
            );
        }
    }
}

fn req_str<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    at: &str,
    faults: &mut Faults,
) -> Option<&'a str> {
    match map.get(key) {
        Some(Value::String(text)) => Some(text),
        Some(_) => {
            faults.add(&format!("{at}.{key}"), "must be text");
            None
        }
        None => {
            faults.add(at, format!("needs `{key}`"));
            None
        }
    }
}

fn opt_str<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    at: &str,
    faults: &mut Faults,
) -> Option<&'a str> {
    match map.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text),
        Some(_) => {
            faults.add(&format!("{at}.{key}"), "must be text");
            None
        }
    }
}

fn word_of<T>(
    word: &str,
    parse: fn(&str) -> Option<T>,
    words: &[&str],
    at: &str,
    faults: &mut Faults,
) -> Option<T> {
    let found = parse(word);
    if found.is_none() {
        faults.add(at, format!("`{word}` is not one of: {}", words.join(", ")));
    }
    found
}

fn limit_of(map: &Map<String, Value>, most: u64, at: &str, faults: &mut Faults) -> Option<u32> {
    match map.get("limit") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().filter(|n| (1..=most).contains(n)) {
            Some(n) => u32::try_from(n).ok(),
            None => {
                faults.add(
                    &format!("{at}.limit"),
                    format!("must be a whole number from 1 to {most}"),
                );
                None
            }
        },
    }
}

fn dataset_of<'a>(
    map: &Map<String, Value>,
    datasets: &'a BTreeMap<String, Dataset>,
    at: &str,
    faults: &mut Faults,
) -> Option<(&'a str, &'a Dataset)> {
    // With one data set there is nothing to choose between.
    let name = match (opt_str(map, "dataset", at, faults), datasets.len()) {
        (Some(name), _) => name,
        (None, 1) => datasets.keys().next()?,
        (None, _) => {
            faults.add(at, "needs `dataset`");
            return None;
        }
    };
    match datasets.get_key_value(name) {
        Some((name, data)) => Some((name, data)),
        None => {
            let known: Vec<&str> = datasets.keys().map(String::as_str).collect();
            faults.add(
                &format!("{at}.dataset"),
                format!("no data set \"{name}\" (data sets: {})", known.join(", ")),
            );
            None
        }
    }
}

fn no_column(id: &str, name: &str, data: &Dataset) -> String {
    format!(
        "no column \"{id}\" in data set \"{name}\" (columns: {})",
        data.column_ids()
    )
}

fn column_of<'a>(
    map: &Map<String, Value>,
    key: &str,
    data: &'a Dataset,
    name: &str,
    at: &str,
    faults: &mut Faults,
) -> Option<&'a Column> {
    let id = req_str(map, key, at, faults)?;
    let column = data.column(id);
    if column.is_none() {
        faults.add(&format!("{at}.{key}"), no_column(id, name, data));
    }
    column
}

/// `{column, agg}`. Only `count` works without a number column: it counts
/// rows, or the filled cells of the column it is given.
fn measure_of(
    map: &Map<String, Value>,
    key: &str,
    data: &Dataset,
    name: &str,
    at: &str,
    faults: &mut Faults,
) -> Option<Measure> {
    let place = format!("{at}.{key}");
    let Some(measure) = map.get(key).and_then(Value::as_object) else {
        faults.add(at, format!("needs `{key}`: {{\"column\": …, \"agg\": …}}"));
        return None;
    };
    unknown_keys(measure, &["column", "agg"], &place, faults);
    let column = match measure.get("column") {
        None | Some(Value::Null) => None,
        Some(_) => Some(column_of(measure, "column", data, name, &place, faults)?),
    };
    let agg = match opt_str(measure, "agg", &place, faults) {
        Some(word) => word_of(
            word,
            Agg::from_word,
            Agg::WORDS,
            &format!("{place}.agg"),
            faults,
        )?,
        None if column.is_some() => Agg::Sum,
        None => Agg::Count,
    };
    match (agg, column) {
        (Agg::Count, _) => {}
        (_, None) => {
            faults.add(&place, format!("`{}` needs a `column`", agg.as_str()));
            return None;
        }
        (_, Some(column)) if column.kind != ColumnType::Number => {
            faults.add(
                &format!("{place}.column"),
                format!(
                    "`{}` is a {} column; `{}` needs a number column (use `count` to count rows)",
                    column.id,
                    column.kind.as_str(),
                    agg.as_str()
                ),
            );
            return None;
        }
        _ => {}
    }
    Some(Measure {
        column: column.map(|column| column.id.clone()),
        agg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sales() -> BTreeMap<String, Dataset> {
        let mut faults = Faults::default();
        let data = Dataset::from_input(
            &json!({ "rows": [
                { "region": "East", "revenue": 120.5, "day": "2026-01-03", "won": true },
                { "region": "West", "revenue": 80, "day": "2026-02-11", "won": false },
            ]}),
            "datasets.sales",
            &mut faults,
        );
        assert!(faults.is_empty(), "{faults}");
        BTreeMap::from([("sales".to_owned(), data.unwrap())])
    }

    fn faults_of(widgets: Value) -> Vec<String> {
        ViewSpec::check(sales(), &widgets, None)
            .expect_err("the layout has a fault")
            .into_lines()
    }

    /// The clients draw from their own copy of the catalog, and the skill
    /// documents it for the model. A word added here and not there is a
    /// widget the model is never told of, or one a client cannot draw.
    #[test]
    fn the_clients_and_the_skill_hold_the_same_catalog() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../packages/ui/src/view/catalog.json"
        ))
        .unwrap();
        assert_eq!(
            fixture,
            catalog(),
            "packages/ui/src/view/catalog.json is out of step"
        );

        let skill = include_str!("../../skills/generative-ui/SKILL.md");
        for (list, words) in catalog().as_object().unwrap() {
            let Some(words) = words.as_array() else {
                continue;
            };
            for word in words.iter().filter_map(Value::as_str) {
                assert!(
                    skill.contains(&format!("`{word}`")),
                    "the generative-ui skill does not name `{word}` ({list})"
                );
            }
        }
        for limit in [MAX_ROWS, MAX_COLUMNS, MAX_DATASETS, MAX_WIDGETS] {
            assert!(
                skill.contains(&limit.to_string()),
                "the skill does not give the limit {limit}"
            );
        }
    }

    #[test]
    fn a_column_takes_the_type_its_cells_agree_on() {
        let data = &sales()["sales"];
        let kinds: Vec<(&str, ColumnType)> = data
            .columns
            .iter()
            .map(|column| (column.id.as_str(), column.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("day", ColumnType::Date),
                ("region", ColumnType::Text),
                ("revenue", ColumnType::Number),
                ("won", ColumnType::Bool),
            ]
        );
    }

    #[test]
    fn a_column_named_for_a_program_gets_a_label_for_a_person() {
        for (name, label) in [
            ("revenue", "Revenue"),
            ("monthly_revenue", "Monthly revenue"),
            ("order-count", "Order count"),
            ("__q1__", "Q1"),
            // Written for a person already: left as it is.
            ("Monthly Revenue ($)", "Monthly Revenue ($)"),
            ("ARR", "ARR"),
            ("pH", "pH"),
            ("net new", "net new"),
            ("_", "_"),
        ] {
            assert_eq!(readable(name), label, "{name}");
        }
        // A label the model wrote is kept as written, lowercase or not.
        let mut faults = Faults::default();
        let data = Dataset::from_input(
            &json!({
                "columns": [{ "id": "mass", "label": "kg" }, "unit_price"],
                "rows": [[1, 2]],
            }),
            "datasets.d",
            &mut faults,
        )
        .unwrap();
        let labels: Vec<&str> = data.columns.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["kg", "Unit price"]);
    }

    fn notes(input: Value) -> Option<ColumnNotes> {
        let mut faults = Faults::default();
        let notes = ColumnNotes::parse(&input, "columns", &mut faults);
        assert!(faults.is_empty(), "{faults}");
        notes
    }

    #[test]
    fn a_file_column_takes_a_label_a_unit_and_a_type_from_the_model() {
        let csv = "Order No,revenue,day\n1001,1200,2026-01-05\n";
        // Read alone, an order number is a number like any other.
        let plain = Dataset::from_csv(csv, b',', None).unwrap();
        assert_eq!(plain.rows[0][0], json!(1001.0));

        let data = Dataset::from_csv(
            csv,
            b',',
            notes(json!([
                { "id": "Order No", "type": "text" },
                { "id": "revenue", "label": "Net revenue", "unit": "$" },
            ])),
        )
        .unwrap();
        assert_eq!(data.columns[0].kind, ColumnType::Text);
        assert_eq!(data.rows[0][0], json!("1001"));
        assert_eq!(data.columns[1].label, "Net revenue");
        assert_eq!(data.columns[1].unit.as_deref(), Some("$"));
        assert_eq!(data.rows[0][1], json!(1200.0));
        // A column that is not named stays as the file has it.
        assert_eq!(data.columns[2].label, "Day");
        assert_eq!(data.columns[2].kind, ColumnType::Date);

        // The same for rows in a JSON file, named by id.
        let data = Dataset::from_json_text(
            r#"[{"Order No": "1001", "revenue": 5}]"#,
            notes(json!([{ "id": "order_no", "type": "text" }, { "id": "revenue", "unit": "$" }])),
        )
        .unwrap();
        assert_eq!(data.rows[0], [json!("1001"), json!(5)]);
        assert_eq!(data.columns[1].unit.as_deref(), Some("$"));
    }

    /// Two columns of a file can read alike once they are ids: `Total ($)`
    /// and `Total (€)` are `total` and `total_2`. A note must reach the one
    /// it names, by the name in the file or by the id, and never the first
    /// that looks alike.
    #[test]
    fn a_note_reaches_the_column_it_names_among_columns_that_read_alike() {
        let csv = "Total ($),Total (€)\n10,9\n";
        let by_name = Dataset::from_csv(
            csv,
            b',',
            notes(json!([{ "id": "Total (€)", "unit": "€" }])),
        )
        .unwrap();
        let units = |data: &Dataset| -> Vec<Option<String>> {
            data.columns.iter().map(|c| c.unit.clone()).collect()
        };
        assert_eq!(units(&by_name), [None, Some("€".to_owned())]);

        let by_id = Dataset::from_csv(
            csv,
            b',',
            notes(json!([{ "id": "total_2", "unit": "€" }, { "id": "total", "unit": "$" }])),
        )
        .unwrap();
        assert_eq!(units(&by_id), [Some("$".to_owned()), Some("€".to_owned())]);
        let ids: Vec<&str> = by_id.columns.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["total", "total_2"]);

        // The fault names the ids the model can use, each one once.
        let missing = Dataset::from_csv(csv, b',', notes(json!([{ "id": "sum", "unit": "$" }])));
        assert_eq!(
            missing.unwrap_err(),
            "columns: no column `sum`; the columns are total, total_2"
        );
    }

    /// `East,1,200` under a header of two names is three cells. To keep the
    /// first two would read a revenue of 1 where the file says 1,200, and
    /// say nothing. The file is refused, with the line and the way to fix it.
    #[test]
    fn a_row_with_more_cells_than_the_header_is_refused_and_a_short_one_is_filled() {
        let long = Dataset::from_csv("region,revenue\nWest,40\nEast,1,200\n", b',', None);
        assert_eq!(
            long.unwrap_err(),
            "line 3 has 3 values and the header names 2 columns; \
             put a value that holds a comma in quotes"
        );
        // In quotes the same value is one cell, and a number.
        let quoted = Dataset::from_csv("region,revenue\nEast,\"1,200\"\n", b',', None).unwrap();
        assert_eq!(quoted.rows[0][1], json!(1200.0));
        // A line that stops early has empty cells at its end.
        let short = Dataset::from_csv("region,revenue,note\nEast,5\n", b',', None).unwrap();
        assert_eq!(short.rows[0], vec![json!("East"), json!(5.0), Value::Null]);
    }

    #[test]
    fn a_note_that_does_not_fit_the_file_is_a_fault() {
        let csv = "region,revenue\nEast,1200\nWest,n/a\n";
        let wrong_type = Dataset::from_csv(
            csv,
            b',',
            notes(json!([{ "id": "revenue", "type": "number" }])),
        );
        assert_eq!(
            wrong_type.unwrap_err(),
            "file.rows[1].revenue: `\"n/a\"` is not a number value"
        );
        let no_column =
            Dataset::from_csv(csv, b',', notes(json!([{ "id": "profit", "unit": "$" }])));
        assert_eq!(
            no_column.unwrap_err(),
            "columns: no column `profit`; the columns are region, revenue"
        );
    }

    /// A postal code, a phone number or an account id is all digits and is
    /// no quantity. A leading zero is the sign: a number is never written
    /// with one. Read as a number the code loses its zero and is drawn as
    /// "2,139"; summed in a chart it is nonsense.
    #[test]
    fn digits_with_a_leading_zero_are_a_code_and_stay_text() {
        let data = Dataset::from_csv(
            "store,zip,sales,share\nHarbor,02139,0,0.5\nMill,10001,40,0.25\n",
            b',',
            None,
        )
        .unwrap();
        let kinds: Vec<_> = data.columns.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                ColumnType::Text,
                ColumnType::Text,
                // A zero alone, and a zero before a decimal point, are numbers.
                ColumnType::Number,
                ColumnType::Number,
            ]
        );
        assert_eq!(data.rows[0][1], json!("02139"));
        assert_eq!(data.rows[1][1], json!("10001"));

        // The same for rows the model writes itself.
        let inline = Dataset::from_json_text(
            r#"[{"zip": "02139", "sales": "007"}, {"zip": "10001", "sales": "12"}]"#,
            None,
        )
        .unwrap();
        for (i, column) in inline.columns.iter().enumerate() {
            assert_eq!(column.kind, ColumnType::Text, "{}", column.id);
            let written = if column.id == "zip" { "02139" } else { "007" };
            assert_eq!(inline.rows[0][i], json!(written));
        }
        assert_eq!(inline.columns.len(), 2);
    }

    #[test]
    fn a_csv_file_reads_money_and_percent_as_numbers_and_blanks_as_empty() {
        let data = Dataset::from_csv(
            "Region,Monthly Revenue ($),Growth,Note\nEast,\"$1,200.50\",12%,\nWest,-$80,,late\n",
            b',',
            None,
        )
        .unwrap();
        let ids: Vec<&str> = data.columns.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["region", "monthly_revenue", "growth", "note"]);
        assert_eq!(data.columns[1].label, "Monthly Revenue ($)");
        assert_eq!(data.columns[1].kind, ColumnType::Number);
        assert_eq!(data.columns[2].kind, ColumnType::Number);
        assert_eq!(
            data.rows,
            vec![
                vec![json!("East"), json!(1200.5), json!(12.0), Value::Null],
                vec![json!("West"), json!(-80.0), Value::Null, json!("late")],
            ]
        );
    }

    #[test]
    fn only_a_number_a_spreadsheet_would_write_reads_as_a_number() {
        for (text, number) in [
            ("1,234.5", Some(1234.5)),
            ("$1,234,567", Some(1_234_567.0)),
            ("-€40", Some(-40.0)),
            ("12%", Some(12.0)),
            (".5", Some(0.5)),
            ("1e3", Some(1000.0)),
            // A list, a decimal comma, a date and a word are not numbers.
            ("1,2,3", None),
            ("1,5", None),
            ("12,34.5", None),
            ("1.2,3", None),
            ("2026-01-03", None),
            ("12 apples", None),
            ("-", None),
            ("$", None),
            ("inf", None),
        ] {
            assert_eq!(number_of(text), number, "{text}");
        }
    }

    #[test]
    fn a_column_of_mixed_cells_is_text_and_keeps_every_cell() {
        let mut faults = Faults::default();
        let data = Dataset::from_input(
            &json!({ "rows": [{ "v": 3 }, { "v": "n/a" }, { "v": true }] }),
            "d",
            &mut faults,
        )
        .unwrap();
        assert_eq!(data.columns[0].kind, ColumnType::Text);
        assert_eq!(
            data.rows,
            vec![vec![json!("3")], vec![json!("n/a")], vec![json!("true")]]
        );
    }

    #[test]
    fn rows_as_lists_are_read_by_the_declared_columns() {
        let mut faults = Faults::default();
        let data = Dataset::from_input(
            &json!({
                "columns": ["name", { "id": "price", "label": "Price", "type": "number", "unit": "$" }],
                "rows": [["tea", "4"], ["cake", 6.5]],
            }),
            "d",
            &mut faults,
        )
        .unwrap();
        assert_eq!(data.columns[1].unit.as_deref(), Some("$"));
        assert_eq!(
            data.rows,
            vec![
                vec![json!("tea"), json!(4.0)],
                vec![json!("cake"), json!(6.5)]
            ]
        );
    }

    #[test]
    fn a_declared_type_a_cell_does_not_fit_is_a_fault_at_that_cell() {
        let mut faults = Faults::default();
        let data = Dataset::from_input(
            &json!({
                "columns": [{ "id": "price", "type": "number" }],
                "rows": [{ "price": 4 }, { "price": "cheap" }],
            }),
            "datasets.menu",
            &mut faults,
        );
        assert!(data.is_none());
        assert_eq!(
            faults.into_lines(),
            ["datasets.menu.rows[1].price: `\"cheap\"` is not a number value"]
        );
    }

    #[test]
    fn a_data_set_past_the_row_cap_is_refused_whole() {
        let rows: Vec<Value> = (0..=MAX_ROWS).map(|n| json!({ "n": n })).collect();
        let mut faults = Faults::default();
        assert!(Dataset::from_input(&json!({ "rows": rows }), "d", &mut faults).is_none());
        assert!(faults.to_string().contains("at most 5000"), "{faults}");
    }

    #[test]
    fn a_layout_gets_ids_sizes_and_sort_orders_it_did_not_give() {
        let spec = ViewSpec::check(
            sales(),
            &json!([
                { "type": "stat", "title": "Revenue", "value": { "column": "revenue" } },
                { "type": "chart", "chart": "bar", "x": "region", "y": { "column": "revenue", "agg": "avg" } },
                { "type": "chart", "chart": "bar", "x": "day", "bucket": "month", "y": { "agg": "count" } },
                { "type": "table", "id": "w2" },
            ]),
            None,
        )
        .unwrap();
        let ids: Vec<&str> = spec.widgets.iter().map(|w| w.id.as_str()).collect();
        // `w2` is the table's, so the widgets with no id step past it.
        assert_eq!(ids, ["w1", "w3", "w4", "w2"]);
        let sizes: Vec<Size> = spec.widgets.iter().map(|w| w.size).collect();
        assert_eq!(sizes, [Size::Small, Size::Half, Size::Half, Size::Full]);
        let WidgetBody::Stat { value, .. } = &spec.widgets[0].body else {
            panic!("the first widget is a stat");
        };
        assert_eq!(value.agg, Agg::Sum, "a measure with a column sums it");
        let sorts: Vec<ChartSort> = spec
            .widgets
            .iter()
            .filter_map(|w| match &w.body {
                WidgetBody::Chart { sort, .. } => Some(*sort),
                _ => None,
            })
            .collect();
        assert_eq!(
            sorts,
            [ChartSort::ValueDesc, ChartSort::X],
            "bars by size, dates in order"
        );
    }

    #[test]
    fn each_fault_names_its_place_and_what_would_fit() {
        for (widget, fault) in [
            (
                json!({ "type": "chart", "chart": "bar", "x": "region", "y": { "column": "revnue" } }),
                "widgets[0].y.column: no column \"revnue\" in data set \"sales\" (columns: day, region, revenue, won)",
            ),
            (
                json!({ "type": "chart", "chart": "pie", "x": "region", "y": { "agg": "count" } }),
                "widgets[0].chart: `pie` is not one of: bar, line, area, donut",
            ),
            (
                json!({ "type": "stat", "value": { "column": "region", "agg": "sum" } }),
                "widgets[0].value.column: `region` is a text column; `sum` needs a number column (use `count` to count rows)",
            ),
            (
                json!({ "type": "chart", "chart": "line", "x": "region", "bucket": "month", "y": { "agg": "count" } }),
                "widgets[0].bucket: `region` is not a date column, so it has no day, month or year to group by",
            ),
            (
                json!({ "type": "chart", "chart": "donut", "x": "region", "series": "won", "y": { "agg": "count" } }),
                "widgets[0].series: a donut has one ring; leave `series` out",
            ),
            (
                json!({ "type": "table", "dataset": "orders" }),
                "widgets[0].dataset: no data set \"orders\" (data sets: sales)",
            ),
            (
                json!({ "type": "table", "colour": "red" }),
                "widgets[0]: unknown key `colour`; it takes: id, type, title, size, dataset, columns, sort, limit",
            ),
            (
                json!({ "type": "gauge" }),
                "widgets[0].type: no widget type `gauge`; use one of: stat, chart, table, text, form, section",
            ),
            (json!({ "type": "section" }), "widgets[0]: a section needs a `title`"),
            (
                json!({ "type": "form", "fields": [{ "label": "Plan", "type": "select" }] }),
                "widgets[0].fields[0]: a select field needs `options`",
            ),
        ] {
            assert_eq!(faults_of(json!([widget])), [fault]);
        }
    }

    #[test]
    fn two_widgets_cannot_share_an_id() {
        let faults = faults_of(json!([
            { "type": "table", "id": "t" },
            { "type": "table", "id": "t" },
        ]));
        assert_eq!(faults, ["widgets[1].id: `t` is used by an earlier widget"]);
    }

    #[test]
    fn a_filter_is_refused_on_a_number_column_and_kept_on_the_others() {
        let widgets = json!([{ "type": "table" }]);
        let spec = ViewSpec::check(
            sales(),
            &widgets,
            Some(&json!([{ "dataset": "sales", "column": "region" }, { "column": "day" }])),
        )
        .unwrap();
        assert_eq!(spec.filters.len(), 2);
        let faults = ViewSpec::check(sales(), &widgets, Some(&json!([{ "column": "revenue" }])))
            .unwrap_err()
            .into_lines();
        assert_eq!(
            faults,
            ["filters[0].column: `revenue` is a number column; a filter works on text, bool and date columns"]
        );
    }

    #[test]
    fn a_form_field_takes_its_id_from_its_label() {
        let spec = ViewSpec::check(
            BTreeMap::new(),
            &json!([{ "type": "form", "prompt": "Book it", "fields": [
                { "label": "Your name", "required": true },
                { "label": "Your name" },
                { "label": "Plan", "type": "select", "options": ["Free", "Pro"] },
            ]}]),
            None,
        )
        .unwrap();
        let WidgetBody::Form { fields, submit, .. } = &spec.widgets[0].body else {
            panic!("the widget is a form");
        };
        let ids: Vec<&str> = fields.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["your_name", "your_name_2", "plan"]);
        assert_eq!(submit, "Submit");
        assert!(fields[0].required && !fields[1].required);
    }

    #[test]
    fn what_is_stored_reads_back_as_the_same_view() {
        let spec = ViewSpec::check(
            sales(),
            &json!([
                { "type": "section", "title": "Overview" },
                { "type": "stat", "value": { "agg": "count" } },
                { "type": "chart", "chart": "line", "x": "day", "bucket": "week", "series": "region",
                  "y": { "column": "revenue" }, "limit": 10 },
                { "type": "table", "columns": ["region", "revenue"], "sort": { "column": "revenue", "dir": "desc" } },
                { "type": "text", "markdown": "**Note**" },
                { "type": "form", "fields": [{ "label": "Ok?", "type": "checkbox" }] },
            ]),
            Some(&json!([{ "column": "won" }])),
        )
        .unwrap();
        let stored = serde_json::to_string(&spec).unwrap();
        assert_eq!(serde_json::from_str::<ViewSpec>(&stored).unwrap(), spec);
    }

    #[test]
    fn the_outline_carries_the_columns_and_the_row_count_and_no_row() {
        let spec = ViewSpec::tables_of(sales());
        let outline = spec.outline();
        assert_eq!(outline["datasets"]["sales"]["rows"], json!(2));
        assert_eq!(
            outline["datasets"]["sales"]["columns"][2]["id"],
            json!("revenue")
        );
        assert!(!outline.to_string().contains("East"), "{outline}");
        assert_eq!(outline["widgets"][0]["type"], json!("table"));
    }
}
