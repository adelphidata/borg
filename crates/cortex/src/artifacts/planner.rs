//! The layout of a view nobody laid out.
//!
//! Code composes the layout: which widgets, in which order, how wide, under
//! which titles. What code cannot read off the data is what the person asked
//! to see: which numbers matter, and what to split them by. Fixed rules
//! guess that from the shape of the data. A decision model, when one is set,
//! judges it against the request. Its answers move the same few numbers the
//! rules set, and the same code composes the result, so a model that fails,
//! or that says something odd, costs a better layout and never a view.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex};

use lru::LruCache;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::spec::{
    readable, Agg, ChartKind, ColumnType, Dataset, ViewSpec, MAX_FILTERS, MAX_WIDGETS,
};
use crate::decision::{Answer, DecisionBackend, Judgments, Question};
use crate::security::secrets::redact_secrets;

// ── thresholds ──────────────────────────────────────────────────────────────
// Every number that decides a layout is here. They sit between the answers
// a real decision model gave to requests that name a thing (relevance and
// split near 1, a choice sure above 0.8) and to requests that do not
// (relevance under 0.15, split under 0.3, a choice sure under 0.5). The
// requests are in `tests/live_decision.rs`; run it before one is moved.

/// A number column this relevant gets a headline number.
const RELEVANT: f64 = 0.5;
/// Below this, the best number column is not worth a sum: count rows.
const BARELY_RELEVANT: f64 = 0.2;
/// A column this likely to be a split the request wants gets a chart.
const SPLIT: f64 = 0.5;
/// How sure a choice of aggregation must be to replace the rule's.
const SURE_OF_AGG: f64 = 0.5;
/// How sure the model must be that the request names a kind of chart.
const SURE_OF_CHART: f64 = 0.7;

const MAX_STATS: usize = 4;
const MAX_CATEGORY_CHARTS: usize = 2;
const MAX_VIEW_FILTERS: usize = 3;
/// A column with more values than this is a list of names, not a dimension.
const MAX_GROUPS: usize = 30;
/// Up to this many groups read as shares of a whole.
const DONUT_GROUPS: usize = 5;
/// A donut the request named is drawn up to this many groups.
const NAMED_DONUT_GROUPS: usize = 8;
/// The bars a chart of many groups shows: the largest ones.
const BAR_LIMIT: usize = 12;

/// Past this many columns the decision model is not asked: the request
/// would be most of its budget, and the answers mostly noise.
const MAX_JUDGED_COLUMNS: usize = 40;
/// Values of a column the decision model is shown, and how much of each.
const EXAMPLES: usize = 3;
const EXAMPLE_CHARS: usize = 40;
/// Plans kept, so the same request over the same data asks once.
const KEPT_PLANS: usize = 64;

/// Where the answers behind a plan come from.
pub enum Decision<'a> {
    /// No decision model is set.
    Off,
    /// One is set and cannot be asked; why, in words.
    Broken(String),
    On(&'a dyn DecisionBackend),
}

/// How a layout was arrived at, for whoever is told about it.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Fixed rules, because nothing else was asked for.
    Rules,
    /// A decision model judged the request.
    Judged,
    /// Fixed rules, because the decision model gave no answer; why.
    Fallback(String),
}

pub struct Plan {
    pub spec: ViewSpec,
    pub source: Source,
    /// The answers a call just paid for, for the usage log. `None` when no
    /// call was made (rules, or a plan that was kept).
    pub judgments: Option<Judgments>,
}

/// A column as the planner sees it: its shape, never its rows.
#[derive(Debug, Clone)]
struct Profile {
    dataset: String,
    id: String,
    label: String,
    kind: ColumnType,
    unit: Option<String>,
    distinct: usize,
    examples: Vec<String>,
}

/// What decides a column's part in a layout.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Signal {
    /// A number column: how much the view is about it, 0 to 1.
    relevance: f64,
    /// Any other column: how likely the view splits by it, 0 to 1.
    split: f64,
    /// A number column: how a group of its values becomes one.
    agg: Agg,
}

/// The signals of every column, and the kind of chart the request named.
#[derive(Debug, Clone, PartialEq)]
struct Signals {
    columns: Vec<Signal>,
    chart: Option<ChartKind>,
}

static PLANS: LazyLock<Mutex<LruCache<[u8; 32], Signals>>> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    let kept = NonZeroUsize::new(KEPT_PLANS).expect("KEPT_PLANS is not zero");
    Mutex::new(LruCache::new(kept))
});

