//! Standalone Fluent compose dialog for sending multi-line UTF-8 text messages over Ferry.

use gpui::*;
use rf_ui::input::{InputEvent, InputState};
use rf_ui::{FluentBuilder as _, Icon, IconName as L, h_flex, tokens::icon, v_flex};

use super::send_text_message;
use crate::t;
use crate::theme::{self, Palette};

const COMPOSE_W: f32 = 440.;
const COMPOSE_H: f32 = 270.;

pub(super) fn open_compose_window(peer_id: String, peer_name: String, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(COMPOSE_W), px(COMPOSE_H)), cx);
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Opaque,
        ..Default::default()
    };
    let opened = cx.open_window(opts, move |window, cx| {
        crate::theme::style_popup(window, cx, Palette::for_window(window).dark, false);
        cx.new(|cx| ComposeView::new(peer_id, peer_name, window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(e) = opened.await {
            log::warn!("ferry: compose window: {e:#}");
        }
    })
    .detach();
}

struct ComposeView {
    peer_id: String,
    peer_name: String,
    input: Entity<InputState>,
    _sub: Subscription,
    error: Option<String>,
}

impl ComposeView {
    fn new(peer_id: String, peer_name: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("Gönderilecek metin mesajını yazın…"))
                .rows(5)
        });
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = ev {
                this.send(window, cx);
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        Self { peer_id, peer_name, input, _sub: sub, error: None }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        match send_text_message(self.peer_id.clone(), self.peer_name.clone(), text, cx) {
            Ok(()) => window.remove_window(),
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }
}

impl Render for ComposeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let title = format!("{} → {}", t!("Metin mesajı gönder"), self.peer_name);
        v_flex()
            .id("ferry-compose")
            .size_full()
            .p_4()
            .gap_3()
            .bg(p.card_bg)
            .text_color(p.text)
            .border_1()
            .border_color(p.border)
            .on_key_down(|ev, window, _| {
                if ev.keystroke.key == "escape" {
                    window.remove_window();
                }
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(L::MessageSquare).size(icon::MD).text_color(p.accent))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title))
                    .child(
                        div()
                            .id("ferry-compose-close")
                            .ml_auto()
                            .size(px(24.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme::RADIUS_SM)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .tooltip(|_, cx| rf_ui::tooltip::label(t!("Kapat"), cx))
                            .child(Icon::new(L::X).size(icon::SM).text_color(p.text_secondary))
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
            .child(div().flex_1().min_h(px(120.)).child(crate::text_menu::textarea(&self.input, &p, None)))
            .when_some(self.error.clone(), |d, e| d.child(div().text_xs().text_color(p.danger).child(e)))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(p.text_secondary).child("Ctrl+Enter"))
                    .child(
                        h_flex()
                            .ml_auto()
                            .gap_2()
                            .child(crate::settings_view::button("ferry-compose-cancel", &p, t!("İptal"), |window, _| window.remove_window()))
                            .child(
                                div()
                                    .id("ferry-compose-send")
                                    .h(px(32.))
                                    .px_4()
                                    .flex()
                                    .items_center()
                                    .rounded(theme::RADIUS_SM)
                                    .bg(p.accent)
                                    .text_color(p.accent_text)
                                    .text_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.9))
                                    .child(t!("Mesajı gönder"))
                                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                            ),
                    ),
            )
    }
}
