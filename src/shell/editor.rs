//! The line being typed, and drawing it.
//!
//! Drawing knows about line wrapping and wide characters, so a long command that spills
//! onto a second row still redraws cleanly and the cursor lands in the right place.

use std::fmt::Write;

use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct Editor {
    pub buf: Vec<char>,
    pub cur: usize,
    /// Which row (counted from the prompt's row) the terminal cursor is on.
    cursor_row: usize,
    history: Vec<String>,
    /// Position while browsing history; == history.len() when not browsing.
    hist_at: usize,
    /// What was typed before browsing started; also the prefix Up/Down search for.
    draft: String,
}

fn width(chars: &[char]) -> usize {
    chars.iter().map(|c| c.width().unwrap_or(0)).sum()
}

/// Width on screen, skipping ANSI colour codes.
pub fn visible_width(s: &str) -> usize {
    let mut w = 0;
    let mut in_esc = false;
    for c in s.chars() {
        if in_esc {
            if c.is_ascii_alphabetic() {
                in_esc = false;
            }
        } else if c == '\x1b' {
            in_esc = true;
        } else {
            w += c.width().unwrap_or(0);
        }
    }
    w
}

impl Editor {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn set(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.cur = self.buf.len();
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Escape sequences that redraw prompt + line and park the cursor.
    pub fn render(&mut self, prompt: &str, cols: usize) -> String {
        let cols = cols.max(1);
        let mut s = String::new();
        if self.cursor_row > 0 {
            let _ = write!(s, "\x1b[{}A", self.cursor_row);
        }
        s += "\r\x1b[J";
        s += prompt;
        s.extend(self.buf.iter());
        let pw = visible_width(prompt);
        let total = pw + width(&self.buf);
        let at = pw + width(&self.buf[..self.cur]);
        if total > 0 && total.is_multiple_of(cols) {
            // Exactly filled the row: the terminal hasn't wrapped yet. Make it.
            s += "\r\n";
        }
        let (end_row, row, col) = (total / cols, at / cols, at % cols);
        if end_row > row {
            let _ = write!(s, "\x1b[{}A", end_row - row);
        }
        s += "\r";
        if col > 0 {
            let _ = write!(s, "\x1b[{col}C");
        }
        self.cursor_row = row;
        s
    }

    /// Insert a character. Returns Some(text to print) when it's the easy case — typing
    /// at the end of the line, not at a row edge — so the caller can skip a full redraw.
    pub fn insert(&mut self, c: char, prompt_width: usize, cols: usize) -> Option<String> {
        self.buf.insert(self.cur, c);
        self.cur += 1;
        let total = prompt_width + width(&self.buf);
        if self.cur == self.buf.len() && !total.is_multiple_of(cols.max(1)) {
            self.cursor_row = total / cols.max(1);
            return Some(c.to_string());
        }
        None
    }

    /// Move the cursor below the line (before printing something under it).
    pub fn finish(&mut self, prompt_width: usize, cols: usize) -> String {
        let cols = cols.max(1);
        let total = prompt_width + width(&self.buf);
        let end_row = if total > 0 && total.is_multiple_of(cols) {
            total / cols - 1
        } else {
            total / cols
        };
        let mut s = String::new();
        if end_row > self.cursor_row {
            let _ = write!(s, "\x1b[{}B", end_row - self.cursor_row);
        }
        s += "\r\n";
        self.cursor_row = 0;
        s
    }

    /// Forget where the cursor was (the screen was cleared, or output scrolled).
    pub fn reset_cursor(&mut self) {
        self.cursor_row = 0;
    }

    /// Escape sequences to erase the line from the screen (to print something above it).
    pub fn erase(&mut self) -> String {
        let mut s = String::new();
        if self.cursor_row > 0 {
            let _ = write!(s, "\x1b[{}A", self.cursor_row);
        }
        s += "\r\x1b[J";
        self.cursor_row = 0;
        s
    }

    // ----- editing -----

    pub fn back(&mut self) {
        if self.cur > 0 {
            self.cur -= 1;
            self.buf.remove(self.cur);
        }
    }

    pub fn delete(&mut self) {
        if self.cur < self.buf.len() {
            self.buf.remove(self.cur);
        }
    }

    pub fn left(&mut self) {
        self.cur = self.cur.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cur = (self.cur + 1).min(self.buf.len());
    }

    fn word_start(&self) -> usize {
        let mut i = self.cur;
        while i > 0 && self.buf[i - 1] == ' ' {
            i -= 1;
        }
        while i > 0 && self.buf[i - 1] != ' ' {
            i -= 1;
        }
        i
    }

    pub fn word_left(&mut self) {
        self.cur = self.word_start();
    }

    pub fn word_right(&mut self) {
        let mut i = self.cur;
        while i < self.buf.len() && self.buf[i] == ' ' {
            i += 1;
        }
        while i < self.buf.len() && self.buf[i] != ' ' {
            i += 1;
        }
        self.cur = i;
    }

    pub fn delete_word(&mut self) {
        let start = self.word_start();
        self.buf.drain(start..self.cur);
        self.cur = start;
    }

    pub fn delete_to_start(&mut self) {
        self.buf.drain(..self.cur);
        self.cur = 0;
    }

    pub fn delete_to_end(&mut self) {
        self.buf.truncate(self.cur);
    }

    /// The word under the cursor, for completion: (start index, text with `\ ` unescaped).
    pub fn current_word(&self) -> (usize, String) {
        let mut start = self.cur;
        while start > 0 {
            let c = self.buf[start - 1];
            let escaped = start >= 2 && self.buf[start - 2] == '\\';
            if (c == ' ' && !escaped) || "|;&<>(".contains(c) {
                break;
            }
            start -= 1;
        }
        let raw: String = self.buf[start..self.cur].iter().collect();
        let mut word = String::new();
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                word.extend(chars.next());
            } else {
                word.push(c);
            }
        }
        (start, word)
    }

    /// Is the word starting at `start` the command name (first word of the line)?
    pub fn is_command_position(&self, start: usize) -> bool {
        self.buf[..start]
            .iter()
            .rev()
            .find(|c| **c != ' ')
            .is_none_or(|c| "|;&(".contains(*c))
    }

    pub fn replace(&mut self, start: usize, with: &str) {
        let with: Vec<char> = with.chars().collect();
        let n = with.len();
        self.buf.splice(start..self.cur, with);
        self.cur = start + n;
    }

    // ----- history -----

    pub fn load_history(&mut self, lines: Vec<String>) {
        self.history = lines;
        self.hist_at = self.history.len();
    }

    pub fn remember(&mut self, line: &str) {
        if self.history.last().map(String::as_str) != Some(line) {
            self.history.push(line.to_string());
        }
        self.hist_at = self.history.len();
    }

    pub fn stop_browsing(&mut self) {
        self.hist_at = self.history.len();
    }

    /// Up/Down. Like fish: if you'd typed something first, only lines starting with it.
    pub fn history_move(&mut self, up: bool) {
        if self.hist_at == self.history.len() {
            self.draft = self.text();
        }
        let current = self.text();
        let matches = |l: &String| l.starts_with(&self.draft) && *l != current;
        let found = if up {
            self.history[..self.hist_at].iter().rposition(matches)
        } else {
            self.history
                .get(self.hist_at + 1..)
                .and_then(|rest| rest.iter().position(matches))
                .map(|p| p + self.hist_at + 1)
        };
        match found {
            Some(i) => {
                self.hist_at = i;
                let line = self.history[i].clone();
                self.set(&line);
            }
            None if !up => {
                self.hist_at = self.history.len();
                let draft = self.draft.clone();
                self.set(&draft);
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(s: &str) -> Editor {
        let mut e = Editor::default();
        e.set(s);
        e
    }

    #[test]
    fn prompt_width_ignores_colours() {
        assert_eq!(visible_width("\x1b[35mbox\x1b[0m ~ ❯ "), 8);
        assert_eq!(visible_width("日本"), 4);
    }

    #[test]
    fn render_short_line() {
        let mut e = ed("ls");
        let s = e.render("$ ", 80);
        assert!(s.ends_with("\r\x1b[4C")); // cursor after "$ ls"
    }

    #[test]
    fn render_wrapped_line_cursor_on_first_row() {
        let mut e = ed("abcdefghij"); // prompt 2 + 10 = 12 wide on a 8-column terminal → 2 rows
        e.cur = 1;
        let s = e.render("$ ", 8);
        assert!(s.contains("\x1b[1A")); // from the end (row 1) back up to row 0
        assert!(s.ends_with("\r\x1b[3C"));
        // the next render first climbs back to the prompt row: we're already on it
        assert!(e.render("$ ", 8).starts_with("\r\x1b[J"));
    }

    #[test]
    fn render_exact_fill_forces_wrap() {
        let mut e = ed("abcdef"); // 2 + 6 = 8 = one full row
        let s = e.render("$ ", 8);
        assert!(s.contains("abcdef\r\n"));
        assert!(e.render("$ ", 8).starts_with("\x1b[1A"));
    }

    #[test]
    fn fast_insert_only_at_the_end() {
        let mut e = ed("ab");
        assert_eq!(e.insert('c', 2, 80), Some("c".into()));
        e.cur = 0;
        assert_eq!(e.insert('x', 2, 80), None);
        assert_eq!(e.text(), "xabc");
    }

    #[test]
    fn word_editing() {
        let mut e = ed("git commit -m");
        e.delete_word();
        assert_eq!(e.text(), "git commit ");
        e.word_left();
        assert_eq!(e.cur, 4);
    }

    #[test]
    fn current_word_with_escaped_space() {
        let e = ed("cat My\\ Doc");
        assert_eq!(e.current_word(), (4, "My Doc".into()));
        assert!(!e.is_command_position(4));
        let e = ed("ls | gr");
        assert!(e.is_command_position(5));
    }

    #[test]
    fn history_prefix_search() {
        let mut e = Editor::default();
        e.load_history(vec!["git status".into(), "ls".into(), "git log".into()]);
        e.set("git");
        e.history_move(true);
        assert_eq!(e.text(), "git log");
        e.history_move(true);
        assert_eq!(e.text(), "git status");
        e.history_move(false);
        assert_eq!(e.text(), "git log");
        e.history_move(false);
        assert_eq!(e.text(), "git"); // back to what was typed
    }
}
