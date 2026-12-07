use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::highlight;
use super::theme;

/// Convert a markdown string into styled ratatui Lines.
pub fn render_markdown(input: &str, width: u16) -> Vec<Line<'static>> {
    let opts = Options::ENABLE_STRIKETHROUGH;
    let parser = Parser::new_ext(input, opts);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default()];
    let mut in_code_block = false;
    let mut code_block_lang: Option<String> = None;
    let mut list_depth: usize = 0;
    let mut ordered_index: Option<u64> = None;
    let mut in_blockquote = false;
    let mut list_item_indents: Vec<usize> = Vec::new();
    // Stack of local file paths for open links — popped on TagEnd::Link. Each
    // entry holds the pre-resolved display string to append in dim after the
    // link text (e.g. " (src/foo.rs:L12)"). `None` = non-local (URL), no suffix.
    let mut link_suffix_stack: Vec<Option<String>> = Vec::new();
    // The visible text of each open link, to tell when the suffix would only
    // say the label again.
    let mut link_label_stack: Vec<String> = Vec::new();
    // The current line holds a list marker and nothing else. The first block
    // of the item belongs on that line, so it must not flush the marker.
    let mut marker_pending = false;

    let wrap_width = width.saturating_sub(2) as usize;

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    if !std::mem::take(&mut marker_pending) {
                        flush_line(&mut current_spans, &mut lines);
                    }
                    // H4–H6 share the italic style (matching the heading hierarchy), but each level
                    // still prints its own number of `#` hashes for the marker prefix.
                    let (style, hashes) = match level {
                        pulldown_cmark::HeadingLevel::H1 => (theme::md_h1_style(), 1),
                        pulldown_cmark::HeadingLevel::H2 => (theme::md_h2_style(), 2),
                        pulldown_cmark::HeadingLevel::H3 => (theme::md_h3_style(), 3),
                        pulldown_cmark::HeadingLevel::H4 => (theme::md_h4_style(), 4),
                        pulldown_cmark::HeadingLevel::H5 => (theme::md_h4_style(), 5),
                        pulldown_cmark::HeadingLevel::H6 => (theme::md_h4_style(), 6),
                    };
                    // render the literal "#"/"##"/... marker before the heading text.
                    current_spans.push(Span::styled(format!("{} ", "#".repeat(hashes)), style));
                    style_stack.push(style);
                }
                Tag::Paragraph => {
                    // A loose list wraps each item's text in a paragraph. The
                    // first one continues the marker's line; a later one
                    // starts under the item's text, not at the margin.
                    // A quote starts its lines with `> `, not with a hang.
                    if !std::mem::take(&mut marker_pending) {
                        flush_line(&mut current_spans, &mut lines);
                        if !in_blockquote {
                            push_hang(&mut current_spans, &list_item_indents);
                        }
                    }
                }
                Tag::CodeBlock(kind) => {
                    flush_line(&mut current_spans, &mut lines);
                    marker_pending = false;
                    in_code_block = true;
                    code_block_lang = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let s = info.trim().to_string();
                            if s.is_empty() {
                                None
                            } else {
                                // info-string may include attributes after the lang
                                // (e.g. "rust,ignore") — take the first token.
                                Some(
                                    s.split(|c: char| c == ',' || c.is_whitespace())
                                        .next()
                                        .unwrap_or("")
                                        .to_string(),
                                )
                            }
                        }
                        CodeBlockKind::Indented => None,
                    };
                }
                Tag::Emphasis => {
                    let base = current_style(&style_stack);
                    style_stack.push(base.add_modifier(Modifier::ITALIC));
                }
                Tag::Strong => {
                    let base = current_style(&style_stack);
                    style_stack.push(base.add_modifier(Modifier::BOLD));
                }
                Tag::Strikethrough => {
                    let base = current_style(&style_stack);
                    style_stack.push(base.add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::BlockQuote(_) => {
                    flush_line(&mut current_spans, &mut lines);
                    marker_pending = false;
                    in_blockquote = true;
                    style_stack.push(theme::success_style());
                }
                Tag::List(start) => {
                    flush_line(&mut current_spans, &mut lines);
                    marker_pending = false;
                    ordered_index = start;
                    list_depth += 1;
                }
                Tag::Item => {
                    flush_line(&mut current_spans, &mut lines);
                    let indent = "  ".repeat(list_depth.saturating_sub(1));
                    let bullet = if let Some(ref mut idx) = ordered_index {
                        let b = format!("{indent}{idx}. ");
                        *idx += 1;
                        // ordered markers use light blue, not the cyan inline-code colour.
                        current_spans
                            .push(Span::styled(b.clone(), theme::md_ordered_marker_style()));
                        b
                    } else {
                        let b = format!("{indent}- ");
                        current_spans.push(Span::styled(b.clone(), current_style(&style_stack)));
                        b
                    };
                    list_item_indents.push(bullet.chars().count());
                    marker_pending = true;
                }
                Tag::Link { dest_url, .. } => {
                    let base = current_style(&style_stack);
                    style_stack.push(base.fg(theme::cyan()).add_modifier(Modifier::UNDERLINED));
                    link_suffix_stack.push(resolve_local_link(dest_url.as_ref()));
                    link_label_stack.push(String::new());
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line(&mut current_spans, &mut lines);
                    lines.push(Line::default());
                }
                TagEnd::Paragraph => {
                    flush_line(&mut current_spans, &mut lines);
                    lines.push(Line::default());
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    code_block_lang = None;
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::Link => {
                    style_stack.pop();
                    let label = link_label_stack.pop().unwrap_or_default();
                    // `[src/a.rs](src/a.rs)` already shows where it points. A
                    // suffix that adds a line anchor differs and stays.
                    if let Some(Some(suffix)) = link_suffix_stack.pop() {
                        if label.trim() != suffix {
                            current_spans.push(Span::styled(format!(" ({suffix})"), theme::dim()));
                        }
                    }
                }
                TagEnd::BlockQuote(_) => {
                    in_blockquote = false;
                    style_stack.pop();
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::List(_) => {
                    list_depth = list_depth.saturating_sub(1);
                    if list_depth == 0 {
                        ordered_index = None;
                    }
                    flush_line(&mut current_spans, &mut lines);
                }
                TagEnd::Item => {
                    flush_line(&mut current_spans, &mut lines);
                    list_item_indents.pop();
                    marker_pending = false;
                }
                _ => {}
            },
            Event::Text(text) => {
                marker_pending = false;
                if let Some(label) = link_label_stack.last_mut() {
                    label.push_str(&text);
                }
                let style = current_style(&style_stack);
                if in_blockquote && current_spans.is_empty() {
                    // blockquote prefix: dim green `> ` marker.
                    current_spans.push(Span::styled(
                        "> ",
                        theme::success_style().add_modifier(Modifier::DIM),
                    ));
                }
                if in_code_block {
                    // Fenced code blocks with a known language get syntax
                    // highlighted; indented blocks and unknown langs fall
                    // back to the existing cyan code-style treatment.
                    if let Some(lang) = code_block_lang.as_deref() {
                        let highlighted = highlight::highlight_code_block(&text, lang);
                        if !highlighted.is_empty() {
                            flush_line(&mut current_spans, &mut lines);
                            lines.extend(highlighted);
                        }
                    } else {
                        for line in text.lines() {
                            current_spans.push(Span::styled(line.to_string(), theme::code_style()));
                            flush_line(&mut current_spans, &mut lines);
                        }
                    }
                } else {
                    // Hang-indent wrapped continuation lines under the list-item
                    // content column (e.g. "- " → 2 cols, "1. " → 3 cols).
                    let hang = list_item_indents.last().copied().unwrap_or(0);
                    let effective_width = wrap_width.saturating_sub(hang).max(20);
                    let wrapped = super::wrapping::wrap(&text, effective_width);
                    if wrapped.len() <= 1 {
                        current_spans.push(Span::styled(text.to_string(), style));
                    } else {
                        for (i, wl) in wrapped.iter().enumerate() {
                            if i > 0 {
                                flush_line(&mut current_spans, &mut lines);
                                if hang > 0 {
                                    current_spans.push(Span::raw(" ".repeat(hang)));
                                }
                            }
                            current_spans.push(Span::styled(wl.to_string(), style));
                        }
                    }
                }
            }
            Event::Code(code) => {
                marker_pending = false;
                if let Some(label) = link_label_stack.last_mut() {
                    label.push_str(&code);
                }
                current_spans.push(Span::styled(format!("`{code}`"), theme::code_style()));
            }
            Event::SoftBreak | Event::HardBreak => {
                flush_line(&mut current_spans, &mut lines);
            }
            Event::Rule => {
                flush_line(&mut current_spans, &mut lines);
                marker_pending = false;
                lines.push(Line::from(Span::styled(
                    "─".repeat(wrap_width.min(40)),
                    theme::dim(),
                )));
                lines.push(Line::default());
            }
            _ => {}
        }
    }
    flush_line(&mut current_spans, &mut lines);

    while lines.last().is_some_and(|l| l.spans.is_empty()) {
        lines.pop();
    }

    lines
}

