//! Arguments the grammar does not read, written as words that it does.
//!
//! After a command name PowerShell reads text, not expressions: `$PSScriptRoot\..\build.ps1` is
//! one word, `Beta, Alpha` a list of two, `-p2` a switch. The grammar reads each of these as an
//! error, and then nothing in the file is compared. [`readable`] returns the source with such
//! arguments replaced by plain words **of the same length**, so every position stays where it
//! was. Only the shape of the tree comes from that text: the caller takes the text of every node
//! from the original source, and keeps the result only when the grammar finds no error in it.

/// What the text at the current position means.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// The start of a statement or of a value.
    Start,
    /// The next word names a command: it follows `&` or `. `.
    Name,
    /// The arguments of a command.
    Arguments,
    /// The name of an entry in `@{ … }`.
    Key,
    Expression,
    /// After a keyword that takes neither, such as `function` or `if`.
    Other,
}

const KEYWORDS: &[&str] = &[
    "begin", "break", "catch", "class", "continue", "data", "define", "do", "dynamicparam", "else",
    "elseif", "end", "enum", "exit", "filter", "finally", "for", "foreach", "from", "function",
    "hidden", "if", "in", "inlinescript", "parallel", "param", "process", "return", "sequence",
    "static", "switch", "throw", "trap", "try", "until", "using", "var", "while", "workflow",
];

/// Keywords with a statement right behind them.
const BEFORE_A_STATEMENT: &[&str] = &[
    "begin", "do", "dynamicparam", "else", "end", "exit", "finally", "process", "return", "throw", "try",
];

/// Brackets inside brackets that are followed. Deeper ones leave the source as it is.
const MAX_NESTING: usize = 100;

pub(crate) fn readable(source: &str) -> Option<String> {
    rewritten(source, false)
}

/// The source with each argument that has a `#` inside, such as `$name#1`, written as a plain
/// word. The grammar takes that `#` for a comment and does not call it an error, so this is for
/// every file.
pub(crate) fn without_false_comments(source: &str) -> Option<String> {
    let inside = |pair: &[u8]| pair[1] == b'#' && !is_blank(pair[0]);
    if !source.as_bytes().windows(2).any(inside) {
        return None;
    }
    rewritten(source, true)
}

fn rewritten(source: &str, only_false_comments: bool) -> Option<String> {
    let out = source.as_bytes().to_vec();
    let mut words = Words { source: source.as_bytes(), out, only_false_comments, nesting: 0, too_deep: false };
    let mut at = 0;
    while at < words.source.len() {
        at = words.code(at, false, false);
    }
    if words.too_deep || words.out == words.source {
        return None;
    }
    String::from_utf8(words.out).ok()
}

fn is_word(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// Whether `byte` ends a word: the end of the source does too.
fn ends_word(byte: u8) -> bool {
    byte == 0 || is_blank(byte) || b";|,(){}&\"'$@`".contains(&byte)
}

struct Words<'a> {
    source: &'a [u8],
    out: Vec<u8>,
    only_false_comments: bool,
    nesting: usize,
    too_deep: bool,
}

