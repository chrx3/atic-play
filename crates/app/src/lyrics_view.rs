//! The logic of the synced lyrics screen: which row is being sung, where every row goes, how
//! bright and how big it is, and how all of that moves when the song goes on.
//!
//! Nothing here draws or asks GPUI for anything: times are plain seconds, so the whole thing is
//! testable. `player.rs` measures the text, calls [`Flow`] once per frame and paints what it says.
//!
//! The model, in short:
//! - The lyrics become **rows**: sung lines, and **gaps** (the three dots) for the silences that
//!   are long enough to deserve them.
//! - Every row has a fixed place in the content (`tops`). Following the song never changes the
//!   layout: it only changes which content position sits at the anchor (about a third of the
//!   way down the panel), so the layout is measured once and each frame is just an offset.
//! - Changing the row being sung is a **transition**: each row remembers how far it was from
//!   where it now belongs (`Residual`) and a spring closes that distance. The rows below the
//!   new active one start a little later, one step after the other. Because the progress comes
//!   from the time since the change and the residuals, an interrupted transition just starts
//!   another one from where every row was: nothing jumps.
//! - The user scrolling by hand is a mode of its own: the rows stop following, all of them show
//!   bright and at full size, and after a few quiet seconds they go back to the song.

use std::ops::Range;

use gpui_m3::motion::Spring;
use play_lyrics::Line;

use crate::motion::CALM;

// ------------------------------------------------------------------ rows

/// A silence this long (seconds) between a line and the next one gets the three dots.
pub const GAP_MIN: f32 = 4.;

/// Before the first line, the dots appear when it takes at least this long (seconds) to start.
pub const INTRO_MIN: f32 = 2.;

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A line somebody sings.
    Line,
    /// The three dots of an instrumental break.
    Gap,
}

/// One word of a line, with the part of the line's time in which it is sung (0 to 1).
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    /// Where the word is in the text, in bytes.
    pub bytes: Range<usize>,
    pub from: f32,
    pub to: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub kind: Kind,
    /// The index of the line in the lyrics (`None` for a gap).
    pub line: Option<usize>,
    pub text: String,
    /// When the row starts, in seconds: a line, when it is sung; a gap, when the silence begins.
    pub start: f32,
    /// When it ends: a line, when its singing is over (a guess if the lyrics do not say); a gap,
    /// when the next line starts.
    pub end: f32,
    /// When the singing of the line is over, in seconds: the sweep runs from `start` to here and
    /// then stays lit until the song moves on. Always within `start..=end`.
    pub sing_end: f32,
    /// This line comes after a pause the lyrics mark with an empty line: it gets more air.
    pub stanza_break: bool,
    pub words: Vec<Word>,
}

/// How fast the voice goes when the lyrics do not say, in syllables per second: Spanish and
/// English pop verses land around 4 to 5. A song measures its own (see [`SingRate::of`]).
pub const SYLLABLES_PER_SEC: f32 = 4.5;
/// The slowest and fastest voice a song may be measured at, in syllables per second: past
/// these the measure comes from pauses and spoken passages, not from singing.
const RATE_RANGE: (f32, f32) = (2.5, 6.5);
/// The shortest a sung window lasts, in seconds: a one-word cry still sweeps instead of flashing.
pub const SING_MIN: f32 = 1.2;
/// The longest a sung window lasts, in seconds: past this the line is already lit and the dots
/// own the longer silences.
pub const SING_MAX: f32 = 9.;
/// After the last word with a real time starts, this much (seconds) is left for singing it.
pub const WORD_TAIL: f32 = 0.6;
/// While the next line comes within this many times the estimate, the voice is taken to fill the
/// time up to it (a breath short of it): an estimate from length alone ends too early for a slow
/// line and the wave would run ahead of the voice.
const FILL_UNTIL: f32 = 1.5;
/// From this many times the estimate on, the gap is a pause and the line ends by the estimate.
/// Between the two the window moves smoothly from one to the other.
const FREE_FROM: f32 = 2.5;

/// How fast the voice goes in one song, in syllables per second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SingRate(f32);

impl Default for SingRate {
    fn default() -> Self {
        Self(SYLLABLES_PER_SEC)
    }
}

impl SingRate {
    /// How many samples a song needs before its own rate is trusted over the default.
    const MIN_LINES: usize = 5;

    /// Measures the song from its own lines: the syllables of each line over the time to the next
    /// one, for the lines that follow each other with no pause mark and no long silence. A
    /// breath inside that time makes each sample a little slow, so a high percentile is taken
    /// (the lines with the least pause are the closest to the voice). Too few lines: the default.
    pub fn of(lines: &[Line]) -> Self {
        let sung: Vec<usize> = (0..lines.len())
            .filter(|&index| !lines[index].text.trim().is_empty())
            .collect();
        let mut rates: Vec<f32> = sung
            .windows(2)
            .filter(|pair| pair[1] == pair[0] + 1)
            .filter_map(|pair| {
                let line = &lines[pair[0]];
                let gap = lines[pair[1]]
                    .start
                    .as_secs_f32()
                    .max(line.start.as_secs_f32())
                    - line.start.as_secs_f32();
                (0.4..=4.5)
                    .contains(&gap)
                    .then(|| syllables(&line.text) / gap)
            })
            .collect();
        if rates.len() < Self::MIN_LINES {
            return Self::default();
        }
        rates.sort_by(|a, b| a.total_cmp(b));
        let at = ((rates.len() - 1) as f32 * 0.65).round() as usize;
        Self(rates[at].clamp(RATE_RANGE.0, RATE_RANGE.1))
    }

    pub fn syllables_per_sec(self) -> f32 {
        self.0
    }
}

/// How many syllables a text has, counted as groups of vowels in each word (a diphthong is one
/// beat, as it is sung): "viaje" is two, "retreating" three. Every word with letters counts at
/// least one; the result is at least one.
pub fn syllables(text: &str) -> f32 {
    text.split_whitespace()
        .map(word_syllables)
        .sum::<f32>()
        .max(1.)
}

/// The syllables of one word (0 when it has no letters at all: a dash, a bracket).
fn word_syllables(word: &str) -> f32 {
    let mut groups = 0;
    let mut in_vowels = false;
    let mut letters = false;
    for ch in word.chars() {
        let vowel = is_vowel(ch);
        if ch.is_alphabetic() {
            letters = true;
        }
        if vowel && !in_vowels {
            groups += 1;
        }
        in_vowels = vowel;
    }
    if !letters {
        return 0.;
    }
    groups.max(1) as f32
}

fn is_vowel(ch: char) -> bool {
    matches!(
        ch.to_lowercase().next().unwrap_or(ch),
        'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'á' | 'é' | 'í' | 'ó' | 'ú' | 'ü' | 'à' | 'è' | 'ì' | 'ò'
            | 'ù' | 'â' | 'ê' | 'î' | 'ô' | 'û' | 'ä' | 'ë' | 'ï' | 'ö'
    )
}

/// When the singing of a line that starts at `start` ends. From its length alone the line takes
/// about `syllables / rate`; but when the next line (`limit`) follows soon the voice is taken to
/// fill the time up to it, a breath short of it, so a slowly sung line is not lit before it is
/// sung; with a long pause after it the estimate stands. With real word times (`last_word`)
/// the last attack stretches the window past the estimate and nothing is guessed. Never past
/// `limit` (the pause mark or the next line); with no room at all the line is lit at once.
pub fn sing_window(start: f32, text: &str, last_word: Option<f32>, limit: f32, rate: SingRate) -> f32 {
    let mut estimate = (syllables(text) / rate.0).clamp(SING_MIN, SING_MAX);
    let room = (limit - start).max(0.);
    if let Some(last) = last_word {
        estimate = estimate.max((last - start).max(0.) + WORD_TAIL);
        return start + estimate.min(room);
    }
    if !room.is_finite() {
        return start + estimate;
    }
    let breath = (room * 0.1).clamp(0.08, 0.35);
    let fill = (room - breath).max(0.);
    let free = ((room / estimate - FILL_UNTIL) / (FREE_FROM - FILL_UNTIL)).clamp(0., 1.);
    let want = fill * (1. - free) + estimate * free;
    start + want.min(room)
}

/// How long a line takes to sing when the lyrics do not say: LRC only has start times.
fn sing_time(text: &str) -> f32 {
    (1.2 + 0.12 * text.chars().count() as f32).min(10.)
}

/// Splits a line into words and gives each the share of the line's time that its syllables earn
/// (and a little for the breath before the next word). The shares add up to 1.
pub fn split_words(text: &str) -> Vec<Word> {
    let ranges = word_ranges(text);
    let count = ranges.len();
    let mut total = 0.;
    let mut weights = Vec::with_capacity(count);
    for (position, range) in ranges.iter().enumerate() {
        // A word with no letters (a dash) still takes a little time so no share is empty.
        let beats = word_syllables(&text[range.clone()]).max(0.5);
        // The last word has no space after it.
        let weight = beats + if position + 1 < count { BREATH_BEATS } else { 0. };
        weights.push(weight);
        total += weight;
    }
    let mut done = 0.;
    ranges
        .into_iter()
        .zip(weights)
        .map(|(bytes, weight)| {
            let from = done / total;
            done += weight;
            Word {
                bytes,
                from,
                to: done / total,
            }
        })
        .collect()
}

/// The breath between two words, in syllables.
const BREATH_BEATS: f32 = 0.3;

/// Where the whitespace-separated words of `text` are, in bytes, in order.
fn word_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        match (ch.is_whitespace(), start) {
            (false, None) => start = Some(index),
            (true, Some(from)) => {
                ranges.push(from..index);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        ranges.push(from..text.len());
    }
    ranges
}

/// Shares the sung window of a row (`start` to `end`, in seconds) between its words from their
/// real start times: each word owns from its attack to the next one, the last one to the end of
/// the window. Monotonic and continuous by construction; attacks outside the window (or out of
/// order, from a sloppy tag) bunch at its edges instead of going backwards.
fn timed_words(ranges: Vec<Range<usize>>, starts: &[f32], start: f32, end: f32) -> Vec<Word> {
    let len = (end - start).max(f32::EPSILON);
    let mut from: Vec<f32> = starts
        .iter()
        .map(|at| ((at - start) / len).clamp(0., 1.))
        .collect();
    for i in 1..from.len() {
        from[i] = from[i].max(from[i - 1]);
    }
    from.iter()
        .enumerate()
        .map(|(i, &f)| {
            let to = from.get(i + 1).copied().unwrap_or(1.).max(f);
            Word {
                bytes: ranges[i].clone(),
                from: f,
                to,
            }
        })
        .collect()
}

/// How wide the front of the sung wave is, in characters: the edge melts over about this many
/// letters, so the sweep reads as a wave and not as a switch flipping letter by letter.
pub const WAVE_EDGE_CHARS: f32 = 2.;

/// One character of the line being sung, with the moment it is sung (0 to 1 of the line).
#[derive(Clone, Debug, PartialEq)]
pub struct SungChar {
    /// Where the character is in the text, in bytes.
    pub bytes: Range<usize>,
    /// When the character is fully sung: the trailing edge of its share of its word.
    pub at: f32,
}

/// Splits the words of a row into characters, sharing each word's time between its characters in
/// order. The sweep follows the characters, so it crosses wrapped lines in reading order, each
/// visual line taking the share its characters earn. Spaces ride with the word before them.
pub fn split_chars(text: &str, words: &[Word]) -> Vec<SungChar> {
    let mut chars = Vec::new();
    for word in words {
        let span = &text[word.bytes.clone()];
        let count = span.chars().count().max(1) as f32;
        let mut byte = word.bytes.start;
        let mut done = 0;
        for ch in span.chars() {
            done += 1;
            chars.push(SungChar {
                bytes: byte..byte + ch.len_utf8(),
                at: word.from + (word.to - word.from) * (done as f32 / count),
            });
            byte += ch.len_utf8();
        }
    }
    chars
}