fn current_style(stack: &[Style]) -> Style {
    stack.last().copied().unwrap_or_default()
}

/// Detect local file links in markdown destination URLs. Returns the display
/// suffix (path + optional `:L<line>` anchor) for local paths, or `None` for
/// http(s)/mailto/anchor-only references.
///
/// When the model links to a file in the repo, show the resolved path so the
/// user sees where it points instead of the bare label.
fn resolve_local_link(dest: &str) -> Option<String> {
    if dest.is_empty() || dest.starts_with('#') {
        return None;
    }
    // Strip file:// prefix if present.
    let raw = dest.strip_prefix("file://").unwrap_or(dest);
    // Reject anything with a scheme (http:, https:, mailto:, etc.).
    if let Some(idx) = raw.find("://") {
        let scheme = &raw[..idx];
        if scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            return None;
        }
    }
    if raw.starts_with("mailto:") || raw.starts_with("tel:") {
        return None;
    }
    // Split off an optional line anchor (`#L12`, `#L2-L4`, `#L4C2`). A bare
    // fragment (`#install`) means an in-document anchor reference, not a
    // file link — skip.
    let (path_part, anchor) = if let Some((p, rest)) = raw.rsplit_once('#') {
        (p, Some(format!(":{}", line_anchor(rest)?)))
    } else {
        (raw, None)
    };
    let path = std::path::Path::new(path_part);
    // Avoid false positives on plain label text like `[click](here)`: require
    // either an absolute path, a path separator, or a file extension.
    let looks_like_path = path.is_absolute()
        || path_part.contains('/')
        || path_part.contains('\\')
        || path.extension().is_some();
    if !looks_like_path {
        return None;
    }
    let resolved = if path.is_absolute() {
        if let Ok(cwd) = std::env::current_dir() {
            path.strip_prefix(&cwd)
                .ok()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| path.display().to_string())
        } else {
            path.display().to_string()
        }
    } else {
        path.display().to_string()
    };
    if resolved.is_empty() {
        return None;
    }
    Some(format!("{resolved}{}", anchor.unwrap_or_default()))
}

