//! The mini-player bar and the "Reproduciendo" sheet, which also holds the lyrics.
//!
//! Both are small views of their own: they watch [`Clock`](crate::model::Clock) and redraw every
//! tick, leaving the rest of the app alone.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Bounds, ClickEvent, ClipboardItem, Context, Corner, Corners, ElementId, Entity, FocusHandle, Font, FontFeatures,
    FontStyle, FontWeight, HighlightStyle, Hsla, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Pixels, Render, ScrollWheelEvent, SharedString,
    StatefulInteractiveElement, StyleRefinement, StyledText, Styled, TextRun, Window, canvas, div,
    linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, relative,
};
use gpui_m3::{
    Button, ButtonGroup, ButtonGroupItem, Card, Chip, ChipSize, Icon, IconButton, ListItem, LoadingIndicator, M3ButtonSize, PopDirection, Popover, Scheme, Segment, SegmentedButtons,
    Shape, ShapeName, Slider, SliderSize, Theme, Tooltip, WavyProgress, corner,
    interaction::keyboard_focus,
    motion::{MotionSettings, animate_f32, clock, replay},
    theme::{
        alpha, text,
        type_scale::{BODY_MEDIUM, HEADLINE_SMALL, TITLE_MEDIUM, TypeScaleExt},
    },
};

use crate::covers::CoverCache;
use crate::ellipsis;
use crate::icons::icon;
use crate::sleep::SleepKind;
use crate::lyrics_view::{
    Fill, Flow, Kind, NEXT_OPACITY, PAINT_HZ, Row, Type, active_row, anchor_for, breath, build_rows,
    char_fill, dot_fill, extrapolate, followed_position, letter_level, paints_by_itself, quantize_time,
    row_progress, sing_progress, split_chars, stack, until_next_row, until_next_step, wave_edge,
};
use crate::model::{Clock, LyricsState, Model, RepeatMode};
use crate::motion::{CALM, CALM_SECS, CALM_SPLIT, calm_ease};
use crate::page::art;
use crate::model::clock_text;
use play_provider::Track;

/// How often the engine is told about a new position while the user drags the seek bar.
const SEEK_THROTTLE: Duration = Duration::from_millis(100);

/// The bar at the bottom of the window: what plays, and the basic transport.
pub struct MiniPlayer {
    model: Entity<Model>,
    clock: Entity<Clock>,
    covers: Entity<CoverCache>,
    /// How wide the bar was the last time it was laid out: what decides what fits in it.
    width: Rc<Cell<f32>>,
    /// Where the volume button is, to tell its own click apart from a click outside the popover.
    volume_button: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Whether the volume popover is open (in narrow windows).
    volume_open: bool,
}

impl MiniPlayer {
    pub fn new(
        model: Entity<Model>,
        clock: Entity<Clock>,
        covers: Entity<CoverCache>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        cx.observe(&clock, |_, _, cx| cx.notify()).detach();
        cx.observe(&covers, |_, _, cx| cx.notify()).detach();
        Self {
            model,
            clock,
            covers,
            width: Rc::new(Cell::new(0.)),
            volume_button: Rc::new(Cell::new(None)),
            volume_open: false,
        }
    }

    fn cover(
        &mut self,
        url: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui::RenderImage>> {
        let peeked = { self.covers.read(cx).peek(url) };
        if peeked.is_some() {
            return peeked;
        }
        self.covers.update(cx, |covers, cx| {
            covers.image(url, cx);
        });
        None
    }
}

impl Render for MiniPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // See `Page::render`: release the GPU texture of covers evicted since the last frame.
        for image in self.covers.update(cx, |covers, _| covers.take_dropped()) {
            let _ = window.drop_image(image);
        }
        let s = *Theme::of(cx);
        let (track, playing, loading, volume, shuffle, repeat, dark, badge) = {
            let model = self.model.read(cx);
            (
                model.current.clone(),
                model.playing,
                model.loading_audio,
                model.volume,
                model.shuffle,
                model.repeat,
                model.dark,
                model.quality_badge(),
            )
        };
        let clock = {
            let clock = self.clock.read(cx);
            (clock.position, clock.duration)
        };
        let model = self.model.clone();
        let duration = if clock.1 > 0. {
            clock.1
        } else {
            track.as_ref().map_or(0., Track::secs)
        };
        let fraction = if duration > 0. {
            (clock.0 / duration).clamp(0., 1.)
        } else {
            0.
        };
        let has_track = track.is_some();
        // The bar measures itself: what fits in it depends on how much room there is.
        let width = match self.width.get() {
            width if width > 0. => width,
            // The first frame: guess from the window, so the bar does not flash narrow.
            _ => f32::from(window.viewport_size().width) - 240.,
        };
        let layout = MiniLayout::for_width(width);

        let artwork = match &track {
            Some(track) => art(
                &track.id,
                self.cover(track.thumbnail.as_deref(), cx),
                52.,
                26.,
                dark,
            ),
            None => art("silence", None, 52., 26., dark),
        };
        let title = track
            .as_ref()
            .map_or_else(|| "Sin canción".to_string(), |t| t.title.clone());
        let subtitle = track
            .as_ref()
            .map_or_else(|| "Elige algo en Inicio".to_string(), Track::subtitle);