/// Lay out `datasets` for `request`: what the person wants to see, in the
/// words the model gave (`intent`, else the title).
pub async fn plan(
    request: &str,
    datasets: BTreeMap<String, Dataset>,
    decision: Decision<'_>,
) -> Plan {
    let profiles = profiles(&datasets);
    let rules = Signals {
        columns: profiles.iter().map(by_rule).collect(),
        chart: None,
    };
    let request = request.trim();
    let (signals, source, judgments) = match decision {
        Decision::Off => (rules, Source::Rules, None),
        Decision::Broken(why) => (rules, Source::Fallback(why), None),
        // With no request there is nothing to judge the data against.
        Decision::On(_) if request.is_empty() || profiles.is_empty() => {
            (rules, Source::Rules, None)
        }
        Decision::On(_) if profiles.len() > MAX_JUDGED_COLUMNS => (
            rules,
            Source::Fallback(format!(
                "the data has {} columns and the decision model is asked about at most {MAX_JUDGED_COLUMNS}",
                profiles.len()
            )),
            None,
        ),
        Decision::On(backend) => {
            let (state, questions) = questions(request, &datasets, &profiles);
            let key = plan_key(&backend.identity(), &state, &questions);
            let kept = PLANS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .cloned();
            match kept {
                Some(signals) => (signals, Source::Judged, None),
                None => match backend.ask(&state, &questions).await {
                    Ok(judgments) => {
                        let signals = judged(&profiles, &rules, &judgments);
                        PLANS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .put(key, signals.clone());
                        (signals, Source::Judged, Some(judgments))
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "the decision model gave no plan; the view is laid out by rule");
                        (rules, Source::Fallback(e.to_string()), None)
                    }
                },
            }
        }
    };
    let (widgets, filters) = compose(&datasets, &profiles, &signals);
    // The layout goes through the same check as one a model wrote. A layout
    // that fails it is a bug here, and the data is still worth showing.
    let spec = match ViewSpec::check(datasets.clone(), &json!(widgets), Some(&json!(filters))) {
        Ok(spec) => spec,
        Err(faults) => {
            tracing::warn!(%faults, "a planned layout did not pass its own check; showing tables");
            ViewSpec::tables_of(datasets)
        }
    };
    Plan {
        spec,
        source,
        judgments,
    }
}

// ── the shape of the data ───────────────────────────────────────────────────

fn profiles(datasets: &BTreeMap<String, Dataset>) -> Vec<Profile> {
    let mut out = Vec::new();
    for (name, data) in datasets {
        for (at, column) in data.columns.iter().enumerate() {
            let mut seen = BTreeSet::new();
            let mut examples = Vec::new();
            for row in &data.rows {
                let text = match row.get(at) {
                    None | Some(Value::Null) => continue,
                    Some(Value::String(text)) if text.trim().is_empty() => continue,
                    Some(Value::String(text)) => text.clone(),
                    // A whole number reads as one: 1200, not 1200.0.
                    Some(Value::Number(n)) => match n.as_f64() {
                        Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
                        _ => n.to_string(),
                    },
                    Some(other) => other.to_string(),
                };
                if seen.insert(text.clone()) && examples.len() < EXAMPLES {
                    // Masked whole, then cut: a secret cut short is one the
                    // mask no longer knows.
                    examples.push(redact_secrets(&text).chars().take(EXAMPLE_CHARS).collect());
                }
            }
            out.push(Profile {
                dataset: name.clone(),
                id: column.id.clone(),
                label: column.label.clone(),
                kind: column.kind,
                unit: column.unit.clone(),
                distinct: seen.len(),
                examples,
            });
        }
    }
    out
}

/// Whether one of `words` is a word of the column's id (`order_id` has the
/// words `order` and `id`).
fn has_word(profile: &Profile, words: &[&str]) -> bool {
    profile
        .id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| words.contains(&word.to_ascii_lowercase().as_str()))
}

/// Numbers that name a thing or a place. Their sum means nothing.
const KEY_WORDS: &[&str] = &[
    "id",
    "key",
    "code",
    "zip",
    "postcode",
    "year",
    "no",
    "num",
    "number",
    "index",
    "lat",
    "lng",
    "lon",
    "latitude",
    "longitude",
    "phone",
];
/// Numbers that only name a thing. No request makes one a number to add up
/// or to average, so a decision model is not asked about it: asked "how many
/// orders", a model takes the order number for the number of orders.
const NAME_WORDS: &[&str] = &["id", "key", "code", "zip", "postcode", "phone"];

/// Whether a number column only names a thing.
fn is_name(profile: &Profile) -> bool {
    profile.kind == ColumnType::Number && has_word(profile, NAME_WORDS)
}

/// Numbers that are a figure per row. A group's value is their average.
const RATE_WORDS: &[&str] = &[
    "rate",
    "avg",
    "average",
    "mean",
    "price",
    "score",
    "rating",
    "percent",
    "pct",
    "ratio",
    "share",
    "margin",
    "age",
    "temperature",
    "temp",
];

/// What the shape of a column says about its part, with no request to go by.
fn by_rule(profile: &Profile) -> Signal {
    let mut signal = Signal {
        relevance: 0.0,
        split: 0.0,
        agg: Agg::Sum,
    };
    match profile.kind {
        ColumnType::Number => {
            let is_rate = profile.unit.as_deref() == Some("%") || has_word(profile, RATE_WORDS);
            if is_rate {
                signal.agg = Agg::Avg;
            }
            // An amount leads a view before a rate does, and a column with
            // a unit was labelled by someone who cared about it.
            signal.relevance = if has_word(profile, KEY_WORDS) {
                0.1
            } else if is_rate {
                0.55
            } else if profile.unit.is_some() {
                0.7
            } else {
                0.6
            };
        }
        ColumnType::Date => signal.split = if profile.distinct >= 2 { 0.8 } else { 0.0 },
        ColumnType::Text | ColumnType::Bool => {
            // The fewer the groups, the better a chart of them reads.
            signal.split = match profile.distinct {
                2..=6 => 0.75,
                7..=12 => 0.7,
                13..=MAX_GROUPS => 0.55,
                _ => 0.0,
            };
        }
    }
    signal
}