/// Normalize a line anchor — `L<n>[C<n>]`, optionally followed by
/// `-[L]<n>[C<n>]` for a range — to `L2-L4` / `L4C2` form. `None` for any
/// other fragment.
fn line_anchor(fragment: &str) -> Option<String> {
    fn position(s: &str) -> Option<String> {
        let (line, column) = match s.split_once('C') {
            Some((line, column)) => (line, Some(column)),
            None => (s, None),
        };
        let digits = |d: &str| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit());
        if !digits(line) || !column.is_none_or(digits) {
            return None;
        }
        Some(match column {
            Some(column) => format!("L{line}C{column}"),
            None => format!("L{line}"),
        })
    }
    let rest = fragment.strip_prefix('L')?;
    match rest.split_once('-') {
        Some((start, end)) => {
            let end = end.strip_prefix('L').unwrap_or(end);
            Some(format!("{}-{}", position(start)?, position(end)?))
        }
        None => position(rest),
    }
}

/// Start a line inside a list item under the item's text column.
fn push_hang(spans: &mut Vec<Span<'static>>, list_item_indents: &[usize]) {
    if let Some(hang) = list_item_indents.last().copied().filter(|hang| *hang > 0) {
        spans.push(Span::raw(" ".repeat(hang)));
    }
}

