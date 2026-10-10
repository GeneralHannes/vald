//! Guessing what a keystroke will show, before the other machine answers.
//!
//! When you type a letter, nearly every program echoes it at the cursor. So we draw it
//! there right away, and when the real screen arrives we check: if the letter is there,
//! the guess was right (and nothing visibly changes); if not, the real screen wins.
//!
//! The trick that keeps this from going wrong (borrowed from mosh) is *epochs*. Every
//! control key (Enter, Esc, arrows, Ctrl-anything) starts a new epoch, because after one
//! of those we can't know what typing will do: in vim, Esc turns `j` from "type j" into
//! "move down". In a new epoch, guesses are made but kept hidden until one of them is
//! confirmed by the real screen. From then on, the rest of that epoch's typing shows
//! instantly. A wrong guess hides its whole epoch again.
//!
//! So in vim insert mode, the first letter after Esc-i waits for the network and the
//! rest are instant; in normal mode nothing wrong ever shows; and password prompts
//! (which never echo) never show a thing.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthChar;

/// When to show confirmed guesses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, clap::ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum Predict {
    /// Only when there's a delay worth hiding (round trip over 5 ms)
    #[default]
    Adaptive,
    /// Always
    Always,
    /// Never: every key waits for the other machine, like plain ssh
    Never,
}

/// Above this round trip, confirmed guesses are drawn. Low on purpose: a wrong guess is
/// never shown, so drawing early costs nothing, while even ssh's own keystroke pacing
/// (OpenSSH 9.5+ holds keys up to ~20 ms) is worth hiding.
const SLOW: Duration = Duration::from_millis(5);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// The cell will show this character.
    Put(char),
    /// The cell will be blank (Backspace at the end of a line).
    Erase,
    /// The cursor will be here (an arrow key).
    Move,
    /// This character was typed and taken back before its echo came: the cell will show
    /// it (`true` once it has) and then be blank again. Drawn blank throughout, so typing
    /// fast and backspacing never brings a letter back for a moment.
    Unput(char, bool),
}

#[derive(Debug, Clone)]
struct Guess {
    row: u16,
    col: u16,
    kind: Kind,
    /// The screen already looked like this when we guessed: seeing it later proves
    /// nothing, so such a guess can never earn trust.
    already: bool,
    at: Instant,
    epoch: u64,
}

pub struct Predictor {
    mode: Predict,
    guesses: Vec<Guess>,
    epoch: u64,
    /// Epochs with at least one confirmed guess: their guesses may be shown.
    trusted: BTreeSet<u64>,
    /// After a key we can't predict, the cursor could be anywhere until output arrives.
    blind: bool,
    /// Where the cursor will be after this epoch's guesses.
    cursor: Option<(u16, u16)>,
    /// Smoothed round-trip time, learned from confirmed guesses.
    srtt: Option<Duration>,
}

fn blank(cell: Option<&vt100::Cell>) -> bool {
    cell.is_none_or(|c| matches!(c.contents(), "" | " "))
}

/// Recognise the arrow keys in an escape sequence starting at `s[0] == ESC`.
/// Returns (key, length): key 'C' right, 'D' left, None for anything else.
fn escape(s: &[char]) -> (Option<char>, usize) {
    match s.get(1) {
        Some('[') | Some('O') => {}
        Some(_) => return (None, 2), // Alt-something
        None => return (None, 1),
    }
    let Some(end) = s.iter().skip(2).position(|c| ('@'..='~').contains(c)) else {
        return (None, s.len());
    };
    let fin = s[2 + end];
    let plain = end == 0; // no parameters: not Ctrl/Shift/Alt-arrow
    let key = (plain && (fin == 'C' || fin == 'D')).then_some(fin);
    (key, 3 + end)
}

impl Predictor {
    pub fn new(mode: Predict) -> Predictor {
        Predictor {
            mode,
            guesses: Vec::new(),
            epoch: 0,
            trusted: BTreeSet::new(),
            blind: false,
            cursor: None,
            srtt: None,
        }
    }

    #[cfg(test)]
    fn srtt(&self) -> Option<Duration> {
        self.srtt
    }

    fn new_epoch(&mut self) {
        self.epoch += 1;
        self.blind = true;
        self.cursor = None;
    }

    /// Where the next guess goes: after this epoch's guesses, or at the real cursor.
    fn here(&self, screen: &vt100::Screen) -> (u16, u16) {
        self.cursor.unwrap_or_else(|| screen.cursor_position())
    }