/// How bright one character is: 0 still to come, 1 sung. `edge` is the width of the front of
/// the wave in the same 0-to-1 units: the character behind the front is bright, the one ahead
/// is dim, and what the front covers melts between the two (smoothstep, so there is no hard
/// cut and the front moves even between two letters).
pub fn char_fill(at: f32, progress: f32, edge: f32) -> f32 {
    // The front never starts before the line does: a character sung within the first `edge`
    // melts over `0..at` instead of over a window that began before the line, so at the start
    // of the line nothing is lit and the first letters fill in from zero, not from half.
    let edge = edge.min(at).max(f32::EPSILON);
    let t = ((progress - at) / edge + 1.).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

/// How bright one letter of the line being sung is, 0 to 1. The sung part is always fully lit: it
/// must not wait for the row's own fade-in (`row_opacity`, a slow spring while the list scrolls
/// to the new line), or the wave would run unseen under the animation and show up already
/// half-way across when it ends. Only the part still to come keeps the row's own level.
pub fn letter_level(row_opacity: f32, bright: f32) -> f32 {
    let unsung = row_opacity.min(NEXT_OPACITY);
    unsung + (1. - unsung) * bright
}

/// The width of the front of the wave for a line: [`WAVE_EDGE_CHARS`] characters in 0-to-1
/// units of the line.
pub fn wave_edge(text: &str) -> f32 {
    WAVE_EDGE_CHARS / text.chars().count().max(1) as f32
}

/// How far through its singing a row is at `position`, 0 to 1: the sweep of a line, which ends
/// before the row does and then stays lit until the song moves on.
pub fn sing_progress(row: &Row, position: f32) -> f32 {
    if row.sing_end <= row.start {
        return 1.;
    }
    ((position - row.start) / (row.sing_end - row.start)).clamp(0., 1.)
}

/// A seek backwards snaps the front instead of sliding it: past this many seconds it is the
/// user jumping, not the clock shivering.
const SEEK_SNAP: f32 = 0.3;

/// The fill of the line being sung, kept monotonic while it sings. The song's position is read
/// from the clock a few times a second and carried between readings, so a raw mapping could
/// shiver backwards a frame; pausing freezes it (the position stands still); and a seek
/// backwards snaps it to where the song is instead of dragging the wave back.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fill {
    row: Option<usize>,
    value: f32,
    seen: f32,
    /// The line was first drawn a little after it started: the front began at zero and is
    /// still catching up with the voice.
    easing: bool,
}

/// A line first drawn this many seconds after it started (or less) still sweeps from its first
/// letter; later than that the user jumped into the middle of it and the front snaps.
pub const LATE_START: f32 = 0.6;
/// How much faster than the voice the front moves while it catches up with a late start.
pub const CATCH_UP: f32 = 2.5;

impl Fill {
    /// The fill to paint for `row` at `position`, whose raw sweep is `target` (0 to 1).
    /// `since_start` is how long ago the row started and `window` how long its sweep lasts, both
    /// in seconds. The first frame of a line can come a little late (the clock is read in steps,
    /// a frame can hitch): instead of showing a chunk already painted, the front starts at the
    /// first letter and runs [`CATCH_UP`] times faster than the voice until it reaches it.
    pub fn update(
        &mut self,
        row: Option<usize>,
        position: f32,
        target: f32,
        since_start: f32,
        window: f32,
    ) -> f32 {
        if self.row == row && row.is_some() && position >= self.seen - SEEK_SNAP {
            let following = if self.easing {
                let step = CATCH_UP * (position - self.seen).max(0.) / window.max(f32::EPSILON);
                (self.value + step).min(target)
            } else {
                target
            };
            self.value = self.value.max(following);
            if self.value >= target {
                self.easing = false;
            }
        } else {
            self.row = row;
            self.easing = row.is_some() && target > 0. && (0. ..=LATE_START).contains(&since_start);
            self.value = if self.easing { 0. } else { target };
        }
        self.seen = position;
        self.value
    }
}

/// Turns the lyrics into rows. Empty lines are not rows: they mark where the singing stops, so
/// the line before ends there, the next one gets more air, and a long enough silence becomes a
/// gap. Without such a mark the end of a line is a guess from its length.
pub fn build_rows(lines: &[Line]) -> Vec<Row> {
    let sung: Vec<usize> = (0..lines.len())
        .filter(|&index| !lines[index].text.trim().is_empty())
        .collect();
    let Some(&first) = sung.first() else {
        return Vec::new();
    };
    let rate = SingRate::of(lines);
    let mut rows = Vec::new();
    let first_start = lines[first].start.as_secs_f32();
    if first_start >= INTRO_MIN {
        rows.push(gap(0., first_start));
    }
    for (n, &index) in sung.iter().enumerate() {
        let line = &lines[index];
        let text = line.text.trim().to_string();
        let start = line.start.as_secs_f32();
        let next_start = sung.get(n + 1).map(|&next| lines[next].start.as_secs_f32());
        let marker = lines
            .get(index + 1)
            .filter(|next| next.text.trim().is_empty())
            .map(|next| next.start.as_secs_f32().max(start));
        let end = match marker {
            Some(marker) => marker,
            None => {
                let guess = start + sing_time(&text);
                next_start.map_or(guess, |next| guess.min(next.max(start)))
            }
        };
        // The sweep ends where the singing does: the pause mark, the next line, or the end of
        // the song. With real word times the last attack stretches the window past the guess.
        let limit = marker.or(next_start).unwrap_or(f32::INFINITY);
        let last_word = line.words.last().map(|word| word.start.as_secs_f32());
        let sing_end = sing_window(start, &text, last_word, limit, rate);
        // With real word times the singing can outlast the guess from the length: the row (and
        // its sweep) stretch together, but never past the pause mark or the next line.
        let end = match marker {
            Some(_) => end,
            None => end.max(sing_end),
        };
        let ranges = word_ranges(&text);
        let words = if !line.words.is_empty() && line.words.len() == ranges.len() {
            let starts: Vec<f32> = line
                .words
                .iter()
                .map(|word| word.start.as_secs_f32())
                .collect();
            timed_words(ranges, &starts, start, sing_end)
        } else {
            split_words(&text)
        };
        let after_pause = n > 0 && index > 0 && lines[index - 1].text.trim().is_empty();
        let after_gap = rows.last().is_some_and(|row| row.kind == Kind::Gap);
        rows.push(Row {
            kind: Kind::Line,
            line: Some(index),
            words,
            text,
            start,
            end,
            sing_end,
            stanza_break: after_pause && !after_gap,
        });
        if let Some(next) = next_start
            && next - end >= GAP_MIN
        {
            rows.push(gap(end, next));
        }
    }
    rows
}

fn gap(start: f32, end: f32) -> Row {
    Row {
        kind: Kind::Gap,
        line: None,
        text: String::new(),
        start,
        end,
        sing_end: end,
        stanza_break: false,
        words: Vec::new(),
    }
}

/// The row being sung at `position` (seconds): the last one that already started. `None` before
/// the first row.
pub fn active_row(rows: &[Row], position: f32) -> Option<usize> {
    let started = rows.partition_point(|row| row.start <= position);
    started.checked_sub(1)
}

/// How far through a row `position` is, 0 to 1: the fill of a line, the dots of a gap.
pub fn row_progress(row: &Row, position: f32) -> f32 {
    if row.end <= row.start {
        return 1.;
    }
    ((position - row.start) / (row.end - row.start)).clamp(0., 1.)
}

/// How much of the three dots is filled: each dot takes a third of the silence.
pub fn dot_fill(progress: f32, dot: usize) -> f32 {
    (progress * 3. - dot as f32).clamp(0., 1.)
}

/// How far ahead of the clock the lyrics run by default (milliseconds). A line has to be lit when
/// it is heard, but the clock counts what the device has taken, not what has come out of the
/// speakers, it reaches the screen up to a tick late, and a line takes a moment to light up.
/// Apple Music leads the voice by about this much too. Bluetooth adds 100 to 250 ms of its own,
/// so the user can change it (`settings::lyrics_offset_ms`).
pub const DEFAULT_OFFSET_MS: i32 = 350;
/// The lowest and highest offset the user can ask for (milliseconds).
pub const OFFSET_MIN_MS: i32 = -500;
pub const OFFSET_MAX_MS: i32 = 1000;
/// What one press of the nudge buttons (and one stop of the slider) moves the offset.
pub const OFFSET_STEP_MS: i32 = 50;

/// An offset as the settings or the slider may hand it over, made valid: a multiple of the step
/// inside the range. Anything that is not a number is the default.
pub fn sanitize_offset_ms(value: f64) -> i32 {
    if !value.is_finite() {
        return DEFAULT_OFFSET_MS;
    }
    let steps = (value / f64::from(OFFSET_STEP_MS)).round();
    let ms = (steps * f64::from(OFFSET_STEP_MS)).clamp(f64::from(OFFSET_MIN_MS), f64::from(OFFSET_MAX_MS));
    ms as i32
}

/// The offset after `steps` presses of the nudge buttons (negative goes earlier).
pub fn nudge_offset_ms(current: i32, steps: i32) -> i32 {
    sanitize_offset_ms(f64::from(current) + f64::from(steps) * f64::from(OFFSET_STEP_MS))
}

/// The offset in seconds, as the clock counts.
pub fn offset_secs(offset_ms: i32) -> f32 {
    offset_ms as f32 / 1000.
}

/// "+0,35 s": the offset as the user reads it, with the sign and a decimal comma.
pub fn offset_text(offset_ms: i32) -> String {
    let sign = match offset_ms {
        0 => "",
        ms if ms > 0 => "+",
        _ => "\u{2212}",
    };
    format!("{sign}{:.2} s", offset_ms.abs() as f32 / 1000.).replace('.', ",")
}

/// The position the lyrics follow for a position of the clock: a little ahead of it, or behind.
pub fn lyrics_time(position: f32, offset_ms: i32) -> f32 {
    position + offset_secs(offset_ms)
}

/// The position the lyrics follow right now. While the user holds the seek bar it is the one
/// under the mouse, as it is (the clock is not there yet, and carrying it between readings would
/// only make the lines lag behind the hand); otherwise it is the song's, carried between readings.
pub fn followed_position(carried: f32, dragged: Option<f32>, offset_ms: i32) -> f32 {
    lyrics_time(dragged.unwrap_or(carried), offset_ms)
}

/// The song's position between two readings of the clock, which comes a bit more than ten times
/// a second: the last reading plus what has passed since, while it plays (never more than a
/// couple of ticks, in case the clock stalls).
pub fn extrapolate(reading: f32, since_reading: f32, playing: bool) -> f32 {
    if playing {
        reading + since_reading.clamp(0., 0.25)
    } else {
        reading
    }
}

/// The breathing of the dots, 0 to 1, for a position in the song. Derived from the position, so
/// it stops when the song does.
pub fn breath(position: f32, dot: usize) -> f32 {
    let turns = position / BREATH_PERIOD - dot as f32 * 0.16;
    0.5 - 0.5 * (turns * std::f32::consts::TAU).cos()
}

/// Seconds of one breath.
const BREATH_PERIOD: f32 = 2.4;

/// How many times a second what the song's position paints (the sweep of the words, the
/// breath of the dots) is allowed to change. The wave follows the voice, so it gets the full
/// frame rate of the panel; the shaping of the text is reused between steps.
pub const PAINT_HZ: f32 = 60.;