fn flush_line(spans: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>) {
    if !spans.is_empty() {
        lines.push(Line::from(std::mem::take(spans)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn plain_text_single_line() {
        let lines = render_markdown("Hello world", 80);
        let texts = text_of(&lines);
        assert_eq!(texts, vec!["Hello world"]);
    }

    #[test]
    fn heading_levels() {
        let lines = render_markdown("# H1\n## H2\n### H3", 80);
        // each heading is rendered with its literal "#" prefix.
        let texts = text_of(&lines);
        assert!(texts.iter().any(|t| t == "# H1"));
        assert!(texts.iter().any(|t| t == "## H2"));
        assert!(texts.iter().any(|t| t == "### H3"));
        // H1 should be bold+underlined (style applied on the "#" prefix span).
        let h1_line = &lines[0];
        let style = h1_line.spans[0].style;
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn inline_code() {
        let lines = render_markdown("Use `foo` here", 80);
        let texts = text_of(&lines);
        assert_eq!(texts[0], "Use `foo` here");
    }

    #[test]
    fn code_block() {
        let lines = render_markdown("```\nlet x = 1;\nlet y = 2;\n```", 80);
        let texts = text_of(&lines);
        assert!(texts.iter().any(|t| t.contains("let x = 1;")));
        assert!(texts.iter().any(|t| t.contains("let y = 2;")));
    }

    #[test]
    fn unordered_list() {
        let lines = render_markdown("- one\n- two\n- three", 80);
        let texts = text_of(&lines);
        assert!(texts.iter().any(|t| t.contains("- one")));
        assert!(texts.iter().any(|t| t.contains("- two")));
    }

    #[test]
    fn ordered_list() {
        let lines = render_markdown("1. first\n2. second", 80);
        let texts = text_of(&lines);
        assert!(texts.iter().any(|t| t.contains("1. first")));
        assert!(texts.iter().any(|t| t.contains("2. second")));
    }

    #[test]
    fn ordered_list_marker_uses_light_blue_not_cyan() {
        // Regression guard: ordered markers were previously rendered with the
        // cyan inline-code style; ordered markers use light blue. If a future
        // change reverts the colour this test fails before the visual hits
        // production.
        let lines = render_markdown("1. one", 40);
        let marker_span = lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.as_ref() == "1. ")
            .expect("ordered marker span present");
        assert_eq!(marker_span.style, theme::md_ordered_marker_style());
        assert_ne!(marker_span.style, theme::code_style());
    }

    #[test]
    fn bold_and_italic() {
        let lines = render_markdown("**bold** and *italic*", 80);
        // Find spans with bold/italic modifiers
        let all_spans: Vec<&Span> = lines.iter().flat_map(|l| &l.spans).collect();
        let bold_span = all_spans.iter().find(|s| s.content.as_ref() == "bold");
        assert!(bold_span.is_some());
        assert!(bold_span
            .unwrap()
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        let italic_span = all_spans.iter().find(|s| s.content.as_ref() == "italic");
        assert!(italic_span.is_some());
        assert!(italic_span
            .unwrap()
            .style
            .add_modifier
            .contains(Modifier::ITALIC));
    }

    #[test]
    fn strikethrough() {
        let lines = render_markdown("~~deleted~~", 80);
        let all_spans: Vec<&Span> = lines.iter().flat_map(|l| &l.spans).collect();
        let struck = all_spans.iter().find(|s| s.content.as_ref() == "deleted");
        assert!(struck.is_some());
        assert!(struck
            .unwrap()
            .style
            .add_modifier
            .contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn horizontal_rule() {
        let lines = render_markdown("above\n\n---\n\nbelow", 80);
        let texts = text_of(&lines);
        // Rule should contain repeated ─
        assert!(texts.iter().any(|t| t.contains("─")));
    }

    #[test]
    fn blockquote() {
        let lines = render_markdown("> quoted text", 80);
        let texts = text_of(&lines);
        // blockquote prefix is `> `, not `│ `.
        assert!(texts.iter().any(|t| t.contains("> ")));
        assert!(texts.iter().any(|t| t.contains("quoted text")));
    }

    #[test]
    fn empty_input() {
        let lines = render_markdown("", 80);
        assert!(lines.is_empty());
    }

    #[test]
    fn unordered_list_wraps_with_hanging_indent() {
        // Width 30; "- " bullet = 2 cols; content wraps with 2-space hang.
        let long = "alpha beta gamma delta epsilon zeta eta theta";
        let lines = render_markdown(&format!("- {long}"), 30);
        let texts = text_of(&lines);
        // Line 1 starts with the bullet.
        assert!(texts[0].starts_with("- "), "first line: {:?}", texts[0]);
        // Line 2 is a continuation and hangs under column 2 (under "a" of alpha).
        assert!(texts.len() >= 2, "expected wrap, got {:?}", texts);
        assert!(
            texts[1].starts_with("  ") && !texts[1].starts_with("   "),
            "expected 2-space hang, got {:?}",
            texts[1]
        );
    }

    #[test]
    fn ordered_list_wraps_with_hanging_indent() {
        // "1. " bullet = 3 cols → continuation hangs under column 3.
        let long = "alpha beta gamma delta epsilon zeta eta theta";
        let lines = render_markdown(&format!("1. {long}"), 30);
        let texts = text_of(&lines);
        assert!(texts[0].starts_with("1. "), "first line: {:?}", texts[0]);
        assert!(texts.len() >= 2, "expected wrap, got {:?}", texts);
        assert!(
            texts[1].starts_with("   ") && !texts[1].starts_with("    "),
            "expected 3-space hang, got {:?}",
            texts[1]
        );
    }

    #[test]
    fn nested_list_wraps_with_hanging_indent() {
        // Nested unordered → "  - " = 4 cols; continuation hangs under column 4.
        let long = "alpha beta gamma delta epsilon zeta eta theta iota";
        let md = format!("- outer\n  - {long}");
        let lines = render_markdown(&md, 30);
        let texts = text_of(&lines);
        let nested_idx = texts
            .iter()
            .position(|t| t.starts_with("  - "))
            .expect("nested bullet line present");
        let cont = &texts[nested_idx + 1];
        assert!(
            cont.starts_with("    ") && !cont.starts_with("     "),
            "expected 4-space hang on nested continuation, got {:?}",
            cont
        );
    }

    #[test]
    fn trailing_empty_lines_removed() {
        let lines = render_markdown("hello\n\n\n", 80);
        // Should not end with empty lines
        if let Some(last) = lines.last() {
            assert!(!last.spans.is_empty());
        }
    }
    /// Spec: a loose list (blank lines between items) wraps each item's text
    /// in a paragraph. The text stays on the marker's line, for both kinds of
    /// marker; the marker never stands alone.
    #[test]
    fn a_loose_list_keeps_each_marker_on_the_line_of_its_text() {
        let texts = text_of(&render_markdown("- one\n\n- two", 80));
        assert!(texts.contains(&"- one".to_string()), "{texts:?}");
        assert!(texts.contains(&"- two".to_string()), "{texts:?}");

        let texts = text_of(&render_markdown("1. first\n\n2. second", 80));
        assert!(texts.contains(&"1. first".to_string()), "{texts:?}");
        assert!(texts.contains(&"2. second".to_string()), "{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|t| ["- ", "1. ", "2. "].contains(&t.as_str())),
            "no marker alone on a line: {texts:?}"
        );
    }

    /// Spec: a heading that opens a list item shares the marker's line too.
    #[test]
    fn a_heading_that_opens_a_list_item_stays_on_the_marker_line() {
        let texts = text_of(&render_markdown("- # Title\n  `code` after", 80));
        assert!(texts.contains(&"- # Title".to_string()), "{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("Title") && t.contains("code")),
            "the code starts its own line: {texts:?}"
        );
    }

    /// Spec: a second paragraph in a list item starts under the item's text,
    /// not at the margin, and a paragraph after the list starts at the margin.
    #[test]
    fn a_later_paragraph_in_a_list_item_hangs_under_the_item_text() {
        let texts = text_of(&render_markdown("1. first\n\n   more\n\nafter", 80));
        assert!(texts.contains(&"1. first".to_string()), "{texts:?}");
        assert!(texts.contains(&"   more".to_string()), "{texts:?}");
        assert!(texts.contains(&"after".to_string()), "{texts:?}");
    }

    /// Spec: a quote inside a list item keeps its `> ` marker, in a loose
    /// item and in a tight one. The hang for a later paragraph must not take
    /// the place of the marker.
    #[test]
    fn a_blockquote_in_a_list_item_keeps_its_marker() {
        for input in ["1. first\n\n   > note", "- item\n  > note"] {
            let texts = text_of(&render_markdown(input, 80));
            assert!(
                texts.contains(&"> note".to_string()),
                "{input:?}: {texts:?}"
            );
        }
    }

    /// Spec: a block that takes the marker's line for itself (a rule here)
    /// uses up the marker. The paragraph after it hangs like any later one.
    #[test]
    fn a_paragraph_after_a_block_that_took_the_marker_line_still_hangs() {
        let texts = text_of(&render_markdown("- ***\n\n  para", 80));
        assert!(texts.contains(&"  para".to_string()), "{texts:?}");
    }

    /// Spec: a local file link whose label is the destination prints once.
    /// A label in code spans counts by its text.
    #[test]
    fn a_file_link_labelled_with_its_own_path_prints_the_path_once() {
        let texts = text_of(&render_markdown("see [docs/guide.md](docs/guide.md)", 80));
        assert_eq!(texts, vec!["see docs/guide.md"]);

        let texts = text_of(&render_markdown("see [`src/a.rs`](src/a.rs) now", 80));
        assert_eq!(texts, vec!["see `src/a.rs` now"]);
    }

    /// Spec: the destination still shows when it says more than the label —
    /// a different name, or a line anchor the label lacks.
    #[test]
    fn a_file_link_keeps_the_destination_that_differs_from_its_label() {
        let texts = text_of(&render_markdown("[the guide](docs/guide.md)", 80));
        assert_eq!(texts, vec!["the guide (docs/guide.md)"]);

        let texts = text_of(&render_markdown("[docs/guide.md](docs/guide.md#L12)", 80));
        assert_eq!(texts, vec!["docs/guide.md (docs/guide.md:L12)"]);
    }

    /// Spec: ranges and columns in a line anchor keep the destination; a
    /// fragment that is not a line anchor still means "not a file link".
    #[test]
    fn a_file_link_shows_line_ranges_and_columns() {
        let cases = [
            ("[Map](guide.md#L2-L4)", "Map (guide.md:L2-L4)"),
            ("[Map](guide.md#L2-4)", "Map (guide.md:L2-L4)"),
            ("[Map](guide.md#L4C2)", "Map (guide.md:L4C2)"),
            ("[Map](guide.md#L4C2-L6C10)", "Map (guide.md:L4C2-L6C10)"),
            ("[Map](guide.md#install)", "Map"),
            ("[Map](guide.md#L2-)", "Map"),
            ("[Map](guide.md#L4C)", "Map"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                text_of(&render_markdown(input, 80)),
                vec![expected],
                "{input}"
            );
        }
    }
}