impl Words<'_> {
    /// Writes `byte` for the grammar, where the author wrote something else.
    fn write(&mut self, range: std::ops::Range<usize>, byte: u8) {
        if !self.only_false_comments {
            self.out[range].fill(byte);
        }
    }

    /// The end of the argument that starts at `start`, if it has a `#` inside. After a string or a
    /// closed bracket a `#` starts a comment, so an argument that begins with one is not meant.
    fn word_with_hash(&mut self, start: usize) -> Option<usize> {
        if !matches!(self.byte(start), b'$' | b'@' | b'-' | b'[') || matches!(self.byte(start + 1), b'"' | b'\'') {
            return None;
        }
        let (mut at, mut found) = (start, false);
        while at < self.source.len() {
            at = match self.byte(at) {
                byte if is_blank(byte) || b";|,)}&{".contains(&byte) && !(byte == b'{' && self.byte(at - 1) == b'$') => break,
                b'(' => self.nested(|words| words.bracketed(at + 1, b')')),
                b'{' => self.nested(|words| words.bracketed(at + 1, b'}')),
                b'[' => self.nested(|words| words.bracketed(at + 1, b']')),
                b'"' => self.expandable(at + 1),
                b'\'' => self.verbatim(at + 1),
                byte => {
                    found |= byte == b'#';
                    at + 1
                }
            };
        }
        let end = at.min(self.source.len());
        (found && !self.source[start..end].contains(&b'\n')).then_some(end)
    }

    /// The byte at `at`, or 0 past the end.
    fn byte(&self, at: usize) -> u8 {
        self.source.get(at).copied().unwrap_or(0)
    }

    /// The position after the next `end`, or the end of the source.
    fn after(&self, at: usize, end: &[u8]) -> usize {
        let rest = self.source.get(at..).unwrap_or_default();
        rest.windows(end.len()).position(|part| part == end).map_or(self.source.len(), |found| at + found + end.len())
    }

    fn word_end(&self, mut at: usize) -> usize {
        while is_word(self.byte(at)) {
            at += 1;
        }
        at
    }

    /// Reads one level of nesting with `read`, or gives up on the whole source.
    fn nested(&mut self, read: impl FnOnce(&mut Self) -> usize) -> usize {
        if self.nesting >= MAX_NESTING {
            self.too_deep = true;
        }
        if self.too_deep {
            return self.source.len();
        }
        self.nesting += 1;
        let end = read(self);
        self.nesting -= 1;
        end
    }

    /// The position after a `"…"` string whose text starts at `at`.
    fn expandable(&mut self, mut at: usize) -> usize {
        while at < self.source.len() {
            match self.byte(at) {
                b'`' => at += 2,
                b'"' if self.byte(at + 1) == b'"' => at += 2,
                b'"' => return at + 1,
                b'$' if self.byte(at + 1) == b'(' => at = self.nested(|words| words.code(at + 2, false, false)),
                _ => at += 1,
            }
        }
        at
    }

    /// The position after a `'…'` string whose text starts at `at`.
    fn verbatim(&self, mut at: usize) -> usize {
        while at < self.source.len() {
            match self.byte(at) {
                b'\'' if self.byte(at + 1) == b'\'' => at += 2,
                b'\'' => return at + 1,
                _ => at += 1,
            }
        }
        at
    }

    /// The position after the bracket `close`, inside an argument.
    fn bracketed(&mut self, mut at: usize, close: u8) -> usize {
        while at < self.source.len() && self.byte(at) != close {
            at = match self.byte(at) {
                b'"' => self.expandable(at + 1),
                b'\'' => self.verbatim(at + 1),
                b'(' => self.nested(|words| words.bracketed(at + 1, b')')),
                b'{' => self.nested(|words| words.bracketed(at + 1, b'}')),
                b'[' => self.nested(|words| words.bracketed(at + 1, b']')),
                _ => at + 1,
            };
        }
        at + 1
    }

    /// The first position from `at` that is neither white space nor inside a comment.
    fn after_trivia(&self, mut at: usize) -> usize {
        loop {
            if is_blank(self.byte(at)) {
                at += 1;
            } else if self.byte(at) == b'<' && self.byte(at + 1) == b'#' {
                at = self.after(at, b"#>");
            } else if self.byte(at) == b'#' {
                at = self.after(at, b"\n");
            } else {
                return at;
            }
        }
    }

    /// An argument that starts with a variable. `$x`, `$x.Name`, `$x[0]` and `$x.Get(1)` are read
    /// as they are; `$x\bin`, `$x/bin` and `$x.Get().Name` become one word.
    fn variable_argument(&mut self, start: usize) -> usize {
        let mut at = start + 1;
        if self.byte(at) == b'{' {
            at = self.bracketed(at + 1, b'}');
        } else {
            while is_word(self.byte(at)) || self.byte(at) == b':' && is_word(self.byte(at + 1)) {
                at += 1;
            }
        }
        let (mut one_word, mut called) = (false, false);
        loop {
            match self.byte(at) {
                0 | b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b',' | b')' | b'}' | b'&' => break,
                b'(' => {
                    at = self.nested(|words| words.bracketed(at + 1, b')'));
                    called = true;
                }
                b'[' => {
                    at = self.nested(|words| words.bracketed(at + 1, b']'));
                    one_word |= called;
                }
                b'"' => {
                    at = self.expandable(at + 1);
                    one_word = true;
                }
                b'\'' => {
                    at = self.verbatim(at + 1);
                    one_word = true;
                }
                byte => {
                    one_word |= called || matches!(byte, b'\\' | b'/' | b'-');
                    at += 1;
                }
            }
        }
        let at = at.min(self.source.len());
        if one_word && !self.source[start..at].contains(&b'\n') {
            self.write(start..at, b'a');
            return at;
        }
        // The brackets are read again, for the commands inside them.
        if called { self.word_end(start + 1).max(start + 1) } else { at }
    }

    /// Reads code from `at` to the bracket that closes it, and returns the position after that.
    /// `entries` is for the inside of `@{ … }`, `call` for the inside of `name( … )`.
    fn code(&mut self, mut at: usize, entries: bool, call: bool) -> usize {
        let mut mode = if call { Mode::Expression } else { Mode::Start };
        // White space right before; a bare word right before; the last byte that was not white
        // space; the parameter list of a `param` comes next.
        let (mut gap, mut word, mut last, mut parameters) = (true, false, 0u8, false);
        while at < self.source.len() {
            let byte = self.byte(at);
            let next = self.byte(at + 1);
            match byte {
                b' ' | b'\t' | b'\r' => {
                    gap = true;
                    at += 1;
                    continue;
                }
                b'`' => {
                    gap = matches!(next, b'\r' | b'\n');
                    at += if next == b'\r' { 3 } else { 2 };
                    continue;
                }
                b'\n' => {
                    if last != b',' && !call {
                        mode = Mode::Start;
                    }
                    gap = true;
                    at += 1;
                    continue;
                }
                b'<' if next == b'#' => {
                    at = self.after(at, b"#>");
                    continue;
                }
                b'#' if gap => {
                    at = self.after(at, b"\n") - 1;
                    if self.byte(at) != b'\n' {
                        at += 1;
                    }
                    continue;
                }
                _ => {}
            }
            let starts = gap || last == b',' && mode == Mode::Arguments;
            if starts && mode == Mode::Arguments && !self.source[at..].starts_with(b"--%") {
                if let Some(end) = self.word_with_hash(at) {
                    self.out[at..end].fill(b'a');
                    (word, gap, last) = (true, false, b'a');
                    at = end;
                    continue;
                }
            }
            let follows_word = std::mem::take(&mut word);
            let previous = if at == 0 { 0 } else { self.byte(at - 1) };
            gap = false;
            last = byte;
            // What a value leaves behind in each mode.
            let after_value = match mode {
                Mode::Start => Mode::Expression,
                Mode::Name => Mode::Arguments,
                other => other,
            };
            match byte {
                b')' | b'}' => return at + 1,
                b';' | b'|' => {
                    (mode, gap) = (Mode::Start, true);
                    at += 1;
                }
                b'&' => {
                    (mode, gap) = (if next == b'&' { Mode::Start } else { Mode::Name }, true);
                    at += if next == b'&' { 2 } else { 1 };
                }
                b'.' if mode == Mode::Start && matches!(next, b' ' | b'\t') => {
                    mode = Mode::Name;
                    at += 1;
                }
                b'>' if matches!(mode, Mode::Expression | Mode::Arguments) && !call => {
                    (mode, gap) = (Mode::Arguments, true);
                    at += 1;
                }
                b'@' if next == b'"' => (at, mode) = (self.after(at, b"\n\"@"), after_value),
                b'@' if next == b'\'' => (at, mode) = (self.after(at, b"\n'@"), after_value),
                b'$' if mode == Mode::Arguments && starts && (is_word(next) || next == b'{') => {
                    let end = self.variable_argument(at);
                    word = self.out[at] == b'a';
                    at = end;
                }
                b'"' => (at, mode) = (self.expandable(at + 1), after_value),
                b'\'' => (at, mode) = (self.verbatim(at + 1), after_value),
                b'{' => {
                    let end = self.after_trivia(at + 1);
                    if mode == Mode::Arguments && end > at + 1 && self.byte(end) == b'}' && is_blank(next) {
                        // The grammar wants a statement in a block that is not `{}`.
                        self.write(at + 1..at + 2, b';');
                    }
                    (at, mode) = (self.nested(|words| words.code(at + 1, previous == b'@', false)), after_value);
                }
                b'(' => {
                    let call = mode != Mode::Other && (is_word(previous) || previous == b']');
                    (at, mode) = (self.nested(|words| words.code(at + 1, false, call)), after_value);
                    if std::mem::take(&mut parameters) && matches!(self.byte(at), b' ' | b'\t') {
                        let mut end = at;
                        while matches!(self.byte(end), b' ' | b'\t') {
                            end += 1;
                        }
                        if !matches!(self.byte(end), 0 | b'\r' | b'\n' | b';' | b'}' | b'#') {
                            // The grammar wants a separator between `param(…)` and the body.
                            self.write(at..at + 1, b';');
                            (mode, gap) = (Mode::Start, true);
                            at += 1;
                        }
                    }
                }
                b'[' if !(is_word(previous) || matches!(previous, b')' | b']')) => {
                    // `[Outer+Inner]`, the name of a nested type.
                    let mut end = at + 1;
                    while is_word(self.byte(end)) || matches!(self.byte(end), b'.' | b'+') {
                        end += 1;
                    }
                    if self.byte(end) == b']' && !next.is_ascii_digit() {
                        for index in at + 1..end {
                            if self.byte(index) == b'+' {
                                self.write(index..index + 1, b'_');
                            }
                        }
                        at = end;
                    } else {
                        at += 1;
                    }
                    mode = after_value;
                }
                b'.' if !starts => {
                    // `$x.Foreach(…)`, a method with the name of a keyword.
                    let end = self.word_end(at + 1);
                    if self.byte(end) == b'(' && is_one_of(&self.source[at + 1..end], KEYWORDS) {
                        self.write(at + 1..at + 2, b'X');
                    }
                    word = mode == Mode::Arguments;
                    at = end;
                }
                _ if matches!(mode, Mode::Start | Mode::Name) => {
                    let mut end = at;
                    while !(ends_word(self.byte(end)) || self.byte(end) == b'=') {
                        end += 1;
                    }
                    let name = &self.source[at..end];
                    mode = if mode == Mode::Name {
                        Mode::Arguments
                    } else if name.is_empty() || !is_word(byte) || byte.is_ascii_digit() {
                        Mode::Expression
                    } else if entries {
                        Mode::Key
                    } else if is_one_of(name, KEYWORDS) {
                        parameters = is_one_of(name, &["param"]);
                        gap = true;
                        if is_one_of(name, BEFORE_A_STATEMENT) { Mode::Start } else { Mode::Other }
                    } else {
                        Mode::Arguments
                    };
                    at = end.max(at + 1);
                }
                b'=' if !call && matches!(mode, Mode::Expression | Mode::Key) => {
                    (mode, gap) = (Mode::Start, true);
                    at += 1;
                }
                b',' if mode == Mode::Arguments => {
                    if follows_word {
                        self.write(at..at + 1, b'_');
                        word = true;
                    }
                    at += 1;
                }
                b'-' if mode == Mode::Arguments && starts && self.source[at..].starts_with(b"--%") => {
                    // The rest of the line goes to the command as it is.
                    while !matches!(self.byte(at), 0 | b'\r' | b'\n') {
                        at += 1;
                    }
                }
                b'-' if mode == Mode::Arguments && starts && (next == b'-' || is_word(next) && !next.is_ascii_digit()) => {
                    // `-p2` and `--color=never`.
                    at += 1;
                    while !(ends_word(self.byte(at)) || self.byte(at) == b':') {
                        if !(matches!(self.byte(at), b'-' | b'?' | b'_') || self.byte(at).is_ascii_alphabetic()) {
                            self.write(at..at + 1, b'_');
                        }
                        at += 1;
                    }
                }
                _ => {
                    word = mode == Mode::Arguments && (is_word(byte) || b"\\/*:~".contains(&byte));
                    at += 1;
                }
            }
        }
        at
    }
}

fn is_one_of(name: &[u8], names: &[&str]) -> bool {
    names.iter().any(|candidate| candidate.as_bytes().eq_ignore_ascii_case(name))
}
