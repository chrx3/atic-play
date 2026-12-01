//! One line of text that ends in an ellipsis at the edge of the box it is given.
//!
//! GPUI's own `truncate()` only cuts with an ellipsis when the text is measured with a width it
//! already knows, and inside a flex row that shrinks it is measured with the width of the whole
//! text first (and that first measure is kept): the text is just clipped, with no ellipsis, or
//! cut to nothing when the box is still empty. This element decides at paint time, with the
//! final width of its box, so it behaves the same wherever it is.
//!
//! It takes its font, size, weight and color from the element it sits in, like text does, and
//! asks for no more room than the text needs (never more than there is). Give the box around it
//! a width the layout can work out (`flex_1().min_w_0()` in a row, or just stretch in a column).
//!
//! Long texts can also ride a vertical carousel ([`carousel`]): when the text does not fit, it is
//! split into wrapped lines and the box (still a single line tall, so the layout never moves)
//! slides them up one by one and loops. The carousel only moves while its view redraws it:
//! during the slides it asks for frames, during the reading pauses a single timer wakes the view
//! for the next slide.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::{
    App, AvailableSpace, Bounds, ContentMask, Element, ElementId, EntityId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, ShapedLine, SharedString, Style, TextStyle,
    Window, point, px, size,
};
use gpui_m3::motion::{MotionSettings, elapsed};

/// The text that is left of `text` when it has to fit `max` (in the unit `measure` answers in,
/// pixels for the app): all of it if it fits, otherwise the longest start of it that fits with
/// "…" after it. Empty when not even the ellipsis fits.
pub fn truncate_to_width(text: &str, max: f32, measure: impl Fn(&str) -> f32) -> String {
    if measure(text) <= max {
        return text.to_string();
    }
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let fits = |chars: usize| {
        let start = text[..ends[chars]].trim_end();
        measure(&format!("{start}…")) <= max
    };
    if !fits(0) {
        return String::new();
    }
    // The widest prefix that fits: `fits` only gets harder as the prefix grows.
    let (mut low, mut high) = (0, ends.len() - 1);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    format!("{}…", text[..ends[low]].trim_end())
}

/// Seconds each carousel line stays still before it slides up.
pub const READ_PAUSE_SECS: f32 = 1.8;
/// Seconds the slide from one carousel line to the next takes, with [`crate::motion::calm_ease`].
pub const SLIDE_SECS: f32 = 0.35;

