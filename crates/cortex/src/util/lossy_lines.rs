//! Line reading for a child process's pipe that tolerates bytes that are not
//! UTF-8.
//!
//! `tokio::io::Lines` returns `InvalidData` for such a line, and every caller
//! stops reading at an error. A stopped reader closes the pipe, so one stray
//! byte in a log line loses the rest of the output and can kill the child with
//! `SIGPIPE` on its next write. [`LossyLines`] replaces the bad bytes with
//! U+FFFD and keeps going.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Reads newline-delimited lines, decoding each one lossily.
///
/// Same contract as `tokio::io::Lines::next_line`: the trailing `\n` (and a
/// `\r` before it) is removed, a last line with no newline is still returned,
/// and `Ok(None)` means end of stream.
pub struct LossyLines<R> {
    reader: R,
    /// Bytes of the line under way. Kept across calls so a cancelled
    /// `next_line` (a timeout, a `select!` branch that lost) loses nothing.
    buf: Vec<u8>,
}

impl<R: AsyncBufRead + Unpin> LossyLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
        }
    }

    /// The next line, or `Ok(None)` at end of stream. Cancel safe.
    pub async fn next_line(&mut self) -> io::Result<Option<String>> {
        // `read_until` returns short of a newline only at end of stream, and
        // leaves what it read in `buf` when it is cancelled.
        self.reader.read_until(b'\n', &mut self.buf).await?;
        if self.buf.is_empty() {
            return Ok(None);
        }
        let mut line = self.buf.as_slice();
        // A `\r` is part of the line ending only when a `\n` follows it.
        if let Some(rest) = line.strip_suffix(b"\n") {
            line = rest.strip_suffix(b"\r").unwrap_or(rest);
        }
        let line = String::from_utf8_lossy(line).into_owned();
        self.buf.clear();
        Ok(Some(line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, BufReader};

    async fn all_lines(input: &[u8]) -> Vec<String> {
        let mut lines = LossyLines::new(BufReader::new(input));
        let mut out = Vec::new();
        while let Some(line) = lines.next_line().await.expect("read") {
            out.push(line);
        }
        out
    }

    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_stream() {
        // `Lines` fails on the second line and the caller never sees the third.
        let got = all_lines(b"first\nbad \xff\xfe byte\nthird\n").await;
        assert_eq!(got, vec!["first", "bad \u{fffd}\u{fffd} byte", "third"]);
    }

    #[tokio::test]
    async fn line_endings_match_the_strict_reader() {
        assert_eq!(
            all_lines(b"a\r\nb\n\nlast").await,
            vec!["a", "b", "", "last"]
        );
        assert_eq!(all_lines(b"").await, Vec::<String>::new());
        // Only one `\r` belongs to the line ending, and only before a `\n`.
        assert_eq!(all_lines(b"x\r\r\n").await, vec!["x\r"]);
        assert_eq!(all_lines(b"tail\r").await, vec!["tail\r"]);
    }

    #[tokio::test]
    async fn a_cancelled_read_keeps_the_bytes_it_took() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut lines = LossyLines::new(BufReader::new(rx));

        tx.write_all(b"half").await.expect("write");
        let cut = tokio::time::timeout(std::time::Duration::from_millis(50), lines.next_line());
        assert!(cut.await.is_err(), "no newline yet, so the read must wait");

        tx.write_all(b" line\nnext").await.expect("write");
        drop(tx);
        assert_eq!(
            lines.next_line().await.expect("read").as_deref(),
            Some("half line")
        );
        assert_eq!(
            lines.next_line().await.expect("read").as_deref(),
            Some("next")
        );
        assert_eq!(lines.next_line().await.expect("read"), None);
    }
}
