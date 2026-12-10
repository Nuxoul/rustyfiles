//! The convert ring (the converter's step 1c, Filee-style): while files are dragged inside rustyfiles and the pointer rests over the
//! empty part of the folder they come from (where a drop would do nothing), the target formats bloom around the pointer. Letting go
//! on one converts the files to it; letting go in the middle, or leaving the ring, does nothing and the drag goes on as before.
//!
//! The rows are the right-click menu's "Dönüştür" submenu (`ctx_menu::convert_rows`), so the ring and the menu always offer the same
//! things and run the same work. This file is the ring's geometry (where each chip sits, which one the pointer is on) and its look;
//! `FolderView` decides when it opens and what a drop does.

use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::*;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::Icon;

use crate::fluent_menu::{Item, Run, Sub};
use crate::theme::Palette;

/// How long the pointer rests before the ring opens.
pub const DWELL: Duration = Duration::from_millis(420);
/// How far the pointer may drift while it "rests".
pub const STILL_PX: f32 = 6.0;
/// Inside this distance from the centre nothing is chosen (letting go there cancels).
const DEAD_R: f32 = 30.0;
/// The bloom's length, and each chip's lag behind the one before it.
const OPEN_MS: u64 = 320;
const STAGGER_MS: f32 = 22.0;

/// At most this many chips: more would crowd the circle (a picture has about a dozen targets).
pub const MAX_TARGETS: usize = 14;
/// How long without a drag event before an open ring closes (Esc ended the drag, or it left the window). Windows repeats the
/// drag-over event while the pointer rests, so a resting pointer keeps it open.
pub const QUIET: Duration = Duration::from_millis(300);

/// Whether a ring is open in some list: the other drop targets leave the drop effect to it meanwhile (`show_drop_effect`).
static OPEN: AtomicBool = AtomicBool::new(false);

pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

/// A list's ring during one drag: the resting point being timed, the dragged files (taken once per drag) and the open ring.
#[derive(Default)]
pub struct RingState {
    pub open: Option<Ring>,
    /// How many files the open ring converts (shown in its middle).
    pub count: usize,
    /// Where the pointer is resting (list coordinates) and the timer's number.
    pub rest: Option<(Point<Pixels>, u64)>,
    pub serial: u64,
    /// The dragged files, and whether they all come from the list's folder.
    pub paths: Option<(Rc<Vec<PathBuf>>, bool)>,
    /// When a drag event last reached the list.
    pub seen: Option<Instant>,
}

impl RingState {
    /// Ends the drag's ring (a drop, or the drag left): what was open, if anything.
    pub fn end(&mut self) -> Option<Ring> {
        self.rest = None;
        self.paths = None;
        self.seen = None;
        if self.open.is_some() {
            OPEN.store(false, Ordering::Relaxed);
        }
        self.open.take()
    }

    pub fn show(&mut self, ring: Ring, count: usize) {
        OPEN.store(true, Ordering::Relaxed);
        self.count = count;
        self.open = Some(ring);
    }
}

/// Whether `a` and `b` are close enough to call the pointer still.
pub fn still(a: Point<Pixels>, b: Point<Pixels>) -> bool {
    let (dx, dy) = (f32::from(a.x - b.x), f32::from(a.y - b.y));
    dx * dx + dy * dy <= STILL_PX * STILL_PX
}

/// One target: its label and the work it starts (the menu row's own).
#[derive(Clone)]
pub struct Target {
    pub label: SharedString,
    pub run: Run,
}

/// An open ring: its centre (in the list's own coordinates), its targets, the one under the pointer.
pub struct Ring {
    pub center: Point<Pixels>,
    pub targets: Vec<Target>,
    pub hot: Option<usize>,
    pub serial: u64,
    pub opened: Instant,
}

/// The menu's rows that can be a target: enabled actions (the hint rows and separators are not).
pub fn targets_of(rows: Vec<Item>) -> Vec<Target> {
    let mut out = Vec::new();
    for row in rows {
        match row {
            Item::Action { label, enabled: true, run, .. } => out.push(Target { label, run }),
            // (a submenu inside the Convert menu: its own rows join the ring)
            Item::Sub { items: Sub::Items(items), .. } => out.extend(targets_of(items.to_vec())),
            _ => {}
        }
    }
    out
}

/// The ring's radius for `n` chips: room for every chip on the circle, between 84 and 150.
pub fn radius(n: usize) -> f32 {
    (n as f32 * 70.0 / TAU).clamp(84.0, 150.0)
}

/// The angle of chip `i` of `n` (radians, 0 = right, growing clockwise on the screen), the first at the top.
pub fn angle(i: usize, n: usize) -> f32 {
    -PI / 2.0 + i as f32 * TAU / n.max(1) as f32
}

/// What the pointer at `(dx, dy)` from the centre means: `Some(Some(i))` on chip `i`, `Some(None)` in the middle (nothing chosen),
/// `None` outside the ring (it closes and the drag goes on).
pub fn hit(dx: f32, dy: f32, n: usize) -> Option<Option<usize>> {
    let d = (dx * dx + dy * dy).sqrt();
    if d < DEAD_R || n == 0 {
        return Some(None);
    }
    if d > radius(n) + 64.0 {
        return None;
    }
    let a = dy.atan2(dx);
    let step = TAU / n as f32;
    // the nearest chip by angle
    let from_first = (a - angle(0, n)).rem_euclid(TAU);
    Some(Some(((from_first / step).round() as usize) % n))
}

/// The bloom's curve: a quick rise that overshoots a little and settles (a soft back-out).
fn ease_out_back(t: f32) -> f32 {
    let c1 = 1.25;
    let c3 = c1 + 1.0;
    let x = t - 1.0;
    1.0 + c3 * x * x * x + c1 * x * x
}