    fn push(&mut self, row: u16, col: u16, kind: Kind, already: bool, now: Instant) {
        self.guesses.push(Guess {
            row,
            col,
            kind,
            already,
            at: now,
            epoch: self.epoch,
        });
    }

    /// The user typed `bytes` (already sent to the other side).
    pub fn typed(&mut self, bytes: &[u8], screen: &vt100::Screen, now: Instant) {
        if self.mode == Predict::Never {
            return;
        }
        let text: Vec<char> = String::from_utf8_lossy(bytes).chars().collect();
        let mut i = 0;
        while i < text.len() {
            let ch = text[i];
            i += 1;
            match ch {
                '\x1b' => {
                    let (key, len) = escape(&text[i - 1..]);
                    i += len - 1;
                    match key {
                        Some('D') => self.left(screen, now),
                        Some('C') => self.right(screen, now),
                        _ => self.new_epoch(),
                    }
                }
                '\x7f' | '\x08' => self.backspace(screen, now),
                c if c.is_control() => self.new_epoch(),
                c if c.width() == Some(1) => self.put(c, screen, now),
                _ => self.new_epoch(), // wide or zero-width characters: don't try
            }
        }
    }

    /// Can we guess at all right now?
    fn able(&self, screen: &vt100::Screen) -> bool {
        !self.blind && !screen.hide_cursor()
    }

    fn put(&mut self, ch: char, screen: &vt100::Screen, now: Instant) {
        if !self.able(screen) {
            return;
        }
        let (rows, cols) = screen.size();
        let (row, col) = self.here(screen);
        // Stay off the last column: wrapping there is the terminal's business.
        if row >= rows || col + 1 >= cols {
            self.new_epoch();
            return;
        }
        let cell = screen.cell(row, col);
        if cell.is_some_and(|c| c.is_wide() || c.is_wide_continuation()) {
            self.new_epoch();
            return;
        }
        let already = cell.is_some_and(|c| c.contents().chars().eq(std::iter::once(ch)));
        self.push(row, col, Kind::Put(ch), already, now);
        self.cursor = Some((row, col + 1));
    }

    fn backspace(&mut self, screen: &vt100::Screen, now: Instant) {
        // Un-type our own last letter, if that's what's right before the cursor (letters
        // already taken back in between don't count). Its echo is still on the way, so the
        // guess stays, as "shown, then blank", rather than going: otherwise the late echo
        // would put the letter back on screen until the Backspace's own echo removes it.
        let last = self
            .guesses
            .iter()
            .rposition(|g| !matches!(g.kind, Kind::Unput(..)) || g.epoch != self.epoch);
        if let Some(i) = last
            && let g = &mut self.guesses[i]
            && g.epoch == self.epoch
            && self.cursor == Some((g.row, g.col + 1))
            && let Kind::Put(ch) = g.kind
        {
            let (row, col) = (g.row, g.col);
            if g.already {
                self.guesses.remove(i); // the screen showed it anyway: nothing to hide
            } else {
                g.kind = Kind::Unput(ch, false);
                g.at = now;
            }
            self.cursor = Some((row, col));
            return;
        }
        if !self.able(screen) {
            return self.new_epoch();
        }
        // At the end of a line, Backspace blanks the last character. (In the middle, the
        // rest of the line would shift left: not something we guess.)
        let (row, col) = self.here(screen);
        let (_, cols) = screen.size();
        let end_of_line = (col..cols).all(|c| blank(screen.cell(row, c)));
        if col == 0 || !end_of_line || blank(screen.cell(row, col - 1)) {
            return self.new_epoch();
        }
        self.push(row, col - 1, Kind::Erase, false, now);
        self.cursor = Some((row, col - 1));
    }

    fn left(&mut self, screen: &vt100::Screen, now: Instant) {
        let (row, col) = self.here(screen);
        if !self.able(screen) || col == 0 {
            return self.new_epoch();
        }
        self.push(row, col - 1, Kind::Move, false, now);
        self.cursor = Some((row, col - 1));
    }

    fn right(&mut self, screen: &vt100::Screen, now: Instant) {
        let (row, col) = self.here(screen);
        let (_, cols) = screen.size();
        // Only within existing text: past its end, editors and readline don't move.
        if !self.able(screen) || col + 2 >= cols || blank(screen.cell(row, col)) {
            return self.new_epoch();
        }
        self.push(row, col + 1, Kind::Move, false, now);
        self.cursor = Some((row, col + 1));
    }