        let info = keyboard_focus(
            div()
                .id("mini-info")
                .flex()
                .items_center()
                .gap(px(12.))
                .flex_shrink()
                .min_w(px(124.))
                .max_w(px(230.))
                .rounded(corner::M)
                .cursor_pointer()
                .hover({
                    let hover = alpha(s.on_surface, 0.07);
                    move |style| style.bg(hover)
                })
                .child(artwork)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .id("mini-title-text")
                                .type_style(TITLE_MEDIUM)
                                .text_size(px(14.))
                                .tooltip(Tooltip::text(title.clone()))
                                .child(ellipsis::carousel("mini-title", title).fade(s.surface_container_high)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_shrink()
                                        .min_w_0()
                                        .text_size(px(12.))
                                        .text_color(s.on_surface_variant)
                                        .child(ellipsis::ellipsis(subtitle)),
                                )
                                // A narrow bar keeps the room for the title and the controls.
                                .children(
                                    badge
                                        .as_ref()
                                        .filter(|_| layout.total)
                                        .map(|badge| crate::badge::chip("mini-quality", badge)),
                                ),
                        ),
                ),
            &ElementId::from("mini-info"),
            Corners::all(corner::M),
            false,
            window,
            cx,
        )
        .on_click({
            let model = model.clone();
            move |_, _, cx| {
                model.update(cx, |model, cx| {
                    model.now_open = true;
                    cx.notify();
                })
            }
        })
        .on_key_down({
            let model = model.clone();
            move |event: &KeyDownEvent, _, cx| {
                let key = event.keystroke.key.as_str();
                if key != "enter" && key != "space" {
                    return;
                }
                // Espacio is also the play/pause key of the window, so without this the
                // focused info would both open the sheet and toggle playback.
                cx.stop_propagation();
                model.update(cx, |model, cx| {
                    model.now_open = true;
                    cx.notify();
                })
            }
        });

        let mut controls = div().flex().items_center().gap(px(6.));
        if layout.extra {
            controls = controls.child(
                IconButton::new("mini-shuffle", icon("shuffle"))
                    .selected(shuffle)
                    .size(px(40.))
                    .disabled(!has_track)
                    .tooltip(if shuffle {
                        "Aleatorio activo"
                    } else {
                        "Aleatorio"
                    })
                    .on_click(crate::model::click(&model, |model, cx| {
                        model.toggle_shuffle(cx)
                    })),
            );
        }
        controls = controls
            .child(
                IconButton::new("mini-prev", icon("previous"))
                    .size(px(40.))
                    .disabled(!has_track)
                    .tooltip("Anterior")
                    .on_click(crate::model::click(&model, |model, cx| model.previous(cx))),
            )
            .child(play_button("mini", playing, loading, &model, window, cx))
            .child(
                IconButton::new("mini-next", icon("next"))
                    .size(px(40.))
                    .disabled(!has_track)
                    .tooltip("Siguiente")
                    .on_click(crate::model::click(&model, |model, cx| model.next(cx))),
            );
        if layout.extra {
            controls = controls.child(
                IconButton::new(
                    "mini-repeat",
                    icon(if repeat == RepeatMode::One {
                        "repeat-one"
                    } else {
                        "repeat"
                    }),
                )
                .selected(repeat != RepeatMode::Off)
                .size(px(40.))
                .disabled(!has_track)
                .tooltip(match repeat {
                    RepeatMode::Off => "Repetir",
                    RepeatMode::All => "Repetiendo todo",
                    RepeatMode::One => "Repetiendo una",
                })
                .on_click(crate::model::click(&model, |model, cx| {
                    model.cycle_repeat(cx)
                })),
            );
        }

        // The progress: the groove is always visible, the wave only while it plays. Each side
        // is only mounted while it shows: both repaint at 30 fps while mounted (see
        // `continuous_at`), so keeping the hidden one around would redraw the bar even in pause.
        let wave = animate_f32("mini-wave", CALM, if playing { 1. } else { 0. }, window, cx);
        // The wave flattens as it goes, the way it does in M3 Expressive.
        let amplitude = animate_f32(
            "mini-wave-amp",
            CALM,
            if playing {
                WavyProgress::DEFAULT_AMPLITUDE
            } else {
                0.
            },
            window,
            cx,
        );
        let progress = div()
            .flex()
            .flex_1()
            .min_w(px(96.))
            .items_center()
            .gap(px(8.))
            .child(time_label(clock.0, false))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h(px(12.))
                    // Only one side is mounted at rest; both during the crossfade.
                    .when(wave < 0.99, |d| {
                        d.child(
                            div()
                                .absolute()
                                .inset(px(0.))
                                .opacity(1. - wave)
                                .child(progress_track(fraction, &s)),
                        )
                    })
                    .when(wave > 0.01, |d| {
                        d.child(
                            div().absolute().inset(px(0.)).opacity(wave).child(
                                WavyProgress::new("mini-wave-bar", Some(fraction))
                                    .amplitude(amplitude),
                            ),
                        )
                    }),
            )
            .when(layout.total, |d| d.child(duration_label(duration, true)));

        let volume_box = match layout.volume {
            Volume::Slider(width) => div()
                .id("mini-volume")
                .flex()
                .items_center()
                .gap(px(8.))
                .child(volume_icon(volume, &s))
                .child(
                    Slider::new("mini-volume-slider", volume, 0.0..=100.)
                        .size(SliderSize::S)
                        .width(px(width))
                        .on_change(crate::model::change_volume(&model)),
                ),
            Volume::Button => {
                let panel = cx.entity();
                let button = self.volume_button.clone();
                div()
                    .id("mini-volume")
                    .relative()
                    // The box the button fills, to tell its own click apart from a click
                    // outside the popover (see `on_dismiss` below).
                    .child(div().absolute().inset(px(0.)).child(canvas(
                        move |here, _, _| {
                            button.set(Some(here));
                        },
                        |_, _, _, _| {},
                    ).size_full()))
                    .child(
                        IconButton::new("mini-volume-button", icon(volume_icon_name(volume)))
                            .size(px(40.))
                            .tooltip("Volumen")
                            .on_click({
                                let panel = panel.clone();
                                move |_, _, cx| {
                                    panel.update(cx, |panel, cx| {
                                        panel.volume_open = !panel.volume_open;
                                        cx.notify();
                                    })
                                }
                            }),
                    )
            }
        };

        // The popover floats over the window from this anchor point (deferred, so it escapes
        // the clip of the pill), opening up and to the left of the volume button.
        let popover = match layout.volume {
            Volume::Button if self.volume_open => Some(
                div()
                    .absolute()
                    .bottom(px(84.))
                    .right(px(0.))
                    .child(
                        Popover::new("mini-volume-popover")
                            .anchor(Corner::BottomRight)
                            .width(px(180.))
                            .padding(px(14.))
                            .radius(corner::L)
                            .gap(px(8.))
                            .on_dismiss({
                                let panel = cx.entity();
                                let button = self.volume_button.clone();
                                move |_, window, cx| {
                                    // On the volume button itself: its own click toggles.
                                    if button.get().is_some_and(|bounds| {
                                        bounds.contains(&window.mouse_position())
                                    }) {
                                        return;
                                    }
                                    panel.update(cx, |panel, cx| {
                                        if panel.volume_open {
                                            panel.volume_open = false;
                                            cx.notify();
                                        }
                                    })
                                }
                            })
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(s.on_surface_variant)
                                    .child(format!("Volumen {volume:.0}%")),
                            )
                            .child(
                                Slider::new("mini-volume-pop", volume, 0.0..=100.)
                                    .size(SliderSize::S)
                                    .width(px(152.))
                                    .on_change(crate::model::change_volume(&model)),
                            ),
                    ),
            ),
            _ => None,
        };

        // The bar measures itself: the canvas fills it and leaves its width behind.
        let measure = {
            let width = self.width.clone();
            div().absolute().inset(px(0.)).child(canvas(
                move |bounds, _, _| {
                    width.set(f32::from(bounds.size.width));
                },
                |_, _, _, _| {},
            ))
        };

        div()
            .relative()
            .w_full()
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .w_full()
                    .h(px(72.))
                    .pl(px(10.))
                    .pr(px(20.))
                    .rounded(px(36.))
                    .bg(s.surface_container_high)
                    .shadow(gpui_m3::Elevation::Level3.shadow(&s))
                    .overflow_hidden()
                    .text_color(s.on_surface)
                    .child(measure)
                    .child(info)
                    .child(controls)
                    .child(progress)
                    .child(volume_box),
            )
            .when_some(popover, |d, popover| d.child(popover))
    }
}

/// What fits in the bar at a given width, in the order things give up their space.
struct MiniLayout {
    /// Whether the shuffle and repeat buttons are there.
    extra: bool,
    /// How the volume is shown.
    volume: Volume,
    /// Whether the total time is shown.
    total: bool,
}

/// The volume control of the bar: a slider of the given width, or just a button.
enum Volume {
    Slider(f32),
    Button,
}

impl MiniLayout {
    /// The layout for a bar of `width` pixels. The volume gives up its space first, then the
    /// shuffle and repeat buttons, and the total time is the last to go.
    fn for_width(width: f32) -> Self {
        if width >= 740. {
            Self {
                extra: true,
                volume: Volume::Slider(96.),
                total: true,
            }
        } else if width >= 700. {
            Self {
                extra: true,
                volume: Volume::Slider(64.),
                total: true,
            }
        } else if width >= 640. {
            Self {
                extra: true,
                volume: Volume::Button,
                total: true,
            }
        } else if width >= 560. {
            Self {
                extra: false,
                volume: Volume::Button,
                total: true,
            }
        } else {
            Self {
                extra: false,
                volume: Volume::Button,
                total: false,
            }
        }
    }
}

/// Space at the sides of the lyrics, inside the rows, so the highlight of a row has room.
const LYRIC_PAD: f32 = 14.;
/// How bright the lines of lyrics without times are.
const PLAIN_OPACITY: f32 = 0.88;
/// The flash of a line that was clicked: how long it takes to fade and how bright it starts.
const FLASH_SECS: f32 = 0.55;
const FLASH_OPACITY: f32 = 0.16;

/// What the lyrics tab keeps about one set of synced lyrics.
struct LyricsScreen {
    /// Which lyrics these are: the address of the `Arc` the model shares.
    source: usize,
    flow: Flow,
    /// How many lines each row takes once wrapped, and the width and size they were measured at.
    counts: Vec<usize>,
    counts_for: Option<(i32, i32)>,
    /// The width, text size and height the layout was last worked out for.
    geometry: Option<(i32, i32, i32)>,
    /// A focus handle per row, so Tab goes from line to line and keeps its place.
    focus: HashMap<usize, FocusHandle>,
    /// The line that was just clicked, and when (in animation time), for its flash.
    flash: Option<(usize, f32)>,
    /// The sweep of the active line, kept monotonic while it sings (see [`Fill`).
    fill: Fill,
    /// When the lyrics were last drawn, to know when they come back after being away.
    last_frame: f32,
    /// Whether a task is waiting for the user to stop scrolling.
    watching: bool,
    /// Whether a timer is already set to draw the next step of the words' fill.
    ticking: bool,
}

impl LyricsScreen {
    fn new(source: usize, rows: Vec<Row>) -> Self {
        Self {
            source,
            flow: Flow::new(rows),
            counts: Vec::new(),
            counts_for: None,
            geometry: None,
            focus: HashMap::new(),
            flash: None,
            fill: Fill::default(),
            last_frame: 0.,
            watching: false,
            ticking: false,
        }
    }
}

