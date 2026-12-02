//! The queue: a standard side sheet with what plays next.

use std::sync::Arc;

use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px,
    prelude::FluentBuilder as _,
};
use gpui_m3::{
    Button, Icon, IconButton, ListItem, SideSheet, Theme,
    theme::type_scale::{BODY_MEDIUM, TypeScaleExt},
};

use crate::covers::{CoverCache, CoverUse};
use crate::icons::icon;
use crate::model::{Model, click, total_duration};
use crate::page::art;
use crate::model::clock_text;
use play_provider::Track;

pub const WIDTH: f32 = 340.;

/// Removes and returns the song that plays after the current one: the first, or a random one with
/// shuffle on. `random` is any number; it is only read when shuffling.
pub fn take_next(queue: &mut Vec<Track>, shuffle: bool, random: u64) -> Option<Track> {
    if queue.is_empty() {
        return None;
    }
    let index = if shuffle { random as usize % queue.len() } else { 0 };
    Some(queue.remove(index))
}

/// With repeat-all, what plays when the queue ran out: the first song of the whole list and the
/// rest of it as the new queue. `None` when there is no list to start over.
pub fn restart_cycle(cycle: &[Track], shuffle: bool, random: u64) -> Option<(Track, Vec<Track>)> {
    let mut rest = cycle.to_vec();
    let first = take_next(&mut rest, shuffle, random)?;
    Some((first, rest))
}

/// Swaps the song at `index` with its neighbour above (`up`) or below. `false` when it is
/// already at that end, or does not exist.
pub fn move_item(queue: &mut [Track], index: usize, up: bool) -> bool {
    let other = if up {
        match index.checked_sub(1) {
            Some(other) => other,
            None => return false,
        }
    } else {
        index + 1
    };
    if index >= queue.len() || other >= queue.len() {
        return false;
    }
    queue.swap(index, other);
    true
}

/// Where the song at `queue_index` of the `queue` lives in the repeat-all `cycle`: the occurrence
/// of its id with the same rank among the duplicates, looking past the current song (the first
/// entry of the cycle). With `[A, B, A]` as the cycle and `[B, A]` as the queue, the `A` at queue
/// index 1 is the cycle index 2, not the current `A` at 0. Falls back to the first occurrence
/// (usually the current song itself, after "anterior" put it back at the front of the queue).
/// `None` when the cycle does not hold the song.
pub fn cycle_position(cycle: &[Track], queue: &[Track], queue_index: usize) -> Option<usize> {
    let id = queue.get(queue_index).map(|track| track.id.clone())?;
    let rank = queue[..=queue_index].iter().filter(|track| track.id == id).count();
    let mut seen = 0;
    let after_current = cycle.iter().enumerate().skip(1).find_map(|(at, track)| {
        if track.id == id {
            seen += 1;
            (seen == rank).then_some(at)
        } else {
            None
        }
    });
    after_current.or_else(|| cycle.iter().position(|track| track.id == id))
}

/// Takes one `id` out of the repeat-all `cycle`, sparing the current song (the first entry) while
/// any other occurrence is left. Taking the second `A` of `[A, B, A]` out of the queue must take
/// the last `A` out of the cycle, not the current one.
pub fn remove_from_cycle(cycle: &mut Vec<Track>, id: &str) {
    let after_current = cycle.iter().skip(1).position(|track| track.id == id).map(|at| at + 1);
    let at = after_current.or_else(|| cycle.iter().position(|track| track.id == id));
    if let Some(at) = at {
        cycle.remove(at);
    }
}

/// The queue as it was before "Vaciar", with what is needed to know whether bringing it back
/// still makes sense.
#[derive(Clone, Debug)]
pub struct ClearedQueue {
    pub queue: Vec<Track>,
    pub cycle: Vec<Track>,
    /// The song that was playing when the queue was emptied.
    pub current_id: Option<String>,
}

impl ClearedQueue {
    /// The queue can only come back while nothing happened since: the same song is still the
    /// current one and nothing was queued in the meantime. Otherwise it would bring back songs
    /// that already played, or bury what the user added after clearing.
    pub fn still_applies(&self, current_id: Option<&str>, queue_is_empty: bool) -> bool {
        queue_is_empty && self.current_id.as_deref() == current_id
    }
}

pub struct QueuePanel {
    model: Entity<Model>,
    covers: Entity<CoverCache>,
}

impl QueuePanel {
    pub fn new(model: Entity<Model>, covers: Entity<CoverCache>, cx: &mut Context<Self>) -> Self {
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        cx.observe(&covers, |_, _, cx| cx.notify()).detach();
        Self { model, covers }
    }

    fn cover(&mut self, url: Option<&str>, cx: &mut Context<Self>) -> Option<Arc<gpui::RenderImage>> {
        // Queue rows are drawn at 44 px: the thumbnail is plenty.
        let peeked = {
            self.covers
                .read(cx)
                .peek_size(url, CoverUse::Row.art_size())
        };
        if peeked.is_some() {
            return peeked;
        }
        self.covers.update(cx, |covers, cx| {
            covers.image_size(url, CoverUse::Row.art_size(), cx);
        });
        None
    }
}