/// Whether a question is asked about the column. A column nobody asks about
/// (a list of names, a column of one value) is in the state by its name only.
fn is_asked_about(profile: &Profile) -> bool {
    (profile.kind == ColumnType::Number && !is_name(profile)) || is_dimension(profile)
}

/// Whether a column can be the groups of a chart at all, whatever its odds.
fn is_dimension(profile: &Profile) -> bool {
    match profile.kind {
        ColumnType::Number => false,
        ColumnType::Date => profile.distinct >= 2,
        ColumnType::Text | ColumnType::Bool => (2..=MAX_GROUPS).contains(&profile.distinct),
    }
}

// ── asking ──────────────────────────────────────────────────────────────────

/// The shape of the data as a decision model is shown it: each table's
/// row count and columns, never its rows.
fn tables_state(datasets: &BTreeMap<String, Dataset>, profiles: &[Profile]) -> Value {
    let mut tables: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for profile in profiles {
        let mut column = Map::new();
        column.insert("label".to_owned(), json!(profile.label));
        column.insert("type".to_owned(), json!(profile.kind.as_str()));
        if let Some(unit) = &profile.unit {
            column.insert("unit".to_owned(), json!(unit));
        }
        column.insert("distinct_values".to_owned(), json!(profile.distinct));
        // Values are shown only where they help to answer a question.
        if is_asked_about(profile) {
            column.insert("examples".to_owned(), json!(profile.examples));
        }
        tables
            .entry(&profile.dataset)
            .or_default()
            .insert(profile.id.clone(), Value::Object(column));
    }
    Value::Object(
        tables
            .into_iter()
            .map(|(name, columns)| {
                let rows = datasets.get(name).map_or(0, |data| data.rows.len());
                (name.to_owned(), json!({ "rows": rows, "columns": columns }))
            })
            .collect(),
    )
}

/// Whether a decision model can be asked about `datasets` at all: they have
/// a column, and no more columns than it is asked about.
pub(crate) fn can_be_judged(datasets: &BTreeMap<String, Dataset>) -> bool {
    let columns: usize = datasets.values().map(|data| data.columns.len()).sum();
    (1..=MAX_JUDGED_COLUMNS).contains(&columns)
}

/// The shape of `datasets`, for another question than the layout's. `None`
/// when there is too much of it to ask about.
pub(crate) fn shape(datasets: &BTreeMap<String, Dataset>) -> Option<Value> {
    let profiles = profiles(datasets);
    (profiles.len() <= MAX_JUDGED_COLUMNS).then(|| tables_state(datasets, &profiles))
}

/// The state and the questions of one request. Every question stands alone:
/// the model answers them side by side and none sees another's answer.
fn questions(
    request: &str,
    datasets: &BTreeMap<String, Dataset>,
    profiles: &[Profile],
) -> (Value, BTreeMap<String, Question>) {
    let state = json!({
        "request": request,
        "tables": tables_state(datasets, profiles),
    });

    let mut asked = BTreeMap::new();
    for (i, profile) in profiles.iter().enumerate() {
        let column = format!("column `{}` of table `{}`", profile.id, profile.dataset);
        match profile.kind {
            ColumnType::Number if is_name(profile) => {}
            ColumnType::Number => {
                asked.insert(
                    format!("relevance.{i}"),
                    Question::Score {
                        instructions: format!(
                            "A dashboard is built for `request`. How much is it about the {column}?"
                        ),
                        levels: vec![
                            "The request has nothing to do with this column".to_owned(),
                            "The column is background detail the request does not ask about"
                                .to_owned(),
                            "The column helps to answer the request".to_owned(),
                            "The column is a main number the request asks to see".to_owned(),
                        ],
                    },
                );
                asked.insert(
                    format!("agg.{i}"),
                    Question::Choice {
                        instructions: format!(
                            "How do the values of the {column} become one number for a group of rows?"
                        ),
                        options: vec![
                            (
                                "sum".to_owned(),
                                "Each row holds an amount or a count, and a group is worth their total".to_owned(),
                            ),
                            (
                                "avg".to_owned(),
                                "Each row holds a rate, price, score, percentage or other figure of its own, and a group is worth their average".to_owned(),
                            ),
                            (
                                "max".to_owned(),
                                "Only the largest value of a group means something".to_owned(),
                            ),
                            (
                                "min".to_owned(),
                                "Only the smallest value of a group means something".to_owned(),
                            ),
                        ],
                    },
                );
            }
            ColumnType::Date if is_dimension(profile) => {
                asked.insert(
                    format!("split.{i}"),
                    Question::Noul {
                        instructions: format!(
                            "`request` asks how numbers change over time, and the {column} is the time they change over."
                        ),
                    },
                );
            }
            ColumnType::Text | ColumnType::Bool if is_dimension(profile) => {
                asked.insert(
                    format!("split.{i}"),
                    Question::Noul {
                        instructions: format!(
                            "`request` asks to compare, group or break numbers down by the {column}."
                        ),
                    },
                );
            }
            _ => {}
        }
    }
    asked.insert(
        "chart".to_owned(),
        Question::Choice {
            instructions: "Which kind of chart does `request` name?".to_owned(),
            options: vec![
                (
                    "none".to_owned(),
                    "The request names no kind of chart".to_owned(),
                ),
                ("bar".to_owned(), "A bar or column chart".to_owned()),
                ("line".to_owned(), "A line chart".to_owned()),
                ("area".to_owned(), "An area chart".to_owned()),
                ("donut".to_owned(), "A pie or donut chart".to_owned()),
            ],
        },
    );
    (state, asked)
}