    /// Are there guesses still waiting to be confirmed (so time matters)?
    pub fn pending(&self) -> bool {
        !self.guesses.is_empty()
    }

    /// Output from the other side has been applied to `screen`.
    pub fn output(&mut self, screen: &vt100::Screen, now: Instant) {
        self.blind = false;
        self.check(screen, now);
        // With nothing left in flight, the real cursor is the truth again.
        if !self.guesses.iter().any(|g| g.epoch == self.epoch) {
            self.cursor = None;
        }
    }

    /// How long a guess may stay unconfirmed: a bit more than one round trip.
    fn timeout(&self) -> Duration {
        self.srtt
            .map(|r| {
                (r * 3 / 2 + Duration::from_millis(50))
                    .clamp(Duration::from_millis(100), Duration::from_millis(1500))
            })
            .unwrap_or(Duration::from_millis(1000))
    }

    /// Compare guesses with the real screen. Returns true if anything changed.
    pub fn check(&mut self, screen: &vt100::Screen, now: Instant) -> bool {
        let (cur_row, cur_col) = screen.cursor_position();
        // Programs hide the cursor while they redraw (nvim's status line, say); where it
        // is meanwhile means nothing, so contradictions are only judged when it's shown.
        let settled = !screen.hide_cursor();
        let timeout = self.timeout();
        // Long: on a badly lossy TCP link a resend can hold the echo up for seconds.
        let trusted_timeout = (timeout * 4).max(Duration::from_millis(3000));
        for g in &mut self.guesses {
            if let Kind::Unput(ch, seen) = &mut g.kind
                && screen
                    .cell(g.row, g.col)
                    .is_some_and(|c| c.contents().chars().eq(std::iter::once(*ch)))
            {
                *seen = true;
            }
        }
        let mut confirmed = Vec::new();
        let mut neutral = Vec::new();
        let mut failed = BTreeSet::new();
        // While a taken-back letter's echo is still due, the screen is behind our typing:
        // what it shows says nothing about the guesses that come after.
        let mut behind = false;
        for (i, g) in self.guesses.iter().enumerate() {
            if let Kind::Unput(ch, seen) = g.kind {
                let cell = screen.cell(g.row, g.col);
                let showing = cell.is_some_and(|c| c.contents().chars().eq(std::iter::once(ch)));
                let late = now.duration_since(g.at) > timeout;
                // done: shown and blank again; or something else is there (the screen
                // wins); or the echo never visibly came (all of it in one go) and time's up
                if (seen && blank(cell)) || (!showing && !blank(cell)) || late {
                    neutral.push(i);
                } else {
                    behind = true;
                }
                continue;
            }
            let cell = screen.cell(g.row, g.col);
            let matches = match g.kind {
                Kind::Put(ch) => cell.is_some_and(|c| c.contents().chars().eq(std::iter::once(ch))),
                Kind::Erase => blank(cell),
                Kind::Move => (cur_row, cur_col) == (g.row, g.col),
                Kind::Unput(..) => unreachable!(),
            };
            // The cursor went past this cell, or left its row, without our letter there.
            let contradicted = settled
                && !behind
                && !matches
                && matches!(g.kind, Kind::Put(_) | Kind::Erase)
                && (cur_col > g.col || cur_row != g.row);
            // A guess already on screen (trusted epoch) is only given up on for being late
            // after much longer: on a lossy link the echo can simply be held up by a resend,
            // and lateness alone isn't evidence the guess was wrong. Hidden guesses use the
            // short timeout.
            let limit = if self.trusted.contains(&g.epoch) {
                trusted_timeout
            } else {
                timeout
            };
            let late = now.duration_since(g.at) > limit;
            if g.already {
                if contradicted || late || !matches {
                    neutral.push(i);
                }
            } else if matches {
                confirmed.push(i);
            } else if contradicted || late {
                failed.insert(g.epoch);
            }
        }
        // A cursor move followed by a confirmed guess was clearly processed too, even if
        // the cursor had already moved on by the time we looked.
        for (i, g) in self.guesses.iter().enumerate() {
            if g.kind == Kind::Move
                && !confirmed.contains(&i)
                && confirmed
                    .iter()
                    .any(|&j| j > i && self.guesses[j].epoch == g.epoch)
            {
                confirmed.push(i);
            }
        }
        if confirmed.is_empty() && failed.is_empty() && neutral.is_empty() {
            return false;
        }
        for &i in &confirmed {
            let g = &self.guesses[i];
            if g.kind != Kind::Move {
                let sample = now.duration_since(g.at);
                self.srtt = Some(match self.srtt {
                    None => sample,
                    Some(s) => (s * 7 + sample) / 8,
                });
            }
            if !failed.contains(&g.epoch) {
                self.trusted.insert(g.epoch);
            }
        }
        let mut i = 0;
        self.guesses.retain(|g| {
            let keep =
                !confirmed.contains(&i) && !neutral.contains(&i) && !failed.contains(&g.epoch);
            i += 1;
            keep
        });
        if failed.contains(&self.epoch) {
            self.cursor = None;
            self.blind = true; // wait for the next output to know where things stand
        }
        for e in failed {
            self.trusted.remove(&e);
        }
        // Old trusted epochs with nothing left can be forgotten.
        let live: BTreeSet<u64> = self.guesses.iter().map(|g| g.epoch).collect();
        self.trusted
            .retain(|e| *e == self.epoch || live.contains(e));
        true
    }

