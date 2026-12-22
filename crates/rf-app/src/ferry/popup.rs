//! Bottom-right queued Ferry HUD window:
//! - Stacks all pending offers, live receives, received text messages, and file arrivals in a vertical queue (never overwriting).
//! - Clicking a received file card directly opens and selects the received file in its folder.
//! - Received text messages render in a read-only selectable multi-line text box (free mouse selection + Ctrl+C + right-click Copy),
//!   plus one-click Copy and an inline Reply box right inside the card.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    ActiveReceive, ArrivalNotice, Ferry, PopupCard, Question, TextNotice, answer, cancel_receive, collect_popup_cards,
    dismiss_all_notices, dismiss_arrival, dismiss_text_message, open_arrival, progress_percent, send_text_message, texts,
};
use crate::settings::{BackdropPref, Settings};
use crate::t;
use crate::theme::{self, Palette};

const WINDOW_W: f32 = 400.;
const WINDOW_INITIAL_H: f32 = 176.;
const MAX_QUEUE_FRACTION: f32 = 0.72;
const COPY_FEEDBACK_LIFE: Duration = Duration::from_millis(1600);

/// Opens, updates, or closes the bottom-right Ferry HUD window based on the current queue.
pub(super) fn sync_window(cx: &mut App) {
    let Some(f) = cx.try_global::<Ferry>() else { return };
    let empty = collect_popup_cards(f).is_empty();
    let window = f.window;
    match (empty, window) {
        (true, Some(w)) => {
            let f = cx.global_mut::<Ferry>();
            f.window = None;
            f.hud_hovered = false;
            f.hud_replying = false;
            cx.defer(move |cx| {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            });
        }
        (false, Some(w)) => {
            cx.defer(move |cx| {
                if w.update(cx, |_, _, cx| cx.notify()).is_err()
                    && cx.try_global::<Ferry>().is_some_and(|f| f.window == Some(w))
                {
                    cx.global_mut::<Ferry>().window = None;
                    open_window(cx);
                }
            });
        }
        (false, None) => open_window(cx),
        (true, None) => {}
    }
}

fn open_window(cx: &mut App) {
    let Some(display) = cx.primary_display() else { return };
    let area = display.visible_bounds();
    let origin = point(
        area.origin.x + area.size.width - px(WINDOW_W + 16.),
        area.origin.y + area.size.height - px(WINDOW_INITIAL_H + 16.),
    );
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, size(px(WINDOW_W), px(WINDOW_INITIAL_H))))),
        display_id: Some(display.id()),
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: match cx.global::<Settings>().menu_material.for_panel(
            glassy(cx),
            false,
            crate::settings::materials_available(),
            crate::settings::glass_available(),
        ) {
            Some((_, bg, _)) => bg,
            None => crate::theme::popup_material(glassy(cx)),
        },
        ..Default::default()
    };
    let glass = match cx.global::<Settings>().menu_material.for_panel(
        glassy(cx),
        false,
        crate::settings::materials_available(),
        crate::settings::glass_available(),
    ) {
        Some((liquid, _, _)) => liquid,
        None => glassy(cx),
    };
    // (the window opens through a task, a tick later: a second ask in between must not make a second window)
    static OPENING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if OPENING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let opened = cx.open_window(opts, move |window, cx| {
        crate::theme::style_popup(window, cx, Palette::for_window(window).dark, false);
        cx.new(|cx| FerryHudView::new(glass, window, cx))
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        OPENING.store(false, std::sync::atomic::Ordering::Release);
        match result {
            Ok(w) => {
                let _ = cx.update(|cx| {
                    cx.global_mut::<Ferry>().window = Some(w);
                    sync_window(cx);
                });
            }
            Err(e) => log::warn!("ferry: hud window: {e:#}"),
        }
    })
    .detach();
}

fn glassy(cx: &App) -> bool {
    crate::settings::glass_available() && cx.try_global::<Settings>().is_some_and(|s| s.backdrop_in_use() == BackdropPref::Glass)
}