/// How many lines `text` takes in the lyrics type at `width`: the same shaping the text element
/// does, so the rows are as tall as what is drawn in them.
fn wrapped_lines(window: &Window, text: &str, typ: &Type, width: f32) -> usize {
    let font = Font {
        family: gpui_m3::theme::FONT_FAMILY.into(),
        features: FontFeatures::default(),
        fallbacks: None,
        weight: FontWeight::BOLD,
        style: FontStyle::Normal,
    };
    let run = TextRun {
        len: text.len(),
        font,
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_text(
            SharedString::from(text.to_string()),
            px(typ.size),
            &[run],
            Some(px(width)),
            None,
        )
        .map_or(1, |lines| {
            lines
                .iter()
                .map(|line| line.wrap_boundaries.len() + 1)
                .sum::<usize>()
                .max(1)
        })
}

/// The color of the sheet the lyrics sit on, which the fades at their edges melt into. It is
/// what the bottom sheet of gpui-m3 paints.
fn sheet_surface(s: &Scheme) -> Hsla {
    s.surface_container_low
}

/// The spinning shape behind the cover of the "Reproduciendo" sheet: its own view, so the
/// redraw clock of the spin notifies this layer instead of the whole sheet (SKILL §5: what is
/// continuous lives in a sibling layer). Same look as before: it only turns while the song
/// plays, and it holds still with reduced motion.
struct CoverBackdrop {
    model: Entity<Model>,
}

impl CoverBackdrop {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        Self { model }
    }
}

impl Render for CoverBackdrop {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = *Theme::of(cx);
        let playing = self.model.read(cx).playing;
        let mut backdrop = Shape::new(ShapeName::Cookie12)
            .size(px(206.))
            .color(alpha(s.tertiary_container, 0.7));
        if playing && !MotionSettings::get(cx).reduced {
            backdrop = backdrop.spin(70.);
        }
        backdrop
    }
}

pub struct NowPlaying {
    model: Entity<Model>,
    clock: Entity<Clock>,
    covers: Entity<CoverCache>,
    /// The spinning shape behind the cover: its own view, so its redraw clock only notifies
    /// that layer instead of the whole sheet (see SKILL §5).
    backdrop: Entity<CoverBackdrop>,
    /// Bumped when the tab changes, to play the transition. Which tab is up (Ahora or Letra)
    /// lives in the model, because the lyrics are only fetched while Letra shows.
    tab_generation: u64,
    /// The synced lyrics on screen: their rows, layout and motion. Built when the lyrics arrive.
    screen: Option<LyricsScreen>,
    /// The size of the lyrics panel, measured while painting.
    panel: Rc<Cell<(f32, f32)>>,
    /// The last position the clock gave and when, to carry it between its ticks.
    reading: Option<(f32, Instant)>,
    /// Where the user is dragging the seek bar to.
    seek_value: Option<f32>,
    /// When the engine was last told about a new position.
    last_seek: Instant,
    /// Bumped on every move of the seek bar, to drop the stale trailing seeks.
    seek_generation: u64,
    /// Whether the speed menu is open (view-local).
    speed_open: bool,
    /// The row of the speed, sleep and EQ buttons: a click on it is not "outside" the options
    /// that float under it (see `quick_options`).
    quick_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// The left column of the sheet, to place the options under the buttons in it.
    left_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Whether the sleep menu is open (view-local).
    sleep_open: bool,
    /// Last stats snapshot for the Detalles tab (~2 Hz, only while visible).
    stats_cache: Option<play_audio::AudioStats>,
    stats_at: Instant,
}

impl NowPlaying {
    pub fn new(
        model: Entity<Model>,
        clock: Entity<Clock>,
        covers: Entity<CoverCache>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        cx.observe(&clock, |_, _, cx| cx.notify()).detach();
        cx.observe(&covers, |_, _, cx| cx.notify()).detach();
        let backdrop = cx.new(|cx| CoverBackdrop::new(model.clone(), cx));
        Self {
            model,
            clock,
            covers,
            backdrop,
            tab_generation: 0,
            screen: None,
            panel: Rc::new(Cell::new((0., 0.))),
            reading: None,
            seek_value: None,
            last_seek: Instant::now(),
            seek_generation: 0,
            speed_open: crate::dev::quick_options().0,
            quick_bounds: Rc::new(Cell::new(None)),
            left_bounds: Rc::new(Cell::new(None)),
            sleep_open: crate::dev::quick_options().1,
            stats_cache: None,
            stats_at: Instant::now() - std::time::Duration::from_secs(10),
        }
    }

    fn cover(
        &mut self,
        url: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<Arc<gpui::RenderImage>> {
        let peeked = { self.covers.read(cx).peek(url) };
        if peeked.is_some() {
            return peeked;
        }
        self.covers.update(cx, |covers, cx| {
            covers.image(url, cx);
        });
        None
    }

    /// Development hook (`ATIC_PLAY_OPEN=lyrics`): opens the sheet on the lyrics tab.
    pub fn show_lyrics(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |model, _| model.now_tab = 1);
        self.tab_generation += 1;
        cx.notify();
    }

