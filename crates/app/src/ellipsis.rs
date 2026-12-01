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
//! Long texts can also ride a horizontal marquee ([`carousel`]): when the text does not fit, the
//! single line scrolls from right to left inside its box (still a single line tall, so the
//! layout never moves) and loops. The marquee only moves while its view redraws it: while it
//! scrolls it asks for frames, during the reading pauses a single timer wakes the view for what
//! comes next.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::{
    App, AvailableSpace, Bounds, ContentMask, Element, ElementId, EntityId, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, Pixels, ShapedLine, SharedString, Style, TextStyle,
    Window, fill, linear_color_stop, linear_gradient, point, px, size,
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

/// Seconds the marquee shows the start of the text before scrolling.
pub const MARQUEE_START_SECS: f32 = 1.5;
/// Seconds the marquee shows the end of the text before going back.
pub const MARQUEE_END_SECS: f32 = 1.5;
/// How fast the marquee scrolls, in pixels per second.
pub const MARQUEE_SPEED: f32 = 42.;
/// Seconds the trip back to the start takes, with the app's calm curve.
pub const MARQUEE_RETURN_SECS: f32 = 0.6;
/// How far past the box's edge the end of the text rests, in pixels.
pub const MARQUEE_END_MARGIN: f32 = 16.;
/// How wide the soft edge that melts the text into its background is, in pixels.
pub const MARQUEE_FADE: f32 = 14.;
/// How much of the scroll the speeding up and slowing down take, on each end.
const MARQUEE_RAMP: f32 = 0.15;

/// How far the marquee travels for a text `full` pixels wide in a box `box_width` pixels wide:
/// nothing when the text fits, otherwise up to its end plus a small margin.
pub fn marquee_distance(full: f32, box_width: f32) -> f32 {
    if full <= box_width + 0.5 {
        0.
    } else {
        full - box_width + MARQUEE_END_MARGIN
    }
}

/// How long one full marquee turn takes for `distance` pixels of travel (0 when the text fits:
/// nothing moves).
pub fn marquee_period(distance: f32) -> f32 {
    if distance <= 0. {
        0.
    } else {
        MARQUEE_START_SECS + distance / MARQUEE_SPEED + MARQUEE_END_SECS + MARQUEE_RETURN_SECS
    }
}

/// How far into the scroll a `progress` of 0 to 1 is, eased: constant speed with a short ramp up
/// and down (a trapezoid: linear ramps, flat middle). A bezier never holds a constant speed, so
/// the scroll uses this and the trip back uses the app's calm curve instead.
pub fn marquee_progress(progress: f32) -> f32 {
    let clamped = progress.clamp(0., 1.);
    // The area under the trapezoid is `1 - RAMP`: the ramps hold half of it each.
    let area = 1. - MARQUEE_RAMP;
    if clamped < MARQUEE_RAMP {
        clamped * clamped / (2. * MARQUEE_RAMP * area)
    } else if clamped <= 1. - MARQUEE_RAMP {
        (MARQUEE_RAMP / 2. + (clamped - MARQUEE_RAMP)) / area
    } else {
        1. - (1. - clamped) * (1. - clamped) / (2. * MARQUEE_RAMP * area)
    }
}