/// Brings the popup window to foreground for keyboard copy/typing without altering its bottom-right rect.
fn activate_quietly(window: &Window) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
    let hwnd = crate::look::window::hwnd_of(window);
    if hwnd != 0 {
        unsafe {
            let _ = SetForegroundWindow(HWND(hwnd as *mut _));
        }
    }
}

struct InlineReply {
    msg_id: u64,
    peer_id: String,
    peer_name: String,
    input: Entity<InputState>,
    error: Option<String>,
    _sub: Subscription,
}

pub(super) struct FerryHudView {
    glass: Option<crate::glass_watch::PopupGlass>,
    _glass_watch: Option<Task<()>>,
    /// Per-message read-only selectable Textarea states so the user can freely drag-select and copy any text.
    text_states: HashMap<u64, Entity<TextareaState>>,
    /// Message ids recently copied (shows checkmark feedback briefly).
    copied_until: HashMap<u64, Instant>,
    /// Message ids recently replied to (shows "Sent" confirmation briefly).
    replied_until: HashMap<u64, Instant>,
    /// Active inline reply editor opened inside one received text card.
    reply: Option<InlineReply>,
    scroll: ScrollHandle,
}

impl FerryHudView {
    fn new(glassy: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let glass = glassy.then(|| crate::glass_watch::PopupGlass::start_panel(crate::look::window::hwnd_of(window), Palette::for_window(window).dark));
        let watch = glass.is_some().then(|| crate::glass_watch::watch(cx, |this: &mut Self| this.glass.as_mut()));
        Self {
            glass,
            _glass_watch: watch,
            text_states: HashMap::new(),
            copied_until: HashMap::new(),
            replied_until: HashMap::new(),
            reply: None,
            scroll: ScrollHandle::new(),
        }
    }

    fn ensure_text_state(&mut self, msg: &TextNotice, window: &mut Window, cx: &mut Context<Self>) -> Entity<TextareaState> {
        if let Some(st) = self.text_states.get(&msg.id) {
            return st.clone();
        }
        let text = msg.text.clone();
        let st = cx.new(|cx| TextareaState::new(window, cx).default_value(text).soft_wrap(true).auto_grow(1, 6));
        self.text_states.insert(msg.id, st.clone());
        st
    }

    fn prune_states(&mut self, cards: &[PopupCard], cx: &mut Context<Self>) {
        let live_texts: HashSet<u64> = cards
            .iter()
            .filter_map(|c| match c {
                PopupCard::Text(m) => Some(m.id),
                _ => None,
            })
            .collect();
        self.text_states.retain(|id, _| live_texts.contains(id));
        let now = Instant::now();
        self.copied_until.retain(|id, t| live_texts.contains(id) && *t > now);
        self.replied_until.retain(|id, t| live_texts.contains(id) && *t > now);
        if self.reply.as_ref().is_some_and(|r| !live_texts.contains(&r.msg_id)) {
            self.reply = None;
            if cx.has_global::<Ferry>() {
                cx.global_mut::<Ferry>().hud_replying = false;
            }
        }
    }

    fn toggle_reply(&mut self, msg: &TextNotice, window: &mut Window, cx: &mut Context<Self>) {
        if self.reply.as_ref().is_some_and(|r| r.msg_id == msg.id) {
            self.close_reply(cx);
            return;
        }
        activate_quietly(window);
        let placeholder = format!("{} {}…", t!("Yanıtla:"), msg.from_name);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::PressEnter { .. } => {
                this.submit_reply(window, cx);
            }
            InputEvent::Change => {
                if let Some(r) = this.reply.as_mut()
                    && r.error.take().is_some()
                {
                    cx.notify();
                }
            }
            _ => {}
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        self.reply = Some(InlineReply {
            msg_id: msg.id,
            peer_id: msg.from_id.clone(),
            peer_name: msg.from_name.clone(),
            input,
            error: None,
            _sub: sub,
        });
        if cx.has_global::<Ferry>() {
            cx.global_mut::<Ferry>().hud_replying = true;
        }
        cx.notify();
    }

