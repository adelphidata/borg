//! Resolve in-line redraws in command output.
//!
//! Progress bars (`npm install`, `pip`, `curl -o`, `cargo` under a pty) redraw
//! one line by sending `\r` and writing over it, often with an erase-line
//! (`ESC [ K`). A terminal shows only the last frame. Rendered as text, every
//! frame would run together, and a raw `\r` written to the screen moves the
//! cursor back over the transcript's own gutter. These helpers apply the
//! redraws the way a terminal would, so only the visible result is kept.

use std::borrow::Cow;

/// One visible column: the escape sequences that came before its character
/// (colours, kept so styling survives) and the character itself.
struct Cell {
    escapes: String,
    ch: char,
}

/// Apply `\r` and erase-line sequences in one line of output and return what a
/// terminal would show. SGR and other escape sequences are kept in place for
/// the ANSI parser; only `\r` and `ESC [ <0|1|2> K` are consumed here.
///
/// Columns are counted in characters, not display width — enough for the
/// progress redraws this is for, which rewrite ASCII counters.
pub(crate) fn resolve_overwrites(line: &str) -> Cow<'_, str> {
    if !line.contains('\r') && !has_erase_line(line) {
        return Cow::Borrowed(line);
    }

    let mut cells: Vec<Cell> = Vec::new();
    let mut col = 0usize;
    // Escapes seen since the last printed character; they attach to the next.
    let mut pending = String::new();
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\r' => col = 0,
            '\x1b' if chars.peek() == Some(&'[') => {
                chars.next();
                let mut params = String::new();
                while let Some(&c) = chars.peek() {
                    if ('\u{20}'..='\u{3f}').contains(&c) {
                        params.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                let final_byte = chars.next_if(|c| ('@'..='~').contains(c));
                if final_byte == Some('K') && matches!(params.as_str(), "" | "0" | "1" | "2") {
                    erase_line(&mut cells, col, &params);
                } else {
                    pending.push_str("\x1b[");
                    pending.push_str(&params);
                    if let Some(f) = final_byte {
                        pending.push(f);
                    }
                }
            }
            _ => {
                while cells.len() < col {
                    cells.push(Cell {
                        escapes: String::new(),
                        ch: ' ',
                    });
                }
                let escapes = std::mem::take(&mut pending);
                if col < cells.len() {
                    // An escape that styled the old character also styled
                    // everything after it, so it stays; the new one follows.
                    cells[col].escapes.push_str(&escapes);
                    cells[col].ch = ch;
                } else {
                    cells.push(Cell { escapes, ch });
                }
                col += 1;
            }
        }
    }

    let mut out = String::with_capacity(line.len());
    for cell in &cells {
        out.push_str(&cell.escapes);
        out.push(cell.ch);
    }
    // Trailing escapes (a closing colour reset) still belong to the line.
    out.push_str(&pending);
    Cow::Owned(out)
}

/// Apply one `ESC [ n K` at column `col`: 0 erases to the end of the line, 1
/// to the start (inclusive), 2 the whole line. The cursor does not move.
fn erase_line(cells: &mut Vec<Cell>, col: usize, params: &str) {
    match params {
        "1" => {
            for cell in cells.iter_mut().take(col + 1) {
                cell.ch = ' ';
            }
        }
        "2" => cells.clear(),
        _ => cells.truncate(col),
    }
}

fn has_erase_line(line: &str) -> bool {
    ["\x1b[K", "\x1b[0K", "\x1b[1K", "\x1b[2K"]
        .iter()
        .any(|seq| line.contains(seq))
}

/// Compact a line that is still receiving output: everything before its last
/// `\r` is resolved to what is visible, and the `\r` and what follows are kept
/// as they are, so the next chunk still writes from column 0. Bounds a
/// progress line to about one frame instead of every frame it ever drew.
pub(crate) fn compact_streaming_line(buf: &mut String) {
    let Some(last_cr) = buf.rfind('\r') else {
        return;
    };
    let resolved = resolve_overwrites(&buf[..last_cr]);
    if let Cow::Owned(head) = resolved {
        let tail = buf.split_off(last_cr);
        *buf = head;
        buf.push_str(&tail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_overwrites_shows_what_a_terminal_would() {
        let cases: &[(&str, &str, &str)] = &[
            ("plain text passes through", "building", "building"),
            ("last frame wins", "10%\r50%\r100%", "100%"),
            (
                "a shorter frame leaves the tail of a longer one",
                "abcdef\rXY",
                "XYcdef",
            ),
            (
                "erase-to-end clears the tail of the old frame",
                "downloading 9 files\r\x1b[Kdone",
                "done",
            ),
            (
                "explicit 0K behaves like K",
                "abcdef\r\x1b[0KXY",
                "XY",
            ),
            (
                "2K clears the whole line without moving the cursor",
                "abcdef\x1b[2Kgh",
                "      gh",
            ),
            (
                "1K blanks from the start through the cursor",
                "abcdef\rxy\x1b[1K",
                "   def",
            ),
            ("a trailing CR keeps the frame", "42%\r", "42%"),
            (
                "colours survive the redraw",
                "\x1b[32m10%\x1b[0m\r\x1b[32m99%\x1b[0m",
                "\x1b[32m\x1b[0m\x1b[32m99%\x1b[0m",
            ),
        ];
        for (why, input, expected) in cases {
            assert_eq!(resolve_overwrites(input), *expected, "{why}");
        }
    }

    #[test]
    fn resolve_overwrites_borrows_when_there_is_nothing_to_resolve() {
        assert!(matches!(
            resolve_overwrites("\x1b[31merror\x1b[0m"),
            Cow::Borrowed(_)
        ));
    }

    /// A progress bar streamed in chunks must keep only about one frame, and
    /// the next chunk must still overwrite from column 0.
    #[test]
    fn compact_streaming_line_keeps_the_latest_frame_and_the_cursor() {
        let mut buf = String::new();
        for pct in 0..=100 {
            buf.push_str(&format!("{pct:>3}%\r"));
            compact_streaming_line(&mut buf);
        }
        assert_eq!(buf, "100%\r");
        buf.push_str("done");
        assert_eq!(resolve_overwrites(&buf), "done");

        let mut no_cr = "plain".to_string();
        compact_streaming_line(&mut no_cr);
        assert_eq!(no_cr, "plain");
    }
}