/// A position in seconds, brought down to the last step of `hz` steps a second.
pub fn quantize_time(position: f32, hz: f32) -> f32 {
    (position * hz).floor() / hz
}

/// Seconds until the next step of `hz` steps a second, never less than a few milliseconds so a
/// timer set from it always lands in the next step.
pub fn until_next_step(position: f32, hz: f32) -> f32 {
    let step = 1. / hz;
    (step - (position - quantize_time(position, hz))).clamp(0.004, step)
}

/// Whether what the active row paints still changes by itself while the song plays: the sweep
/// of a line until it is all lit, and the dots of a break for as long as it lasts. When it does
/// not, the screen has no reason to draw again until something else happens.
pub fn paints_by_itself(rows: &[Row], active: Option<usize>, position: f32) -> bool {
    match active.and_then(|active| rows.get(active)) {
        Some(row) if row.kind == Kind::Gap => true,
        Some(row) => !row.words.is_empty() && sing_progress(row, position) < 1.,
        None => false,
    }
}

/// Seconds until the next row starts, `None` when there is none after `position`. The screen
/// stops drawing while a line is all lit; this is when it must wake up so the next line starts
/// sweeping on time instead of at the next reading of the clock, already part-way through.
pub fn until_next_row(rows: &[Row], position: f32) -> Option<f32> {
    rows.iter()
        .map(|row| row.start)
        .find(|&start| start > position)
        .map(|start| (start - position).max(0.004))
}

// ------------------------------------------------------------------ type and layout

/// Sizes of the text for a panel of a given width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Type {
    pub size: f32,
    pub line_height: f32,
    /// Space between two rows.
    pub gap: f32,
    /// Space before a line that comes after a pause.
    pub stanza_gap: f32,
    /// Height of the row of dots.
    pub dots_height: f32,
}

impl Type {
    /// Big bold lines that scale with the panel, from 24 to 34 px.
    pub fn for_width(width: f32) -> Self {
        let size = (width / 17.).clamp(24., 34.).round();
        Self {
            size,
            line_height: (size * 1.22).round(),
            gap: (size * 0.55).round(),
            stanza_gap: (size * 1.3).round(),
            dots_height: (size * 1.5).round(),
        }
    }
}

/// Where every row is in the content, which does not change while the song plays.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metrics {
    pub tops: Vec<f32>,
    pub heights: Vec<f32>,
    /// Where the credit goes, after the last row.
    pub credit_top: f32,
}

/// Stacks the rows: `line_counts[i]` is how many lines of text the row `i` takes once wrapped
/// (ignored for gaps).
pub fn stack(rows: &[Row], line_counts: &[usize], typ: &Type) -> Metrics {
    let mut tops = Vec::with_capacity(rows.len());
    let mut heights = Vec::with_capacity(rows.len());
    let mut y = 0.;
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            y += if row.stanza_break {
                typ.stanza_gap
            } else {
                typ.gap
            };
        }
        let height = match row.kind {
            Kind::Line => typ.line_height * line_counts.get(index).copied().unwrap_or(1).max(1) as f32,
            Kind::Gap => typ.dots_height,
        };
        tops.push(y);
        heights.push(height);
        y += height;
    }
    Metrics {
        tops,
        heights,
        credit_top: y + typ.stanza_gap,
    }
}

/// How high in the panel the row being sung sits: about a third of the way down.
pub fn anchor_for(height: f32) -> f32 {
    (height * 0.32).max(0.)
}

// ------------------------------------------------------------------ looks

/// How a row is shown: its opacity and its scale (anchored at its top left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub opacity: f32,
    pub scale: f32,
}

/// Opacity of the first line after the one being sung, and of the first one already sung.
pub const NEXT_OPACITY: f32 = 0.45;
const PAST_OPACITY: f32 = 0.36;
/// What every step further from the active line takes away, down to [`MIN_OPACITY`].
const OPACITY_STEP: f32 = 0.05;
const MIN_OPACITY: f32 = 0.2;
const INACTIVE_SCALE: f32 = 0.94;
/// How bright the rows are while the user scrolls.
const BROWSE_OPACITY: f32 = 0.85;
const BROWSE_GAP_OPACITY: f32 = 0.5;

/// The look of row `index` while the song is followed and `active` is the row being sung.
pub fn follow_look(kind: Kind, index: usize, active: Option<usize>) -> Look {
    // Before the first row, everything is still to come.
    let (distance, past) = match active {
        Some(active) => (index.abs_diff(active), index < active),
        None => (index + 1, false),
    };
    match kind {
        Kind::Line if distance == 0 => Look {
            opacity: 1.,
            scale: 1.,
        },
        Kind::Line => {
            let first = if past { PAST_OPACITY } else { NEXT_OPACITY };
            Look {
                opacity: (first - OPACITY_STEP * (distance - 1) as f32).max(MIN_OPACITY),
                scale: INACTIVE_SCALE,
            }
        }
        Kind::Gap if distance == 0 => Look {
            opacity: 1.,
            scale: 1.,
        },
        // The dots of a break to come are a hint; the ones already played are gone.
        Kind::Gap if !past => Look {
            opacity: 0.3,
            scale: 0.8,
        },
        Kind::Gap => Look {
            opacity: 0.,
            scale: 0.6,
        },
    }
}

/// The look of a row while the user scrolls: bright and at full size.
pub fn browse_look(kind: Kind) -> Look {
    Look {
        opacity: match kind {
            Kind::Line => BROWSE_OPACITY,
            Kind::Gap => BROWSE_GAP_OPACITY,
        },
        scale: 1.,
    }
}

// ------------------------------------------------------------------ motion

/// Seconds the rows further down wait for each step of distance from the new active row.
pub const STAGGER: f32 = 0.035;
/// The stagger stops growing after this many steps: what is further down is out of sight.
pub const STAGGER_STEPS: usize = 6;
/// A transition is over (and dropped) this long after its last row started: the spring is
/// within a fraction of a pixel by then.
const SETTLE: f32 = 0.8;
/// Seconds without scrolling after which the panel goes back to the song.
pub const BROWSE_IDLE: f32 = 3.;

/// A spring for jumps the eye cannot follow row by row: the lyrics are settled in about 0.2 s.
pub const QUICK: Spring = Spring {
    stiffness: 1100.,
    damping_ratio: 1.,
};
/// Where a quick transition is over (and dropped): [`QUICK`] is within a fraction of a pixel.
const QUICK_SETTLE: f32 = 0.35;
/// The active row may move this many rows and still get the full transition (the spring and the
/// stagger are made for the song going on, one row at a time).
pub const FULL_TRAVEL_ROWS: usize = 2;
/// Past this many rows the new place is taken at once: a trip that long is a blur, not a motion.
pub const DIRECT_TRAVEL_ROWS: usize = 8;

/// How a change of the active row gets there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Travel {
    /// The calm spring with the rows below starting one after the other.
    Full,
    /// A short spring, all the rows together: for a few rows at once, or a hand on the seek bar,
    /// which changes the row again before a calm spring would have gone anywhere.
    Quick,
    /// No trip.
    Direct,
}

/// How to travel when the active row moves `rows_moved` rows. While `seeking` (the user holds the
/// seek bar) it is never the calm one: the target changes every few frames and a spring that
/// starts from rest each time would crawl behind the hand.
pub fn travel_for(rows_moved: usize, seeking: bool) -> Travel {
    if rows_moved > DIRECT_TRAVEL_ROWS {
        Travel::Direct
    } else if seeking || rows_moved > FULL_TRAVEL_ROWS {
        Travel::Quick
    } else {
        Travel::Full
    }
}

/// How many rows apart two active rows are (a missing one counts as the place before the first).
pub fn rows_between(from: Option<usize>, to: Option<usize>) -> usize {
    let place = |row: Option<usize>| row.map_or(0, |row| row + 1);
    place(from).abs_diff(place(to))
}

/// How long row `index` waits before it starts moving, in seconds.
pub fn stagger_delay(index: usize, anchor: usize) -> f32 {
    STAGGER * index.saturating_sub(anchor).min(STAGGER_STEPS) as f32
}

/// How far along a spring is, 0 to 1, `elapsed` seconds after its transition began and after
/// waiting `delay` seconds.
pub fn progress(spring: Spring, elapsed: f32, delay: f32) -> f32 {
    spring.step((elapsed - delay).max(0.)).clamp(0., 1.)
}

/// Where the content has to be so that row `index` sits at the anchor.
pub fn scroll_for(metrics: &Metrics, index: usize, anchor_y: f32) -> f32 {
    metrics.tops.get(index).copied().unwrap_or(0.) - anchor_y
}

/// What is shown for one row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shown {
    /// The content position at the top of the panel, as this row sees it.
    pub scroll: f32,
    pub opacity: f32,
    pub scale: f32,
}

impl Shown {
    fn minus(self, other: Shown) -> Shown {
        Shown {
            scroll: self.scroll - other.scroll,
            opacity: self.opacity - other.opacity,
            scale: self.scale - other.scale,
        }
    }

    fn plus_scaled(self, residual: Shown, left: f32) -> Shown {
        Shown {
            scroll: self.scroll + residual.scroll * left,
            opacity: (self.opacity + residual.opacity * left).clamp(0., 1.),
            scale: self.scale + residual.scale * left,
        }
    }
}

/// How a transition moves: its spring, whether the rows below wait their turn, and when it is
/// over.
#[derive(Clone, Copy, Debug)]
struct Style {
    spring: Spring,
    stagger: bool,
    settle: f32,
}

impl Style {
    const FULL: Style = Style {
        spring: CALM,
        stagger: true,
        settle: SETTLE,
    };
    const FULL_TOGETHER: Style = Style {
        spring: CALM,
        stagger: false,
        settle: SETTLE,
    };
    const QUICK: Style = Style {
        spring: QUICK,
        stagger: false,
        settle: QUICK_SETTLE,
    };
}

#[derive(Clone, Debug)]
struct Transition {
    started: f32,
    /// The row the stagger is counted from.
    anchor: usize,
    style: Style,
    /// For every row, how far it was from where it now belongs when the transition began.
    residuals: Vec<Shown>,
}

impl Transition {
    fn left(&self, index: usize, now: f32) -> f32 {
        let delay = if self.style.stagger {
            stagger_delay(index, self.anchor)
        } else {
            0.
        };
        1. - progress(self.style.spring, now - self.started, delay)
    }

    fn is_over(&self, now: f32) -> bool {
        let wait = if self.style.stagger {
            STAGGER * STAGGER_STEPS as f32
        } else {
            0.
        };
        now - self.started >= wait + self.style.settle
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// The rows follow the song.
    Follow,
    /// The user is scrolling: `offset` is the content position at the top of the panel.
    Browse { offset: f32, last_input: f32 },
}

/// The state of the lyrics screen over time.
pub struct Flow {
    rows: Vec<Row>,
    active: Option<usize>,
    mode: Mode,
    transition: Option<Transition>,
    metrics: Metrics,
    anchor_y: f32,
    viewport: f32,
    /// Whether the active row has been set once: the first one is a placement, not a change.
    placed: bool,
    /// The user holds the seek bar: the rows follow the hand and take the quick way.
    seeking: bool,
}

impl Flow {
    pub fn new(rows: Vec<Row>) -> Self {
        Self {
            rows,
            active: None,
            mode: Mode::Follow,
            transition: None,
            metrics: Metrics::default(),
            anchor_y: 0.,
            viewport: 0.,
            placed: false,
            seeking: false,
        }
    }