    fn close_reply(&mut self, cx: &mut Context<Self>) {
        self.reply = None;
        if cx.has_global::<Ferry>() {
            cx.global_mut::<Ferry>().hud_replying = false;
        }
        cx.notify();
    }

    fn submit_reply(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.reply.as_ref() else { return };
        let text = r.input.read(cx).value().to_string();
        let (msg_id, peer_id, peer_name) = (r.msg_id, r.peer_id.clone(), r.peer_name.clone());
        match send_text_message(peer_id, peer_name, text, cx) {
            Ok(()) => {
                self.reply = None;
                if cx.has_global::<Ferry>() {
                    cx.global_mut::<Ferry>().hud_replying = false;
                }
                self.replied_until.insert(msg_id, Instant::now() + COPY_FEEDBACK_LIFE);
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(COPY_FEEDBACK_LIFE).await;
                    let _ = this.update(cx, |this, cx| {
                        this.replied_until.remove(&msg_id);
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
            Err(err) => {
                if let Some(r) = self.reply.as_mut() {
                    r.error = Some(err);
                }
                cx.notify();
            }
        }
    }

    fn copy_text(&mut self, msg_id: u64, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_until.insert(msg_id, Instant::now() + COPY_FEEDBACK_LIFE);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_FEEDBACK_LIFE).await;
            let _ = this.update(cx, |this, cx| {
                this.copied_until.remove(&msg_id);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for FerryHudView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let cards = cx.try_global::<Ferry>().map(collect_popup_cards).unwrap_or_default();
        if cards.is_empty() {
            let me = window.window_handle().window_id();
            if cx.try_global::<Ferry>().is_some_and(|f| f.window.is_some_and(|w| w.window_id() == me)) {
                let f = cx.global_mut::<Ferry>();
                f.window = None;
                f.hud_hovered = false;
                f.hud_replying = false;
            }
            window.remove_window();
            return div().into_any_element();
        }
        self.prune_states(&cards, cx);

        let opaque = cx
            .global::<Settings>()
            .menu_material
            .for_panel(false, false, crate::settings::materials_available(), crate::settings::glass_available())
            .is_some_and(|(_, _, o)| o);
        let fill = if opaque {
            Some(p.card_bg)
        } else {
            self.glass
                .as_ref()
                .map(|g| crate::glass_watch::panel_fill(p.dark, g.fallback()))
                .or_else(|| crate::theme::popup_fill(&p))
        };

        let dismissible_count = cards
            .iter()
            .filter(|c| matches!(c, PopupCard::Arrived(_) | PopupCard::Text(_)))
            .count();
        let show_header = cards.len() > 1;
        let max_h = cx
            .primary_display()
            .map(|d| f32::from(d.visible_bounds().size.height) * MAX_QUEUE_FRACTION)
            .unwrap_or(620.)
            .max(260.);

        let mut stack = v_flex().w_full().p_2().gap_2();
        if show_header {
            stack = stack.child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(L::Send).size(px(14.)).text_color(p.accent))
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text_secondary).child(format!("Ferry · {}", cards.len())))
                    .children((dismissible_count > 0).then(|| {
                        div()
                            .id("ferry-clear-all")
                            .ml_auto()
                            .px_2()
                            .py_0p5()
                            .rounded(theme::RADIUS_SM)
                            .text_xs()
                            .text_color(p.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover).text_color(p.text))
                            .child(t!("Tümünü kapat"))
                            .on_click(|_, _, cx| dismiss_all_notices(cx))
                    })),
            );
        }

        for (idx, card) in cards.into_iter().enumerate() {
            let elem = match card {
                PopupCard::Question(q) => render_question_card(&p, q, idx),
                PopupCard::Receiving(rx) => render_receiving_card(&p, rx, idx),
                PopupCard::Text(msg) => self.render_text_card(&p, msg, window, cx),
                PopupCard::Arrived(arr) => render_arrival_card(&p, arr),
            };
            stack = stack.child(elem);
        }