/// Splits `text` into lines of at most `max_width` (in the unit `measure` answers in): word by
/// word, and a word wider than the width is split by characters. A single line when everything
/// fits, empty when the text is blank or nothing fits. Never splits inside a character.
pub fn wrap_lines(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> Vec<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() || max_width <= 0. {
        return Vec::new();
    }
    if measure(&flat) <= max_width {
        return vec![flat];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in flat.split(' ') {
        if word.is_empty() {
            continue;
        }
        let candidate = if current.is_empty() {
            word.to_string()
        } else {
            format!("{current} {word}")
        };
        if measure(&candidate) <= max_width {
            current = candidate;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if measure(word) <= max_width {
            current = word.to_string();
        } else {
            let mut pieces = split_word(word, max_width, &measure);
            if let Some(last) = pieces.pop() {
                lines.extend(pieces);
                current = last;
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Splits a word wider than the width into pieces that fit, by characters.
fn split_word(word: &str, max_width: f32, measure: &impl Fn(&str) -> f32) -> Vec<String> {
    let ends: Vec<usize> = word
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(word.len()))
        .collect();
    let mut pieces = Vec::new();
    let mut from = 0;
    while from < ends.len() - 1 {
        // The widest run of characters from `from` that fits (at least one, so it ends).
        let (mut low, mut high) = (1, ends.len() - 1 - from);
        while low < high {
            let middle = (low + high).div_ceil(2);
            if measure(&word[ends[from]..ends[from + middle]]) <= max_width {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        let chars = if measure(&word[ends[from]..ends[from + low]]) <= max_width {
            low
        } else {
            1
        };
        let until = ends[from + chars].min(word.len());
        pieces.push(word[ends[from]..until].to_string());
        from += chars;
    }
    pieces
}

/// How long one full carousel turn takes for `line_count` lines (0 when a single line is enough:
/// nothing moves). Two lines swing there and back; three or more roll up through every line and
/// wrap around to the first one.
pub fn carousel_period(line_count: usize) -> f32 {
    match line_count {
        0 | 1 => 0.,
        2 => 2. * (READ_PAUSE_SECS + SLIDE_SECS),
        lines => lines as f32 * (READ_PAUSE_SECS + SLIDE_SECS),
    }
}

/// Where the carousel is at `at` seconds (animation time, already slowed by `ATIC_PLAY_SLOW`),
/// in line heights above the first line: `0` shows the first line, `1` the second one, and so on.
/// `ease` shapes each slide (the app passes its calm curve). With three lines or more the offset
/// reaches `line_count` at the very end of the turn, which paints the same as `0`: the loop has
/// no jump.
pub fn carousel_offset(line_count: usize, at: f32, ease: impl Fn(f32) -> f32) -> f32 {
    let period = carousel_period(line_count);
    if period <= 0. {
        return 0.;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    if line_count == 2 {
        if moment < READ_PAUSE_SECS {
            0.
        } else if moment < READ_PAUSE_SECS + SLIDE_SECS {
            ease((moment - READ_PAUSE_SECS) / SLIDE_SECS)
        } else if moment < 2. * READ_PAUSE_SECS + SLIDE_SECS {
            1.
        } else {
            1. - ease((moment - 2. * READ_PAUSE_SECS - SLIDE_SECS) / SLIDE_SECS)
        }
    } else {
        let span = READ_PAUSE_SECS + SLIDE_SECS;
        let line = (moment / span).floor();
        let local = moment - line * span;
        if local < READ_PAUSE_SECS {
            line
        } else {
            line + ease((local - READ_PAUSE_SECS) / SLIDE_SECS)
        }
    }
}

/// Whether the carousel is inside a slide at `at` seconds (and so needs a frame after this one).
/// Reading pauses ask for nothing: a single timer wakes the view for the next slide.
pub fn carousel_sliding(line_count: usize, at: f32) -> bool {
    let period = carousel_period(line_count);
    if period <= 0. {
        return false;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    if line_count == 2 {
        (READ_PAUSE_SECS..READ_PAUSE_SECS + SLIDE_SECS).contains(&moment)
            || moment >= 2. * READ_PAUSE_SECS + SLIDE_SECS
    } else {
        moment - (moment / (READ_PAUSE_SECS + SLIDE_SECS)).floor() * (READ_PAUSE_SECS + SLIDE_SECS)
            >= READ_PAUSE_SECS
    }
}

/// Seconds from `at` until the current hold or slide ends: when the view has to be woken.
/// Infinite when a single line is enough.
pub fn carousel_next_change(line_count: usize, at: f32) -> f32 {
    let period = carousel_period(line_count);
    if period <= 0. {
        return f32::INFINITY;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    if line_count == 2 {
        for end in [
            READ_PAUSE_SECS,
            READ_PAUSE_SECS + SLIDE_SECS,
            2. * READ_PAUSE_SECS + SLIDE_SECS,
            period,
        ] {
            if end - moment > 1e-6 {
                return end - moment;
            }
        }
        period - moment
    } else {
        let span = READ_PAUSE_SECS + SLIDE_SECS;
        let local = moment - (moment / span).floor() * span;
        if local < READ_PAUSE_SECS {
            READ_PAUSE_SECS - local
        } else {
            span - local
        }
    }
}

/// Which lines an `offset` (see [`carousel_offset`]) shows: the line leaving, the line entering
/// (already wrapped around, so the last slide brings the first line back) and how far into the
/// slide it is. A fraction of `0` means a single still line.
pub fn carousel_visible(line_count: usize, offset: f32) -> (usize, usize, f32) {
    let lines = line_count.max(1);
    let clamped = offset.max(0.);
    let base = clamped.floor() as usize;
    let fraction = (clamped - clamped.floor()).clamp(0., 1.);
    (base % lines, (base + 1) % lines, fraction)
}

/// Whether the carousel has to start over: it was still and now runs, or the text or the width
/// changed. Coming back from hover or focus, or a new song, always begins on the first line.
pub fn carousel_restart(
    was_active: bool,
    was_text: &str,
    was_width: i32,
    active: bool,
    text: &str,
    width: i32,
) -> bool {
    (!was_active && active) || was_text != text || was_width != width
}

/// A line of text cut with an ellipsis at the edge of its box.
pub fn ellipsis(text: impl Into<SharedString>) -> Ellipsis {
    let text: SharedString = text.into();
    // One line: a line break would be a panic in the shaper.
    let text = if text.contains(['\n', '\r']) {
        SharedString::from(text.replace(['\n', '\r'], " "))
    } else {
        text
    };
    Ellipsis { text }
}

/// A long text that rides a vertical carousel when it does not fit.
///
/// It looks and measures exactly like [`ellipsis`] (one line tall, so the row around it never
/// moves) and paints the same ellipsis when still: with «Reducir movimiento», when `active` is
/// false, or when the text fits. Otherwise the text is wrapped to the box width and the lines
/// slide up one by one (see [`carousel_period`]) inside the box, clipped to it.
///
/// `id` identifies the carousel across frames and must be unique within the view: it keeps the
/// wrapped lines and the start of the turn. `.active(true)` (the default) runs it on its own,
/// for what is playing; `.active(hovered || focused)` only runs it while the pointer is over it
/// or it has the keyboard focus, for cards, rows and suggestions. A new text, a new width, or a
/// fresh hover always begins on the first line.
pub fn carousel(id: impl Into<SharedString>, text: impl Into<SharedString>) -> Carousel {
    let text: SharedString = text.into();
    let text = if text.contains(['\n', '\r']) {
        SharedString::from(text.replace(['\n', '\r'], " "))
    } else {
        text
    };
    Carousel {
        id: id.into(),
        text,
        active: true,
    }
}

pub struct Carousel {
    id: SharedString,
    text: SharedString,
    active: bool,
}

impl Carousel {
    /// Whether the carousel runs on its own (`true`) or only while hovered or focused (`false`
    /// paints the ellipsis until the caller passes `true`).
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
}

pub struct Ellipsis {
    text: SharedString,
}

/// What the layout decided about the text, for the paint.
pub struct Measured {
    style: TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    /// How wide the whole text is.
    full: Pixels,
}

impl Ellipsis {
    fn shape(window: &Window, text: &SharedString, measured: &TextStyle, font_size: Pixels) -> ShapedLine {
        window.text_system().shape_line(
            text.clone(),
            font_size,
            &[measured.to_run(text.len())],
            None,
        )
    }
}

impl IntoElement for Ellipsis {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Ellipsis {
    type RequestLayoutState = Measured;
    type PrepaintState = Option<ShapedLine>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Measured) {
        let style = window.text_style();
        let rem = window.rem_size();
        let font_size = style.font_size.to_pixels(rem);
        let line_height = style.line_height_in_pixels(rem);
        let full = Self::shape(window, &self.text, &style, font_size).width;
        // It asks for the width of its text, can give up all of it (so a row can shrink it) and
        // takes whatever it is stretched to.
        let layout_id = window.request_measured_layout(Style::default(), move |known, available, _, _| {
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(room) => full.min(room),
                AvailableSpace::MinContent => px(0.),
                AvailableSpace::MaxContent => full,
            });
            size(width, known.height.unwrap_or(line_height))
        });
        (
            layout_id,
            Measured {
                style,
                font_size,
                line_height,
                full,
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        measured: &mut Measured,
        window: &mut Window,
        _cx: &mut App,
    ) -> Option<ShapedLine> {
        if self.text.is_empty() {
            return None;
        }
        // Half a pixel of slack: the box was rounded up from the text's own width.
        if measured.full <= bounds.size.width + px(0.5) {
            return Some(Self::shape(window, &self.text, &measured.style, measured.font_size));
        }
        let cut = truncate_to_width(&self.text, f32::from(bounds.size.width), |text| {
            f32::from(Self::shape(window, &SharedString::from(text.to_string()), &measured.style, measured.font_size).width)
        });
        (!cut.is_empty()).then(|| Self::shape(window, &SharedString::from(cut), &measured.style, measured.font_size))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        measured: &mut Measured,
        line: &mut Option<ShapedLine>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(line) = line {
            let _ = line.paint(bounds.origin, measured.line_height, window, cx);
        }
    }
}

/// What a running carousel keeps across frames: the wrapped lines and when the turn started.
/// It lives only while the element is drawn in consecutive frames, so hiding the sheet or the
/// window drops it and the text begins on the first line when it comes back.
#[derive(Clone)]
struct CarouselState {
    text: SharedString,
    width: i32,
    lines: Vec<String>,
    start: Instant,
    active: bool,
}

impl Default for CarouselState {
    fn default() -> Self {
        Self {
            text: SharedString::from(""),
            width: -1,
            lines: Vec::new(),
            start: Instant::now(),
            active: false,
        }
    }
}

// Views with a carousel wake already scheduled: one timer per carousel, not one per frame.
thread_local! {
    static CAROUSEL_WAKES: RefCell<HashSet<(EntityId, String)>> = RefCell::new(HashSet::new());
}

/// Wakes `view` in `delay_secs`, once: the redrawing the carousel needs at the end of a reading
/// pause. While the view redraws for other reasons anyway the timer simply fires into a fresh
/// pause and schedules the next one.
fn wake_view_for_carousel(view: EntityId, key: String, delay_secs: f32, cx: &mut App) {
    if !delay_secs.is_finite() || !CAROUSEL_WAKES.with(|wakes| wakes.borrow_mut().insert((view, key.clone()))) {
        return;
    }
    let delay = Duration::from_secs_f32(delay_secs.clamp(0.02, 5.));
    let timer = cx.background_executor().timer(delay);
    cx.spawn(async move |cx| {
        timer.await;
        CAROUSEL_WAKES.with(|wakes| wakes.borrow_mut().remove(&(view, key)));
        cx.update(|cx| cx.notify(view)).ok();
    })
    .detach();
}

/// What the carousel decided at paint time: a still line like [`ellipsis`], or the two lines
/// around the current offset.
pub enum CarouselPrepaint {
    Still(Option<Box<ShapedLine>>),
    Moving(Box<MovingLines>),
}

/// The two lines around the current carousel offset.
pub struct MovingLines {
    top: ShapedLine,
    bottom: Option<ShapedLine>,
    /// How far into the next line the slide is, in pixels.
    shift: f32,
}

impl IntoElement for Carousel {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Carousel {
    type RequestLayoutState = Measured;
    type PrepaintState = CarouselPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(self.id.clone()))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Measured) {
        // Same room as `ellipsis`: one line tall, so the row around it never moves.
        let style = window.text_style();
        let rem = window.rem_size();
        let font_size = style.font_size.to_pixels(rem);
        let line_height = style.line_height_in_pixels(rem);
        let full = Ellipsis::shape(window, &self.text, &style, font_size).width;
        let layout_id = window.request_measured_layout(Style::default(), move |known, available, _, _| {
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(room) => full.min(room),
                AvailableSpace::MinContent => px(0.),
                AvailableSpace::MaxContent => full,
            });
            size(width, known.height.unwrap_or(line_height))
        });
        (
            layout_id,
            Measured {
                style,
                font_size,
                line_height,
                full,
            },
        )
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        measured: &mut Measured,
        window: &mut Window,
        cx: &mut App,
    ) -> CarouselPrepaint {
        let shape = |window: &Window, text: &str| {
            Ellipsis::shape(
                window,
                &SharedString::from(text.to_string()),
                &measured.style,
                measured.font_size,
            )
        };
        let still = |cut: Option<ShapedLine>| CarouselPrepaint::Still(cut.map(Box::new));
        if self.text.is_empty() {
            return still(None);
        }
        let width = bounds.size.width;
        // Half a pixel of slack, like `ellipsis`.
        if measured.full <= width + px(0.5) {
            return still(Some(shape(window, &self.text)));
        }
        let reduced = MotionSettings::get(cx).reduced;
        let running = self.active && !reduced && width > px(1.);
        let width_key = f32::from(width).round() as i32;
        // The wrapped lines, once per text and width: a new song, a resized window or a fresh
        // hover begins on the first line.
        let (lines, start) = match id {
            Some(global) => window.with_element_state(
                global,
                |state: Option<CarouselState>, window| {
                    let mut state = state.unwrap_or_default();
                    if carousel_restart(
                        state.active,
                        &state.text,
                        state.width,
                        running,
                        &self.text,
                        width_key,
                    ) {
                        let lines = if running {
                            wrap_lines(&self.text, f32::from(width), |text| {
                                f32::from(shape(window, text).width)
                            })
                        } else {
                            Vec::new()
                        };
                        state = CarouselState {
                            text: self.text.clone(),
                            width: width_key,
                            lines,
                            start: Instant::now(),
                            active: running,
                        };
                    } else {
                        state.active = running;
                    }
                    let out = (state.lines.clone(), state.start);
                    (out, state)
                },
            ),
            None => (Vec::new(), Instant::now()),
        };
        if !running || lines.len() < 2 {
            // Still, hovered out, or room for a single line after all: the ellipsis, as before.
            let cut = truncate_to_width(&self.text, f32::from(width), |text| {
                f32::from(shape(window, text).width)
            });
            return still((!cut.is_empty()).then(|| shape(window, &cut)));
        }
        let at = elapsed(start, cx);
        let count = lines.len();
        let offset = carousel_offset(count, at, crate::motion::calm_ease());
        if carousel_sliding(count, at) {
            window.request_animation_frame();
        } else {
            wake_view_for_carousel(
                window.current_view(),
                self.id.to_string(),
                carousel_next_change(count, at),
                cx,
            );
        }
        let (first, second, fraction) = carousel_visible(count, offset);
        let top = shape(window, &lines[first]);
        let bottom = (fraction > 0.001).then(|| shape(window, &lines[second]));
        CarouselPrepaint::Moving(Box::new(MovingLines {
            top,
            bottom,
            shift: fraction * f32::from(measured.line_height),
        }))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        measured: &mut Measured,
        prepaint: &mut CarouselPrepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        match prepaint {
            CarouselPrepaint::Still(line) => {
                if let Some(line) = line {
                    let _ = line.paint(bounds.origin, measured.line_height, window, cx);
                }
            }
            CarouselPrepaint::Moving(lines) => {
                // Clipped to the single-line box: the leaving and entering lines are seen
                // together mid-slide, never above or below it.
                let x = bounds.origin.x;
                let y = f32::from(bounds.origin.y);
                let height = f32::from(measured.line_height);
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let _ = lines.top.paint(
                        point(x, px(y - lines.shift)),
                        measured.line_height,
                        window,
                        cx,
                    );
                    if let Some(bottom) = &lines.bottom {
                        let _ = bottom.paint(
                            point(x, px(y + height - lines.shift)),
                            measured.line_height,
                            window,
                            cx,
                        );
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character is 10 wide, the ellipsis too.
    fn mono(text: &str) -> f32 {
        text.chars().count() as f32 * 10.
    }

    #[test]
    fn text_that_fits_is_left_alone() {
        assert_eq!(truncate_to_width("Glass Tide", 100., mono), "Glass Tide");
        assert_eq!(truncate_to_width("Glass Tide", 500., mono), "Glass Tide");
        assert_eq!(truncate_to_width("", 0., mono), "");
    }

    #[test]
    fn text_that_does_not_fit_ends_in_an_ellipsis_within_the_width() {
        let cut = truncate_to_width("Glass Tide of the morning", 100., mono);
        assert_eq!(cut, "Glass Tid…");
        assert!(mono(&cut) <= 100.);
        // One more pixel of room is not enough for one more letter; ten is.
        assert_eq!(truncate_to_width("Glass Tide of the morning", 109., mono), "Glass Tid…");
        assert_eq!(truncate_to_width("Glass Tide of the morning", 110., mono), "Glass Tide…");
    }

    #[test]
    fn the_space_before_the_ellipsis_is_dropped() {
        // "Glass " would end in a space: "Glass…" reads better than "Glass …".
        assert_eq!(truncate_to_width("Glass Tide of the morning", 70., mono), "Glass…");
    }

    #[test]
    fn nothing_is_left_when_not_even_the_ellipsis_fits() {
        assert_eq!(truncate_to_width("Glass Tide", 5., mono), "");
        assert_eq!(truncate_to_width("Glass Tide", 10., mono), "…");
    }

    #[test]
    fn characters_are_never_cut_in_the_middle() {
        let cut = truncate_to_width("canción única año", 80., mono);
        assert_eq!(cut, "canción…");
        assert!(mono(&cut) <= 80.);
        // Wide characters (a measure that counts them double) still fit.
        let wide = |text: &str| text.chars().map(|c| if c.is_ascii() { 10. } else { 20. }).sum::<f32>();
        let cut = truncate_to_width("日本語のタイトル", 70., wide);
        assert!(wide(&cut) <= 70., "{cut}");
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn a_line_break_becomes_a_space() {
        let element = ellipsis("one\ntwo\r\nthree");
        assert_eq!(element.text.as_ref(), "one two  three");
    }

    fn approx(left: f32, right: f32) -> bool {
        (left - right).abs() < 1e-4
    }

    #[test]
    fn short_text_stays_on_a_single_line() {
        assert_eq!(wrap_lines("Glass Tide", 500., mono), vec!["Glass Tide"]);
        assert_eq!(wrap_lines("Glass Tide", 100., mono), vec!["Glass Tide"]);
        assert!(wrap_lines("", 100., mono).is_empty());
        assert!(wrap_lines("   ", 100., mono).is_empty());
        assert!(wrap_lines("Glass Tide", 0., mono).is_empty());
    }

    #[test]
    fn long_text_wraps_word_by_word() {
        assert_eq!(
            wrap_lines("Glass Tide of the morning", 100., mono),
            vec!["Glass Tide", "of the", "morning"]
        );
        for line in wrap_lines("Glass Tide of the morning", 100., mono) {
            assert!(mono(&line) <= 100., "{line}");
        }
    }

    #[test]
    fn a_word_wider_than_the_box_splits_by_characters() {
        let lines = wrap_lines("Supercalifragilistic", 50., mono);
        assert!(lines.len() > 1);
        assert_eq!(lines.concat(), "Supercalifragilistic");
        for line in &lines {
            assert!(mono(line) <= 50., "{line}");
        }
    }

    #[test]
    fn wrapping_never_splits_inside_a_character() {
        let lines = wrap_lines("año de luz", 25., mono);
        assert_eq!(lines.concat().replace(' ', ""), "añodeluz".replace(' ', ""));
        for line in &lines {
            assert!(mono(line) <= 25. + 1e-4, "{line}");
        }
        // "añ" fits in 25, "año" does not: the first piece keeps the ñ whole.
        assert_eq!(wrap_lines("año", 25., mono), vec!["añ", "o"]);
    }

    #[test]
    fn the_turn_lasts_a_pause_and_a_slide_per_line() {
        let span = READ_PAUSE_SECS + SLIDE_SECS;
        assert_eq!(carousel_period(0), 0.);
        assert_eq!(carousel_period(1), 0.);
        assert!(approx(carousel_period(2), 2. * span));
        assert!(approx(carousel_period(3), 3. * span));
    }

    #[test]
    fn two_lines_swing_there_and_back() {
        let linear = |t: f32| t;
        let (r, s) = (READ_PAUSE_SECS, SLIDE_SECS);
        assert!(approx(carousel_offset(2, 0., linear), 0.));
        assert!(approx(carousel_offset(2, r / 2., linear), 0.));
        assert!(approx(carousel_offset(2, r + s / 2., linear), 0.5));
        assert!(approx(carousel_offset(2, r + s, linear), 1.));
        assert!(approx(carousel_offset(2, r + s + r / 2., linear), 1.));
        assert!(approx(carousel_offset(2, 2. * r + s + s / 2., linear), 0.5));
        assert!(approx(carousel_offset(2, carousel_period(2), linear), 0.));
    }

    #[test]
    fn three_lines_roll_through_every_line_and_wrap_around() {
        let linear = |t: f32| t;
        let span = READ_PAUSE_SECS + SLIDE_SECS;
        assert!(approx(carousel_offset(3, 0., linear), 0.));
        assert!(approx(carousel_offset(3, span, linear), 1.));
        assert!(approx(carousel_offset(3, 2. * span, linear), 2.));
        // Near the end of the turn the third line is almost gone and the first one is almost
        // fully back: what the loop restart paints is the same picture.
        let end = carousel_offset(3, carousel_period(3) - 0.001, linear);
        assert!(end > 2.99 && end < 3., "{end}");
        assert!(approx(carousel_offset(3, carousel_period(3), linear), 0.));
        let (first, second, fraction) = carousel_visible(3, end);
        assert_eq!((first, second), (2, 0));
        assert!(fraction > 0.99);
    }

    #[test]
    fn a_single_line_never_moves() {
        let linear = |t: f32| t;
        assert_eq!(carousel_offset(0, 100., linear), 0.);
        assert_eq!(carousel_offset(1, 100., linear), 0.);
        assert!(!carousel_sliding(0, 1.));
        assert!(!carousel_sliding(1, 100.));
        assert_eq!(carousel_next_change(1, 5.), f32::INFINITY);
    }

    #[test]
    fn only_slides_ask_for_frames() {
        assert!(!carousel_sliding(2, 0.5));
        assert!(carousel_sliding(2, READ_PAUSE_SECS + 0.01));
        assert!(!carousel_sliding(2, READ_PAUSE_SECS + SLIDE_SECS + 0.01));
        assert!(carousel_sliding(2, 2. * READ_PAUSE_SECS + SLIDE_SECS + 0.01));
        assert!(!carousel_sliding(3, 0.));
        assert!(carousel_sliding(3, READ_PAUSE_SECS + 0.01));
    }

    #[test]
    fn pauses_wake_exactly_when_they_end() {
        assert!(approx(carousel_next_change(2, 0.), READ_PAUSE_SECS));
        assert!(approx(
            carousel_next_change(2, READ_PAUSE_SECS + 0.1),
            SLIDE_SECS - 0.1
        ));
        assert!(approx(carousel_next_change(3, 0.), READ_PAUSE_SECS));
        assert!(approx(carousel_next_change(3, READ_PAUSE_SECS + 0.2), SLIDE_SECS - 0.2));
    }

    #[test]
    fn the_visible_lines_wrap_around_without_a_jump() {
        assert_eq!(carousel_visible(2, 0.5), (0, 1, 0.5));
        assert_eq!(carousel_visible(2, 1.0), (1, 0, 0.0));
        assert_eq!(carousel_visible(1, 0.0), (0, 0, 0.0));
    }

    #[test]
    fn a_new_text_width_or_hover_starts_over() {
        assert!(carousel_restart(false, "a", 100, true, "a", 100));
        assert!(!carousel_restart(true, "a", 100, true, "a", 100));
        assert!(carousel_restart(true, "a", 100, true, "b", 100));
        assert!(carousel_restart(true, "a", 100, true, "a", 120));
        assert!(!carousel_restart(true, "a", 100, false, "a", 100));
        assert!(!carousel_restart(false, "a", 100, false, "a", 100));
    }

    #[test]
    fn the_calm_curve_starts_and_ends_where_the_slide_does() {
        let ease = crate::motion::calm_ease();
        assert!(approx(ease(0.), 0.));
        assert!(approx(ease(1.), 1.));
        let middle = ease(0.5);
        assert!(middle > 0. && middle < 1., "{middle}");
    }
}