    /// Tells the flow whether the seek bar is being dragged.
    pub fn set_seeking(&mut self, seeking: bool) {
        self.seeking = seeking;
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn active(&self) -> Option<usize> {
        self.active
    }

    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    pub fn is_browsing(&self) -> bool {
        matches!(self.mode, Mode::Browse { .. })
    }

    /// The text got measured again, or the panel changed size: the places of the rows moved, so
    /// whatever was in flight no longer applies.
    pub fn set_geometry(&mut self, metrics: Metrics, anchor_y: f32, viewport: f32) {
        if metrics != self.metrics || anchor_y != self.anchor_y {
            self.transition = None;
        }
        self.metrics = metrics;
        self.anchor_y = anchor_y;
        self.viewport = viewport;
        if let Mode::Browse { offset, last_input } = self.mode {
            self.mode = Mode::Browse {
                offset: self.clamp_offset(offset),
                last_input,
            };
        }
    }

    /// The content positions the user can scroll to: from the first row at the anchor to the
    /// credit at it.
    fn bounds(&self) -> (f32, f32) {
        let min = -self.anchor_y;
        let max = (self.metrics.credit_top - self.anchor_y).max(min);
        (min, max)
    }

    fn clamp_offset(&self, offset: f32) -> f32 {
        let (min, max) = self.bounds();
        offset.clamp(min, max)
    }

    /// The row the content is aligned to while following.
    fn anchor_row(&self) -> usize {
        self.active.unwrap_or(0)
    }

    /// Where a row belongs, with no transition in flight.
    fn target(&self, index: usize) -> Shown {
        let kind = self.rows[index].kind;
        match self.mode {
            Mode::Follow => {
                let look = follow_look(kind, index, self.active);
                Shown {
                    scroll: scroll_for(&self.metrics, self.anchor_row(), self.anchor_y),
                    opacity: look.opacity,
                    scale: look.scale,
                }
            }
            Mode::Browse { offset, .. } => {
                let look = browse_look(kind);
                Shown {
                    scroll: offset,
                    opacity: look.opacity,
                    scale: look.scale,
                }
            }
        }
    }

    /// What is shown for row `index` at time `now`.
    pub fn shown(&self, index: usize, now: f32) -> Shown {
        let target = self.target(index);
        match &self.transition {
            Some(transition) => target.plus_scaled(transition.residuals[index], transition.left(index, now)),
            None => target,
        }
    }

    /// Starts a transition that begins where the rows are now and ends at their new targets.
    /// `change` moves the state; whatever it leaves is where the rows are heading.
    fn retarget(&mut self, now: f32, style: Style, change: impl FnOnce(&mut Self)) {
        let before: Vec<Shown> = (0..self.rows.len()).map(|index| self.shown(index, now)).collect();
        change(self);
        let residuals = before
            .into_iter()
            .enumerate()
            .map(|(index, shown)| shown.minus(self.target(index)))
            .collect();
        self.transition = Some(Transition {
            started: now,
            anchor: self.anchor_row(),
            style,
            residuals,
        });
    }

    /// The row being sung changed (or was found for the first time). Returns whether it did.
    /// With `animate` off, everything lands at once; with it on, how far the row moved says how
    /// (see [`travel_for`]).
    pub fn set_active(&mut self, active: Option<usize>, now: f32, animate: bool) -> bool {
        if self.placed && active == self.active {
            return false;
        }
        let first = !self.placed;
        self.placed = true;
        if first || !animate {
            self.active = active;
            self.transition = None;
            return true;
        }
        if self.is_browsing() {
            // The user is in charge of the scroll; the song just goes on.
            self.active = active;
            return true;
        }
        match travel_for(rows_between(self.active, active), self.seeking) {
            Travel::Direct => {
                self.active = active;
                self.transition = None;
            }
            Travel::Quick => self.retarget(now, Style::QUICK, |flow| flow.active = active),
            Travel::Full => self.retarget(now, Style::FULL, |flow| flow.active = active),
        }
        true
    }

    /// The user scrolled by `delta` content pixels (positive goes down the song). Returns
    /// whether this was the first move, the one that leaves the song.
    pub fn scroll_by(&mut self, delta: f32, now: f32, animate: bool) -> bool {
        let entered = !self.is_browsing();
        if entered {
            let offset = self.shown(self.anchor_row_checked(), now).scroll;
            let offset = self.clamp_offset(offset);
            self.retarget_with_mode(now, animate, Mode::Browse { offset, last_input: now });
        }
        if let Mode::Browse { offset, .. } = self.mode {
            self.mode = Mode::Browse {
                offset: self.clamp_offset(offset + delta),
                last_input: now,
            };
        }
        entered
    }

    fn anchor_row_checked(&self) -> usize {
        self.anchor_row().min(self.rows.len().saturating_sub(1))
    }

    fn retarget_with_mode(&mut self, now: f32, animate: bool, mode: Mode) {
        if animate {
            self.retarget(now, Style::FULL_TOGETHER, |flow| flow.mode = mode);
        } else {
            self.mode = mode;
            self.transition = None;
        }
    }

    /// Forgets everything in flight and places the rows where the song is, with no trip. For
    /// when the screen comes back after being away.
    pub fn restart(&mut self) {
        self.mode = Mode::Follow;
        self.transition = None;
        self.placed = false;
    }

    /// While the user scrolls: how many seconds are left before the panel goes back to the song.
    pub fn browse_wait(&self, now: f32) -> Option<f32> {
        match self.mode {
            Mode::Browse { last_input, .. } => Some(BROWSE_IDLE - (now - last_input)),
            Mode::Follow => None,
        }
    }

    /// Whether the user stopped scrolling long enough ago for the panel to go back to the song.
    pub fn browse_due(&self, now: f32) -> bool {
        matches!(self.mode, Mode::Browse { last_input, .. } if browse_expired(last_input, now))
    }

    /// Goes back to following the song, from wherever the rows are.
    pub fn resume_follow(&mut self, now: f32, animate: bool) {
        if !self.is_browsing() {
            return;
        }
        if animate {
            // Coming back from far away is a quick trip, the way it is for a jump of the song:
            // a calm spring with a stagger would take the whole second to cross dozens of rows.
            let style = match travel_for(self.rows_away(now), false) {
                Travel::Full => Style::FULL,
                Travel::Quick | Travel::Direct => Style::QUICK,
            };
            self.retarget(now, style, |flow| flow.mode = Mode::Follow);
        } else {
            self.mode = Mode::Follow;
            self.transition = None;
        }
    }

    /// How many rows (at the average pitch) the content is from where following the song would
    /// have it.
    fn rows_away(&self, now: f32) -> usize {
        let here = self.shown(self.anchor_row_checked(), now).scroll;
        let there = scroll_for(&self.metrics, self.anchor_row(), self.anchor_y);
        let pitch = (self.metrics.credit_top / self.rows.len().max(1) as f32).max(1.);
        ((here - there).abs() / pitch).round() as usize
    }

    /// Drops a transition that is over. Call it once per frame, before drawing.
    pub fn settle(&mut self, now: f32) {
        if self.transition.as_ref().is_some_and(|transition| transition.is_over(now)) {
            self.transition = None;
        }
    }

    /// Whether anything is still moving: the window has to keep drawing.
    pub fn is_animating(&self) -> bool {
        self.transition.is_some()
    }

    /// The rows that are on screen (or close to it) at `now`, with the top of each in panel
    /// pixels.
    pub fn visible(&self, now: f32, margin: f32) -> Vec<(usize, f32, Shown)> {
        let mut visible = Vec::new();
        for index in 0..self.rows.len() {
            let shown = self.shown(index, now);
            let y = self.metrics.tops[index] - shown.scroll;
            let height = self.metrics.heights[index];
            if y + height >= -margin && y <= self.viewport + margin {
                visible.push((index, y, shown));
            }
        }
        visible
    }

    /// Where the credit is, in panel pixels (it moves with the last row).
    pub fn credit_y(&self, now: f32) -> Option<f32> {
        let last = self.rows.len().checked_sub(1)?;
        Some(self.metrics.credit_top - self.shown(last, now).scroll)
    }
}

/// Whether the user has been quiet long enough (`last_input` and `now` in seconds).
pub fn browse_expired(last_input: f32, now: f32) -> bool {
    now - last_input >= BROWSE_IDLE
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn line(secs: f32, text: &str) -> Line {
        Line {
            start: Duration::from_secs_f32(secs),
            text: text.to_string(),
            words: Vec::new(),
        }
    }

    fn sample() -> Vec<Line> {
        // The fixture of the lyrics crate, so the tests read the same song the demo shows.
        play_lyrics::parse_lrc(include_str!("../../lyrics/tests/fixtures/sample.lrc"))
    }

    fn typ() -> Type {
        Type::for_width(520.)
    }

    /// A flow over `n` one-line rows, close enough to have no dots between them, in a panel 400
    /// px tall.
    fn flow(n: usize) -> Flow {
        let lines: Vec<Line> = (0..n).map(|i| line(i as f32 * 3., &format!("line {i}"))).collect();
        assert_eq!(build_rows(&lines).len(), n);
        let rows = build_rows(&lines);
        let metrics = stack(&rows, &vec![1; rows.len()], &typ());
        let mut flow = Flow::new(rows);
        flow.set_geometry(metrics, anchor_for(400.), 400.);
        flow
    }

    // ---------------------------------------------------------------- rows

    #[test]
    fn the_active_row_is_the_last_one_that_started() {
        let rows = build_rows(&[line(5., "one"), line(10., "two"), line(15., "three")]);
        // The first line starts at 5 s: before it there is the intro gap, which starts at 0.
        assert_eq!(rows[0].kind, Kind::Gap);
        assert_eq!(active_row(&rows, 0.), Some(0));
        assert_eq!(active_row(&rows, 4.9), Some(0));
        assert_eq!(active_row(&rows, 5.), Some(1));
        assert_eq!(active_row(&rows, 12.), Some(2));
    }

    #[test]
    fn before_the_first_line_and_after_the_last_one() {
        let rows = build_rows(&[line(1., "one"), line(5., "two")]);
        assert_eq!(rows.len(), 2, "a 1 s intro is too short for the dots");
        assert_eq!(active_row(&rows, 0.5), None);
        assert_eq!(active_row(&rows, 1.), Some(0));
        assert_eq!(active_row(&rows, 5.), Some(1));
        assert_eq!(active_row(&rows, 600.), Some(1));
        assert_eq!(active_row(&[], 3.), None);
    }

    #[test]
    fn rows_with_the_same_start_do_not_confuse_the_active_one() {
        let rows = build_rows(&[line(2., "a"), line(2., "b"), line(3., "c")]);
        let active = active_row(&rows, 2.).unwrap();
        assert_eq!(rows[active].text, "b");
    }

    #[test]
    fn empty_lines_are_not_rows_but_marks() {
        let rows = build_rows(&sample());
        let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "First line",
                "Second line",
                "Same words twice",
                "Repeated words",
                "Repeated words",
                "Last line"
            ]
        );
        // "Second line" ends where the empty line marks the pause, and "Same words twice" is
        // the first line of a new stanza.
        assert_eq!(rows[1].end, 4.);
        assert!(rows[2].stanza_break);
        assert!(!rows[3].stanza_break);
    }