/// Where the marquee is at `at` seconds (animation time, already slowed by `ATIC_PLAY_SLOW`), in
/// pixels left of the start: `0` shows the start, `distance` the end. `ease` shapes the trip
/// back (the app's calm curve); the scroll itself keeps a constant speed with short ramps.
pub fn marquee_offset(distance: f32, at: f32, ease: impl Fn(f32) -> f32) -> f32 {
    let period = marquee_period(distance);
    if period <= 0. {
        return 0.;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    let scroll = distance / MARQUEE_SPEED;
    if moment < MARQUEE_START_SECS {
        0.
    } else if moment < MARQUEE_START_SECS + scroll {
        distance * marquee_progress((moment - MARQUEE_START_SECS) / scroll)
    } else if moment < MARQUEE_START_SECS + scroll + MARQUEE_END_SECS {
        distance
    } else {
        distance
            * (1. - ease((moment - MARQUEE_START_SECS - scroll - MARQUEE_END_SECS) / MARQUEE_RETURN_SECS))
    }
}

/// Whether the marquee is travelling at `at` seconds (and so needs a frame after this one): the
/// scroll there or the trip back. Reading pauses ask for nothing: a single timer wakes the view
/// for what comes next.
pub fn marquee_sliding(distance: f32, at: f32) -> bool {
    let period = marquee_period(distance);
    if period <= 0. {
        return false;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    let scroll = distance / MARQUEE_SPEED;
    (MARQUEE_START_SECS..MARQUEE_START_SECS + scroll).contains(&moment)
        || moment >= MARQUEE_START_SECS + scroll + MARQUEE_END_SECS
}

/// Seconds from `at` until the current hold or trip ends: when the view has to be woken.
/// Infinite when the text fits.
pub fn marquee_next_change(distance: f32, at: f32) -> f32 {
    let period = marquee_period(distance);
    if period <= 0. {
        return f32::INFINITY;
    }
    let mut moment = at % period;
    if moment < 0. {
        moment += period;
    }
    let scroll = distance / MARQUEE_SPEED;
    for end in [
        MARQUEE_START_SECS,
        MARQUEE_START_SECS + scroll,
        MARQUEE_START_SECS + scroll + MARQUEE_END_SECS,
        period,
    ] {
        if end - moment > 1e-6 {
            return end - moment;
        }
    }
    period - moment
}

/// Whether the marquee has to start over: it was still and now runs, or the box changed width. A
/// new text or a new size restarts the turn on its own (the full width is measured again), and a
/// fresh hover or focus always begins at the start.
pub fn carousel_restart(was_active: bool, was_box: i32, active: bool, box_width: i32) -> bool {
    (!was_active && active) || (active && was_box != box_width)
}

/// Whether the full width of the text has to be measured again: the text or the font changed.
pub fn carousel_remeasure(was_text: &str, was_font: i32, text: &str, font: i32) -> bool {
    was_text != text || was_font != font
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

/// A long text that rides a horizontal marquee when it does not fit.
///
/// It looks and measures exactly like [`ellipsis`] (one line tall, so the row around it never
/// moves) and paints the same ellipsis when still: with «Reducir movimiento», when `active` is
/// false, or when the text fits. Otherwise the single line reads still for a moment, scrolls at
/// a constant speed until its end is visible, reads again and rides back to the start, in a
/// loop, clipped to its box. While an edge cuts the text, a short gradient melts it into the
/// background ([`Carousel::fade`]).
///
/// `id` identifies the marquee across frames and must be unique within the view: it keeps the
/// measured width and the start of the turn. `.active(true)` (the default) runs it on its own,
/// for what is playing; `.active(hovered || focused)` only runs it while the pointer is over it
/// or it has the keyboard focus, for cards, rows and suggestions. A new text, a resized box, or
/// a fresh hover always begins at the start.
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
        fade: None,
    }
}

pub struct Carousel {
    id: SharedString,
    text: SharedString,
    active: bool,
    fade: Option<Hsla>,
}

impl Carousel {
    /// Whether the marquee runs on its own (`true`) or only while hovered or focused (`false`
    /// paints the ellipsis until the caller passes `true`).
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// The background the text melts into at the edges while it scrolls: the solid color of the
    /// container right behind the text (the sheet for the «Reproduciendo» title, the bar for the
    /// mini player, the page for the cards). Without it the text is cut hard at the box's edge.
    pub fn fade(mut self, color: impl Into<Hsla>) -> Self {
        self.fade = Some(color.into());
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

/// What a running marquee keeps across frames: the full width of the text and when the turn
/// started. It lives only while the element is drawn in consecutive frames, so hiding the sheet
/// or the window drops it and the text begins at the start when it comes back.
#[derive(Clone)]
struct CarouselState {
    text: SharedString,
    font: i32,
    full: f32,
    box_width: i32,
    start: Instant,
    active: bool,
}

impl Default for CarouselState {
    fn default() -> Self {
        Self {
            text: SharedString::from(""),
            font: -1,
            full: 0.,
            box_width: -1,
            start: Instant::now(),
            active: false,
        }
    }
}

// Views with a marquee wake already scheduled: one timer per marquee, not one per frame.
thread_local! {
    static CAROUSEL_WAKES: RefCell<HashSet<(EntityId, String)>> = RefCell::new(HashSet::new());
}

/// Wakes `view` in `delay_secs`, once: the redrawing the marquee needs at the end of a reading
/// pause. While the view redraws for other reasons anyway the timer simply fires into a fresh
/// pause and schedules the next one.
fn wake_view_for_carousel(view: EntityId, key: String, delay_secs: f32, cx: &mut App) {
    if !delay_secs.is_finite() || !CAROUSEL_WAKES.with(|wakes| wakes.borrow_mut().insert((view, key.clone()))) {
        return;
    }
    let delay = Duration::from_secs_f32(delay_secs.clamp(0.02, 8.));
    let timer = cx.background_executor().timer(delay);
    cx.spawn(async move |cx| {
        timer.await;
        CAROUSEL_WAKES.with(|wakes| wakes.borrow_mut().remove(&(view, key)));
        cx.update(|cx| cx.notify(view)).ok();
    })
    .detach();
}

/// What the marquee decided at paint time: a still line like [`ellipsis`], or the line riding at
/// an offset, melting into its background at the edges that cut it.
pub enum CarouselPrepaint {
    Still(Option<Box<ShapedLine>>),
    Moving(Box<MovingLine>),
}

/// The line and how far left of the start it is, with the background it melts into.
pub struct MovingLine {
    line: ShapedLine,
    /// Pixels the line moved left.
    shift: f32,
    distance: f32,
    fade: Option<Hsla>,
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
        let shape = |window: &Window| {
            Ellipsis::shape(
                window,
                &self.text,
                &measured.style,
                measured.font_size,
            )
        };
        let still = |cut: Option<ShapedLine>| CarouselPrepaint::Still(cut.map(Box::new));
        if self.text.is_empty() {
            return still(None);
        }
        let box_width = f32::from(bounds.size.width);
        // Half a pixel of slack, like `ellipsis`.
        if measured.full <= bounds.size.width + px(0.5) {
            return still(Some(shape(window)));
        }
        let reduced = MotionSettings::get(cx).reduced;
        let font_key = (f32::from(measured.font_size) * 4.).round() as i32;
        let box_key = box_width.round() as i32;
        // The full width, once per text and font: a new song restarts the turn on its own.
        // The turn also restarts when the box changes width or the marquee wakes up.
        let (full, start) = match id {
            Some(global) => window.with_element_state(
                global,
                |state: Option<CarouselState>, window| {
                    let mut state = state.unwrap_or_default();
                    if carousel_remeasure(&state.text, state.font, &self.text, font_key) {
                        state.full =
                            f32::from(Ellipsis::shape(window, &self.text, &measured.style, measured.font_size).width);
                        state.text = self.text.clone();
                        state.font = font_key;
                        state.start = Instant::now();
                    }
                    let distance = marquee_distance(state.full, box_width);
                    let running = self.active && !reduced && distance > 0.;
                    if carousel_restart(state.active, state.box_width, running, box_key) {
                        state.start = Instant::now();
                    }
                    state.active = running;
                    state.box_width = box_key;
                    let out = (state.full, state.start);
                    (out, state)
                },
            ),
            None => (f32::from(measured.full), Instant::now()),
        };
        let distance = marquee_distance(full, box_width);
        if !self.active || reduced || distance <= 0. {
            // Still, hovered out, or room for the whole line after all: the ellipsis, as before.
            let cut = truncate_to_width(&self.text, box_width, |text| {
                f32::from(
                    Ellipsis::shape(
                        window,
                        &SharedString::from(text.to_string()),
                        &measured.style,
                        measured.font_size,
                    )
                    .width,
                )
            });
            return still((!cut.is_empty()).then(|| Ellipsis::shape(
                window,
                &SharedString::from(cut),
                &measured.style,
                measured.font_size,
            )));
        }
        let at = elapsed(start, cx);
        let offset = marquee_offset(distance, at, crate::motion::calm_ease());
        if marquee_sliding(distance, at) {
            window.request_animation_frame();
        } else {
            wake_view_for_carousel(
                window.current_view(),
                self.id.to_string(),
                marquee_next_change(distance, at),
                cx,
            );
        }
        CarouselPrepaint::Moving(Box::new(MovingLine {
            line: shape(window),
            shift: offset,
            distance,
            fade: self.fade,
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
            CarouselPrepaint::Moving(riding) => {
                // Clipped to the single-line box: the text slides inside it, never above, below
                // or past it.
                let left = f32::from(bounds.origin.x);
                let top = bounds.origin.y;
                let width = f32::from(bounds.size.width);
                let height = bounds.size.height;
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let _ = riding.line.paint(
                        point(px(left - riding.shift), top),
                        measured.line_height,
                        window,
                        cx,
                    );
                    // Where an edge cuts the text, it melts into the background instead of a hard
                    // cut (only there: a fitting edge stays crisp).
                    if let Some(bg) = riding.fade {
                        let fade = MARQUEE_FADE.min(width / 2.);
                        if fade >= 1. {
                            let clear = Hsla { a: 0., ..bg };
                            if riding.shift > 0.5 {
                                window.paint_quad(fill(
                                    Bounds::new(point(px(left), top), size(px(fade), height)),
                                    linear_gradient(
                                        90.,
                                        linear_color_stop(bg, 0.),
                                        linear_color_stop(clear, 1.),
                                    ),
                                ));
                            }
                            if riding.shift < riding.distance - 0.5 {
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(px(left + width - fade), top),
                                        size(px(fade), height),
                                    ),
                                    linear_gradient(
                                        90.,
                                        linear_color_stop(clear, 0.),
                                        linear_color_stop(bg, 1.),
                                    ),
                                ));
                            }
                        }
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
    fn a_text_that_fits_travels_nothing() {
        assert_eq!(marquee_distance(100., 100.), 0.);
        assert_eq!(marquee_distance(90., 100.), 0.);
        assert_eq!(marquee_period(0.), 0.);
        let linear = |t: f32| t;
        assert_eq!(marquee_offset(0., 100., linear), 0.);
        assert!(!marquee_sliding(0., 1.));
        assert_eq!(marquee_next_change(0., 5.), f32::INFINITY);
    }

    #[test]
    fn the_trip_reaches_the_end_plus_a_margin() {
        assert!(approx(marquee_distance(300., 100.), 200. + MARQUEE_END_MARGIN));
    }

    #[test]
    fn the_turn_reads_scrolls_reads_and_returns() {
        // 84 px at 42 px/s: a two-second scroll.
        let distance = 84.;
        let scroll = 2.;
        assert!(approx(
            marquee_period(distance),
            MARQUEE_START_SECS + scroll + MARQUEE_END_SECS + MARQUEE_RETURN_SECS
        ));
        let linear = |t: f32| t;
        // The start reads still.
        assert!(approx(marquee_offset(distance, 0., linear), 0.));
        assert!(approx(marquee_offset(distance, MARQUEE_START_SECS, linear), 0.));
        // Half the scroll in half the time: constant speed between the ramps.
        assert!(approx(
            marquee_offset(distance, MARQUEE_START_SECS + scroll / 2., linear),
            distance / 2.
        ));
        // The end reads still.
        assert!(approx(
            marquee_offset(distance, MARQUEE_START_SECS + scroll, linear),
            distance
        ));
        assert!(approx(
            marquee_offset(distance, MARQUEE_START_SECS + scroll + MARQUEE_END_SECS, linear),
            distance
        ));
        // The trip back is linear here, so half of it is half the way back.
        assert!(approx(
            marquee_offset(
                distance,
                MARQUEE_START_SECS + scroll + MARQUEE_END_SECS + MARQUEE_RETURN_SECS / 2.,
                linear
            ),
            distance / 2.
        ));
        // The loop has no jump: the very end is the start again.
        assert!(approx(marquee_offset(distance, marquee_period(distance), linear), 0.));
        let almost = marquee_offset(distance, marquee_period(distance) - 0.001, linear);
        assert!(almost > 0. && almost < 1., "{almost}");
    }

    #[test]
    fn the_ramps_start_and_stop_smoothly() {
        // The speed at the ends is below the average: no jump when the scroll starts or stops.
        assert!(approx(marquee_progress(0.), 0.));
        assert!(approx(marquee_progress(1.), 1.));
        assert!(approx(marquee_progress(0.5), 0.5));
        assert!(marquee_progress(0.05) < 0.05);
        assert!(marquee_progress(0.95) > 0.95);
        // Symmetric and monotone.
        let mut last = 0.;
        let mut p = 0.;
        while p <= 1. {
            let value = marquee_progress(p);
            assert!(value >= last);
            assert!(approx(value + marquee_progress(1. - p), 1.));
            last = value;
            p += 0.05;
        }
    }

    #[test]
    fn only_trips_ask_for_frames() {
        let distance = 84.;
        let scroll = distance / MARQUEE_SPEED;
        assert!(!marquee_sliding(distance, 0.5));
        assert!(marquee_sliding(distance, MARQUEE_START_SECS + 0.01));
        assert!(!marquee_sliding(
            distance,
            MARQUEE_START_SECS + scroll + 0.01
        ));
        assert!(marquee_sliding(
            distance,
            MARQUEE_START_SECS + scroll + MARQUEE_END_SECS + 0.01
        ));
    }

    #[test]
    fn pauses_wake_exactly_when_they_end() {
        let distance = 84.;
        let scroll = distance / MARQUEE_SPEED;
        assert!(approx(marquee_next_change(distance, 0.), MARQUEE_START_SECS));
        assert!(approx(
            marquee_next_change(distance, MARQUEE_START_SECS + 0.5),
            scroll - 0.5
        ));
        assert!(approx(
            marquee_next_change(distance, MARQUEE_START_SECS + scroll),
            MARQUEE_END_SECS
        ));
    }

    #[test]
    fn a_new_box_or_a_fresh_hover_starts_over() {
        assert!(carousel_restart(false, 100, true, 100));
        assert!(!carousel_restart(true, 100, true, 100));
        assert!(carousel_restart(true, 100, true, 120));
        assert!(!carousel_restart(true, 100, false, 100));
        assert!(!carousel_restart(false, 100, false, 100));
    }

    #[test]
    fn a_new_text_or_font_is_measured_again() {
        assert!(carousel_remeasure("a", 1, "b", 1));
        assert!(carousel_remeasure("a", 1, "a", 2));
        assert!(!carousel_remeasure("a", 1, "a", 1));
    }

    #[test]
    fn the_calm_curve_starts_and_ends_where_the_trip_back_does() {
        let ease = crate::motion::calm_ease();
        assert!(approx(ease(0.), 0.));
        assert!(approx(ease(1.), 1.));
        let middle = ease(0.5);
        assert!(middle > 0. && middle < 1., "{middle}");
    }
}