    fn showing(&self) -> bool {
        match self.mode {
            Predict::Always => true,
            Predict::Never => false,
            Predict::Adaptive => self.srtt.is_some_and(|r| r >= SLOW),
        }
    }

    /// The cells to draw now: (row, col, char), a blank for an erase.
    pub fn visible(&self) -> Vec<(u16, u16, char)> {
        if !self.showing() {
            return Vec::new();
        }
        self.guesses
            .iter()
            .filter(|g| self.trusted.contains(&g.epoch))
            .filter_map(|g| match g.kind {
                Kind::Put(ch) => Some((g.row, g.col, ch)),
                Kind::Erase | Kind::Unput(..) => Some((g.row, g.col, ' ')),
                Kind::Move => None,
            })
            .collect()
    }

    /// Where to show the cursor, if our guesses move it.
    pub fn visible_cursor(&self) -> Option<(u16, u16)> {
        let ours = self.guesses.iter().any(|g| g.epoch == self.epoch);
        (self.showing() && ours && self.trusted.contains(&self.epoch))
            .then_some(self.cursor)
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(bytes: &[u8]) -> vt100::Parser {
        let mut p = vt100::Parser::new(5, 20, 0);
        p.process(bytes);
        p
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn hidden_until_confirmed_then_instant() {
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"l", p.screen(), t);
        assert!(
            pr.visible().is_empty(),
            "first guess of an epoch stays hidden"
        );

        p.process(b"l"); // the echo comes back
        pr.output(p.screen(), t + ms(100));
        assert_eq!(pr.srtt(), Some(ms(100)));

        pr.typed(b"s -la", p.screen(), t + ms(110));
        let shown: String = pr.visible().iter().map(|v| v.2).collect();
        assert_eq!(shown, "s -la");
        assert_eq!(pr.visible()[0], (0, 3, 's'));
    }

    #[test]
    fn vim_normal_mode_never_shows_wrong_letters() {
        let t = Instant::now();
        let mut p = screen(b"line one\r\nline two\x1b[1;1H");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"\x1b", p.screen(), t); // Esc: new epoch, blind
        p.process(b""); // (vim answers Esc with nothing visible)
        pr.output(p.screen(), t + ms(50));
        pr.typed(b"j", p.screen(), t + ms(60)); // means "down" in normal mode
        assert!(pr.visible().is_empty());
        p.process(b"\x1b[2;1H"); // cursor moves down, no 'j' anywhere
        pr.output(p.screen(), t + ms(160));
        pr.typed(b"j", p.screen(), t + ms(170));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn wrong_guess_hides_its_epoch() {
        let t = Instant::now();
        let mut p = screen(b"> ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(80)); // trusted now
        pr.typed(b"b", p.screen(), t + ms(90));
        assert_eq!(pr.visible().len(), 1);
        p.process(b"X"); // the program printed something else there, cursor moved past
        pr.output(p.screen(), t + ms(170));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn a_letter_already_on_screen_proves_nothing() {
        // vim normal mode over "hello": `l` moves the cursor; the cell under one guess
        // happens to hold an `l` already. That must not count as the echo.
        let t = Instant::now();
        let mut p = screen(b"hello\x1b[1;1H");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"\x1b", p.screen(), t);
        pr.output(p.screen(), t + ms(50));
        pr.typed(b"ll", p.screen(), t + ms(60)); // guesses at col 0 ('h') and col 1 ('e')
        pr.typed(b"l", p.screen(), t + ms(61)); // col 2 already shows 'l'
        p.process(b"\x1b[1;4H"); // vim: cursor moved three to the right
        pr.output(p.screen(), t + ms(160));
        pr.typed(b"lo", p.screen(), t + ms(170));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn a_late_echo_does_not_hide_trusted_typing() {
        // Lossy link: one echo is held up by a resend for far longer than usual.
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(100)); // srtt 100 ms, epoch trusted
        pr.typed(b"b", p.screen(), t + ms(110));
        pr.check(p.screen(), t + ms(600)); // 490 ms and still no echo
        pr.typed(b"c", p.screen(), t + ms(610));
        let shown: String = pr.visible().iter().map(|v| v.2).collect();
        assert_eq!(shown, "bc");
        p.process(b"bc");
        pr.output(p.screen(), t + ms(700));
        assert!(pr.visible().is_empty()); // confirmed, nothing left to draw
    }

    /// A trusted epoch at a "$ " prompt with "abc" typed and echoed.
    fn typed_abc() -> (vt100::Parser, Predictor, Instant) {
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"abc", p.screen(), t);
        p.process(b"abc");
        pr.output(p.screen(), t + ms(100));
        (p, pr, t)
    }

    #[test]
    fn arrows_move_the_cursor_instantly() {
        let (p, mut pr, t) = typed_abc();
        pr.typed(b"\x1b[D\x1b[D", p.screen(), t + ms(110));
        assert_eq!(pr.visible_cursor(), Some((0, 3))); // on the 'b'
        pr.typed(b"\x1b[C", p.screen(), t + ms(120));
        assert_eq!(pr.visible_cursor(), Some((0, 4)));
    }

    #[test]
    fn typing_after_an_arrow_stays_instant() {
        let (mut p, mut pr, t) = typed_abc();
        pr.typed(b"\x1b[DX", p.screen(), t + ms(110));
        assert_eq!(pr.visible(), vec![(0, 4, 'X')]);
        assert_eq!(pr.visible_cursor(), Some((0, 5)));
        p.process(b"\x08Xc\x08"); // readline: insert X before c, cursor after X
        pr.output(p.screen(), t + ms(210));
        assert!(pr.visible().is_empty()); // confirmed
    }

    #[test]
    fn backspace_at_end_of_line_erases_instantly() {
        let (mut p, mut pr, t) = typed_abc();
        pr.typed(b"\x7f", p.screen(), t + ms(110));
        assert_eq!(pr.visible(), vec![(0, 4, ' ')]);
        assert_eq!(pr.visible_cursor(), Some((0, 4)));
        p.process(b"\x08 \x08");
        pr.output(p.screen(), t + ms(210));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn right_arrow_past_the_end_is_not_guessed() {
        let (p, mut pr, t) = typed_abc();
        pr.typed(b"\x1b[C", p.screen(), t + ms(110)); // nothing to the right of "abc"
        assert_eq!(pr.visible_cursor(), None);
    }

    #[test]
    fn ctrl_arrows_are_not_guessed() {
        let (p, mut pr, t) = typed_abc();
        pr.typed(b"\x1b[1;5D", p.screen(), t + ms(110)); // word left: who knows where
        assert_eq!(pr.visible_cursor(), None);
        pr.typed(b"x", p.screen(), t + ms(111));
        assert!(pr.visible().is_empty()); // blind until output
    }

    #[test]
    fn vim_normal_mode_after_arrows_is_still_clean() {
        // Arrows earn trust in vim, then Esc+`j` (move down). `j` must not stay drawn.
        let t = Instant::now();
        let mut p = screen(b"one\r\ntwo\x1b[1;3H");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"\x1b[D", p.screen(), t);
        p.process(b"\x1b[1;2H");
        pr.output(p.screen(), t + ms(100)); // the move is confirmed: epoch trusted
        pr.typed(b"j", p.screen(), t + ms(110)); // still the same epoch
        p.process(b"\x1b[2;2H"); // vim moved down a line; no 'j' anywhere
        pr.output(p.screen(), t + ms(210));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn hidden_cursor_redraws_are_not_contradictions() {
        // nvim hides the cursor and visits the status line while redrawing.
        let (mut p, mut pr, t) = typed_abc();
        pr.typed(b"d", p.screen(), t + ms(110));
        p.process(b"\x1b[?25l\x1b[5;1Hstatus");
        pr.output(p.screen(), t + ms(150));
        assert_eq!(pr.visible(), vec![(0, 5, 'd')]); // still shown
        p.process(b"\x1b[1;6Hd\x1b[?25h");
        pr.output(p.screen(), t + ms(210));
        assert!(pr.visible().is_empty()); // and now confirmed
    }

    #[test]
    fn password_prompt_never_shows() {
        let t = Instant::now();
        let p = screen(b"Password: ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"\r", p.screen(), t);
        pr.output(p.screen(), t + ms(80));
        pr.typed(b"hunter2", p.screen(), t + ms(90));
        assert!(pr.visible().is_empty());
        pr.check(p.screen(), t + ms(2000)); // no echo ever: guesses time out
        assert!(pr.visible().is_empty());
    }

    /// What the user sees: the real screen with our guesses drawn on top.
    fn seen(p: &vt100::Parser, pr: &Predictor) -> String {
        let mut row: Vec<char> = (0..20)
            .map(|c| {
                p.screen()
                    .cell(0, c)
                    .map_or(' ', |x| x.contents().chars().next().unwrap_or(' '))
            })
            .collect();
        for (r, c, ch) in pr.visible() {
            if r == 0 {
                row[c as usize] = ch;
            }
        }
        row.into_iter().collect::<String>().trim_end().to_string()
    }

    #[test]
    fn fast_backspace_never_brings_a_letter_back() {
        // Type "bc" and erase both before any echo arrives; the echoes then trickle in in
        // order. At no point may b or c reappear.
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(80)); // trusted
        pr.typed(b"bc\x7f\x7f", p.screen(), t + ms(90));
        assert_eq!(seen(&p, &pr), "$ a");
        for (i, echo) in [&b"b"[..], b"c", b"\x08 \x08", b"\x08 \x08"]
            .iter()
            .enumerate()
        {
            p.process(echo);
            pr.output(p.screen(), t + ms(170 + i as u64 * 5));
            assert_eq!(seen(&p, &pr), "$ a", "after echo {i}");
        }
        assert!(!pr.pending(), "everything settled");
        // and typing goes on instantly
        pr.typed(b"d", p.screen(), t + ms(200));
        assert_eq!(seen(&p, &pr), "$ ad");
    }

    #[test]
    fn retyping_over_a_taken_back_letter() {
        // "c", Backspace, "d" typed fast: the echo of c arrives first and must neither show
        // nor count as proof that the guess d was wrong.
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(80));
        pr.typed(b"c\x7fd", p.screen(), t + ms(90));
        assert_eq!(seen(&p, &pr), "$ ad");
        p.process(b"c");
        pr.output(p.screen(), t + ms(170));
        assert_eq!(seen(&p, &pr), "$ ad");
        p.process(b"\x08 \x08d");
        pr.output(p.screen(), t + ms(175));
        assert_eq!(seen(&p, &pr), "$ ad");
        assert!(!pr.pending());
    }

    #[test]
    fn backspace_takes_back_a_guess() {
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(80));
        pr.typed(b"bc\x7f", p.screen(), t + ms(90));
        let shown: String = pr.visible().iter().map(|v| v.2).collect();
        assert_eq!(shown, "b "); // c's cell is held blank until its late echo has come and gone
        assert_eq!(pr.visible_cursor(), Some((0, 4)));
    }

    #[test]
    fn adaptive_stays_quiet_on_a_fast_link() {
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Adaptive);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(2));
        pr.typed(b"b", p.screen(), t + ms(3));
        assert!(pr.visible().is_empty());
    }

    #[test]
    fn adaptive_hides_ssh_keystroke_pacing() {
        // ~10 ms round trip: a LAN plus OpenSSH's keystroke pacing. Worth hiding.
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Adaptive);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(10));
        pr.typed(b"b", p.screen(), t + ms(11));
        assert_eq!(pr.visible().len(), 1);
    }

    #[test]
    fn never_guesses_on_the_last_column() {
        let t = Instant::now();
        let mut p = screen(b"$ ");
        let mut pr = Predictor::new(Predict::Always);
        pr.typed(b"a", p.screen(), t);
        p.process(b"a");
        pr.output(p.screen(), t + ms(80));
        pr.typed(&[b'x'; 30], p.screen(), t + ms(90));
        assert!(pr.visible().iter().all(|v| v.1 < 19));
    }
}