fn plan_key(identity: &str, state: &Value, questions: &BTreeMap<String, Question>) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(identity.as_bytes());
    hash.update([0]);
    hash.update(state.to_string().as_bytes());
    hash.update([0]);
    hash.update(format!("{questions:?}").as_bytes());
    hash.finalize().into()
}

/// The rules' signals, moved by what the model answered. An answer that is
/// missing or of the wrong kind leaves the rule's value where it was.
fn judged(profiles: &[Profile], rules: &Signals, judgments: &Judgments) -> Signals {
    let answers = &judgments.answers;
    let mut columns = rules.columns.clone();
    for (i, signal) in columns.iter_mut().enumerate() {
        // Nothing was asked about a name, so nothing said about one counts.
        if is_name(&profiles[i]) {
            continue;
        }
        if let Some(share) = answers
            .get(&format!("relevance.{i}"))
            .and_then(Answer::share)
        {
            signal.relevance = share;
        }
        if let Some(yes) = answers.get(&format!("split.{i}")).and_then(Answer::yes) {
            signal.split = yes;
        }
        if let Some((word, sure)) = answers.get(&format!("agg.{i}")).and_then(Answer::choice) {
            if let Some(agg) = Agg::from_word(word).filter(|_| sure >= SURE_OF_AGG) {
                signal.agg = agg;
            }
        }
    }
    // A request that asks for no split still gets a chart: a view of
    // numbers and a table alone tells little. The rules pick it.
    let tables: BTreeSet<&str> = profiles.iter().map(|p| p.dataset.as_str()).collect();
    for table in tables {
        let of_table = |i: &usize| profiles[*i].dataset == table;
        let any_split = (0..profiles.len())
            .filter(of_table)
            .any(|i| is_dimension(&profiles[i]) && columns[i].split >= SPLIT);
        if !any_split {
            for i in (0..profiles.len()).filter(of_table) {
                columns[i].split = rules.columns[i].split;
            }
        }
    }
    let chart = answers
        .get("chart")
        .and_then(Answer::choice)
        .filter(|(_, sure)| *sure >= SURE_OF_CHART)
        .and_then(|(word, _)| ChartKind::from_word(word));
    Signals { columns, chart }
}

// ── composing ───────────────────────────────────────────────────────────────

/// One number from many rows, with the words a person reads for it.
struct Pick {
    measure: Value,
    /// "Revenue", "Average price", "Count".
    name: String,
    /// The same as a headline: "Total revenue".
    headline: String,
    agg: Agg,
}

fn pick(profile: &Profile, agg: Agg) -> Pick {
    let label = profile.label.trim();
    let (name, headline) = match agg {
        Agg::Sum => (label.to_owned(), format!("Total {label}")),
        Agg::Avg => (format!("Average {label}"), format!("Average {label}")),
        Agg::Min => (format!("Lowest {label}"), format!("Lowest {label}")),
        Agg::Max => (format!("Highest {label}"), format!("Highest {label}")),
        Agg::Count => ("Count".to_owned(), "Count".to_owned()),
    };
    Pick {
        measure: json!({ "column": profile.id, "agg": agg.as_str() }),
        name,
        headline,
        agg,
    }
}

fn count() -> Pick {
    Pick {
        measure: json!({ "agg": "count" }),
        name: "Count".to_owned(),
        headline: "Count".to_owned(),
        agg: Agg::Count,
    }
}

/// The widgets and the filters of the whole view.
fn compose(
    datasets: &BTreeMap<String, Dataset>,
    profiles: &[Profile],
    signals: &Signals,
) -> (Vec<Value>, Vec<Value>) {
    let many = datasets.len() > 1;
    // A heading and a table for each data set, whatever else fits.
    let floor = if many { 2 } else { 1 };
    let mut widgets = Vec::new();
    let mut filters = Vec::new();
    for (n, (name, data)) in datasets.iter().enumerate() {
        let columns: Vec<(&Profile, &Signal)> = profiles
            .iter()
            .zip(&signals.columns)
            .filter(|(profile, _)| &profile.dataset == name)
            .collect();
        let (rich, splits) = charts_of(name, data, &columns, signals.chart);
        let owed = floor * (datasets.len() - n);
        if widgets.len() + rich.len() + owed <= MAX_WIDGETS {
            widgets.extend(rich);
            for column in splits {
                if filters.len() < MAX_VIEW_FILTERS.min(MAX_FILTERS) {
                    filters.push(json!({ "dataset": name, "column": column }));
                }
            }
        }
        if many {
            widgets.push(json!({ "type": "section", "title": readable(name) }));
        }
        let mut table = json!({ "type": "table", "dataset": name, "size": "full" });
        if !many {
            table["title"] = json!(readable(name));
        }
        widgets.push(table);
    }
    // A section heads its data set, so it goes above that set's charts.
    if many {
        widgets = sections_first(widgets);
    }
    (widgets, filters)
}

/// Move each section heading to the front of the run of widgets it closes.
fn sections_first(widgets: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(widgets.len());
    let mut run_start = 0;
    for widget in widgets {
        let is_section = widget["type"] == json!("section");
        let is_table = widget["type"] == json!("table");
        if is_section {
            out.insert(run_start, widget);
        } else {
            out.push(widget);
        }
        if is_table {
            run_start = out.len();
        }
    }
    out
}