impl Render for QueuePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // See `Page::render`: release the GPU texture of covers evicted since the last frame.
        for image in self.covers.update(cx, |covers, _| covers.take_dropped()) {
            let _ = window.drop_image(image);
        }
        let s = *Theme::of(cx);
        let (queue, current, playing, dark, can_undo) = {
            let model = self.model.read(cx);
            (
                model.queue.clone(),
                model.current.clone(),
                model.playing,
                model.dark,
                model.can_undo_clear_queue(),
            )
        };
        let total = total_duration(&queue);
        let mut rows = div().flex().flex_col().gap(px(2.));
        if let Some(track) = &current {
            let image = self.cover(track.thumbnail.as_deref(), cx);
            // The waves only while it plays: in pause the row is the one that is on.
            let marker = if playing {
                Icon::new(icon("waves")).size(px(18.)).color(s.primary)
            } else {
                Icon::new(icon("disc")).size(px(18.)).color(s.on_surface_variant)
            };
            rows = rows.child(
                ListItem::new("queue-current", track.title.clone())
                    .subtitle(track.subtitle())
                    .leading(art(&track.id, image, 44., 10., dark))
                    .trailing(marker),
            );
        }
        for (index, track) in queue.iter().enumerate() {
            let image = self.cover(track.thumbnail.as_deref(), cx);
            let model = self.model.clone();
            let label = match track.duration {
                Some(_) => format!("{} · {}", track.artist, clock_text(track.secs())),
                None => track.artist.clone(),
            };
            let last = index + 1 == queue.len();
            let item_button = |id: &'static str, glyph: &'static str, tip: &'static str, action: fn(&mut Model, usize, &mut Context<Model>)| {
                let model = self.model.clone();
                IconButton::new((id, index), glyph)
                    .size(px(36.))
                    .tooltip(tip)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        model.update(cx, |model, cx| action(model, index, cx));
                    })
            };
            let controls = div()
                .flex()
                .items_center()
                .child(item_button("queue-up", "up", "Subir", |model, index, cx| {
                    model.move_queue_item(index, true, cx)
                }).disabled(index == 0))
                .child(item_button("queue-down", "chevron-down", "Bajar", |model, index, cx| {
                    model.move_queue_item(index, false, cx)
                }).disabled(last))
                .child(item_button("queue-remove", "x", "Quitar de la cola", |model, index, cx| {
                    model.remove_queue_item(index, cx)
                }));
            rows = rows.child(
                ListItem::new(("queue-row", index), track.title.clone())
                    .subtitle(label)
                    .leading(art(&track.id, image, 44., 10., dark))
                    .trailing(controls)
                    .on_click(move |_, _, cx| {
                        model.update(cx, |model, cx| model.play_queue_item(index, cx))
                    }),
            );
        }
        let empty = current.is_none() && queue.is_empty();

        SideSheet::standard("queue-sheet")
            .width(px(WIDTH))
            .title("Cola")
            .on_close(click(&self.model, |model, cx| {
                model.queue_open = false;
                cx.notify();
            }))
            .child(
                div()
                    .pb(px(8.))
                    .px(px(12.))
                    .type_style(BODY_MEDIUM)
                    .text_color(s.on_surface_variant)
                    .child(if empty {
                        "La cola está vacía".to_string()
                    } else if playing {
                        format!(
                            "{} en cola · {} min · sonando",
                            queue.len(),
                            total.as_secs() / 60
                        )
                    } else {
                        format!("{} en cola · {} min", queue.len(), total.as_secs() / 60)
                    }),
            )
            .child(if empty {
                div()
                    .flex()
                    .h(px(200.))
                    .items_center()
                    .justify_center()
                    .px(px(24.))
                    .text_size(px(13.))
                    .text_color(s.on_surface_variant)
                    .child("Elige una canción y aquí verás lo que sigue.")
                    .into_any_element()
            } else {
                rows.into_any_element()
            })
            // "Vaciar" leaves the undo next to it, so a mistake is one click away from being
            // fixed.
            .when(can_undo, |sheet| {
                sheet.action(
                    Button::new("queue-undo", "Deshacer")
                        .text()
                        .on_click(click(&self.model, |model, cx| model.undo_clear_queue(cx))),
                )
            })
            .when(!can_undo && !queue.is_empty(), |sheet| {
                sheet.action(
                    Button::new("queue-clear", "Vaciar")
                        .text()
                        .on_click(click(&self.model, |model, cx| {
                            model.clear_queue(cx);
                            model.say("Cola vaciada", cx);
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn songs(ids: &[&str]) -> Vec<Track> {
        ids.iter()
            .map(|id| Track {
                id: id.to_string(),
                ..Track::default()
            })
            .collect()
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.id.as_str()).collect()
    }

    #[test]
    fn next_takes_the_first_without_shuffle() {
        let mut queue = songs(&["a", "b", "c"]);
        assert_eq!(take_next(&mut queue, false, 99).unwrap().id, "a");
        assert_eq!(ids(&queue), ["b", "c"]);
    }

    #[test]
    fn next_with_shuffle_picks_by_the_random_number() {
        let mut queue = songs(&["a", "b", "c"]);
        assert_eq!(take_next(&mut queue, true, 4).unwrap().id, "b");
        assert_eq!(ids(&queue), ["a", "c"]);
    }

    #[test]
    fn next_of_an_empty_queue_is_nothing() {
        let mut queue = Vec::new();
        assert!(take_next(&mut queue, false, 0).is_none());
        assert!(take_next(&mut queue, true, 7).is_none());
    }

    #[test]
    fn repeat_all_starts_the_whole_list_over() {
        let cycle = songs(&["a", "b", "c"]);
        let (first, rest) = restart_cycle(&cycle, false, 0).unwrap();
        assert_eq!(first.id, "a");
        assert_eq!(ids(&rest), ["b", "c"]);
        // The list itself is left alone: it can start over again.
        assert_eq!(cycle.len(), 3);
        assert!(restart_cycle(&[], false, 0).is_none());
        // One song repeats itself.
        let (only, rest) = restart_cycle(&songs(&["z"]), true, 5).unwrap();
        assert_eq!(only.id, "z");
        assert!(rest.is_empty());
    }

    #[test]
    fn removing_from_the_cycle_spares_the_current_song() {
        // `[A, B, A]` with `[B, A]` left to play: taking the queued `A` out takes the last one
        // out of the cycle, not the current one at 0.
        let mut cycle = songs(&["a", "b", "a"]);
        remove_from_cycle(&mut cycle, "a");
        assert_eq!(ids(&cycle), ["a", "b"]);
        // Taking `B` out leaves `[A, A]`.
        let mut cycle = songs(&["a", "b", "a"]);
        remove_from_cycle(&mut cycle, "b");
        assert_eq!(ids(&cycle), ["a", "a"]);
        // A song that is only the current one still goes: nothing else matches.
        let mut cycle = songs(&["a", "b"]);
        remove_from_cycle(&mut cycle, "a");
        assert_eq!(ids(&cycle), ["b"]);
        // Unknown ids change nothing.
        let mut cycle = songs(&["a"]);
        remove_from_cycle(&mut cycle, "z");
        assert_eq!(ids(&cycle), ["a"]);
    }

    #[test]
    fn the_queue_index_maps_to_the_matching_occurrence_in_the_cycle() {
        let cycle = songs(&["a", "b", "a"]);
        let queue = songs(&["b", "a"]);
        assert_eq!(cycle_position(&cycle, &queue, 0), Some(1));
        // Not the first `A` (the current one): the second one.
        assert_eq!(cycle_position(&cycle, &queue, 1), Some(2));
        // The rank counts within the queue: the second `A` of the queue is the second `A` past
        // the current one.
        let queue = songs(&["a", "a"]);
        assert_eq!(cycle_position(&cycle, &queue, 0), Some(2));
        // Only one `A` past the current one: the second falls back to the current song itself.
        assert_eq!(cycle_position(&cycle, &queue, 1), Some(0));
        assert_eq!(cycle_position(&cycle, &queue, 9), None);
        assert_eq!(cycle_position(&[], &queue, 0), None);
    }

    #[test]
    fn moving_in_the_queue_mirrors_in_the_cycle() {
        // Moving `B` up in `[B, A]` swaps the same two entries in `[A, B, A]`.
        let cycle = songs(&["a", "b", "a"]);
        let queue = songs(&["b", "a"]);
        let from = cycle_position(&cycle, &queue, 0).unwrap();
        let to = cycle_position(&cycle, &queue, 1).unwrap();
        let mut mirrored = cycle.clone();
        mirrored.swap(from, to);
        assert_eq!(ids(&mirrored), ["a", "a", "b"]);
    }

    #[test]
    fn songs_move_up_and_down_but_not_past_the_ends() {
        let mut queue = songs(&["a", "b", "c"]);
        assert!(move_item(&mut queue, 1, true));
        assert_eq!(ids(&queue), ["b", "a", "c"]);
        assert!(move_item(&mut queue, 1, false));
        assert_eq!(ids(&queue), ["b", "c", "a"]);
        assert!(!move_item(&mut queue, 0, true));
        assert!(!move_item(&mut queue, 2, false));
        assert!(!move_item(&mut queue, 9, true));
        assert!(!move_item(&mut queue, 9, false));
        assert_eq!(ids(&queue), ["b", "c", "a"]);
    }

    #[test]
    fn a_cleared_queue_only_comes_back_while_nothing_happened() {
        let cleared = ClearedQueue {
            queue: songs(&["b", "c"]),
            cycle: songs(&["a", "b", "c"]),
            current_id: Some("a".into()),
        };
        assert!(cleared.still_applies(Some("a"), true));
        // Another song is playing now: the old queue would bring back what already played.
        assert!(!cleared.still_applies(Some("b"), true));
        // Something was queued after clearing: it would be buried.
        assert!(!cleared.still_applies(Some("a"), false));
        assert!(!cleared.still_applies(None, true));
    }
}
