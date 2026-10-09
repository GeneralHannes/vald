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

#[derive(Debug, Clone)]
struct Guess {
    row: u16,
    col: u16,
    ch: char,
    /// The cell already showed this character when we guessed: seeing it there later
    /// proves nothing, so such a guess can never earn trust.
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
    /// After a control key, the cursor could be anywhere until output arrives.
    blind: bool,
    /// Smoothed round-trip time, learned from confirmed guesses.
    srtt: Option<Duration>,
}

impl Predictor {
    pub fn new(mode: Predict) -> Predictor {
        Predictor {
            mode,
            guesses: Vec::new(),
            epoch: 0,
            trusted: BTreeSet::new(),
            blind: false,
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
    }

    /// The user typed `bytes` (already sent to the other side).
    pub fn typed(&mut self, bytes: &[u8], screen: &vt100::Screen, now: Instant) {
        if self.mode == Predict::Never {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        for ch in text.chars() {
            match ch {
                '\x1b' => {
                    // An escape sequence (arrow key, Alt-x...): the rest of this burst is part of it.
                    self.new_epoch();
                    return;
                }
                '\x7f' | '\x08' => {
                    // Backspace: un-type our own last guess if it's on screen-to-be.
                    if self.guesses.last().is_some_and(|g| g.epoch == self.epoch) {
                        self.guesses.pop();
                    } else {
                        self.new_epoch();
                    }
                }
                c if c.is_control() => self.new_epoch(),
                c if c.width() == Some(1) => self.guess(c, screen, now),
                _ => self.new_epoch(), // wide or zero-width characters: don't try
            }
        }
    }

    fn guess(&mut self, ch: char, screen: &vt100::Screen, now: Instant) {
        if self.blind || screen.hide_cursor() {
            return;
        }
        let (rows, cols) = screen.size();
        let (row, col) = match self.guesses.last() {
            Some(g) if g.epoch == self.epoch => (g.row, g.col + 1),
            _ => screen.cursor_position(),
        };
        // Stay off the last column: wrapping there is the terminal's business.
        if row >= rows || col + 1 >= cols {
            return;
        }
        if let Some(cell) = screen.cell(row, col)
            && (cell.is_wide() || cell.is_wide_continuation())
        {
            return;
        }
        let already = screen
            .cell(row, col)
            .is_some_and(|c| c.contents().chars().eq(std::iter::once(ch)));
        self.guesses.push(Guess {
            row,
            col,
            ch,
            already,
            at: now,
            epoch: self.epoch,
        });
    }

    /// Are there guesses still waiting to be confirmed (so time matters)?
    pub fn pending(&self) -> bool {
        !self.guesses.is_empty()
    }

    /// Output from the other side has been applied to `screen`.
    pub fn output(&mut self, screen: &vt100::Screen, now: Instant) {
        self.blind = false;
        self.check(screen, now);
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
        let timeout = self.timeout();
        let trusted_timeout = (timeout * 4).max(Duration::from_millis(1500));
        let mut confirmed = Vec::new();
        let mut neutral = Vec::new();
        let mut failed = BTreeSet::new();
        for (i, g) in self.guesses.iter().enumerate() {
            let cell = screen
                .cell(g.row, g.col)
                .map(|c| c.contents())
                .unwrap_or("");
            let mut chars = cell.chars();
            let matches = chars.next() == Some(g.ch) && chars.next().is_none();
            let passed = cur_row == g.row && cur_col > g.col;
            // A guess already on screen (trusted epoch) is only given up on for being late
            // after much longer: on a lossy link the echo can simply be held up by a resend,
            // and lateness alone isn't evidence the guess was wrong. Contradictions still
            // end it at once. Hidden guesses use the short timeout.
            let limit = if self.trusted.contains(&g.epoch) {
                trusted_timeout
            } else {
                timeout
            };
            let late = now.duration_since(g.at) > limit;
            if g.already {
                // This cell proves nothing either way: drop the guess once it's moot.
                if passed || late || !matches {
                    neutral.push(i);
                }
            } else if matches {
                confirmed.push(i);
            } else if passed || late {
                // The cursor went past this cell and it isn't our letter, or it's taking too long.
                failed.insert(g.epoch);
            }
        }
        if confirmed.is_empty() && failed.is_empty() && neutral.is_empty() {
            return false;
        }
        for &i in &confirmed {
            let g = &self.guesses[i];
            let sample = now.duration_since(g.at);
            self.srtt = Some(match self.srtt {
                None => sample,
                Some(s) => (s * 7 + sample) / 8,
            });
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

    /// The guesses to draw now: (row, col, char).
    pub fn visible(&self) -> Vec<(u16, u16, char)> {
        if !self.showing() {
            return Vec::new();
        }
        self.guesses
            .iter()
            .filter(|g| self.trusted.contains(&g.epoch))
            .map(|g| (g.row, g.col, g.ch))
            .collect()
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
        assert_eq!(shown, "b");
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