/// The headline numbers and the charts of one data set, and the columns its
/// charts split by (which make good filters).
fn charts_of(
    name: &str,
    data: &Dataset,
    columns: &[(&Profile, &Signal)],
    named: Option<ChartKind>,
) -> (Vec<Value>, Vec<String>) {
    // Numbers, the most relevant first; column order breaks a tie.
    let mut numbers: Vec<&(&Profile, &Signal)> = columns
        .iter()
        .filter(|(profile, _)| profile.kind == ColumnType::Number)
        .collect();
    numbers.sort_by(|a, b| b.1.relevance.total_cmp(&a.1.relevance));
    let mut picks: Vec<Pick> = numbers
        .iter()
        .filter(|(_, signal)| signal.relevance >= RELEVANT)
        .take(MAX_STATS)
        .map(|(profile, signal)| pick(profile, signal.agg))
        .collect();
    if picks.is_empty() {
        picks.push(match numbers.first() {
            Some((profile, signal)) if signal.relevance >= BARELY_RELEVANT => {
                pick(profile, signal.agg)
            }
            _ => count(),
        });
    }

    let wanted = |kind_is_date: bool| {
        let mut found: Vec<&(&Profile, &Signal)> = columns
            .iter()
            .filter(|(profile, signal)| {
                is_dimension(profile)
                    && (profile.kind == ColumnType::Date) == kind_is_date
                    && signal.split >= SPLIT
            })
            .collect();
        found.sort_by(|a, b| b.1.split.total_cmp(&a.1.split));
        found
    };
    let time = wanted(true).first().map(|(profile, _)| *profile);
    let categories: Vec<&Profile> = wanted(false)
        .into_iter()
        .take(MAX_CATEGORY_CHARTS)
        .map(|(profile, _)| *profile)
        .collect();

    let mut out = Vec::new();
    // One row is its own headline; the table shows it.
    if data.rows.len() >= 2 {
        for pick in &picks {
            out.push(json!({
                "type": "stat", "dataset": name, "title": pick.headline,
                "value": pick.measure, "size": "small",
            }));
        }
    }
    let lead = &picks[0];
    if let Some(time) = time {
        let chart = match named {
            Some(kind @ (ChartKind::Line | ChartKind::Area | ChartKind::Bar)) => kind,
            _ => ChartKind::Line,
        };
        out.push(json!({
            "type": "chart", "chart": chart.as_str(), "dataset": name,
            "title": format!("{} over time", lead.name),
            "x": time.id, "y": lead.measure, "sort": "x", "size": "full",
        }));
    }
    // One chart per split of the lead number; with one split and a second
    // number, that number by the same split fills the row.
    let mut pairs: Vec<(&Pick, &Profile)> = categories.iter().map(|c| (lead, *c)).collect();
    if let ([only], Some(second)) = (categories.as_slice(), picks.get(1)) {
        pairs.push((second, *only));
    }
    let alone = pairs.len() == 1;
    for (pick, category) in pairs {
        let parts_of_a_whole = matches!(pick.agg, Agg::Sum | Agg::Count);
        let chart = match named {
            Some(ChartKind::Donut) if category.distinct <= NAMED_DONUT_GROUPS => ChartKind::Donut,
            Some(ChartKind::Bar) => ChartKind::Bar,
            _ if parts_of_a_whole && category.distinct <= DONUT_GROUPS => ChartKind::Donut,
            _ => ChartKind::Bar,
        };
        let mut widget = json!({
            "type": "chart", "chart": chart.as_str(), "dataset": name,
            "title": format!("{} by {}", pick.name, category.label.trim()),
            "x": category.id, "y": pick.measure, "sort": "-value",
            "size": if alone { "full" } else { "half" },
        });
        if category.distinct > BAR_LIMIT {
            widget["limit"] = json!(BAR_LIMIT);
        }
        out.push(widget);
    }
    let splits = categories.iter().map(|c| c.id.clone()).collect();
    (out, splits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::spec::{Faults, WidgetBody};
    use crate::decision::DecisionError;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn dataset(input: Value) -> Dataset {
        let mut faults = Faults::default();
        let data = Dataset::from_input(&input, "data", &mut faults);
        assert!(faults.is_empty(), "{faults}");
        data.unwrap()
    }

    /// Sales by region, product and month, with an order number and a rate.
    fn sales() -> BTreeMap<String, Dataset> {
        let regions = ["East", "West", "North"];
        let products = ["Desk", "Chair", "Lamp", "Shelf", "Rug", "Sofa", "Bed"];
        let rows: Vec<Value> = (0..42)
            .map(|i| {
                json!({
                    "order_id": 1000 + i,
                    "month": format!("2026-{:02}-01", 1 + i % 6),
                    "region": regions[i % 3],
                    "product": products[i % 7],
                    "revenue": 100 + i * 7,
                    "units": 1 + i % 5,
                    "discount_rate": (i % 4) as f64 * 0.05,
                    "customer": format!("Customer {i}"),
                })
            })
            .collect();
        BTreeMap::from([("sales".to_owned(), dataset(json!({ "rows": rows })))])
    }

    /// The widgets of a plan as (type, title, what it draws), in order.
    fn drawn(spec: &ViewSpec) -> Vec<String> {
        spec.widgets
            .iter()
            .map(|widget| {
                let title = widget.title.clone().unwrap_or_default();
                match &widget.body {
                    WidgetBody::Stat { value, .. } => format!(
                        "stat {title} = {}({})",
                        value.agg.as_str(),
                        value.column.clone().unwrap_or_default()
                    ),
                    WidgetBody::Chart { chart, x, y, .. } => format!(
                        "{} {title} = {}({}) by {x}",
                        chart.as_str(),
                        y.agg.as_str(),
                        y.column.clone().unwrap_or_default()
                    ),
                    WidgetBody::Table { dataset, .. } => format!("table {dataset}"),
                    WidgetBody::Section => format!("section {title}"),
                    other => format!("{other:?}"),
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn with_no_one_to_ask_the_shape_of_the_data_lays_it_out() {
        let plan = plan("", sales(), Decision::Off).await;
        assert_eq!(plan.source, Source::Rules);
        assert!(plan.judgments.is_none());
        assert_eq!(
            drawn(&plan.spec),
            [
                // An order number is never summed; a rate is averaged.
                "stat Total Revenue = sum(revenue)",
                "stat Total Units = sum(units)",
                "stat Average Discount rate = avg(discount_rate)",
                "line Revenue over time = sum(revenue) by month",
                // Three regions are shares of a whole; seven products are bars.
                "donut Revenue by Region = sum(revenue) by region",
                "bar Revenue by Product = sum(revenue) by product",
                "table sales",
            ]
        );
        // The charts' splits are the filters; 42 customers are not a split.
        let filters: Vec<&str> = plan
            .spec
            .filters
            .iter()
            .map(|f| f.column.as_str())
            .collect();
        assert_eq!(filters, ["region", "product"]);
    }

    #[tokio::test]
    async fn data_with_nothing_to_add_up_is_counted() {
        let rows: Vec<Value> = (0..9)
            .map(|i| {
                let status = ["open", "closed", "waiting"][i % 3];
                json!({ "ticket_id": i, "status": status, "owner": format!("P{}", i % 2) })
            })
            .collect();
        let data = BTreeMap::from([("tickets".to_owned(), dataset(json!({ "rows": rows })))]);
        let plan = plan("", data, Decision::Off).await;
        assert_eq!(
            drawn(&plan.spec),
            [
                "stat Count = count()",
                "donut Count by Owner = count() by owner",
                "donut Count by Status = count() by status",
                "table tickets",
            ]
        );
    }

    #[tokio::test]
    async fn one_row_or_no_shape_is_a_table_and_never_a_fault() {
        let one = BTreeMap::from([(
            "note".to_owned(),
            dataset(json!({ "rows": [{ "text": "hello" }] })),
        )]);
        assert_eq!(
            drawn(&plan("", one, Decision::Off).await.spec),
            ["table note"]
        );
    }

    #[tokio::test]
    async fn many_data_sets_each_get_a_heading_and_the_view_keeps_its_limit() {
        let mut data = BTreeMap::new();
        for i in 0..12 {
            data.insert(format!("set_{i:02}"), sales().remove("sales").unwrap());
        }
        let plan = plan("", data, Decision::Off).await;
        let drawn = drawn(&plan.spec);
        assert!(drawn.len() <= MAX_WIDGETS, "{}", drawn.len());
        // The first set gets its charts under its heading; every set gets
        // its heading and its table, in order.
        assert_eq!(drawn[0], "section Set 00");
        assert_eq!(drawn[1], "stat Total Revenue = sum(revenue)");
        let tables: Vec<&String> = drawn.iter().filter(|w| w.starts_with("table")).collect();
        assert_eq!(tables.len(), 12);
        for (i, widget) in drawn.iter().enumerate() {
            if widget.starts_with("table") {
                let before = &drawn[..i];
                let heading = before.iter().rposition(|w| w.starts_with("section"));
                let table = before.iter().rposition(|w| w.starts_with("table"));
                assert!(
                    heading > table,
                    "{widget} has no heading of its own: {drawn:?}"
                );
            }
        }
    }

    /// A decision model that answers from a table, and counts its calls.
    struct Recorded {
        name: &'static str,
        answers: BTreeMap<&'static str, Answer>,
        calls: AtomicUsize,
        fails: Option<DecisionError>,
        /// The state of each call, as it was sent.
        sent: Mutex<Vec<Value>>,
    }

    impl Recorded {
        fn new(name: &'static str, answers: &[(&'static str, Answer)]) -> Self {
            Self {
                name,
                answers: answers.iter().cloned().collect(),
                calls: AtomicUsize::new(0),
                fails: None,
                sent: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl DecisionBackend for Recorded {
        fn identity(&self) -> String {
            self.name.to_owned()
        }

        async fn ask(
            &self,
            state: &Value,
            questions: &BTreeMap<String, Question>,
        ) -> Result<Judgments, DecisionError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.sent.lock().unwrap().push(state.clone());
            if let Some(e) = &self.fails {
                return Err(e.clone());
            }
            // An answer is keyed by the column the question names.
            let mut answers = BTreeMap::new();
            for (name, question) in questions {
                let text = match question {
                    Question::Noul { instructions }
                    | Question::Choice { instructions, .. }
                    | Question::Score { instructions, .. } => instructions,
                };
                let kind = name.split('.').next().unwrap();
                let recorded = self.answers.iter().find(|(key, _)| {
                    let (k, column) = key.split_once(' ').unwrap_or((key, ""));
                    k == kind && (column.is_empty() || text.contains(&format!("`{column}`")))
                });
                let answer = match (recorded, question) {
                    (Some((_, answer)), _) => answer.clone(),
                    (None, Question::Noul { .. }) => Answer::Noul { yes: 0.02 },
                    (None, Question::Score { levels, .. }) => Answer::Score {
                        score: 0.0,
                        confidence: 0.9,
                        levels: levels.len(),
                    },
                    (None, Question::Choice { options, .. }) => Answer::Choice {
                        choice: options[0].0.clone(),
                        confidence: 0.0,
                        probabilities: BTreeMap::new(),
                    },
                };
                answers.insert(name.clone(), answer);
            }
            Ok(Judgments {
                answers,
                provider: "recorded".to_owned(),
                model: "recorded-1".to_owned(),
                input_tokens: 900,
                output_tokens: 12,
                latency: std::time::Duration::from_millis(40),
            })
        }
    }

    fn main_number() -> Answer {
        Answer::Score {
            score: 2.8,
            confidence: 0.8,
            levels: 4,
        }
    }

    fn chosen(word: &str, sure: f64) -> Answer {
        Answer::Choice {
            choice: word.to_owned(),
            confidence: sure,
            probabilities: BTreeMap::new(),
        }
    }

    /// Seen with a real model: "how many orders each region has" made it
    /// call the order number the main number of the view, to add up.
    #[tokio::test]
    async fn a_number_that_names_a_thing_is_never_added_up_whatever_the_model_says() {
        let model = Recorded::new(
            "ids-by-region",
            &[
                ("relevance order_id", main_number()),
                ("agg order_id", chosen("sum", 0.8)),
                ("split region", Answer::Noul { yes: 0.99 }),
            ],
        );
        let plan = plan(
            "add up the order ids for each region",
            sales(),
            Decision::On(&model),
        )
        .await;
        assert_eq!(plan.source, Source::Judged);
        assert_eq!(
            drawn(&plan.spec),
            [
                "stat Count = count()",
                "donut Count by Region = count() by region",
                "table sales",
            ]
        );
        // Nothing is asked about it either: its examples stay on the machine.
        let sent = model.sent.lock().unwrap();
        let column = &sent[0]["tables"]["sales"]["columns"]["order_id"];
        assert_eq!(column["type"], "number");
        assert!(column.get("examples").is_none(), "{column}");
    }

    #[tokio::test]
    async fn the_request_decides_which_numbers_and_which_split() {
        let model = Recorded::new(
            "units-by-product",
            &[
                ("relevance units", main_number()),
                ("split product", Answer::Noul { yes: 0.93 }),
                // Sure enough to replace the rule's sum.
                ("agg units", chosen("avg", 0.6)),
                ("chart", chosen("bar", 0.8)),
            ],
        );
        let plan = plan(
            "average units per order for each product, as bars",
            sales(),
            Decision::On(&model),
        )
        .await;
        assert_eq!(plan.source, Source::Judged);
        assert_eq!(
            drawn(&plan.spec),
            [
                "stat Average Units = avg(units)",
                "bar Average Units by Product = avg(units) by product",
                "table sales",
            ]
        );
        let judgments = plan.judgments.expect("the call is there to be logged");
        assert_eq!(judgments.usage().total_tokens, 912);
    }

    #[tokio::test]
    async fn an_unsure_answer_does_not_move_the_rule() {
        let model = Recorded::new(
            "unsure",
            &[
                ("relevance revenue", main_number()),
                ("split region", Answer::Noul { yes: 0.9 }),
                // Not sure enough: revenue stays a sum, the chart a donut.
                ("agg revenue", chosen("max", 0.1)),
                ("chart", chosen("area", 0.2)),
            ],
        );
        let plan = plan("revenue by region", sales(), Decision::On(&model)).await;
        assert_eq!(
            drawn(&plan.spec),
            [
                "stat Total Revenue = sum(revenue)",
                "donut Revenue by Region = sum(revenue) by region",
                "table sales",
            ]
        );
    }

    #[tokio::test]
    async fn a_request_that_names_no_split_still_gets_the_rules_charts() {
        let model = Recorded::new("no-split", &[("relevance revenue", main_number())]);
        let plan = plan("show me revenue", sales(), Decision::On(&model)).await;
        assert_eq!(
            drawn(&plan.spec),
            [
                "stat Total Revenue = sum(revenue)",
                "line Revenue over time = sum(revenue) by month",
                "donut Revenue by Region = sum(revenue) by region",
                "bar Revenue by Product = sum(revenue) by product",
                "table sales",
            ]
        );
    }

    #[tokio::test]
    async fn a_model_that_fails_costs_the_better_layout_and_not_the_view() {
        let mut model = Recorded::new("down", &[]);
        model.fails = Some(DecisionError::Timeout(3000));
        let failed = plan("revenue by region", sales(), Decision::On(&model)).await;
        assert_eq!(
            failed.source,
            Source::Fallback("the decision model did not answer in 3000 ms".to_owned())
        );
        assert!(failed.judgments.is_none());
        let by_rule = plan("", sales(), Decision::Off).await;
        assert_eq!(drawn(&failed.spec), drawn(&by_rule.spec));

        // A model that cannot be asked at all says why, and the rules lay
        // the view out the same.
        let broken = plan(
            "revenue by region",
            sales(),
            Decision::Broken("the decision model needs an API key".to_owned()),
        )
        .await;
        assert_eq!(
            broken.source,
            Source::Fallback("the decision model needs an API key".to_owned())
        );
        assert_eq!(drawn(&broken.spec), drawn(&by_rule.spec));
    }

    #[tokio::test]
    async fn the_same_request_over_the_same_data_asks_once() {
        let model = Recorded::new("kept", &[("relevance units", main_number())]);
        let first = plan("units", sales(), Decision::On(&model)).await;
        let again = plan("units", sales(), Decision::On(&model)).await;
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert_eq!(again.source, Source::Judged);
        assert_eq!(drawn(&first.spec), drawn(&again.spec));
        // Nothing was paid for the second, so nothing is logged for it.
        assert!(again.judgments.is_none());
        // Another request is another question.
        plan("revenue", sales(), Decision::On(&model)).await;
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        // A failure is not kept: the next try asks again.
        let mut down = Recorded::new("kept-down", &[]);
        down.fails = Some(DecisionError::Busy(429));
        plan("units", sales(), Decision::On(&down)).await;
        plan("units", sales(), Decision::On(&down)).await;
        assert_eq!(down.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_model_is_sent_the_shape_of_the_data_and_never_its_rows() {
        let model = Recorded::new("shape", &[]);
        plan("revenue by region", sales(), Decision::On(&model)).await;
        let sent = model.sent.lock().unwrap();
        let state = &sent[0];
        assert_eq!(state["request"], json!("revenue by region"));
        assert_eq!(state["tables"]["sales"]["rows"], json!(42));
        let columns = &state["tables"]["sales"]["columns"];
        // A few values of a column a question is about, as a person would
        // write them.
        assert_eq!(columns["revenue"]["examples"], json!(["100", "107", "114"]));
        assert_eq!(
            columns["region"]["examples"],
            json!(["East", "West", "North"])
        );
        assert_eq!(columns["region"]["distinct_values"], json!(3));
        // A column no question is about is there by its name, with no value
        // of it: 42 customers are not a split.
        assert_eq!(columns["customer"]["label"], json!("Customer"));
        assert_eq!(columns["customer"]["distinct_values"], json!(42));
        assert!(columns["customer"].get("examples").is_none());
        // The same for a number that only names a row.
        assert!(columns["order_id"].get("examples").is_none());
        assert!(!state.to_string().contains("Customer 1"), "{state}");
    }

    #[tokio::test]
    async fn a_secret_among_the_values_is_masked_before_it_is_cut_to_length() {
        // Longer than an example is: cut first, the mask would not know it.
        let secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
        assert!(secret.len() > EXAMPLE_CHARS);
        let rows: Vec<Value> = (0..4)
            .map(|i| json!({ "service": if i % 2 == 0 { secret } else { "mail" }, "calls": i }))
            .collect();
        let data = BTreeMap::from([("usage".to_owned(), dataset(json!({ "rows": rows })))]);
        let model = Recorded::new("masked", &[]);
        plan("calls by service", data, Decision::On(&model)).await;
        let sent = model.sent.lock().unwrap();
        let examples = &sent[0]["tables"]["usage"]["columns"]["service"]["examples"];
        assert_eq!(examples.as_array().map(Vec::len), Some(2), "{examples}");
        let text = sent[0].to_string();
        assert!(!text.contains(&secret[..EXAMPLE_CHARS]), "{text}");
        assert!(!text.contains("abcdefghij"), "{text}");
        assert!(text.contains("mail"), "{text}");
    }

    #[tokio::test]
    async fn data_with_no_rows_is_a_table_and_nobody_is_asked_to_guess() {
        let empty = || {
            BTreeMap::from([(
                "orders".to_owned(),
                dataset(json!({
                    "columns": [{ "id": "region" }, { "id": "total", "type": "number" }],
                    "rows": [],
                })),
            )])
        };
        // No row: no headline number of nothing, and no chart of no groups.
        let by_rule = plan("", empty(), Decision::Off).await;
        assert_eq!(drawn(&by_rule.spec), ["table orders"]);
        // Whatever a model makes of the request, there is nothing to draw.
        let model = Recorded::new("no-rows", &[("relevance total", main_number())]);
        let judged = plan("totals by region", empty(), Decision::On(&model)).await;
        assert_eq!(drawn(&judged.spec), ["table orders"]);
        assert!(judged.spec.filters.is_empty());
    }

    #[tokio::test]
    async fn nothing_to_judge_against_and_too_much_to_judge_ask_nobody() {
        let model = Recorded::new("unasked", &[]);
        let untold = plan("  ", sales(), Decision::On(&model)).await;
        assert_eq!(untold.source, Source::Rules);

        let wide: Map<String, Value> = (0..=MAX_JUDGED_COLUMNS)
            .map(|i| (format!("c{i}"), json!(i)))
            .collect();
        let data = BTreeMap::from([(
            "wide".to_owned(),
            dataset(json!({ "rows": [wide.clone(), wide] })),
        )]);
        let wide = plan("everything", data, Decision::On(&model)).await;
        assert!(matches!(wide.source, Source::Fallback(why) if why.contains("41 columns")));
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    }
}