    /// A move of the seek bar: the position follows the mouse (the bar and the lyrics both read
    /// `seek_value`, which only [`Self::commit_seek`] clears), but the engine only hears about it
    /// every 100 ms, and the last value is always sent.
    fn drag_seek(&mut self, value: f32, cx: &mut Context<Self>) {
        self.seek_value = Some(value);
        self.seek_generation += 1;
        let generation = self.seek_generation;
        let now = Instant::now();
        if now.duration_since(self.last_seek) >= SEEK_THROTTLE {
            self.last_seek = now;
            self.apply_seek(value, cx);
        }
        // Whatever the last move was, it reaches the engine a moment later.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEEK_THROTTLE).await;
            this.update(cx, |view, cx| {
                if view.seek_generation == generation {
                    view.commit_seek(cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The user let go of the seek bar: the engine gets the position right away.
    fn commit_seek(&mut self, cx: &mut Context<Self>) {
        let Some(value) = self.seek_value.take() else {
            return;
        };
        self.last_seek = Instant::now();
        self.apply_seek(value, cx);
        cx.notify();
    }

    fn apply_seek(&mut self, value: f32, cx: &mut Context<Self>) {
        let model = self.model.clone();
        model.update(cx, |model, cx| model.seek(value, cx));
    }

    /// The song's position, carried between the ticks of the clock (a bit more than ten a second)
    /// so what depends on it moves at the pace of the frames.
    fn song_position(&mut self, clock_secs: f32, playing: bool) -> f32 {
        let now = Instant::now();
        let reading = match self.reading {
            Some((value, at)) if (value - clock_secs).abs() < 1e-4 => (value, at),
            _ => (clock_secs, now),
        };
        self.reading = Some(reading);
        extrapolate(reading.0, now.duration_since(reading.1).as_secs_f32(), playing)
    }

    /// The size of the lyrics panel: what was measured while painting, or a guess from the
    /// window for the first frame.
    fn panel_size(&self, window: &Window) -> (f32, f32) {
        match self.panel.get() {
            (width, height) if width > 0. && height > 0. => (width, height),
            _ => {
                let sheet = f32::from(window.viewport_size().width).min(1000.);
                ((sheet - 48. - 364.).max(340.), 440.)
            }
        }
    }

    /// The user clicked (or pressed Enter on) a line: the song goes there, with a flash.
    fn seek_to_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let reduced = MotionSettings::get(cx).reduced;
        let now = clock(cx);
        let Some(screen) = self.screen.as_mut() else {
            return;
        };
        let Some(row) = screen.flow.rows().get(index) else {
            return;
        };
        let start = row.start;
        screen.last_frame = now;
        screen.flow.resume_follow(now, !reduced);
        if !reduced {
            screen.flash = Some((index, now));
        }
        self.model.update(cx, |model, cx| model.seek(start, cx));
        cx.notify();
    }

    /// The wheel or the trackpad moved over the lyrics: they leave the song and go where the
    /// user takes them, until he stops for a few seconds.
    fn scroll_lyrics(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let reduced = MotionSettings::get(cx).reduced;
        let now = clock(cx);
        let dy = f32::from(event.delta.pixel_delta(px(24.)).y);
        let Some(screen) = self.screen.as_mut() else {
            return;
        };
        screen.flow.scroll_by(-dy, now, !reduced);
        screen.last_frame = now;
        if !screen.watching {
            screen.watching = true;
            cx.spawn(async move |this, cx| {
                loop {
                    let wait = this
                        .update(cx, |view, cx| view.quiet_wait(cx))
                        .ok()
                        .flatten();
                    let Some(wait) = wait else {
                        break;
                    };
                    if wait <= 0. {
                        this.update(cx, |view, cx| view.follow_again(cx)).ok();
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_secs_f32(wait.max(0.05)))
                        .await;
                }
            })
            .detach();
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Seconds before the lyrics go back to the song; `None` when they are not scrolled by hand.
    fn quiet_wait(&mut self, cx: &mut Context<Self>) -> Option<f32> {
        let now = clock(cx);
        let screen = self.screen.as_mut()?;
        let wait = screen.flow.browse_wait(now);
        if wait.is_none() {
            screen.watching = false;
        }
        wait
    }

    /// Three quiet seconds went by: back to the line that is being sung.
    fn follow_again(&mut self, cx: &mut Context<Self>) {
        let reduced = MotionSettings::get(cx).reduced;
        let now = clock(cx);
        if let Some(screen) = self.screen.as_mut() {
            screen.watching = false;
            screen.last_frame = now;
            screen.flow.resume_follow(now, !reduced);
        }
        cx.notify();
    }

    fn lyrics(
        &mut self,
        s: &Scheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (state, playing) = {
            let model = self.model.read(cx);
            (model.lyrics.clone(), model.playing)
        };
        let content: AnyElement = match state {
            LyricsState::Idle | LyricsState::Loading => div()
                .flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .child(LoadingIndicator::new().size(px(20.)))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(s.on_surface_variant)
                        .child("Buscando la letra…"),
                )
                .into_any_element(),
            LyricsState::None => note(s, "Sin letra para esta canción.").into_any_element(),
            // The model already wrote the sentence for the reader.
            LyricsState::Failed(message) => note(s, message.as_ref()).into_any_element(),
            LyricsState::Ready(lyrics) => match &*lyrics {
                play_lyrics::Lyrics::Instrumental => {
                    note(s, "Es instrumental: no hay letra que cantar.").into_any_element()
                }
                play_lyrics::Lyrics::Plain(text) => self.plain_lyrics(text, s, window),
                play_lyrics::Lyrics::Synced(lines) => {
                    self.synced_lyrics(&lyrics, lines, playing, s, window, cx)
                }
            },
        };
        // The panel has no surface of its own: the lyrics float over the sheet and fade into it
        // at the top and at the bottom.
        let sheet = sheet_surface(s);
        let panel = self.panel.clone();
        // It fills the box its parent got from the sheet, whatever the lyrics are.
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, window, _| {
                        let size = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                        let before = panel.get();
                        if (size.0 - before.0).abs() >= 1. || (size.1 - before.1).abs() >= 1. {
                            panel.set(size);
                            // The rows are laid out for this size: draw them again.
                            window.request_animation_frame();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(content)
            .child(fade(sheet, true))
            .child(fade(sheet, false))
    }

    /// Lyrics without times: all the lines bright and at one size, in the same type as the
    /// synced ones, and an ordinary scroll.
    fn plain_lyrics(&self, text: &str, s: &Scheme, window: &Window) -> AnyElement {
        let (width, _) = self.panel_size(window);
        let typ = Type::for_width(width - 2. * LYRIC_PAD);
        // The blank lines of the text are the breaks between stanzas: keeping them as gaps is
        // what turns a wall of lines into something readable.
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(typ.stanza_gap))
            .px(px(LYRIC_PAD))
            .pt(px(8.))
            .pb(px(typ.stanza_gap))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(s.on_surface_variant)
                    .child("Letra sin sincronizar"),
            );
        let mut stanza: Vec<&str> = Vec::new();
        for line in text.lines().chain(std::iter::once("")) {
            if line.trim().is_empty() {
                if !stanza.is_empty() {
                    body = body.child(
                        div()
                            .text_size(px(typ.size))
                            .line_height(px(typ.line_height))
                            .font_weight(FontWeight::BOLD)
                            .text_color(alpha(s.on_surface, PLAIN_OPACITY))
                            .child(stanza.join("\n")),
                    );
                    stanza.clear();
                }
            } else {
                stanza.push(line.trim());
            }
        }
        body = body.child(lyrics_credit(s));
        div()
            .id("lyrics-plain")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    /// Synced lyrics: big lines that give way to the next one, the one being sung anchored near
    /// the top, the rest dimmer and a little smaller the farther they are. `lyrics_view::Flow`
    /// says where every row goes; this measures the text, paints the rows that are in view and
    /// asks for frames only while something moves.
    fn synced_lyrics(
        &mut self,
        lyrics: &Arc<play_lyrics::Lyrics>,
        lines: &[play_lyrics::Line],
        playing: bool,
        s: &Scheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let reduced = MotionSettings::get(cx).reduced;
        let now = clock(cx);
        let (panel_w, panel_h) = self.panel_size(window);
        let text_w = (panel_w - 2. * LYRIC_PAD).round().max(120.);
        let typ = Type::for_width(text_w);
        let clock_secs = self.clock.read(cx).position.max(0.);
        let offset_ms = self.model.read(cx).lyrics_offset_ms;
        // Held on the seek bar, the lyrics follow the hand and not the clock, which hears about
        // the seek at most ten times a second.
        let dragged = self.seek_value.map(|value| value.max(0.));
        let position = followed_position(self.song_position(clock_secs, playing), dragged, offset_ms);

        // The rows belong to one set of lyrics (told apart by the address of the shared `Arc`).
        let source = Arc::as_ptr(lyrics) as usize;
        if self.screen.as_ref().is_none_or(|screen| screen.source != source) {
            let rows = build_rows(lines);
            self.screen = (!rows.is_empty()).then(|| LyricsScreen::new(source, rows));
        }
        let Some(screen) = self.screen.as_mut() else {
            return note(s, "Sin letra para esta canción.").into_any_element();
        };

        // Back after being away (another tab, the sheet closed): the song may have moved on a
        // lot, and the rows should just be where it is, not travel there.
        if now - screen.last_frame > 0.4 && !screen.flow.is_browsing() {
            screen.flow.restart();
            screen.flash = None;
        }
        screen.last_frame = now;

        // The text is measured when the panel changes size, not on every frame.
        let key = (text_w as i32, typ.size as i32, panel_h.round() as i32);
        if screen.geometry != Some(key) {
            if screen.counts_for != Some((key.0, key.1)) {
                screen.counts = screen
                    .flow
                    .rows()
                    .iter()
                    .map(|row| match row.kind {
                        Kind::Line => wrapped_lines(window, &row.text, &typ, text_w),
                        Kind::Gap => 1,
                    })
                    .collect();
                screen.counts_for = Some((key.0, key.1));
            }
            let metrics = stack(screen.flow.rows(), &screen.counts, &typ);
            screen.flow.set_geometry(metrics, anchor_for(panel_h), panel_h);
            screen.geometry = Some(key);
        }

        let active = active_row(screen.flow.rows(), position);
        screen.flow.set_seeking(dragged.is_some());
        screen.flow.set_active(active, now, !reduced);
        if screen.flow.browse_due(now) {
            screen.flow.resume_follow(now, !reduced);
        }
        screen.flow.settle(now);
        if screen.flash.is_some_and(|(_, at)| now - at >= FLASH_SECS) {
            screen.flash = None;
        }

        let visible = screen.flow.visible(now, typ.line_height * 2.);
        let credit_y = screen.flow.credit_y(now);
        // A transition or a flash needs a frame after frame. The sweep of the words and the
        // breath of the dots only need a step now and then, and nothing at all once the line is
        // all lit or the song is paused.
        let moving = screen.flow.is_animating() || screen.flash.is_some();
        let tick_in = (!moving
            && playing
            && !reduced
            && paints_by_itself(screen.flow.rows(), active, position))
        .then(|| until_next_step(position, PAINT_HZ))
        // While the active line is all lit nothing paints by itself: wake exactly when the next
        // row starts so its sweep begins from the first letter, not from wherever the next
        // reading of the clock finds it.
        .or_else(|| {
            (!moving && playing && !reduced)
                .then(|| until_next_row(screen.flow.rows(), position))
                .flatten()
        });
        // What the song's position paints changes in steps of 1/60 s, which is as fast as it is seen.
        let paint_position = quantize_time(position, PAINT_HZ);
        // The sweep of the active line, monotonic while it sings: pausing freezes it where it
        // was, and a seek backwards snaps it to where the song is.
        let progress = {
            let rows = screen.flow.rows();
            let current = active.and_then(|index| rows.get(index));
            let target = current.map_or(0., |row| match row.kind {
                Kind::Line => sing_progress(row, paint_position),
                Kind::Gap => row_progress(row, paint_position),
            });
            // Only a line eases in; a gap (the dots) has no sweep to start from the first letter.
            let (since_start, window) = current.map_or((f32::MAX, 1.), |row| match row.kind {
                Kind::Line => (paint_position - row.start, row.sing_end - row.start),
                Kind::Gap => (f32::MAX, 1.),
            });
            screen.fill.update(active, paint_position, target, since_start, window)
        };
        let LyricsScreen {
            flow, focus, flash, ..
        } = screen;
        let rows = flow.rows();
        let heights = &flow.metrics().heights;
        let active = flow.active();

        let mut children: Vec<AnyElement> = Vec::with_capacity(visible.len() + 1);
        for (index, y, shown) in visible {
            let row = &rows[index];
            let height = heights[index];
            if row.kind == Kind::Gap {
                let is_active = active == Some(index);
                let fill = row_progress(row, paint_position);
                let slot = typ.size * 0.7;
                let mut dots = div()
                    .absolute()
                    .left(px(LYRIC_PAD + 2.))
                    .top(px(y))
                    .h(px(height))
                    .flex()
                    .items_center()
                    .gap(px(typ.size * 0.2));
                for dot in 0..3 {
                    // They breathe while the song plays (the breath comes from the position, so
                    // it stops with it) and fill up as the silence goes by.
                    let breathing = if is_active && !reduced {
                        breath(paint_position, dot)
                    } else {
                        0.
                    };
                    let diameter = typ.size * 0.42 * shown.scale * (1. + 0.2 * breathing);
                    let level = (0.3 + 0.7 * dot_fill(fill, dot)) * (0.85 + 0.15 * breathing);
                    dots = dots.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(slot))
                            .child(
                                div()
                                    .size(px(diameter))
                                    .rounded_full()
                                    .bg(alpha(s.on_surface, level * shown.opacity)),
                            ),
                    );
                }
                children.push(dots.into_any_element());
                continue;
            }

            let is_active = active == Some(index);
            // The text is the size of the row at full scale, shrunk by changing the size of the
            // letters (GPUI has no transform for text) and the width they wrap at with it, so a
            // line breaks at the same words at any scale. The size moves in quarter pixels, so
            // the shaped lines are reused from one frame to the next.
            let size = ((typ.size * shown.scale) * 4.).ceil() / 4.;
            let k = size / typ.size;
            // With reduced motion the active line shows at full brightness at once, with no sweep.
            let sung = is_active && !row.words.is_empty() && !reduced;
            // Words not sung yet stay at the level of the next line; the sung ones take the
            // row's own, which is what it grows to. When the row is still dim, both are one.
            let unsung = shown.opacity.min(NEXT_OPACITY);
            let text: AnyElement = if sung {
                // The wave: every letter melts from dim to bright as the front passes it, a
                // couple of letters wide, in reading order across wrapped lines.
                let edge = wave_edge(&row.text);
                let highlights = split_chars(&row.text, &row.words)
                    .iter()
                    .map(|letter| {
                        let bright = char_fill(letter.at, progress, edge);
                        let level = letter_level(shown.opacity, bright);
                        (
                            letter.bytes.clone(),
                            HighlightStyle {
                                color: Some(alpha(s.on_surface, level)),
                                ..Default::default()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                StyledText::new(SharedString::from(row.text.clone()))
                    .with_highlights(highlights)
                    .into_any_element()
            } else {
                SharedString::from(row.text.clone()).into_any_element()
            };
            let text = div()
                .w(px(text_w * k * 1.005))
                .text_size(px(size))
                .line_height(px(typ.line_height * k))
                .font_weight(FontWeight::BOLD)
                .text_color(alpha(s.on_surface, if sung { unsung } else { shown.opacity }))
                .child(text);

            let handle = focus
                .entry(index)
                .or_insert_with(|| cx.focus_handle())
                .clone();
            let focused = handle.is_focused(window);
            let flash_level = flash.and_then(|(at_row, at)| {
                (at_row == index).then(|| {
                    let left = 1. - ((now - at) / FLASH_SECS).clamp(0., 1.);
                    FLASH_OPACITY * left * left
                })
            });
            let row_el = div()
                .id(("lyric-row", index))
                .absolute()
                .top(px(y))
                .left_0()
                .w(px(panel_w))
                .h(px(height))
                .px(px(LYRIC_PAD))
                .rounded(corner::L)
                .cursor_pointer()
                .hover({
                    let hover = alpha(s.on_surface, 0.07);
                    move |style| style.bg(hover)
                })
                .when_some(flash_level, |d, level| d.bg(alpha(s.on_surface, level)))
                .track_focus(&handle)
                .tab_index(0)
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    // A click is not a way to move through the lines with the keyboard: the
                    // ring is for Tab, so the mouse leaves no focus behind.
                    window.blur();
                    view.seek_to_row(index, cx);
                }))
                .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                    let key = event.keystroke.key.as_str();
                    if key != "enter" && key != "space" {
                        return;
                    }
                    // Stopping here matters: Espacio is also the play/pause key of the window, so
                    // without this the focused row would both seek and toggle playback.
                    cx.stop_propagation();
                    view.seek_to_row(index, cx);
                }))
                .child(text)
                .when(focused, |d| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(corner::L)
                            .border_2()
                            .border_color(s.primary),
                    )
                });
            children.push(row_el.into_any_element());
        }
        if let Some(y) = credit_y {
            children.push(
                div()
                    .absolute()
                    .left(px(LYRIC_PAD))
                    .top(px(y))
                    .text_size(px(11.))
                    .text_color(alpha(s.on_surface_variant, 0.7))
                    .child("Letra de LRCLIB")
                    .into_any_element(),
            );
        }

        if moving {
            window.request_animation_frame();
        }

        if let Some(wait) = tick_in {
            self.draw_again_in(wait, cx);
        }

        div()
            .id("lyrics-synced")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .on_scroll_wheel(cx.listener(|view, event: &ScrollWheelEvent, _, cx| {
                view.scroll_lyrics(event, cx);
            }))
            .children(children)
            .into_any_element()
    }