        let vh = window.viewport_size().height;
        let scale = window.scale_factor();
        let min_top = cx
            .primary_display()
            .map(|d| (f32::from(d.visible_bounds().origin.y) + 16.) * scale)
            .unwrap_or(16.)
            .round() as i32;
        div()
            .id("ferry-hud-root")
            .size_full()
            .when_some(fill, |d, f| d.bg(f))
            .text_color(p.text)
            .on_hover(|hovered, _, cx| {
                if cx.has_global::<Ferry>() {
                    cx.global_mut::<Ferry>().hud_hovered = *hovered;
                }
            })
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.reply.is_some() {
                    this.close_reply(cx);
                }
            }))
            .child(
                div()
                    .id("ferry-hud-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div().relative().w_full().child(stack).child(
                            canvas(
                                move |b, window, cx| {
                                    let target_h = f32::from(b.size.height.ceil()).min(max_h).max(96.);
                                    if (target_h - f32::from(vh)).abs() > 1. {
                                        let hwnd = crate::look::window::hwnd_of(window);
                                        let cur_client_h = (f32::from(vh) * scale).round() as i32;
                                        let want_client_h = (target_h * scale).round() as i32;
                                        // Run SetWindowPos on the foreground executor outside the current frame/App
                                        // borrow so Win32's synchronous WM_SIZE lets GPUI run `window.bounds_changed`
                                        // and update both `viewport_size` and the D3D swapchain cleanly.
                                        cx.foreground_executor()
                                            .spawn(async move {
                                                if let Some((r, _)) = rf_win::window::rect(hwnd) {
                                                    let cur_outer_h = r[3] - r[1];
                                                    let frame_extra = (cur_outer_h - cur_client_h).max(0);
                                                    let new_outer_h = want_client_h + frame_extra;
                                                    if (new_outer_h - cur_outer_h).abs() > 1 {
                                                        let top = (r[3] - new_outer_h).max(min_top);
                                                        rf_win::window::place_quietly(hwnd, [r[0], top, r[2], top + new_outer_h]);
                                                    }
                                                }
                                            })
                                            .detach();
                                    }
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        ),
                    ),
            )
            .into_any_element()
    }
}

