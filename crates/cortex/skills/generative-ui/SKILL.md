---
name: generative-ui
description: "Build an interactive view beside the conversation with the artifact tool: dashboards, charts, tables, headline numbers, forms"
category: core
triggers:
  - "dashboard"
  - "chart this"
  - "visualize"
  - "show me a graph"
  - "plot"
  - "build a report"
  - "make a form"
  - "compare these numbers"
---

# Generative UI

The `artifact` tool shows a **view** beside the conversation. A view is data
plus a layout of widgets. The user can sort, filter and step back through
versions.

## When to build a view

Build one when the result is easier to see or use than to read:

- numbers over time or across categories (a chart tells it faster than prose)
- a table the user will sort or scan (more than about eight rows)
- several figures the user asked to compare or track
- questions the user must answer (a form beats a list of questions)

Answer in text when the answer is a sentence, one number, or a short list. Do
not build a view for a greeting, an explanation, or code.

After a view is saved the user already sees it. Reply with one or two
sentences on what it shows or what stands out. Never repeat its rows.

## Data

`datasets` maps a name to rows. Two ways:

```json
{"sales": {"rows": [{"region": "East", "month": "2026-01-01", "revenue": 1200}]}}
{"sales": {"path": "exports/sales.csv"}}
```

- Prefer `path` for a CSV, TSV or JSON file: the rows do not pass through
  you. Make the file with `run_shell` when the data needs cleaning or
  aggregating first.
- Give `path` as the user named the file. A name with no folder is read from
  the conversation's folder; do not search the disk for it first. The tool
  says when there is no such file.
- Column types are inferred: `number`, `date` (write `YYYY-MM-DD`), `bool`,
  else `text`. `$1,200` and `12%` read as numbers.
- A column's id is its name in lowercase with `_` for anything else
  (`Monthly Revenue ($)` → `monthly_revenue`). Widgets use the id.
- Limits: 5000 rows and 50 columns per data set, 12 data sets, 40 widgets.
  Aggregate first when the data is larger.
- To set a label, type or unit, give `columns`. Beside `path` it names only
  the columns to change: `{"path": "sales.csv", "columns": [{"id": "revenue", "unit": "$"}]}`.
  Beside `rows` it also sets the order:
  `{"columns": [{"id": "revenue", "label": "Revenue", "type": "number", "unit": "$"}], "rows": [...]}`.

## Widgets

`widgets` is a list, drawn top to bottom in a grid. Every widget takes
`title` and `size` (`small` a quarter of the row, `half`, `full`). With one
data set, `dataset` may be left out.

| type | keys | use for |
|---|---|---|
| `stat` | `value` | one headline number |
| `chart` | `chart`, `x`, `y`, `series`, `bucket`, `sort`, `limit` | groups along an axis |
| `table` | `columns`, `sort`, `limit` | the rows themselves |
| `text` | `markdown` | a note, a caveat, a conclusion |
| `form` | `fields`, `submit`, `prompt` | answers from the user |
| `section` | `title` | a heading that starts a new row |

A measure (`value`, `y`) is `{"column": "revenue", "agg": "sum"}`. `agg` is
one of `sum`, `avg`, `min`, `max`, `count`. `{"agg": "count"}` counts rows.

### chart

- `chart`: `bar` (compare categories), `line` (a trend over time), `area`
  (a trend where the total matters), `donut` (shares of a whole, at most
  about six slices).
- `x`: the column to group by. `y`: the measure.
- `series`: a text column that splits each group into coloured parts (not
  for `donut`).
- `bucket`: for a date `x`, one of `day`, `week`, `month`, `quarter`, `year`.
  Without it a time line takes the rhythm of the data (monthly numbers are
  drawn by month). Set it to sum finer data into longer periods.
- `sort`: `x`, `value` or `-value` (largest first). `limit`: keep the first n.

### table

`columns` picks and orders column ids. `sort` is
`{"column": "revenue", "dir": "desc"}`; `dir` is `asc` or `desc`. The user
can sort by any column with a click.

### form

```json
{"type": "form", "title": "Trip details", "prompt": "Plan the trip with these answers.",
 "submit": "Plan it",
 "fields": [{"label": "Destination", "required": true},
            {"label": "Nights", "type": "number"},
            {"label": "Style", "type": "select", "options": ["Budget", "Comfort"]}]}
```

Field `type` is `text`, `textarea`, `number`, `date`, `select` or
`checkbox`. When the user submits, their answers arrive as their next
message, after your `prompt`.

## Filters

`filters` puts controls above the widgets: `[{"dataset": "sales", "column": "region"}]`.
A filter works on text, bool and date columns and narrows every widget of
that data set.

## Layout that reads well

- Lead with two to four `stat` widgets, then charts, then the table.
- One idea per chart. Two `half` charts side by side compare well.
- Give every chart a title that says what it shows ("Revenue by region").
- A trend gets `line` with a `bucket`; a ranking gets `bar` with `-value`.

## Changing a view

Call `artifact` with `action: "update"` and the `id`. Send only what
changes: new `widgets` keep the data, new `datasets` keep the layout. Each
update is a new version. Use `action: "read"` to see a view's columns and
layout before you change one you did not just make.

## Example

```json
{"action": "create", "title": "Q1 sales",
 "datasets": {"sales": {"path": "q1_sales.csv"}},
 "filters": [{"column": "region"}],
 "widgets": [
   {"type": "stat", "title": "Revenue", "value": {"column": "revenue", "agg": "sum"}},
   {"type": "stat", "title": "Orders", "value": {"agg": "count"}},
   {"type": "chart", "title": "Revenue by month", "chart": "line", "x": "day", "bucket": "month",
    "y": {"column": "revenue", "agg": "sum"}, "size": "full"},
   {"type": "chart", "title": "Revenue by region", "chart": "bar", "x": "region",
    "y": {"column": "revenue", "agg": "sum"}},
   {"type": "chart", "title": "Share by channel", "chart": "donut", "x": "channel",
    "y": {"column": "revenue", "agg": "sum"}},
   {"type": "table", "title": "Orders", "sort": {"column": "revenue", "dir": "desc"}}
 ]}
```