    #[test]
    fn a_long_silence_between_lines_gets_the_dots() {
        let lines = [line(1., "one"), line(2., ""), line(10., "two")];
        let rows = build_rows(&lines);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].kind, Kind::Gap);
        assert_eq!((rows[1].start, rows[1].end), (2., 10.));
        // A pause of 3 s is only a stanza break.
        let rows = build_rows(&[line(1., "one"), line(2., ""), line(5., "two")]);
        assert_eq!(rows.len(), 2);
        assert!(rows[1].stanza_break);
    }

    #[test]
    fn without_an_empty_line_the_end_of_a_line_is_a_guess_from_its_length() {
        let rows = build_rows(&[line(0., "short"), line(30., "after a long wait")]);
        // "short" takes about 1.8 s; the silence that follows is long enough for dots.
        assert_eq!(rows.len(), 3);
        assert!(rows[0].end > 1. && rows[0].end < 3.);
        assert_eq!(rows[1].kind, Kind::Gap);
        // A line that is followed closely ends when the next one starts.
        let rows = build_rows(&[line(0., "a line that is quite long to sing"), line(2., "next")]);
        assert_eq!(rows[0].end, 2.);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn the_intro_gap_needs_a_long_enough_wait() {
        assert_eq!(build_rows(&[line(1.9, "x")]).len(), 1);
        let rows = build_rows(&[line(8., "x")]);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].start, rows[0].end), (0., 8.));
    }

    #[test]
    fn gap_progress_runs_from_the_start_of_the_silence_to_the_next_line() {
        let rows = build_rows(&[line(0., "one"), line(1., ""), line(11., "two")]);
        let gap = &rows[1];
        assert_eq!(row_progress(gap, 0.), 0.);
        assert_eq!(row_progress(gap, 1.), 0.);
        assert!((row_progress(gap, 6.) - 0.5).abs() < 1e-6);
        assert_eq!(row_progress(gap, 11.), 1.);
        assert_eq!(row_progress(gap, 99.), 1.);
        // The dots fill one after the other.
        assert_eq!(dot_fill(0., 0), 0.);
        assert!((dot_fill(0.5, 0) - 1.).abs() < 1e-6);
        assert!((dot_fill(0.5, 1) - 0.5).abs() < 1e-6);
        assert_eq!(dot_fill(0.5, 2), 0.);
        assert_eq!(dot_fill(1., 2), 1.);
    }

    #[test]
    fn the_time_of_a_line_is_shared_between_its_words_by_length() {
        let words = split_words("go home now");
        assert_eq!(words.len(), 3);
        assert_eq!(&"go home now"[words[1].bytes.clone()], "home");
        assert_eq!(words[0].from, 0.);
        assert!((words[2].to - 1.).abs() < 1e-6);
        // Each starts where the one before ended, and the longer word gets more time.
        assert!((words[0].to - words[1].from).abs() < 1e-6);
        assert!((words[1].to - words[1].from) > (words[0].to - words[0].from));
        assert!(split_words("   ").is_empty());
        assert_eq!(split_words("単語 two").len(), 2);
    }

    #[test]
    fn syllables_are_counted_as_groups_of_vowels() {
        assert_eq!(syllables("viaje"), 2.);
        assert_eq!(syllables("retreating"), 3.);
        assert_eq!(syllables("Y si el viaje es largo"), 8.);
        // Accents and diphthongs: one beat each.
        assert_eq!(syllables("canción"), 2.);
        // Nothing sung still counts as one so the line is not empty.
        assert_eq!(syllables("..."), 1.);
        assert_eq!(syllables("oh"), 1.);
    }

    #[test]
    fn the_song_measures_its_own_rate_and_falls_back_with_little_data() {
        // Ten lines of 10 syllables, two seconds apart: five syllables a second.
        let text = "la la la la la la la la la la";
        let lines: Vec<Line> = (0..10).map(|i| line(i as f32 * 2., text)).collect();
        let rate = SingRate::of(&lines);
        assert!((rate.syllables_per_sec() - syllables(text) / 2.).abs() < 0.3, "{rate:?}");
        // Too few lines to trust: the default.
        assert_eq!(SingRate::of(&lines[..3]), SingRate::default());
        // A pause mark between lines is not a sample, and a silent gap is not singing.
        let spread: Vec<Line> = (0..10).map(|i| line(i as f32 * 30., text)).collect();
        assert_eq!(SingRate::of(&spread), SingRate::default());
        // The measure stays inside what a voice can do.
        let fast: Vec<Line> = (0..10).map(|i| line(i as f32 * 0.5, text)).collect();
        assert!(SingRate::of(&fast).syllables_per_sec() <= RATE_RANGE.1 + 1e-6);
    }

    #[test]
    fn the_sung_window_comes_from_the_length_of_the_line() {
        let rate = SingRate::default();
        // 9 syllables at 4.5 a second: two seconds, ending well before a far next line.
        let nine = "la la la la la la la la la";
        let end = sing_window(10., nine, None, 30., rate);
        assert!((end - 12.).abs() < 1e-3, "{end}");
        // A very short line still sweeps instead of flashing.
        assert_eq!(sing_window(10., "oh", None, 30., rate), 10. + SING_MIN);
        // A very long line is capped: the dots own the longer silences.
        let long = "la ".repeat(100);
        assert_eq!(sing_window(10., &long, None, 100., rate), 10. + SING_MAX);
        // With no room at all the line is lit at once (two lines at the same time).
        assert_eq!(sing_window(10., "oh", None, 10., rate), 10.);
        // The last line of the song has no limit.
        assert!((sing_window(10., nine, None, f32::INFINITY, rate) - 12.).abs() < 1e-3);
    }

    #[test]
    fn a_line_followed_closely_is_taken_to_fill_the_time_to_the_next() {
        let rate = SingRate::default();
        let nine = "la la la la la la la la la"; // nine syllables: estimated two seconds
        // Sung slowly (the voice takes longer than the estimate) with the next line 3.4 s later:
        // the wave does not finish after two seconds and run ahead of the voice.
        let end = sing_window(10., nine, None, 13.4, rate);
        assert!(end > 12.5 && end < 13.4, "{end}");
        // Next line soon after: it ends a breath before it.
        let soon = sing_window(10., nine, None, 12.5, rate);
        assert!(soon > 12.0 && soon < 12.5, "{soon}");
        // A long pause after it: the estimate, not the whole silence.
        let far = sing_window(10., nine, None, 40., rate);
        assert!((far - 12.).abs() < 1e-3, "{far}");
    }

    #[test]
    fn the_window_changes_smoothly_with_the_room_and_never_passes_it() {
        let rate = SingRate::default();
        let text = "so retreating all night long now";
        let estimate = (syllables(text) / rate.syllables_per_sec()).clamp(SING_MIN, SING_MAX);
        let mut previous = 10.;
        for tenth in 1..=400 {
            let limit = 10. + tenth as f32 / 10.;
            let end = sing_window(10., text, None, limit, rate);
            assert!(end <= limit + 1e-6, "past the limit at {limit}: {end}");
            // It fills the time while the next line follows closely and goes back to the
            // estimate over a pause, with no jump in between.
            assert!((end - previous).abs() <= 0.2, "jumped {} at {limit}", end - previous);
            previous = end;
        }
        // From a pause on, exactly the estimate.
        let far = sing_window(10., text, None, 10. + estimate * FREE_FROM + 5., rate);
        assert!((far - (10. + estimate)).abs() < 1e-4);
    }

    #[test]
    fn real_word_times_stretch_the_window_past_the_guess() {
        let rate = SingRate::default();
        // Two syllables guess about a second, but the voice takes three.
        let end = sing_window(10., "go home", Some(13.), 20., rate);
        assert!(end > 11., "{end}");
        assert!((end - (13. + WORD_TAIL)).abs() < 1e-6);
        // ...unless the next line is already there.
        assert_eq!(sing_window(10., "go home", Some(13.), 12., rate), 12.);
        // Real times are not guessed: a close next line does not stretch them to fill it.
        let timed = sing_window(10., "go home", Some(10.5), 14., rate);
        assert!(timed < 12.5, "{timed}");
    }

    #[test]
    fn words_with_real_times_own_from_their_attack_to_the_next() {
        let lines = play_lyrics::parse_lrc("[00:10.00]<00:10.00>go <00:11.00>home <00:13.00>now");
        let rows = build_rows(&lines);
        // Row 0 is the intro gap; row 1 the line.
        assert_eq!(rows.len(), 2);
        let row = &rows[1];
        let words = &row.words;
        assert_eq!(words.len(), 3);
        assert_eq!(words[0].from, 0.);
        // "home" starts a second into the window, "now" at three seconds.
        let len = row.sing_end - row.start;
        assert!((words[1].from - 1. / len).abs() < 1e-4, "{words:?} in {len}");
        assert!((words[2].from - 3. / len).abs() < 1e-4, "{words:?} in {len}");
        assert_eq!(words[2].to, 1.);
        // Each starts where the one before ends: continuous, no jumps.
        assert_eq!(words[0].to, words[1].from);
        assert_eq!(words[1].to, words[2].from);
    }

    #[test]
    fn sloppy_word_times_still_move_forward() {
        // Two attacks at the same time and one before the line: no word goes backwards.
        let lines = play_lyrics::parse_lrc("[00:10.00]<00:10.00>a <00:10.00>b <00:09.00>c");
        let rows = build_rows(&lines);
        let words = &rows[1].words;
        assert_eq!(words.len(), 3);
        assert!(words[0].to <= words[1].from + 1e-6);
        assert!(words[1].to <= words[2].from + 1e-6);
        assert!(words.iter().all(|word| (0. ..=1.).contains(&word.from)));
    }

    #[test]
    fn mismatched_word_times_fall_back_to_the_length_guess() {
        // The parser only keeps timed words when they match the words of the line one to one;
        // anything else sings by length.
        let rows = build_rows(&[line(0., "one two three")]);
        let plain = split_words("one two three");
        assert_eq!(rows[0].words, plain);
        let sung = rows[0].sing_end - rows[0].start;
        let want = (syllables("one two three") / SingRate::default().syllables_per_sec()).max(SING_MIN);
        assert!((sung - want).abs() < 1e-4, "{sung} vs {want}");
    }

    #[test]
    fn words_share_the_time_by_syllables_not_by_letters() {
        // "strength" has many letters and one beat; "banana" three: the long word in letters
        // does not take the longer time.
        let words = split_words("strengths banana");
        let first = words[0].to - words[0].from;
        let second = words[1].to - words[1].from;
        assert!(second > first, "{first} vs {second}");
    }

    #[test]
    fn the_sweep_follows_the_characters_in_order() {
        let words = split_words("go home");
        let chars = split_chars("go home", &words);
        // "go home" sings 6 letters; the space between the words has no ink and rides along dim.
        assert_eq!(chars.len(), 6);
        assert_eq!(&"go home"[chars[0].bytes.clone()], "g");
        assert_eq!(&"go home"[chars[5].bytes.clone()], "e");
        // Times move forward with the text...
        for pair in chars.windows(2) {
            assert!(pair[0].at <= pair[1].at + 1e-6);
        }
        assert!(chars.first().unwrap().at > 0.);
        assert_eq!(chars.last().unwrap().at, 1.);
        // ...and every sung letter is covered, in order.
        let sung: String = chars.iter().map(|ch| &"go home"[ch.bytes.clone()]).collect();
        assert_eq!(sung, "gohome");
        // Multibyte characters keep their byte ranges on their boundaries.
        let words = split_words("sí tú");
        let chars = split_chars("sí tú", &words);
        let joined: String = chars
            .iter()
            .map(|ch| &"sí tú"[ch.bytes.clone()])
            .collect();
        assert_eq!(joined, "sítú");
    }

    #[test]
    fn the_sung_part_is_lit_even_while_the_row_is_still_fading_in() {
        // The row of a new line starts at the dim level and fades in over the scroll: the wave
        // must already show white where it has passed, from the first frame.
        let mid_fade = 0.5;
        assert_eq!(letter_level(mid_fade, 1.), 1., "sung letters are white at once");
        assert_eq!(letter_level(mid_fade, 0.), mid_fade.min(NEXT_OPACITY), "the rest keeps the row's level");
        let half = letter_level(mid_fade, 0.5);
        assert!(half > NEXT_OPACITY && half < 1.);
        // The row fully in does not change what a sung letter looks like.
        assert_eq!(letter_level(1., 1.), 1.);
        // And a row that is still dimmer than the next-line level keeps the dimmer one.
        assert_eq!(letter_level(0.3, 0.), 0.3);
    }

    #[test]
    fn the_screen_wakes_when_the_next_row_starts() {
        let rows = build_rows(&sample());
        let first = rows[0].start;
        let second = rows[1].start;
        let wait = until_next_row(&rows, first + 0.01).expect("a row comes next");
        assert!((wait - (second - first - 0.01)).abs() < 1e-3, "{wait}");
        // Never zero (a timer set from it must land after the start), and none after the last.
        assert!(until_next_row(&rows, second - 0.0001).unwrap() >= 0.004);
        let last = rows.last().unwrap().start;
        assert_eq!(until_next_row(&rows, last), None);
    }

    #[test]
    fn the_front_of_the_wave_melts_instead_of_cutting() {
        // Behind the front: bright; ahead: dim; under it: between, smooth.
        assert_eq!(char_fill(0.5, 0.5, 0.1), 1.);
        assert_eq!(char_fill(0.5, 0.3, 0.1), 0.);
        let mid = char_fill(0.5, 0.47, 0.1);
        assert!(mid > 0. && mid < 1., "{mid}");
        // It moves between two letters: a nudge of the progress is a nudge of brightness.
        let (a, b) = (char_fill(0.5, 0.44, 0.1), char_fill(0.5, 0.46, 0.1));
        assert!(b > a && b - a < 0.5, "{a} {b}");
        // A one-word line ramps as a whole instead of flipping at once.
        assert_eq!(wave_edge("oh"), WAVE_EDGE_CHARS / 2.);
        // At the very start of a line nothing is lit yet, even the first letters, whose
        // sung moment falls inside the width of the front.
        let edge = wave_edge("Hola mundo cruel");
        for letter in split_chars("Hola mundo cruel", &split_words("Hola mundo cruel")) {
            assert_eq!(char_fill(letter.at, 0., edge), 0., "letter at {} is lit at 0", letter.at);
        }
        // ...and the first one still fills in monotonically up to full at its moment.
        let at = split_chars("Hola mundo cruel", &split_words("Hola mundo cruel"))[0].at;
        let (early, later) = (char_fill(at, at * 0.4, edge), char_fill(at, at * 0.8, edge));
        assert!(early > 0. && early < later && later < 1., "{early} {later}");
        assert_eq!(char_fill(at, at, edge), 1.);
        assert!(wave_edge(&"a".repeat(40)) < 0.06);
    }

    #[test]
    fn the_sweep_stays_lit_once_the_singing_is_over() {
        let rows = build_rows(&[line(10., "a short line"), line(30., "later")]);
        // Row 0 is the intro gap; row 1 the line, whose singing ends before its row does.
        let row = &rows[1];
        assert!(row.sing_end < row.end);
        assert_eq!(sing_progress(row, 9.), 0.);
        assert!(sing_progress(row, (row.start + row.sing_end) / 2.) > 0.);
        assert!(sing_progress(row, (row.start + row.sing_end) / 2.) < 1.);
        assert_eq!(sing_progress(row, row.sing_end), 1.);
        assert_eq!(sing_progress(row, row.sing_end + 5.), 1., "until the song moves on");
        // A line with no room sings at once, never backwards.
        let rows = build_rows(&[line(10., "a"), line(10., "b")]);
        assert_eq!(sing_progress(&rows[0], 10.), 1.);
    }

    #[test]
    fn a_late_first_frame_starts_at_the_first_letter_and_catches_up() {
        let mut fill = Fill::default();
        // The first frame of the line comes 0.3 s after it started (target 0.1 of a 3 s sweep):
        // the front shows 0, not the chunk.
        assert_eq!(fill.update(Some(4), 23.3, 0.1, 0.3, 3.), 0.);
        // Frames later it runs faster than the voice but never past it.
        let mut previous = 0.;
        for frame in 1..=40 {
            let position = 23.3 + frame as f32 / 60.;
            let target = 0.1 + frame as f32 / 60. / 3.;
            let shown = fill.update(Some(4), position, target, position - 23., 3.);
            assert!(shown >= previous && shown <= target + 1e-6, "{shown} vs {target}");
            // Never a jump: at most CATCH_UP times the voice's own step per frame.
            assert!(shown - previous <= CATCH_UP / 60. / 3. + 1e-4, "jumped {}", shown - previous);
            previous = shown;
        }
        assert!((previous - (0.1 + 40. / 60. / 3.)).abs() < 1e-4, "caught up: {previous}");
        // Landing in the middle of a line (a seek) snaps, as before.
        let mut seeking = Fill::default();
        assert_eq!(seeking.update(Some(4), 25., 0.6, 2., 3.), 0.6);
        // So does a line that has not progressed at all.
        let mut exact = Fill::default();
        assert_eq!(exact.update(Some(4), 23., 0., 0., 3.), 0.);
    }

    #[test]
    fn the_fill_never_goes_back_while_the_line_sings() {
        let mut fill = Fill::default();
        // The clock shivers a frame backwards: the front holds.
        assert_eq!(fill.update(Some(0), 10.0, 0.5, 5., 10.), 0.5);
        assert_eq!(fill.update(Some(0), 10.1, 0.55, 5., 10.), 0.55);
        assert_eq!(fill.update(Some(0), 10.08, 0.54, 5., 10.), 0.55, "a shiver is not a step back");
        // Pausing freezes it where it was.
        assert_eq!(fill.update(Some(0), 10.08, 0.55, 5., 10.), 0.55);
        // The song moves on: a new line starts its own sweep.
        assert_eq!(fill.update(Some(1), 12.0, 0.05, 5., 10.), 0.05);
        // A seek backwards snaps to where the song is.
        assert_eq!(fill.update(Some(1), 12.5, 0.4, 5., 10.), 0.4);
        assert_eq!(fill.update(Some(1), 11.0, 0.1, 5., 10.), 0.1, "the hand jumped back");
        // And the loop of the demo (back to zero) starts over too.
        assert_eq!(fill.update(Some(1), 0.0, 0.0, 5., 10.), 0.0);
    }

    #[test]
    fn the_lyrics_run_a_little_ahead_of_the_clock() {
        // Row 0 is the intro gap, row 1 the first line, which starts at 5 s.
        let rows = build_rows(&[line(5., "one"), line(10., "two")]);
        let lead = offset_secs(DEFAULT_OFFSET_MS);
        // Just before the line starts by the clock, the lyrics already show it...
        assert_eq!(active_row(&rows, lyrics_time(5. - lead + 0.01, DEFAULT_OFFSET_MS)), Some(1));
        // ...but not earlier than the lead.
        assert_eq!(active_row(&rows, lyrics_time(5. - lead - 0.01, DEFAULT_OFFSET_MS)), Some(0));
        assert!(lead > 0. && lead < 1.);
    }

    #[test]
    fn the_offset_is_made_valid_and_moves_in_steps() {
        assert_eq!(sanitize_offset_ms(350.), 350);
        // Between two steps it goes to the nearest one.
        assert_eq!(sanitize_offset_ms(374.), 350);
        assert_eq!(sanitize_offset_ms(376.), 400);
        assert_eq!(sanitize_offset_ms(-26.), -50);
        // Out of the range it stops at the ends; what is not a number is the default.
        assert_eq!(sanitize_offset_ms(-9_000.), OFFSET_MIN_MS);
        assert_eq!(sanitize_offset_ms(9_000.), OFFSET_MAX_MS);
        assert_eq!(sanitize_offset_ms(f64::NAN), DEFAULT_OFFSET_MS);
        assert_eq!(sanitize_offset_ms(f64::INFINITY), DEFAULT_OFFSET_MS);
        // The default and the ends are themselves valid steps.
        for ms in [DEFAULT_OFFSET_MS, OFFSET_MIN_MS, OFFSET_MAX_MS, 0] {
            assert_eq!(sanitize_offset_ms(f64::from(ms)), ms);
            assert_eq!(ms % OFFSET_STEP_MS, 0);
        }
    }

    #[test]
    fn the_nudge_buttons_move_one_step_and_stop_at_the_ends() {
        assert_eq!(nudge_offset_ms(350, 1), 400);
        assert_eq!(nudge_offset_ms(350, -1), 300);
        assert_eq!(nudge_offset_ms(0, -1), -50);
        assert_eq!(nudge_offset_ms(OFFSET_MAX_MS, 1), OFFSET_MAX_MS);
        assert_eq!(nudge_offset_ms(OFFSET_MIN_MS, -1), OFFSET_MIN_MS);
        assert_eq!(nudge_offset_ms(-450, -3), OFFSET_MIN_MS);
        assert_eq!(nudge_offset_ms(350, 0), 350);
    }

    #[test]
    fn the_offset_is_read_in_seconds_and_in_words() {
        assert!((offset_secs(350) - 0.35).abs() < 1e-6);
        assert!((offset_secs(-500) + 0.5).abs() < 1e-6);
        assert_eq!(offset_secs(0), 0.);
        assert_eq!(offset_text(350), "+0,35 s");
        assert_eq!(offset_text(50), "+0,05 s");
        assert_eq!(offset_text(1000), "+1,00 s");
        assert_eq!(offset_text(0), "0,00 s");
        assert_eq!(offset_text(-150), "\u{2212}0,15 s");
        assert!((lyrics_time(10., -500) - 9.5).abs() < 1e-6);
        assert!((lyrics_time(10., 0) - 10.).abs() < 1e-6);
    }

    #[test]
    fn held_on_the_seek_bar_the_lyrics_follow_the_hand() {
        // The clock still says 10 s, the hand is at 95 s: the lyrics are at the hand (plus the
        // offset), not at the clock.
        assert!((followed_position(10., Some(95.), 350) - 95.35).abs() < 1e-4);
        assert!((followed_position(10., None, 350) - 10.35).abs() < 1e-4);
        assert!((followed_position(10., Some(0.), -500) + 0.5).abs() < 1e-4);
    }

    #[test]
    fn the_travel_depends_on_how_far_the_active_row_moved() {
        // The song going on: one row, the calm way.
        assert_eq!(travel_for(1, false), Travel::Full);
        assert_eq!(travel_for(FULL_TRAVEL_ROWS, false), Travel::Full);
        // A few rows: quick, together.
        assert_eq!(travel_for(FULL_TRAVEL_ROWS + 1, false), Travel::Quick);
        assert_eq!(travel_for(DIRECT_TRAVEL_ROWS, false), Travel::Quick);
        // A trip nobody can follow: no trip.
        assert_eq!(travel_for(DIRECT_TRAVEL_ROWS + 1, false), Travel::Direct);
        assert_eq!(travel_for(40, true), Travel::Direct);
        // With a hand on the seek bar even one row is quick.
        assert_eq!(travel_for(1, true), Travel::Quick);
        assert_eq!(rows_between(Some(3), Some(7)), 4);
        assert_eq!(rows_between(Some(7), Some(3)), 4);
        assert_eq!(rows_between(None, Some(2)), 3);
        assert_eq!(rows_between(Some(2), None), 3);
        assert_eq!(rows_between(None, None), 0);
    }

    #[test]
    fn what_paints_by_itself_is_the_active_line_until_it_is_lit_and_the_dots() {
        let rows = build_rows(&[line(0., "one two three"), line(1., ""), line(11., "later")]);
        // Rows: the line (0 to 1 s, the pause marks its end), the dots (1 to 11), the last line.
        assert_eq!(rows[1].kind, Kind::Gap);
        assert!(paints_by_itself(&rows, Some(0), 0.5), "the words are filling");
        assert!(!paints_by_itself(&rows, Some(0), 1.5), "the line is all lit");
        assert!(paints_by_itself(&rows, Some(1), 5.), "the dots breathe");
        assert!(!paints_by_itself(&rows, None, 0.), "nothing sung yet");
        assert!(!paints_by_itself(&rows, Some(99), 0.));
    }

    #[test]
    fn the_paint_steps_are_a_sixtieth_of_a_second() {
        assert_eq!(quantize_time(1.0, 60.), 1.0);
        assert!((quantize_time(1.02, 60.) - 61. / 60.).abs() < 1e-5, "it stays inside the step");
        assert!((quantize_time(1.04, 60.) - 62. / 60.).abs() < 1e-5);
        let wait = until_next_step(1.02, 60.);
        assert!(wait > 0.004 && wait <= 1. / 60.);
        // A timer set for it lands in the next step.
        assert!(quantize_time(1.02 + wait + 0.0005, 60.) > quantize_time(1.02, 60.));
        // On the edge it waits a whole step (and never a zero that would spin).
        assert!(until_next_step(1.0, 60.) > 0.015);
        assert!(until_next_step(1. + 1. / 60. - 1e-6, 60.) >= 0.004);
    }

    #[test]
    fn the_position_is_carried_between_clock_readings() {
        assert!((extrapolate(10., 0.04, true) - 10.04).abs() < 1e-6);
        assert_eq!(extrapolate(10., 0.04, false), 10.);
        // A stalled clock does not run away.
        assert_eq!(extrapolate(10., 5., true), 10.25);
        assert_eq!(extrapolate(10., -1., true), 10.);
    }

    #[test]
    fn the_dots_breathe_with_the_song() {
        let a = breath(0., 0);
        let b = breath(BREATH_PERIOD / 2., 0);
        assert!(a < 0.01 && b > 0.99);
        assert!((breath(0.3, 0) - breath(0.3 + BREATH_PERIOD, 0)).abs() < 1e-4);
        // Each dot is a little behind the one before.
        assert_ne!(breath(0.5, 0), breath(0.5, 1));
    }

    // ---------------------------------------------------------------- layout and looks

    #[test]
    fn the_type_scales_with_the_panel_between_24_and_34() {
        assert_eq!(Type::for_width(300.).size, 24.);
        assert_eq!(Type::for_width(1000.).size, 34.);
        let mid = Type::for_width(510.);
        assert_eq!(mid.size, 30.);
        assert!(mid.line_height > mid.size);
        assert!(mid.stanza_gap > mid.gap);
    }

    #[test]
    fn rows_stack_with_more_air_after_a_pause() {
        let rows = build_rows(&sample());
        let t = typ();
        let metrics = stack(&rows, &[1, 2, 1, 1, 1, 1], &t);
        assert_eq!(metrics.tops[0], 0.);
        assert_eq!(metrics.heights[1], 2. * t.line_height);
        assert_eq!(metrics.tops[1], t.line_height + t.gap);
        let after_second = metrics.tops[1] + metrics.heights[1];
        assert_eq!(metrics.tops[2], after_second + t.stanza_gap, "a new stanza");
        assert_eq!(metrics.tops[3], metrics.tops[2] + t.line_height + t.gap);
        assert!(metrics.credit_top > metrics.tops[5] + metrics.heights[5]);
    }

    #[test]
    fn gaps_take_the_height_of_the_dots() {
        let rows = build_rows(&[line(6., "x")]);
        let metrics = stack(&rows, &[1, 1], &typ());
        assert_eq!(metrics.heights[0], typ().dots_height);
    }

    #[test]
    fn farther_rows_are_dimmer_down_to_a_floor() {
        let opacity = |index| follow_look(Kind::Line, index, Some(10)).opacity;
        assert_eq!(opacity(10), 1.);
        assert!(opacity(11) < 0.5 && opacity(11) > 0.3);
        assert!(opacity(12) < opacity(11));
        assert!(opacity(13) < opacity(12));
        assert_eq!(opacity(40), MIN_OPACITY);
        assert_eq!(opacity(0), MIN_OPACITY);
        // What was sung is a little dimmer than what is to come, at the same distance.
        assert!(opacity(9) < opacity(11));
        assert!(opacity(8) < opacity(12));
    }

    #[test]
    fn only_the_active_line_is_at_full_size() {
        assert_eq!(follow_look(Kind::Line, 3, Some(3)).scale, 1.);
        let other = follow_look(Kind::Line, 4, Some(3)).scale;
        assert!((0.92..=0.95).contains(&other));
    }

    #[test]
    fn before_the_first_row_everything_is_still_to_come() {
        let first = follow_look(Kind::Line, 0, None);
        assert_eq!(first.opacity, NEXT_OPACITY);
        assert!(follow_look(Kind::Line, 1, None).opacity < first.opacity);
    }

    #[test]
    fn dots_show_while_they_are_up_and_go_away_after() {
        assert_eq!(follow_look(Kind::Gap, 2, Some(2)).opacity, 1.);
        assert!(follow_look(Kind::Gap, 3, Some(2)).opacity > 0.);
        assert_eq!(follow_look(Kind::Gap, 1, Some(2)).opacity, 0.);
    }

    #[test]
    fn scrolling_makes_everything_bright_and_full_size() {
        let look = browse_look(Kind::Line);
        assert!(look.opacity > 0.8 && look.scale == 1.);
        assert!(browse_look(Kind::Gap).opacity < look.opacity);
    }

    // ---------------------------------------------------------------- motion

    #[test]
    fn the_rows_below_start_later_one_step_after_the_other() {
        assert_eq!(stagger_delay(4, 4), 0.);
        assert_eq!(stagger_delay(2, 4), 0., "what is above moves with the first");
        assert!((stagger_delay(5, 4) - STAGGER).abs() < 1e-6);
        assert!((stagger_delay(7, 4) - 3. * STAGGER).abs() < 1e-6);
        // It stops growing: the rest is out of sight.
        assert_eq!(stagger_delay(40, 4), STAGGER * STAGGER_STEPS as f32);
        assert!(STAGGER >= 0.03 && STAGGER <= 0.05);
    }

    #[test]
    fn the_spring_goes_from_nothing_to_everything_without_overshoot() {
        assert_eq!(progress(CALM, 0., 0.), 0.);
        assert_eq!(progress(CALM, 0.3, 0.5), 0., "still waiting its turn");
        let mut last = 0.;
        for step in 1..=100 {
            let p = progress(CALM, step as f32 * 0.01, 0.);
            assert!(p >= last && p <= 1.);
            last = p;
        }
        assert!(progress(CALM, 0.62, 0.) > 0.98);
        assert!(progress(CALM, 0.3, 0.) > 0.3 && progress(CALM, 0.3, 0.) < 0.9);
    }

    #[test]
    fn the_target_scroll_puts_the_active_row_at_the_anchor() {
        let mut flow = flow(10);
        flow.set_active(Some(3), 0., true);
        let anchor = anchor_for(400.);
        let row_y = flow.metrics().tops[3] - flow.shown(3, 0.).scroll;
        assert!((row_y - anchor).abs() < 1e-4);
        assert!((0.3..=0.35).contains(&(anchor / 400.)));
    }

    #[test]
    fn the_first_row_found_is_placed_without_moving() {
        let mut flow = flow(10);
        assert!(flow.set_active(Some(2), 0., true));
        assert!(!flow.is_animating());
        // The same one again is nothing.
        assert!(!flow.set_active(Some(2), 1., true));
    }

    #[test]
    fn changing_row_slides_everything_up_and_lands_exactly() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        assert!(flow.set_active(Some(3), 10., true));
        assert!(flow.is_animating());
        // At the start nothing has moved yet...
        let start = flow.metrics().tops[3] - flow.shown(3, 10.).scroll;
        let anchor = anchor_for(400.);
        assert!((start - (anchor + flow.metrics().tops[3] - flow.metrics().tops[2])).abs() < 1e-3);
        // ...in the middle the row is on its way...
        let mid = flow.metrics().tops[3] - flow.shown(3, 10.2).scroll;
        assert!(mid < start && mid > anchor);
        // ...and in the end it is at the anchor.
        flow.settle(11.5);
        assert!(!flow.is_animating());
        let end = flow.metrics().tops[3] - flow.shown(3, 11.5).scroll;
        assert!((end - anchor).abs() < 1e-3);
    }

    #[test]
    fn the_rows_further_down_trail_the_ones_before() {
        let mut flow = flow(12);
        flow.set_active(Some(2), 0., true);
        flow.set_active(Some(3), 5., true);
        // Distance travelled so far by each row, in the middle of the move.
        let travelled = |index: usize| {
            let from = flow.metrics().tops[index] - flow.shown(index, 5.).scroll;
            let now = flow.metrics().tops[index] - flow.shown(index, 5.25).scroll;
            from - now
        };
        assert!(travelled(3) > travelled(5));
        assert!(travelled(5) > travelled(8));
        assert!(travelled(8) >= 0.);
        // What was above moves with the first.
        assert!((travelled(0) - travelled(3)).abs() < 1e-3);
    }

    #[test]
    fn the_new_active_row_brightens_and_the_old_one_dims_on_the_way() {
        let mut flow = flow(8);
        flow.set_active(Some(2), 0., true);
        flow.set_active(Some(3), 5., true);
        let old = |t| flow.shown(2, t).opacity;
        let new = |t| flow.shown(3, t).opacity;
        assert_eq!(old(5.), 1.);
        assert_eq!(new(5.), NEXT_OPACITY);
        assert!(old(5.2) < 1. && old(5.2) > PAST_OPACITY);
        assert!(new(5.2) > NEXT_OPACITY && new(5.2) < 1.);
        flow.settle(6.5);
        assert_eq!(flow.shown(3, 6.5).opacity, 1.);
        assert_eq!(flow.shown(2, 6.5).opacity, PAST_OPACITY);
        assert_eq!(flow.shown(3, 6.5).scale, 1.);
    }

    #[test]
    fn an_interrupted_transition_continues_from_where_every_row_was() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        flow.set_active(Some(3), 5., true);
        let before: Vec<Shown> = (0..10).map(|index| flow.shown(index, 5.2)).collect();
        // The song jumps on at the worst moment.
        flow.set_active(Some(5), 5.2, true);
        for (index, was) in before.iter().enumerate() {
            let now = flow.shown(index, 5.2);
            assert!((now.scroll - was.scroll).abs() < 1e-3, "row {index} jumped");
            assert!((now.opacity - was.opacity).abs() < 1e-3);
            assert!((now.scale - was.scale).abs() < 1e-3);
        }
        flow.settle(7.);
        let anchor = anchor_for(400.);
        let end = flow.metrics().tops[5] - flow.shown(5, 7.).scroll;
        assert!((end - anchor).abs() < 1e-3);
    }

    #[test]
    fn going_back_in_the_song_moves_the_rows_down() {
        let mut flow = flow(10);
        flow.set_active(Some(6), 0., true);
        flow.set_active(Some(2), 1., true);
        let anchor = anchor_for(400.);
        let start = flow.metrics().tops[2] - flow.shown(2, 1.).scroll;
        let mid = flow.metrics().tops[2] - flow.shown(2, 1.25).scroll;
        assert!(start < anchor, "the row of the song starts above the anchor");
        assert!(mid > start && mid < anchor, "and comes down to it");
        flow.settle(3.);
        let end = flow.metrics().tops[2] - flow.shown(2, 3.).scroll;
        assert!((end - anchor).abs() < 1e-3);
    }

    #[test]
    fn a_jump_of_many_rows_is_placed_at_once() {
        let mut flow = flow(40);
        flow.set_active(Some(2), 0., true);
        assert!(flow.set_active(Some(2 + DIRECT_TRAVEL_ROWS + 1), 1., true));
        assert!(!flow.is_animating(), "no trip of twenty rows");
        let row = 2 + DIRECT_TRAVEL_ROWS + 1;
        let y = flow.metrics().tops[row] - flow.shown(row, 1.).scroll;
        assert!((y - anchor_for(400.)).abs() < 1e-3);
        assert_eq!(flow.shown(row, 1.).opacity, 1.);
    }

    #[test]
    fn a_few_rows_go_together_with_the_quick_spring() {
        let mut flow = flow(20);
        flow.set_active(Some(2), 0., true);
        flow.set_active(Some(2 + FULL_TRAVEL_ROWS + 2), 5., true);
        assert!(flow.is_animating());
        // No stagger: every row has covered the same share of its way at any moment.
        let share = |index: usize, t: f32| {
            let target = flow.metrics().tops[index] - flow.shown(index, 5. + 10.).scroll;
            let start = flow.metrics().tops[index] - flow.shown(index, 5.).scroll;
            let now = flow.metrics().tops[index] - flow.shown(index, t).scroll;
            (start - now) / (start - target)
        };
        assert!((share(3, 5.05) - share(12, 5.05)).abs() < 1e-3);
        assert!(share(3, 5.05) > 0.3, "already well on its way");
        // And it is over in a fraction of what the calm spring takes.
        flow.settle(5. + QUICK_SETTLE + 0.01);
        assert!(!flow.is_animating());
    }

    #[test]
    fn the_quick_spring_is_settled_in_a_fifth_of_a_second() {
        assert!(progress(QUICK, 0.2, 0.) > 0.98);
        assert!(progress(QUICK, 0.2, 0.) > progress(CALM, 0.2, 0.) + 0.3);
        let mut last = 0.;
        for step in 1..=50 {
            let p = progress(QUICK, step as f32 * 0.01, 0.);
            assert!(p >= last && p <= 1., "no overshoot");
            last = p;
        }
    }

    #[test]
    fn with_a_hand_on_the_seek_bar_one_row_is_quick_too() {
        let mut flow = flow(12);
        flow.set_active(Some(2), 0., true);
        flow.set_seeking(true);
        flow.set_active(Some(3), 5., true);
        flow.settle(5. + QUICK_SETTLE + 0.01);
        assert!(!flow.is_animating(), "the calm spring would still be going");
        let y = flow.metrics().tops[3] - flow.shown(3, 5.4).scroll;
        assert!((y - anchor_for(400.)).abs() < 1e-3);
        // Let go: a row at a time goes back to the calm way.
        flow.set_seeking(false);
        flow.set_active(Some(4), 6., true);
        flow.settle(6. + QUICK_SETTLE + 0.01);
        assert!(flow.is_animating(), "the calm spring is still going");
    }

    #[test]
    fn a_fast_drag_keeps_the_rows_close_to_the_hand() {
        // The hand crosses a row every four frames (about 15 rows a second, a hard drag). How far
        // behind the hand is the row that the song is at, at the end of it?
        let pitch = typ().line_height + typ().gap;
        let lag = |seeking: bool| {
            let mut flow = flow(60);
            flow.set_active(Some(0), 0., true);
            flow.set_seeking(seeking);
            let mut now = 0.;
            for frame in 1..=60usize {
                now = frame as f32 * 0.016;
                flow.settle(now);
                flow.set_active(Some(frame / 4), now, true);
            }
            let y = flow.metrics().tops[15] - flow.shown(15, now).scroll;
            // And it lands exactly where the hand stopped.
            flow.settle(now + 1.5);
            let end = flow.metrics().tops[15] - flow.shown(15, now + 1.5).scroll;
            assert!((end - anchor_for(400.)).abs() < 1e-3);
            (y - anchor_for(400.)).abs()
        };
        let (quick, calm) = (lag(true), lag(false));
        assert!(quick < 2. * pitch, "{quick} px behind");
        // The calm spring, restarted from rest every few frames, crawls.
        assert!(calm > 2. * quick, "calm {calm} px, quick {quick} px");
    }

    #[test]
    fn without_animation_everything_lands_at_once() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., false);
        flow.set_active(Some(6), 1., false);
        assert!(!flow.is_animating());
        assert_eq!(flow.shown(6, 1.).opacity, 1.);
        assert_eq!(flow.shown(2, 1.).opacity, follow_look(Kind::Line, 2, Some(6)).opacity);
        let end = flow.metrics().tops[6] - flow.shown(6, 1.).scroll;
        assert!((end - anchor_for(400.)).abs() < 1e-3);
    }

    // ---------------------------------------------------------------- scrolling by hand

    #[test]
    fn scrolling_leaves_the_song_and_shows_every_row_bright() {
        let mut flow = flow(12);
        flow.set_active(Some(4), 0., true);
        let before = flow.metrics().tops[4] - flow.shown(4, 1.).scroll;
        assert!(flow.scroll_by(0., 1., true), "the first move leaves the song");
        assert!(flow.is_browsing());
        // No jump: the row is where it was...
        let at_once = flow.metrics().tops[4] - flow.shown(4, 1.).scroll;
        assert!((at_once - before).abs() < 1e-3);
        // ...and every row ends bright and full size.
        flow.settle(3.);
        for index in 0..12 {
            let shown = flow.shown(index, 3.);
            assert_eq!(shown.opacity, BROWSE_OPACITY);
            assert_eq!(shown.scale, 1.);
        }
    }

    #[test]
    fn the_scroll_follows_the_hand_one_to_one() {
        let mut flow = flow(12);
        flow.set_active(Some(4), 0., true);
        flow.scroll_by(0., 1., true);
        flow.settle(3.);
        let y = |flow: &Flow| flow.metrics().tops[6] - flow.shown(6, 3.).scroll;
        let before = y(&flow);
        assert!(!flow.scroll_by(40., 3., true));
        assert!((before - y(&flow) - 40.).abs() < 1e-3, "down the song by 40 px");
        flow.scroll_by(-100., 3., true);
        assert!((y(&flow) - before - 60.).abs() < 1e-3);
    }

    #[test]
    fn the_hand_cannot_scroll_past_the_ends() {
        let mut flow = flow(5);
        flow.set_active(Some(2), 0., true);
        flow.scroll_by(-100_000., 1., true);
        flow.settle(3.);
        let first = flow.metrics().tops[0] - flow.shown(0, 3.).scroll;
        assert!((first - anchor_for(400.)).abs() < 1e-3, "the first row stops at the anchor");
        flow.scroll_by(100_000., 3., true);
        let credit = flow.credit_y(3.).unwrap();
        assert!((credit - anchor_for(400.)).abs() < 1e-3, "the credit stops at the anchor");
    }

    #[test]
    fn the_song_going_on_does_not_move_the_rows_the_user_is_reading() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        flow.scroll_by(30., 1., true);
        flow.settle(3.);
        let y = |flow: &Flow| flow.metrics().tops[5] - flow.shown(5, 3.).scroll;
        let before = y(&flow);
        assert!(flow.set_active(Some(3), 3., true));
        assert_eq!(flow.active(), Some(3));
        assert!((y(&flow) - before).abs() < 1e-6);
        assert!(!flow.is_animating());
    }

    #[test]
    fn after_three_quiet_seconds_it_goes_back_to_the_song() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        flow.scroll_by(200., 10., true);
        assert!(!browse_expired(10., 12.9));
        assert!(browse_expired(10., 13.));
        assert!(!flow.browse_due(12.9));
        assert!(flow.browse_due(13.));
        // More scrolling postpones it.
        flow.scroll_by(10., 12., true);
        assert!(!flow.browse_due(13.));
        assert!(flow.browse_due(15.));
        flow.set_active(Some(4), 14., true);
        flow.resume_follow(15., true);
        assert!(!flow.is_browsing());
        assert!(flow.is_animating());
        // The panel comes back to the line that is sung now, smoothly.
        let here = flow.metrics().tops[4] - flow.shown(4, 15.).scroll;
        let mid = flow.metrics().tops[4] - flow.shown(4, 15.25).scroll;
        let anchor = anchor_for(400.);
        assert!((mid - anchor).abs() < (here - anchor).abs());
        flow.settle(16.5);
        assert_eq!(flow.shown(4, 16.5).opacity, 1.);
        assert!((flow.metrics().tops[4] - flow.shown(4, 16.5).scroll - anchor).abs() < 1e-3);
    }

    #[test]
    fn coming_back_from_far_away_is_quick_and_from_close_is_calm() {
        let mut flow = flow(60);
        flow.set_active(Some(5), 0., true);
        flow.scroll_by(0., 1., true);
        flow.scroll_by(40. * 54., 3., true);
        flow.resume_follow(10., true);
        assert!(flow.is_animating());
        flow.settle(10. + QUICK_SETTLE + 0.01);
        assert!(!flow.is_animating(), "forty rows away: over in a fraction of a second");
        let y = flow.metrics().tops[5] - flow.shown(5, 10.4).scroll;
        assert!((y - anchor_for(400.)).abs() < 1e-3);

        let mut flow = self::flow(60);
        flow.set_active(Some(5), 0., true);
        flow.scroll_by(0., 1., true);
        flow.scroll_by(30., 3., true);
        flow.resume_follow(10., true);
        flow.settle(10. + QUICK_SETTLE + 0.01);
        assert!(flow.is_animating(), "a row away: the calm way");
    }

    #[test]
    fn the_wait_for_the_song_counts_down_from_the_last_scroll() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        assert_eq!(flow.browse_wait(1.), None);
        flow.scroll_by(5., 10., true);
        assert!((flow.browse_wait(11.).unwrap() - 2.).abs() < 1e-6);
        flow.scroll_by(5., 11., true);
        assert!((flow.browse_wait(11.).unwrap() - BROWSE_IDLE).abs() < 1e-6);
        assert!(flow.browse_wait(15.).unwrap() <= 0.);
    }

    #[test]
    fn coming_back_to_the_screen_places_it_without_a_trip() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        flow.scroll_by(80., 1., true);
        flow.restart();
        assert!(!flow.is_browsing());
        assert!(flow.set_active(Some(7), 100., true));
        assert!(!flow.is_animating());
        let end = flow.metrics().tops[7] - flow.shown(7, 100.).scroll;
        assert!((end - anchor_for(400.)).abs() < 1e-3);
        assert_eq!(flow.shown(7, 100.).opacity, 1.);
    }

    #[test]
    fn only_the_rows_near_the_panel_are_drawn() {
        let mut flow = flow(100);
        flow.set_active(Some(50), 0., true);
        let visible = flow.visible(0., 40.);
        assert!(visible.len() < 25, "{} rows", visible.len());
        assert!(visible.iter().any(|(index, _, _)| *index == 50));
        assert!(visible.iter().all(|(index, _, _)| (30..70).contains(index)));
        let (_, y, _) = visible.iter().find(|(index, _, _)| *index == 50).unwrap();
        assert!((*y - anchor_for(400.)).abs() < 1e-3);
    }

    #[test]
    fn a_new_layout_drops_whatever_was_in_flight() {
        let mut flow = flow(10);
        flow.set_active(Some(2), 0., true);
        flow.set_active(Some(3), 1., true);
        assert!(flow.is_animating());
        let mut metrics = flow.metrics().clone();
        metrics.tops[5] += 10.;
        flow.set_geometry(metrics, anchor_for(400.), 400.);
        assert!(!flow.is_animating());
    }

    #[test]
    fn lyrics_without_a_single_line_have_no_rows() {
        assert!(build_rows(&[]).is_empty());
        assert!(build_rows(&[line(1., ""), line(2., "  ")]).is_empty());
    }
}