impl FerryHudView {
    fn render_text_card(&mut self, p: &Palette, msg: TextNotice, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = self.ensure_text_state(&msg, window, cx);
        let msg_id = msg.id;
        let full_text = msg.text.clone();
        let copied = self.copied_until.get(&msg_id).is_some_and(|t| *t > Instant::now());
        let replied = self.replied_until.get(&msg_id).is_some_and(|t| *t > Instant::now());
        let reply_open = self.reply.as_ref().is_some_and(|r| r.msg_id == msg_id);
        let reply_state = self.reply.as_ref().filter(|r| r.msg_id == msg_id).map(|r| (r.input.clone(), r.error.clone()));
        let msg_for_reply = msg.clone();
        let ok_color: Hsla = if p.dark { rgb(0x6ccb5f).into() } else { rgb(0x0f7b0f).into() };
        let bubble_bg: Hsla = if p.dark { rgba(0xffffff0e).into() } else { rgba(0x00000008).into() };

        card_shell(p)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(L::MessageSquare).size(px(15.)).text_color(p.accent))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(msg.from_name.clone()))
                    .child(div().text_xs().text_color(p.text_secondary).child(msg.time_label.clone()))
                    .child(close_x(("ferry-msg-x", msg_id as usize), p, move |_, cx| dismiss_text_message(msg_id, cx))),
            )
            .when(!msg.trusted, |d| {
                d.child(div().text_xs().text_color(p.text_secondary).child(t!("Eşleşmemiş cihaz: adı doğrulanamaz")))
            })
            .child(
                div()
                    .id(("ferry-msg-body", msg_id as usize))
                    .mt_1()
                    .px_2()
                    .py_1()
                    .rounded(theme::RADIUS_SM)
                    .bg(bubble_bg)
                    .border_1()
                    .border_color(p.border)
                    .on_mouse_down(MouseButton::Left, move |_, window, _| {
                        activate_quietly(window);
                    })
                    .child(
                        crate::text_menu::textarea(&state)
                            .readonly(true)
                            .appearance(false)
                            .bordered(false)
                            .text_sm(),
                    ),
            )
            .when_some(reply_state, |d, (input, err)| {
                d.child(
                    v_flex()
                        .mt_2()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .on_mouse_down(MouseButton::Left, |_, window, _| activate_quietly(window))
                                        .child(crate::text_menu::input(&input)),
                                )
                                .child(primary_small(
                                    ("ferry-reply-send", msg_id as usize),
                                    p,
                                    t!("Mesajı gönder"),
                                    cx.listener(|this, _, window, cx| this.submit_reply(window, cx)),
                                )),
                        )
                        .when_some(err, |d, e| d.child(div().text_xs().text_color(p.danger).whitespace_normal().child(e))),
                )
            })
            .child(
                h_flex()
                    .mt_2()
                    .gap_2()
                    .items_center()
                    .when(replied, |d| {
                        d.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(Icon::new(L::Check).size(px(13.)).text_color(ok_color))
                                .child(div().text_xs().text_color(ok_color).child(t!("Gönderildi"))),
                        )
                    })
                    .child(
                        h_flex()
                            .ml_auto()
                            .gap_2()
                            .child(small_action(
                                ("ferry-msg-copy", msg_id as usize),
                                p,
                                if copied { L::Check } else { L::Copy },
                                if copied { t!("Kopyalandı") } else { t!("Kopyala") },
                                cx.listener(move |this, _, _, cx| this.copy_text(msg_id, full_text.clone(), cx)),
                            ))
                            .child(small_action(
                                ("ferry-msg-reply", msg_id as usize),
                                p,
                                L::CornerUpLeft,
                                if reply_open { t!("İptal") } else { t!("Yanıtla") },
                                cx.listener(move |this, _, window, cx| this.toggle_reply(&msg_for_reply, window, cx)),
                            )),
                    ),
            )
            .into_any_element()
    }
}

fn card_shell(p: &Palette) -> Div {
    v_flex()
        .w_full()
        .p_3()
        .gap_1()
        .rounded(theme::RADIUS)
        .bg(p.card_bg)
        .border_1()
        .border_color(p.border)
}

fn close_x(id: impl Into<ElementId>, p: &Palette, on_click: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .ml_auto()
        .size(px(24.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_SM)
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Kapat")).build(w, cx))
        .child(Icon::new(L::X).size(px(14.)).text_color(p.text_secondary))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .into_any_element()
}

fn render_question_card(p: &Palette, q: Question, idx: usize) -> AnyElement {
    let (title, lines, code, no, yes) = texts(&q);
    let (qn, qy, qx) = (q.clone(), q.clone(), q);
    card_shell(p)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(L::Send).size(px(15.)).text_color(p.accent))
                .child(div().text_xs().text_color(p.text_secondary).child("Ferry"))
                .child(close_x(("ferry-q-x", idx), p, move |_, cx| answer(&qx, false, cx))),
        )
        .child(div().mt_0p5().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
        .children(lines.into_iter().map(|line| div().text_xs().text_color(p.text_secondary).whitespace_normal().child(line)))
        .children(code.map(|c| div().mt_1().text_2xl().font_weight(FontWeight::BOLD).child(c)))
        .child(
            h_flex()
                .mt_2()
                .gap_2()
                .justify_end()
                .child(crate::settings_view::button(("ferry-no", idx), p, no, move |_, cx| answer(&qn, false, cx)))
                .child(primary(("ferry-yes", idx), p, yes, move |_, cx| answer(&qy, true, cx))),
        )
        .into_any_element()
}