    /// Draws the lyrics again in `wait` seconds (one timer at a time).
    fn draw_again_in(&mut self, wait: f32, cx: &mut Context<Self>) {
        let Some(screen) = self.screen.as_mut() else {
            return;
        };
        if screen.ticking {
            return;
        }
        screen.ticking = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs_f32(wait))
                .await;
            this.update(cx, |view, cx| {
                if let Some(screen) = view.screen.as_mut() {
                    screen.ticking = false;
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl NowPlaying {
    /// "Detalles técnicos": what the engine is doing, in Spanish. The snapshot is taken at most
    /// every half second and only while this tab shows: nothing of it is built when closed.
    fn tech_panel(
        &mut self,
        s: &gpui_m3::Scheme,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now = Instant::now();
        if now.duration_since(self.stats_at).as_secs_f32() >= 0.5 {
            let stats = self.model.read(cx).audio.stats();
            self.stats_cache = stats;
            self.stats_at = now;
        }
        let (skip_enabled, skip_text) = {
            let m = self.model.read(cx);
            let skip = m.skip_silence;
            let text = format!(
                "{} dB · {} ms",
                skip.threshold_db as i32,
                skip.min_ms
            )
            .replace('-', "−");
            (skip.enabled, text)
        };
        let rows = self
            .stats_cache
            .clone()
            .map(|stats| crate::tech::tech_rows(&stats, skip_enabled, &skip_text))
            .unwrap_or_default();
        let body: AnyElement = if rows.is_empty() {
            div()
                .text_size(px(13.))
                .text_color(s.on_surface_variant)
                .child("Sin datos todavía: reproduce una canción y vuelve aquí.")
                .into_any_element()
        } else {
            let mut list = div().flex().flex_col().gap(px(4.));
            for row in &rows {
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .text_size(text::LABEL)
                                .text_color(s.on_surface_variant)
                                .child(row.label.clone()),
                        )
                        .child(
                            div()
                                .font(tabular(FontWeight::NORMAL))
                                .text_size(text::LABEL)
                                .text_color(s.on_surface)
                                .child(row.value.clone()),
                        ),
                );
            }
            list.into_any_element()
        };
        let copy_text = crate::tech::tech_text(&rows);
        let model = self.model.clone();
        Card::plain()
            .bg(s.surface_container)
            .radius(px(24.))
            .padding(px(16.))
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().type_emphasized(TITLE_MEDIUM).child("Detalles técnicos"))
                    .child(
                        gpui_m3::Button::new("tech-copy", "Copiar")
                            .text()
                            .icon("copy")
                            .disabled(rows.is_empty())
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                model.update(cx, |model, cx| {
                                    model.say("Detalles copiados", cx)
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .id("tech-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
    }
}

impl Render for NowPlaying {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.covers.update(cx, |covers, _| covers.take_dropped()) {
            let _ = window.drop_image(image);
        }
        let s = *Theme::of(cx);
        let (track, playing, loading, volume, shuffle, repeat, dark, queue, badge) = {
            let model = self.model.read(cx);
            (
                model.current.clone(),
                model.playing,
                model.loading_audio,
                model.volume,
                model.shuffle,
                model.repeat,
                model.dark,
                model.queue.iter().take(6).cloned().collect::<Vec<Track>>(),
                model.quality_badge(),
            )
        };
        let queue_len = self.model.read(cx).queue.len();
        let (position, duration) = {
            let clock = self.clock.read(cx);
            (clock.position, clock.duration)
        };
        let model = self.model.clone();
        let duration = if duration > 0. {
            duration
        } else {
            track.as_ref().map_or(0., Track::secs)
        };
        // While the user drags the bar, the position is the one under the mouse.
        let position = self.seek_value.unwrap_or(position).min(duration.max(0.5));
        let has_track = track.is_some();

        let artwork = match &track {
            Some(track) => art(
                &track.id,
                self.cover(track.thumbnail.as_deref(), cx),
                176.,
                88.,
                dark,
            ),
            None => art("silence", None, 176., 88., dark),
        };
        let title = track
            .as_ref()
            .map_or_else(|| "Sin canción".to_string(), |t| t.title.clone());
        let subtitle = track.as_ref().map_or_else(
            || "Elige una canción para empezar".to_string(),
            Track::subtitle,
        );

        let stage = div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .w_full()
            .h(px(206.))
            .child(
                AnyView::from(self.backdrop.clone())
                    .cached(StyleRefinement::default().size(px(206.))),
            )
            .child(div().absolute().child(artwork));

        // One line each, cut with an ellipsis at the edge of the column (see `ellipsis`): `min_w_0`
        // all the way up, since a flex child never shrinks below its content otherwise, and the
        // heart and the badge keep their size, so a long title or a long "artist · album" never
        // reaches the lyrics.
        let title_block = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .pt(px(10.))
            .child(
                div()
                    .id("now-title")
                    .w_full()
                    .min_w_0()
                    .type_emphasized(HEADLINE_SMALL)
                    .tooltip(Tooltip::text(title.clone()))
                    .child(ellipsis::carousel("now-title", title).fade(sheet_surface(&s))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("now-subtitle")
                            .flex_shrink()
                            .min_w_0()
                            .type_style(BODY_MEDIUM)
                            .text_color(s.on_surface_variant)
                            .tooltip(Tooltip::text(subtitle.clone()))
                            .child(ellipsis::carousel("now-subtitle", subtitle).fade(sheet_surface(&s))),
                    )
                    .children(
                        badge
                            .as_ref()
                            .map(|badge| crate::badge::chip("now-quality", badge)),
                    ),
            );

        // The heart of the song that is playing: right there, next to its name.
        let title_row = div()
            .flex()
            .items_start()
            .gap(px(8.))
            .w_full()
            .min_w_0()
            .child(div().flex_1().min_w_0().overflow_hidden().child(title_block))
            .child(
                div().flex_none().child(crate::library::heart(
                    &model,
                    track.as_ref(),
                    "now-like",
                    40.,
                    cx,
                )),
            );

        let seek = div()
            .id("now-seek-box")
            .flex()
            .flex_col()
            .pt(px(4.))
            .on_mouse_up(MouseButton::Left, {
                let now = cx.entity();
                move |_, _, cx| {
                    now.update(cx, |view, cx| view.commit_seek(cx));
                }
            })
            .child(
                Slider::new("now-seek", position, 0.0..=duration.max(0.5))
                    .disabled(!has_track)
                    // The wave only moves while the song plays; paused it lies flat.
                    .wavy(if playing { WavyProgress::DEFAULT_AMPLITUDE } else { 0. })
                    .width(px(340.))
                    .on_change({
                        let now = cx.entity();
                        move |value, _, cx| {
                            now.update(cx, |view, cx| view.drag_seek(value, cx));
                        }
                    }),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_size(px(12.))
                    .text_color(s.on_surface_variant)
                    .child(time_label(position, false))
                    .child(duration_label(duration, true)),
            );

        let transport = div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .pt(px(8.))
            .child(
                IconButton::new("now-shuffle", icon("shuffle"))
                    .selected(shuffle)
                    .size(px(44.))
                    .disabled(!has_track)
                    .tooltip(if shuffle {
                        "Aleatorio activo"
                    } else {
                        "Aleatorio"
                    })
                    .on_click(crate::model::click(&model, |model, cx| {
                        model.toggle_shuffle(cx)
                    })),
            )
            .child(
                IconButton::new("now-prev", icon("previous"))
                    .size(px(44.))
                    .disabled(!has_track)
                    .tooltip("Anterior")
                    .on_click(crate::model::click(&model, |model, cx| model.previous(cx))),
            )
            .child(play_button("now", playing, loading, &model, window, cx))
            .child(
                IconButton::new("now-next", icon("next"))
                    .size(px(44.))
                    .disabled(!has_track)
                    .tooltip("Siguiente")
                    .on_click(crate::model::click(&model, |model, cx| model.next(cx))),
            )
            .child(
                IconButton::new(
                    "now-repeat",
                    icon(if repeat == RepeatMode::One {
                        "repeat-one"
                    } else {
                        "repeat"
                    }),
                )
                .selected(repeat != RepeatMode::Off)
                .size(px(44.))
                .disabled(!has_track)
                .tooltip(match repeat {
                    RepeatMode::Off => "Repetir",
                    RepeatMode::All => "Repetiendo todo",
                    RepeatMode::One => "Repetiendo una",
                })
                .on_click(crate::model::click(&model, |model, cx| {
                    model.cycle_repeat(cx)
                })),
            );

        let volume_row = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .pt(px(10.))
            .child(volume_icon(volume, &s))
            .child(
                Slider::new("now-volume", volume, 0.0..=100.)
                    .size(SliderSize::S)
                    .width(px(180.))
                    .on_change(crate::model::change_volume(&model)),
            );

        // Speed, sleep timer and EQ under the transport. The menus are view-local: they
        // only change what this sheet shows.
        let (speed, sleep_active, sleep_text, sleep_kind, _tech_open) = {
            let m = self.model.read(cx);
            (
                m.speed,
                m.sleep.is_active(),
                m.sleep.remaining_text(),
                m.sleep.kind.clone(),
                m.tech_open,
            )
        };
        let view = cx.entity();
        // Speed and the sleep timer as one connected group (M3 Expressive): they open
        // their options under it, so they read as pressed while those are showing. EQ opens
        // a dialog instead of a pressed state, so it is a separate tonal button.
        let quick = {
            let view = view.clone();
            let open = [self.speed_open, self.sleep_open];
            let mut speed_item = ButtonGroupItem::label(crate::playback::speed_label(speed)).disabled(!has_track);
            // A tip would sit on top of the options that open right under the buttons.
            if !self.speed_open {
                speed_item = speed_item.tooltip("Velocidad");
            }
            let mut sleep_item = ButtonGroupItem::label(if sleep_active {
                format!("En {sleep_text}")
            } else {
                "Apagado".to_string()
            })
            .with_icon("moon")
            .disabled(!has_track);
            if !self.sleep_open {
                sleep_item = sleep_item.tooltip(if sleep_active {
                    format!("Temporizador: {sleep_text}")
                } else {
                    "Temporizador de apagado".to_string()
                });
            }
            ButtonGroup::new("now-quick", [speed_item, sleep_item])
                .connected()
                .tonal()
                .size(M3ButtonSize::Xs)
                .selected_many(open)
                .on_change_many(move |next, _, cx| {
                    let Some(index) = (0..2).find(|&i| next.get(i).copied().unwrap_or(false) != open[i]) else {
                        return;
                    };
                    match index {
                        0 => view.update(cx, |view, cx| {
                            view.speed_open = !view.speed_open;
                            view.sleep_open = false;
                            cx.notify();
                        }),
                        _ => view.update(cx, |view, cx| {
                            view.sleep_open = !view.sleep_open;
                            view.speed_open = false;
                            cx.notify();
                        }),
                    }
                })
        };
        let eq = {
            let eq_model = self.model.clone();
            let view = view.clone();
            Button::new("now-eq", "EQ")
                .tonal()
                .m3_size(M3ButtonSize::Xs)
                .icon("gauge")
                .tooltip("Ecualizador")
                .on_click(move |_, _, cx| {
                    view.update(cx, |view, cx| {
                        view.speed_open = false;
                        view.sleep_open = false;
                        cx.notify();
                    });
                    eq_model.update(cx, |model, cx| {
                        model.dialogs.eq_open = true;
                        cx.notify();
                    })
                })
        };
        let quick_bounds = self.quick_bounds.clone();
        let extra = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(8.))
            .pt(px(8.))
            // Where the buttons are, to tell a click on them from a click outside the options.
            .child(div().absolute().inset(px(0.)).child(canvas(
                move |here, _, _| {
                    quick_bounds.set(Some(here));
                },
                |_, _, _, _| {},
            ).size_full()))
            .child(quick)
            .child(eq);
        // The options float under the buttons over the sheet, as chips that wrap: opening them
        // in the column pushed the volume and the queue count down and up on every press.
        let options_row = || div().flex().flex_wrap().items_center().gap(px(6.)).w_full();
        let quick_options = |row: gpui::Div| -> AnyElement {
            let view = view.clone();
            let bounds = self.quick_bounds.clone();
            // Not anchored: an anchored popover is drawn deferred, and the sheet is already.
            Popover::new("now-quick-popover")
                .direction(PopDirection::Down)
                .width(px(320.))
                .padding(px(10.))
                .radius(corner::L)
                .gap(px(6.))
                .on_dismiss(move |_, window, cx| {
                    // A press on the buttons themselves toggles the options on its own.
                    if bounds.get().is_some_and(|bounds| bounds.contains(&window.mouse_position())) {
                        return;
                    }
                    view.update(cx, |view, cx| {
                        if view.speed_open || view.sleep_open {
                            view.speed_open = false;
                            view.sleep_open = false;
                            cx.notify();
                        }
                    });
                })
                .child(row)
                .into_any_element()
        };
        let mut options: Option<AnyElement> = None;
        if self.speed_open {
            let mut row = options_row();
            for step in crate::playback::SPEED_STEPS {
                let model = self.model.clone();
                let view = view.clone();
                row = row.child(
                    Chip::new(
                        SharedString::from(format!("now-speed-{step}")),
                        crate::playback::speed_label(step),
                    )
                    .size(ChipSize::Small)
                    .filter((step - speed).abs() < 1e-6)
                    .muted(!has_track)
                    .inert(!has_track)
                    .on_click(move |_, _, cx| {
                        let view = view.clone();
                        model.update(cx, |model, cx| model.set_speed(step, cx));
                        view.update(cx, |view, cx| {
                            view.speed_open = false;
                            cx.notify();
                        });
                    }),
                );
            }
            options = Some(quick_options(row));
        }
        if self.sleep_open {
            let mut row = options_row();
            for minutes in [15u32, 30, 45, 60, 90] {
                let model = self.model.clone();
                let view = view.clone();
                let active = sleep_kind == Some(SleepKind::Minutes(minutes));
                row = row.child(
                    Chip::new(
                        SharedString::from(format!("now-sleep-{minutes}")),
                        format!("{minutes} min"),
                    )
                    .size(ChipSize::Small)
                    .filter(active)
                    .muted(!has_track)
                    .inert(!has_track)
                    .on_click(move |_, _, cx| {
                        let view = view.clone();
                        model.update(cx, |model, cx| model.set_sleep_minutes(minutes, cx));
                        view.update(cx, |view, cx| {
                            view.sleep_open = false;
                            cx.notify();
                        });
                    }),
                );
            }
            {
                let model = self.model.clone();
                let view = view.clone();
                row = row.child(
                    Chip::new("now-sleep-track", "Al terminar")
                        .size(ChipSize::Small)
                        .filter(matches!(sleep_kind, Some(SleepKind::EndOfTrack { .. })))
                        .muted(!has_track)
                        .inert(!has_track)
                        .on_click(move |_, _, cx| {
                            let view = view.clone();
                            model.update(cx, |model, cx| model.set_sleep_end_of_track(cx));
                            view.update(cx, |view, cx| {
                                view.sleep_open = false;
                                cx.notify();
                            });
                        }),
                );
            }
            if sleep_active {
                let model = self.model.clone();
                let view = view.clone();
                row = row.child(
                    Button::new("now-sleep-off", "Desactivar")
                        .text()
                        .on_click(move |_, _, cx| {
                            let view = view.clone();
                            model.update(cx, |model, cx| model.cancel_sleep(cx));
                            view.update(cx, |view, cx| {
                                view.sleep_open = false;
                                cx.notify();
                            });
                        }),
                );
            }
            options = Some(quick_options(row));
        }
        // Where the options go: right under the buttons, over what follows (the volume and the
        // queue count), so opening them moves nothing. Last in the column to paint above it.
        let options_top = match (self.quick_bounds.get(), self.left_bounds.get()) {
            (Some(quick), Some(left)) => f32::from(quick.bottom() - left.top()) + 4.,
            _ => 96.,
        };
        let left_bounds = self.left_bounds.clone();
        let left = div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(340.))
            .child(div().absolute().inset(px(0.)).child(canvas(
                move |here, _, _| {
                    left_bounds.set(Some(here));
                },
                |_, _, _, _| {},
            ).size_full()))
            .child(stage)
            .child(title_row)
            .child(seek)
            .child(transport)
            .child(extra)
            .child(volume_row)
            .child(
                div()
                    .pt(px(6.))
                    .text_size(px(12.))
                    .text_color(s.on_surface_variant)
                    .child(format!("{queue_len} en la cola")),
            )
            .children(options.map(|options| {
                div().absolute().top(px(options_top)).left(px(0.)).child(options)
            }));

        let now_tab = self.model.read(cx).now_tab.min(2);
        let tabs = SegmentedButtons::new(
            "now-tabs",
            [
                Segment::label("Ahora"),
                Segment::label("Letra"),
                Segment::label("Detalles"),
            ],
            now_tab,
        )
        .sliding(true)
        .on_change(cx.processor(|view, index: usize, _, cx| {
            view.model.update(cx, |model, _| model.now_tab = index);
            view.tab_generation += 1;
            cx.notify();
        }));

        // The tab change: the panel that arrives fades in and comes from above.
        let change = replay("now-tab", self.tab_generation, CALM_SECS, window, cx);
        let (_, arrive) = split_transition(change);

        // On the lyrics tab, the two small buttons that move the lyrics earlier or later (the
        // delay of Bluetooth headphones, for one): the toast says where they are.
        let offset_ms = self.model.read(cx).lyrics_offset_ms;
        let nudge = (now_tab == 1).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                // A tonal pill, the way M3 groups a value with its steppers.
                .h(px(36.))
                .px(px(2.))
                .rounded_full()
                .bg(s.surface_container_high)
                .child(
                    IconButton::new("lyrics-later", icon("minus"))
                        .size(px(32.))
                        .tooltip("Atrasar la letra 0,05 s")
                        .on_click(crate::model::click(&model, |model, cx| {
                            model.nudge_lyrics_offset(-1, cx)
                        })),
                )
                // The toast sits under the sheet, so the value is also shown right here.
                .child(
                    div()
                        .w(px(52.))
                        .text_center()
                        .font(tabular(FontWeight::NORMAL))
                        .text_size(px(12.))
                        .text_color(s.on_surface_variant)
                        .child(crate::lyrics_view::offset_text(offset_ms)),
                )
                .child(
                    IconButton::new("lyrics-earlier", "plus")
                        .size(px(32.))
                        .tooltip("Adelantar la letra 0,05 s")
                        .on_click(crate::model::click(&model, |model, cx| {
                            model.nudge_lyrics_offset(1, cx)
                        })),
                )
        });

        let right = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(tabs))
                    .children(nudge),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .opacity(arrive)
                    .top(px(-6. * (1. - arrive)))
                    .child(if now_tab == 1 {
                        self.lyrics(&s, window, cx).into_any_element()
                    } else if now_tab == 2 {
                        self.tech_panel(&s, window, cx).into_any_element()
                    } else {
                        let mut next = div().flex().flex_col().gap(px(2.));
                        for (index, track) in queue.iter().enumerate() {
                            let m = model.clone();
                            let image = self.cover(track.thumbnail.as_deref(), cx);
                            next = next.child(
                                ListItem::new(("next", index), track.title.clone())
                                    .subtitle(track.artist.clone())
                                    .leading(art(&track.id, image, 36., 8., dark))
                                    .trailing(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(duration_label(track.secs(), true))
                                            .child(crate::dialogs::song_menu_button(
                                                &model,
                                                track.clone(),
                                                SharedString::from(format!("next-menu-{index}")),
                                            )),
                                    )
                                    .on_click(move |_, _, cx| {
                                        m.update(cx, |model, cx| model.play_queue_item(index, cx))
                                    }),
                            );
                        }
                        let body = if queue.is_empty() {
                            note(&s, "No hay nada más en la cola.").into_any_element()
                        } else {
                            next.into_any_element()
                        };
                        Card::plain()
                            .bg(s.surface_container)
                            .radius(px(24.))
                            .padding(px(16.))
                            .gap(px(10.))
                            .child(div().type_emphasized(TITLE_MEDIUM).child("A continuación"))
                            .child(body)
                            .into_any_element()
                    }),
            );

        div().flex().gap(px(24.)).w_full().child(left).child(right)
    }
}

