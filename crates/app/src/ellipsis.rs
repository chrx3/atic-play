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

use gpui::{
    App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, ShapedLine, SharedString, Style, TextStyle, Window, px, size,
};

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
}