fn render_receiving_card(p: &Palette, rx: ActiveReceive, idx: usize) -> AnyElement {
    let pct = progress_percent(rx.done, rx.total);
    let transfer = rx.transfer;
    let title = format!("{} {}", rx.from_name, t!("dosya gönderiyor"));
    let progress_line = if rx.total > 0 {
        format!(
            "{} · {} / {} ({}%)",
            rx.summary,
            rf_core::format::size(rx.done.min(rx.total)),
            rf_core::format::size(rx.total),
            pct.unwrap_or(0)
        )
    } else {
        rx.summary.clone()
    };
    let bar_frac = pct.map_or(0.15_f32, |v| (v as f32 / 100.0).clamp(0.02, 1.0));
    card_shell(p)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(L::Download).size(px(15.)).text_color(p.accent))
                .child(div().text_xs().text_color(p.text_secondary).child("Ferry"))
                .child(close_x(("ferry-rx-x", idx), p, move |_, cx| cancel_receive(transfer, cx))),
        )
        .child(div().mt_0p5().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
        .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(progress_line))
        .child(
            div()
                .mt_1()
                .w_full()
                .h(px(6.))
                .rounded_full()
                .bg(p.hover)
                .overflow_hidden()
                .child(div().h_full().w(relative(bar_frac)).rounded_full().bg(p.accent)),
        )
        .child(
            h_flex()
                .mt_2()
                .gap_2()
                .justify_end()
                .child(crate::settings_view::button(("ferry-rx-cancel", idx), p, t!("İptal"), move |_, cx| cancel_receive(transfer, cx))),
        )
        .into_any_element()
}

fn render_arrival_card(p: &Palette, arr: ArrivalNotice) -> AnyElement {
    let id = arr.id;
    let path_card = arr.first_path.clone();
    let path_btn = arr.first_path.clone();
    let title = format!("{} {}", arr.from_name, t!("dosya gönderdi"));
    let ok_color: Hsla = if p.dark { rgb(0x6ccb5f).into() } else { rgb(0x0f7b0f).into() };

    card_shell(p)
        .id(("ferry-arr-card", id as usize))
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .on_click(move |_, _, cx| open_arrival(id, path_card.clone(), cx))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(Icon::new(L::CircleCheck).size(px(15.)).text_color(ok_color))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
                .child(close_x(("ferry-arr-x", id as usize), p, move |_, cx| dismiss_arrival(id, cx))),
        )
        .child(div().text_xs().text_color(p.text).whitespace_normal().child(arr.summary))
        .when(!arr.folder_label.is_empty(), |d| {
            d.child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(arr.folder_label))
        })
        .child(
            h_flex()
                .mt_2()
                .gap_2()
                .items_center()
                .child(div().text_xs().text_color(p.text_secondary).child(t!("Konumu açmak için tıklayın")))
                .child(
                    div()
                        .ml_auto()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(primary(("ferry-arr-open", id as usize), p, t!("Klasörde göster"), move |_, cx| {
                            open_arrival(id, path_btn.clone(), cx);
                        })),
                ),
        )
        .into_any_element()
}

fn primary(id: impl Into<ElementId>, p: &Palette, label: &str, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .h(px(30.))
        .px_3()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.accent)
        .text_color(p.accent_text)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.opacity(0.9))
        .active(|s| s.opacity(0.8))
        .child(label.to_string())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            run(window, cx);
        })
        .into_any_element()
}

fn primary_small(id: impl Into<ElementId>, p: &Palette, label: &str, run: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .flex_shrink_0()
        .h(px(30.))
        .px_3()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.accent)
        .text_color(p.accent_text)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child(label.to_string())
        .on_click(run)
        .into_any_element()
}

fn small_action(
    id: impl Into<ElementId>,
    p: &Palette,
    icon_name: L,
    label: &str,
    run: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    h_flex()
        .id(id)
        .h(px(26.))
        .px_2()
        .gap_1()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .border_1()
        .border_color(p.border)
        .bg(p.tile_bg)
        .text_xs()
        .text_color(p.text)
        .cursor_pointer()
        .hover(|s| s.bg(p.hover))
        .child(Icon::new(icon_name).size(px(13.)).text_color(p.text_secondary))
        .child(label.to_string())
        .on_click(run)
        .into_any_element()
}
