//! Shared incremental splitter for SQL restore and the disk shell.
use super::{io_error, Error, ErrorKind, Result};
use std::io::{self, BufReader, Bytes, Read};
use std::iter::Peekable;

/// A complete SQL statement, or a single dot-command line in shell mode.
pub enum ScriptItem<'a> {
    Sql(&'a str),
    Dot(&'a str),
}

/// UTF-8 input bounded per statement. Only the shell enables dot commands.
/// The reader retains at most one statement plus its buffered input.
pub struct ScriptReader<R: Read> {
    input: Peekable<Bytes<BufReader<R>>>,
    text: Vec<u8>,
    max: usize,
    line_start: bool,
    leading: bool,
}

#[derive(Default)]
enum Prefix {
    #[default]
    Start,
    Create,
    Temporary,
    Trigger,
    Body(usize),
    End,
    Ordinary,
}
impl Prefix {
    fn word(&mut self, word: &[u8]) -> Result<()> {
        use Prefix::*;
        let is = |s: &[u8]| word.eq_ignore_ascii_case(s);
        *self = match *self {
            Start if is(b"CREATE") => Create,
            Create if is(b"TEMP") || is(b"TEMPORARY") => Temporary,
            Create | Temporary if is(b"TRIGGER") => Trigger,
            Trigger if is(b"BEGIN") => Body(0),
            Trigger => Trigger,
            Body(n) if is(b"CASE") => Body(
                n.checked_add(1)
                    .ok_or_else(|| io_error("SQL CASE nesting overflow"))?,
            ),
            Body(0) if is(b"END") => End,
            Body(n) if is(b"END") => Body(n - 1),
            Body(n) => Body(n),
            _ => Ordinary,
        };
        Ok(())
    }
}

impl<R: Read> ScriptReader<R> {
    pub fn new(input: R, max: usize) -> Self {
        Self {
            input: BufReader::new(input).bytes().peekable(),
            text: Vec::new(),
            max,
            line_start: true,
            leading: true,
        }
    }
    fn push(&mut self, byte: u8) -> Result<()> {
        if self.text.len() >= self.max {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                "SQL statement byte limit exceeded",
            ));
        }
        self.text.push(byte);
        Ok(())
    }
    fn text(&self) -> Result<&str> {
        std::str::from_utf8(&self.text).map_err(io_error)
    }

    /// Calls before_line just before reading a new line. Its boolean indicates
    /// whether a statement, quote or block comment is in progress. SQL and
    /// dot commands borrow this reader until the caller requests another item.
    pub fn read(
        &mut self,
        allow_dot: bool,
        mut before_line: impl FnMut(bool) -> io::Result<()>,
    ) -> Result<Option<ScriptItem<'_>>> {
        self.text.clear();
        let mut quote = None;
        let mut comments = 0usize;
        let mut line_comment = false;
        let mut word = None;
        let mut prefix = Prefix::default();
        let mut has_sql = false;
        loop {
            if self.line_start {
                before_line(has_sql || comments > 0 || quote.is_some()).map_err(io_error)?;
                self.line_start = false;
            }
            let Some(byte) = self.input.next() else {
                return if has_sql || comments > 0 {
                    Ok(Some(ScriptItem::Sql(self.text()?)))
                } else {
                    Ok(None)
                };
            };
            let byte = byte.map_err(io_error)?;
            let code = quote.is_none() && comments == 0 && !line_comment;
            if allow_dot && code && !has_sql && self.leading && byte == b'.' {
                self.text.clear();
                self.push(byte)?;
                while let Some(byte) = self.input.next() {
                    let byte = byte.map_err(io_error)?;
                    if byte == b'\n' {
                        self.line_start = true;
                        self.leading = true;
                        break;
                    }
                    self.push(byte)?;
                }
                return Ok(Some(ScriptItem::Dot(self.text()?.trim_end_matches('\r'))));
            }
            if byte == b'\n' {
                self.line_start = true;
                self.leading = true;
            } else if !byte.is_ascii_whitespace() {
                self.leading = false;
            }
            if code && (byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 128) {
                word.get_or_insert(self.text.len());
            } else if let Some(start) = word.take() {
                prefix.word(&self.text[start..])?;
            }
            self.push(byte)?;
            // Looking past a newline would block a terminal before the next
            // prompt. Only delimiters that can be doubled need look-ahead.
            let next = if matches!(byte, b'-' | b'/' | b'*' | b'\'' | b'"' | b'\x60') {
                self.input.peek().and_then(|r| r.as_ref().ok()).copied()
            } else {
                None
            };
            let pair = if line_comment {
                line_comment = byte != b'\n';
                false
            } else if comments > 0 {
                if byte == b'/' && next == Some(b'*') {
                    comments = comments
                        .checked_add(1)
                        .ok_or_else(|| io_error("SQL comment nesting overflow"))?;
                    true
                } else if byte == b'*' && next == Some(b'/') {
                    comments -= 1;
                    true
                } else {
                    false
                }
            } else if let Some(delimiter) = quote {
                if byte == delimiter && next == Some(delimiter) {
                    true
                } else {
                    if byte == delimiter {
                        quote = None;
                    }
                    false
                }
            } else if byte == b'-' && next == Some(b'-') {
                line_comment = true;
                true
            } else if byte == b'/' && next == Some(b'*') {
                comments = 1;
                true
            } else if (byte == b';' && !matches!(prefix, Prefix::Body(_)))
                // Older RUSQL dumps wrote a bare END on the last trigger line.
                || (byte == b'\n' && matches!(prefix, Prefix::End))
            {
                if has_sql {
                    return Ok(Some(ScriptItem::Sql(self.text()?)));
                }
                self.text.clear();
                false
            } else {
                if matches!(byte, b'\'' | b'"' | b'\x60') {
                    quote = Some(byte);
                }
                has_sql |= !byte.is_ascii_whitespace();
                false
            };
            if pair {
                let byte = self
                    .input
                    .next()
                    .expect("peeked delimiter")
                    .map_err(io_error)?;
                self.push(byte)?;
            }
        }
    }
}