/// The play/pause button: one filled button whose glyph swaps play/pause with a crossfade,
/// morphing between circle and squircle as an M3 Expressive toggle, with the spinner taking
/// its place while the audio loads. Everything lives in the same box, so nothing around it
/// moves.
fn play_button(
    prefix: &'static str,
    playing: bool,
    loading: bool,
    model: &Entity<Model>,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let icon_id: SharedString = format!("{prefix}-icon").into();
    let load_id: SharedString = format!("{prefix}-load").into();
    let icon_p = animate_f32(icon_id, CALM, if playing { 1. } else { 0. }, window, cx);
    let load_p = animate_f32(load_id, CALM, if loading { 1. } else { 0. }, window, cx);
    let s = *Theme::of(cx);
    let label = if playing { "Pausar" } else { "Reproducir" };
    // The glyph the button shows (the new state) and the one it replaces, fading out over it:
    // a single button, so a single tooltip and no duplicate tab stop.
    let (glyph, ghost) = if playing {
        ("pause", "play")
    } else {
        ("play", "pause")
    };
    let ghost_p = (if playing { 1. } else { 0. } - icon_p).abs() * (1. - load_p);
    div()
        .id(SharedString::from(format!("{prefix}-box")))
        .relative()
        .size(px(56.))
        .cursor_pointer()
        .on_click(crate::model::click(model, |model, cx| {
            model.toggle_play(cx)
        }))
        .child(
            IconButton::new(
                SharedString::from(format!("{prefix}-playpause")),
                icon(glyph),
            )
            .filled()
            .m3_size(M3ButtonSize::M)
            .selected(playing)
            .tooltip(label),
        )
        // Only mounted mid-swap: the ghost repaints while it fades, never at rest.
        .when(ghost_p > 0.01, |d| {
            d.child(
                div()
                    .absolute()
                    .size(px(56.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(ghost_p)
                    .child(
                        Icon::new(icon(ghost))
                            .size(px(24.))
                            .color(if playing { s.on_primary } else { s.primary }),
                    ),
            )
        })
        // Only mounted while it shows: the spinner repaints at 30 fps, so keeping it
        // around invisible would redraw the bar even with nothing loading.
        .when(load_p > 0.01, |d| {
            d.child(
                div()
                    .absolute()
                    .size(px(56.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(load_p)
                    .child(LoadingIndicator::new().size(px(24.))),
            )
        })
}

/// The groove of a progress bar: visible even in the light theme, with the part already played.
fn progress_track(fraction: f32, s: &Scheme) -> impl IntoElement {
    div()
        .relative()
        .h(px(12.))
        .w_full()
        .child(
            div()
                .absolute()
                .top(px(4.))
                .h(px(4.))
                .w_full()
                .rounded(px(2.))
                .bg(s.outline_variant),
        )
        .child(
            div()
                .absolute()
                .top(px(4.))
                .h(px(4.))
                .w(relative(fraction.clamp(0., 1.)))
                .rounded(px(2.))
                .bg(s.primary),
        )
}

/// A clock with tabular figures, so the numbers do not dance while they change.
fn time_label(secs: f32, right: bool) -> impl IntoElement {
    div()
        .w(px(38.))
        .font(tabular(FontWeight::NORMAL))
        .text_size(px(12.))
        .when(right, |d| d.text_right())
        .child(clock_text(secs.max(0.)))
}

/// The total time of a song: a dash while it is not known yet.
fn duration_label(secs: f32, right: bool) -> impl IntoElement {
    div()
        .w(px(38.))
        .font(tabular(FontWeight::NORMAL))
        .text_size(px(12.))
        .when(right, |d| d.text_right())
        .child(if secs > 0. {
            clock_text(secs)
        } else {
            "—:—".to_string()
        })
}

/// The font of the clocks: the same width for every digit.
pub(crate) fn tabular(weight: FontWeight) -> Font {
    Font {
        family: gpui_m3::theme::FONT_FAMILY.into(),
        features: FontFeatures(Arc::new(vec![("tnum".into(), 1)])),
        fallbacks: None,
        weight,
        style: FontStyle::Normal,
    }
}

/// The name of the volume icon, according to how loud it is.
fn volume_icon_name(volume: f32) -> &'static str {
    if volume <= 0. {
        "volume-off"
    } else if volume < 55. {
        "volume-low"
    } else {
        "volume"
    }
}

/// The volume icon, in the muted color of the scheme.
fn volume_icon(volume: f32, s: &Scheme) -> impl IntoElement {
    Icon::new(icon(volume_icon_name(volume)))
        .size(px(20.))
        .color(s.on_surface_variant)
}

/// The two halves of a timed transition: what leaves and what arrives.
fn split_transition(t: Option<f32>) -> (f32, f32) {
    let Some(t) = t else {
        return (1., 1.);
    };
    let p = (t / CALM_SECS).clamp(0., 1.);
    let ease = calm_ease();
    (
        ease((p / CALM_SPLIT).min(1.)),
        ease(((p - CALM_SPLIT) / (1. - CALM_SPLIT)).max(0.)),
    )
}

/// A band that fades the lyrics into the sheet, at the top or at the bottom (the bottom one is
/// taller: the lines that are still to come melt away slowly).
fn fade(color: Hsla, top: bool) -> impl IntoElement {
    // The gradient always points down: at the top it goes from the sheet color to nothing, at
    // the bottom from nothing to the sheet color.
    let (from, to) = if top {
        (color, alpha(color, 0.))
    } else {
        (alpha(color, 0.), color)
    };
    div()
        .absolute()
        .left_0()
        .right_0()
        .h(px(if top { 56. } else { 96. }))
        .when(top, |d| d.top_0())
        .when(!top, |d| d.bottom_0())
        .bg(linear_gradient(
            180.,
            linear_color_stop(from, 0.),
            linear_color_stop(to, 1.),
        ))
}

/// Where the lyrics come from, under them and out of the way.
fn lyrics_credit(s: &Scheme) -> impl IntoElement {
    div()
        .pt(px(20.))
        .text_size(px(11.))
        .text_color(alpha(s.on_surface_variant, 0.7))
        .child("Letra de LRCLIB")
}

fn note(s: &Scheme, text: &str) -> impl IntoElement {
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .text_size(text::BODY)
        .text_color(s.on_surface_variant)
        .child(text.to_string())
}