impl Ring {
    /// The ring drawn over the list: a faint circle, the chips around it, a disc in the middle. Animated as it opens unless
    /// animations are off (Settings > Appearance, or Windows' own switch).
    pub fn render(&self, p: &Palette, count: usize) -> AnyElement {
        let n = self.targets.len();
        let r = radius(n);
        let (cx_, cy_) = (f32::from(self.center.x), f32::from(self.center.y));
        let animate = crate::settings::animations();
        let since = self.opened.elapsed().as_millis() as f32;
        let accent = p.accent;
        let hot = self.hot;
        let chip = |i: usize, t: &Target| {
            let a = angle(i, n);
            let is_hot = hot == Some(i);
            let label = t.label.clone();
            let delay = i as f32 * STAGGER_MS;
            let body = div()
                .px(px(if is_hot { 14. } else { 11. }))
                .h(px(if is_hot { 34. } else { 30. }))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .text_sm()
                .font_weight(if is_hot { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .bg(if is_hot { accent } else { p.card_bg })
                .text_color(if is_hot { p.accent_text } else { p.text })
                .border_1()
                .border_color(if is_hot { accent } else { p.border })
                .shadow_md()
                .whitespace_nowrap()
                .child(label);
            // a chip is laid out at its place and slid there from the centre; its own anchor is its middle
            let place = move |el: Div, k: f32| {
                let (x, y) = (cx_ + a.cos() * r * k, cy_ + a.sin() * r * k);
                el.absolute().left(px(x)).top(px(y)).w(px(0.)).h(px(0.)).flex().items_center().justify_center().opacity(k.clamp(0.0, 1.0))
            };
            let wrap = div().child(body);
            if animate && since < OPEN_MS as f32 + delay {
                place(wrap, 0.0)
                    .with_animation(
                        ("ring-chip", self.serial as usize * 64 + i),
                        Animation::new(Duration::from_millis(OPEN_MS)),
                        move |el, t| {
                            let local = ((t * OPEN_MS as f32 - delay) / (OPEN_MS as f32 - delay).max(1.0)).clamp(0.0, 1.0);
                            let k = ease_out_back(local);
                            let (x, y) = (cx_ + a.cos() * r * k, cy_ + a.sin() * r * k);
                            el.left(px(x)).top(px(y)).opacity(local.min(1.0))
                        },
                    )
                    .into_any_element()
            } else {
                place(wrap, 1.0).into_any_element()
            }
        };
        let track = div()
            .absolute()
            .left(px(cx_ - r))
            .top(px(cy_ - r))
            .size(px(r * 2.))
            .rounded_full()
            .border_1()
            .border_color(accent.opacity(0.28))
            .bg(accent.opacity(0.05));
        let disc = div()
            .absolute()
            .left(px(cx_ - 26.))
            .top(px(cy_ - 26.))
            .size(px(52.))
            .rounded_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(p.card_bg)
            .border_1()
            .border_color(accent.opacity(0.6))
            .shadow_lg()
            .child(Icon::new(L::Replace).size(px(18.)).text_color(accent))
            .child(div().text_xs().text_color(p.text_secondary).child(count.to_string()));
        let mut root = div().absolute().inset_0();
        root = if animate && since < OPEN_MS as f32 {
            root.child(track.with_animation(
                ("ring-track", self.serial as usize),
                Animation::new(Duration::from_millis(OPEN_MS)).with_easing(ease_out_quint()),
                // (the circle grows out of the middle as the chips fly out)
                move |el, t| {
                    let k = 0.55 + 0.45 * t;
                    el.left(px(cx_ - r * k)).top(px(cy_ - r * k)).size(px(r * 2. * k)).opacity(t)
                },
            ))
        } else {
            root.child(track)
        };
        for (i, t) in self.targets.iter().enumerate() {
            root = root.child(chip(i, t));
        }
        root.child(disc).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{ease_out_back, hit, radius};

    #[test]
    fn the_first_chip_is_at_the_top_and_the_pointer_picks_the_nearest() {
        let n = 6;
        let r = radius(n);
        // straight up is chip 0
        assert_eq!(hit(0.0, -r, n), Some(Some(0)));
        // to the right (90 degrees clockwise from the top): chip at a quarter of the way round, 1.5 of 6 rounds to 2
        assert_eq!(hit(r, 0.0, n), Some(Some(2)));
        // straight down is chip 3
        assert_eq!(hit(0.0, r, n), Some(Some(3)));
        // a little left of the top is still chip 0, not chip 5
        assert_eq!(hit(-10.0, -r, n), Some(Some(0)));
    }

    #[test]
    fn the_middle_chooses_nothing_and_far_away_leaves_the_ring() {
        assert_eq!(hit(5.0, 5.0, 4), Some(None));
        assert_eq!(hit(0.0, -(radius(4) + 200.0), 4), None);
        assert_eq!(hit(50.0, 50.0, 0), Some(None), "no targets, nothing to pick");
    }

    #[test]
    fn the_ring_grows_with_its_chips_within_limits() {
        assert_eq!(radius(2), 84.0);
        assert!(radius(12) > 84.0 && radius(12) <= 150.0);
        assert_eq!(radius(40), 150.0);
    }

    #[test]
    fn the_bloom_settles_on_its_place() {
        assert!((ease_out_back(1.0) - 1.0).abs() < 1e-5);
        assert!(ease_out_back(0.0).abs() < 1e-5);
        assert!((0.55..=1.2).contains(&ease_out_back(0.7)), "it overshoots a little, not much");
    }
}
