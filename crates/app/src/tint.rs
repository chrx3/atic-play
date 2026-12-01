//! How the colour of the cover paints the app.
//!
//! `SchemeVariant::TonalSpot` fixes how colourful a scheme is (only the hue of the seed matters),
//! so a very green cover made every accent and every container of the app green. The scheme the
//! app wears keeps the hue of the cover, but the colourfulness is ours: the surfaces, the text and
//! the outlines come from the `Neutral` variant (they hardly change from one song to the next) and
//! the accents (primary, secondary, tertiary and their containers) are `TonalSpot` pulled
//! [`CALM`] of the way to the `Neutral` ones.

use gpui::Hsla;
use gpui_m3::{Scheme, SchemeVariant};

/// How far the accents go from `TonalSpot` to `Neutral`: 0 is the full colour of the cover, 1 is
/// the gray with a hint of it.
pub const CALM: f32 = 0.4;

/// The scheme for a cover whose colour is `seed`.
pub fn scheme(seed: Hsla, dark: bool) -> Scheme {
    let tonal = Scheme::from_seed_variant(seed, dark, SchemeVariant::TonalSpot, 0.);
    let neutral = Scheme::from_seed_variant(seed, dark, SchemeVariant::Neutral, 0.);
    mix(&tonal, &neutral, CALM)
}

/// `neutral` for everything but the accents, which are `tonal` taken `calm` of the way to `neutral`.
fn mix(tonal: &Scheme, neutral: &Scheme, calm: f32) -> Scheme {
    let accents = tonal.lerp(neutral, calm);
    Scheme {
        primary: accents.primary,
        on_primary: accents.on_primary,
        primary_container: accents.primary_container,
        on_primary_container: accents.on_primary_container,
        secondary: accents.secondary,
        on_secondary: accents.on_secondary,
        secondary_container: accents.secondary_container,
        on_secondary_container: accents.on_secondary_container,
        tertiary: accents.tertiary,
        on_tertiary: accents.on_tertiary,
        tertiary_container: accents.tertiary_container,
        on_tertiary_container: accents.on_tertiary_container,
        ..*neutral
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Rgba, hsla};

    use super::*;

    fn luminance(color: Hsla) -> f32 {
        let c = Rgba::from(color);
        let channel = |v: f32| {
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
    }

    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// How colourful a colour is: the distance between its strongest and weakest channel.
    fn colourfulness(color: Hsla) -> f32 {
        let c = Rgba::from(color);
        c.r.max(c.g).max(c.b) - c.r.min(c.g).min(c.b)
    }

    /// Every hue, at the lowest and highest saturation a cover seed has.
    fn seeds() -> Vec<Hsla> {
        (0..36)
            .flat_map(|step| [0.22, 0.58].map(|s| hsla(step as f32 / 36., s, 0.5, 1.)))
            .collect()
    }

    #[test]
    fn text_on_every_accent_stays_readable_for_any_cover_and_mode() {
        for dark in [false, true] {
            for seed in seeds() {
                let s = scheme(seed, dark);
                let pairs = [
                    ("primary", s.on_primary, s.primary),
                    ("primary container", s.on_primary_container, s.primary_container),
                    ("secondary", s.on_secondary, s.secondary),
                    ("secondary container", s.on_secondary_container, s.secondary_container),
                    ("tertiary", s.on_tertiary, s.tertiary),
                    ("tertiary container", s.on_tertiary_container, s.tertiary_container),
                    ("surface", s.on_surface, s.surface),
                    ("surface variant", s.on_surface_variant, s.surface_container_high),
                ];
                for (name, on, background) in pairs {
                    let ratio = contrast(on, background);
                    assert!(ratio >= 4.5, "{name}: {ratio:.2} (dark {dark}, seed {seed:?})");
                }
            }
        }
    }

    #[test]
    fn the_surfaces_are_nearly_gray_whatever_the_cover() {
        for dark in [false, true] {
            for seed in seeds() {
                let s = scheme(seed, dark);
                for (name, surface) in [
                    ("surface", s.surface),
                    ("container", s.surface_container),
                    ("highest", s.surface_container_highest),
                ] {
                    // A tonal-spot surface of a green cover is several times as colourful.
                    assert!(colourfulness(surface) < 0.05, "{name}: {} (dark {dark}, seed {seed:?})", colourfulness(surface));
                }
            }
        }
    }

    #[test]
    fn the_accents_keep_the_hue_of_the_cover_but_are_calmer_than_tonal_spot() {
        let green = hsla(0.36, 0.5, 0.5, 1.);
        for dark in [false, true] {
            let tonal = Scheme::from_seed_variant(green, dark, SchemeVariant::TonalSpot, 0.);
            let calm = scheme(green, dark);
            assert!(colourfulness(calm.primary) < colourfulness(tonal.primary));
            assert!(colourfulness(calm.primary_container) < colourfulness(tonal.primary_container));
            // Still green: the green channel leads.
            let c = Rgba::from(calm.primary);
            assert!(c.g > c.r && c.g > c.b, "{c:?}");
        }
    }

    #[test]
    fn one_cover_gives_one_scheme_and_the_two_modes_differ() {
        let seed = hsla(0.1, 0.4, 0.5, 1.);
        assert_eq!(scheme(seed, true), scheme(seed, true));
        assert_ne!(scheme(seed, true).surface, scheme(seed, false).surface);
    }
}
