//! Settings > Ferry UI page and visibility lifecycle while the page is on screen.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::*;
use rf_ui::scrollbar::{Scrollbar, ScrollbarMode};
use rf_ui::{FluentBuilder as _, Icon, IconName as L, h_flex, tokens::icon, v_flex};
use rf_nearby::{EstimateSource, LinkKind, Peer, SpeedResult};

use super::{
    Ferry, Viewing, allow_firewall, failure_text, inbox_of, measure, name_of, open_compose, pair, peer_display_name,
    prompt_rename_peer, refresh_firewall_status, status_dot_color,
};
use crate::settings::{self, FerryVisibility, Settings};
use crate::t;
use crate::theme::Palette;

static CHOSEN: AtomicBool = AtomicBool::new(false);
const PAGE_GONE: Duration = Duration::from_secs(5);

thread_local! {
    static FERRY_SCROLL_Y: Cell<Option<f32>> = const { Cell::new(None) };
}

/// Standalone Ferry page (`Location::Ferry`), opened directly from the main sidebar.
pub(crate) fn render_page(p: &Palette, window: &mut Window, cx: &mut App, scroll: &ScrollHandle) -> AnyElement {
    // Keep this PC visible to everyone while the standalone Ferry page is open on screen, matching Settings > Ferry.
    page_seen(window.window_handle(), cx);
    let s = cx.global::<Settings>().clone();
    let on = s.ferry_enabled;
    let body = page(p, &s, cx);
    let scroll_seen = scroll.clone();
    div()
        .relative()
        .size_full()
        .child(
            div().id("ferry-page").size_full().overflow_y_scroll().track_scroll(scroll).child(
                v_flex()
                    .relative()
                    .w_full()
                    .max_w(px(980.))
                    .px_6()
                    .pt_5()
                    .pb_8()
                    .gap_2()
                    // Close any open dropdown popup (e.g. visibility selector) when the standalone Ferry page scrolls.
                    .child(
                        canvas(
                            move |_, window, cx| {
                                let y = f32::from(scroll_seen.offset().y);
                                let moved = FERRY_SCROLL_Y.with(|c| {
                                    let prev = c.get();
                                    c.set(Some(y));
                                    prev.is_some_and(|p| (p - y).abs() > 1.0)
                                });
                                if moved {
                                    crate::select_box::close_open_for(window.window_handle(), cx);
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    .child(
                        h_flex()
                            .pb_2()
                            .gap_3()
                            .items_center()
                            .child(Icon::new(L::Send).size(icon::XL).text_color(if on { p.accent } else { p.text_secondary }))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Ferry"))
                                    .child(div().text_xs().text_color(p.text_secondary).child(t!("Yakındaki cihazlara dosya gönderme"))),
                            ),
                    )
                    .children(body),
            ),
        )
        .child(Scrollbar::vertical("ferry-scrollbar", scroll, ScrollbarMode::Always))
        .into_any_element()
}

fn peer_card(p: &Palette, icon: L, title: &str, online: bool, desc: Option<&str>, control: AnyElement) -> AnyElement {
    let dot_color = status_dot_color(online, p.dark);
    let status_label = if online { t!("Çevrimiçi") } else { t!("Çevrimdışı") };
    crate::settings_view::shell(p)
        .child(
            h_flex()
                .min_h(px(64.))
                .px_4()
                .py_3()
                .gap_x_4()
                .gap_y_2()
                .items_center()
                .flex_wrap()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w(px(crate::settings_view::WORDS_MIN + 34.))
                        .gap_4()
                        .items_center()
                        .child(Icon::new(icon).size(icon::LG).text_color(if online { p.text } else { p.text_secondary }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .flex_wrap()
                                        .child(div().text_sm().child(title.to_string()))
                                        .child(
                                            h_flex()
                                                .gap(px(5.))
                                                .items_center()
                                                .flex_shrink_0()
                                                .child(div().size(px(8.)).rounded_full().bg(dot_color))
                                                .child(div().text_xs().text_color(dot_color).child(status_label)),
                                        ),
                                )
                                .children(desc.map(|d| div().text_xs().text_color(p.text_secondary).child(d.to_string()))),
                        ),
                )
                .child(crate::settings_view::beside(control)),
        )
        .into_any_element()
}

/// Settings > Ferry.
pub(crate) fn page(p: &Palette, s: &Settings, cx: &mut App) -> Vec<AnyElement> {
    use crate::settings_spec::note_line;
    use crate::settings_view::{button, card, card_body, dropdown, needs_on, section, shell, switch};
    let on = s.ferry_enabled;
    let mut v = vec![card(
        p,
        L::Send,
        t!("Ferry'yi kullan"),
        Some(t!("Aynı ağdaki rustyfiles'lar birbirini bulur; dosyalar şifreli olarak doğrudan cihazdan cihaza gider, sunucu ya da hesap yok. Açınca Windows Güvenlik Duvarı rustyfiles'ın ağı kullanmasına izin vermenizi isteyebilir: özel ağlar için izin verin.")),
        switch("ferry-on", p, on, move |_, cx| settings::update(cx, |s| s.ferry_enabled = !on)),
    )];
    // Show the settings even before Ferry is enabled, but only list devices and network problems while it runs.
    let n = Cell::new(0usize);
    let need = |row: AnyElement| {
        n.set(n.get() + 1);
        needs_on(p, ("ferry-needs", n.get()), on, t!("Ferry'yi kullan"), row, |_, cx| settings::update(cx, |s| s.ferry_enabled = true))
    };
    let (nearby, peers, problem, firewall, firewall_busy) = if on {
        cx.try_global::<Ferry>()
            .map(|f| (f.nearby.clone(), f.peers.clone(), f.problem.clone(), f.firewall, f.firewall_busy))
            .unwrap_or_default()
    } else {
        Default::default()
    };
    if let Some(problem) = problem {
        v.push(card(p, L::TriangleAlert, t!("Yakındaki cihazlar aranamıyor"), Some(problem.as_str()), div().into_any_element()));
    }
    if matches!(firewall, Some(rf_win::firewall::FerryFirewallState::Blocked | rf_win::firewall::FerryFirewallState::Missing)) {
        let title = if firewall == Some(rf_win::firewall::FerryFirewallState::Blocked) {
            t!("Windows Güvenlik Duvarı Ferry'yi engelliyor")
        } else {
            t!("Windows Güvenlik Duvarı Ferry'yi engelliyor olabilir")
        };
        let label = if firewall_busy { t!("İzin veriliyor…") } else { t!("Güvenlik duvarında izin ver") };
        v.push(card(
            p,
            L::TriangleAlert,
            title,
            Some(t!("Ağdaki cihazlar çevrimiçi görünse de hız testi ve dosya gönderimi yanıt vermez. Gelen UDP trafiğine izin verin (her iki bilgisayarda da).")),
            button("ferry-firewall", p, label, move |_, cx| allow_firewall(cx)),
        ));
    }
    let auto = s.ferry_auto_accept_trusted;
    v.push(need(card(
        p,
        L::ShieldCheck,
        t!("Güvenilir cihazlardan sormadan al"),
        Some(t!("Eşleştirdiğiniz cihazların gönderdikleri doğrudan Gelen dosyalar klasörüne iner; diğer cihazlar her seferinde sorulur.")),
        switch("ferry-auto", p, auto, move |_, cx| settings::update(cx, |s| s.ferry_auto_accept_trusted = !auto)),
    )));
    // Explain why `page_seen` temporarily changes the choice to Everyone.
    let everyone = s.ferry_visibility == FerryVisibility::Everyone;
    let seen_by_all = nearby.is_some() && everyone;
    v.push(need(shell(p).child(card_body(
        p,
        L::Eye,
        t!("Bu bilgisayarı kimler görebilir").into(),
        Some(t!("Herkes seçeneği 10 dakika sürer, sonra yalnız güvenilir cihazlara döner. Eşleşmemiş bir cihazdan dosya almak ya da onunla eşleşmek için Herkes seçili olmalı.").into()),
        Some(dropdown(
            "ferry-vis",
            p,
            s.ferry_visibility,
            vec![
                (FerryVisibility::Off, t!("Hiç kimse").to_string()),
                (FerryVisibility::Trusted, t!("Yalnız güvenilir cihazlar").to_string()),
                (FerryVisibility::Everyone, t!("Herkes (10 dakika)").to_string()),
            ],
            |s, v| {
                s.ferry_visibility = v;
                CHOSEN.store(true, Ordering::Relaxed);
            },
        )),
    ))
    .when(seen_by_all, |d| d.child(note_line(p, t!("Bu sayfa açıkken bu bilgisayarı herkes görür; sayfadan çıkınca önceki seçim geri gelir. Listeden yaptığınız seçim kalır."), false)))
    .into_any_element()));
    let name = name_of(s);
    let local_endpoint = nearby.as_ref().and_then(|n| n.local_addrs().into_iter().next());
    let name_desc = match local_endpoint {
        Some(ep) => format!("{name} · {ep}"),
        None => name,
    };
    v.push(need(card(
        p,
        L::Pencil,
        t!("Cihaz adı"),
        Some(name_desc.as_str()),
        button("ferry-name", p, t!("Değiştir…"), move |window, cx| {
            let ok = crate::prompt::Button::new(t!("Kaydet"), crate::prompt::Kind::Primary, |text, _, cx| {
                let text = text.unwrap_or_default().trim().to_string();
                settings::update(cx, |s| s.ferry_name = text);
                Ok(())
            });
            let current = cx.global::<Settings>().ferry_name.clone();
            crate::prompt::show(
                t!("Cihaz adı"),
                Some(t!("Diğer cihazlar bu bilgisayarı bu adla görür. Boş bırakırsanız bilgisayarın adı kullanılır.").to_string()),
                Some((current, std::env::var("COMPUTERNAME").unwrap_or_default())),
                vec![ok, crate::prompt::Button::cancel()],
                window,
                cx,
            );
        }),
    )));
    let inbox = inbox_of(s).to_string_lossy().into_owned();
    let custom = !s.ferry_inbox.trim().is_empty();
    v.push(need(card(
        p,
        L::FolderDown,
        t!("Gelen dosyalar"),
        Some(inbox.as_str()),
        h_flex()
            .gap_2()
            .children(custom.then(|| button("ferry-inbox-reset", p, t!("Varsayılan"), |_, cx| settings::update(cx, |s| s.ferry_inbox.clear()))))
            .child(button("ferry-inbox", p, t!("Değiştir…"), |_, cx| {
                let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
                let title = t!("Gelen dosyaların klasörünü seçin");
                rf_win::sta::run(move |owner| {
                    let _ = tx.send(rf_win::dialogs::pick(owner, title, rf_win::dialogs::Pick::Folder));
                });
                cx.spawn(async move |cx| {
                    if let Ok(Some(path)) = rx.await {
                        let _ = cx.update(|cx| settings::update(cx, |s| s.ferry_inbox = path.to_string_lossy().into_owned()));
                    }
                })
                .detach();
            }))
            .into_any_element(),
    )));

    v.push(section(p, t!("Yakındaki cihazlar")));
    v.push(need(card(
        p,
        L::RefreshCw,
        t!("Cihazları yeniden ara"),
        Some(t!("Ağdaki cihazlar kendiliğinden bulunur; yeni açılan bir cihaz görünmüyorsa yeniden arayın.")),
        h_flex()
            .gap_2()
            .children((!everyone).then(|| button("ferry-everyone", p, t!("10 dakika herkese görün"), |_, cx| settings::update(cx, |s| s.ferry_visibility = FerryVisibility::Everyone))))
            .child(button("ferry-refresh", p, t!("Yenile"), |_, cx| {
                if let Some(n) = cx.global::<Ferry>().nearby.clone() {
                    n.refresh();
                }
            }))
            .into_any_element(),
    )));
    if on && peers.is_empty() {
        v.push(card(
            p,
            L::Wifi,
            t!("Henüz cihaz yok"),
            Some(t!("Diğer cihazda rustyfiles açık ve Ferry'si açık olmalı. İki cihaz henüz eşleşmediyse en az birinin görünürlüğü Herkes olmalı.")),
            div().into_any_element(),
        ));
    }
    for (i, peer) in peers.iter().enumerate() {
        let (measuring, last) = cx.try_global::<Ferry>().map(|f| (f.measuring.contains(&peer.id), f.speeds.get(&peer.id).cloned())).unwrap_or_default();
        let shown = peer_display_name(&peer.id, &peer.name, &s.ferry_peer_aliases);
        let aliased = shown != peer.name;
        let mut desc = os_name(&peer.os).to_string();
        if aliased {
            desc = format!("{} · {desc}", peer.name);
        }
        if !peer.addr.is_empty() {
            desc = format!("{desc} · {}", peer.addr);
        }
        if peer.trusted {
            desc = format!("{desc} · {}", t!("Güvenilir"));
        }
        if let Some(speed) = speed_text(peer, measuring, last.as_ref()) {
            desc = format!("{desc} · {speed}");
        }
        let msg_id = peer.id.clone();
        let msg_name = shown.clone();
        let speed_id = peer.id.clone();
        let control = h_flex()
            .gap_2()
            .child(button(("ferry-msg", i), p, t!("Mesaj gönder…"), move |_, cx| open_compose(msg_id.clone(), msg_name.clone(), cx)))
            .child(button(("ferry-speed", i), p, if measuring { t!("Ölçülüyor…") } else { t!("Hızı ölç") }, move |_, cx| measure(speed_id.clone(), cx)))
            .children(peer.trusted.then(|| {
                let id = peer.id.clone();
                let orig = peer.name.clone();
                button(("ferry-peer-rename", i), p, t!("Takma ad…"), move |window, cx| prompt_rename_peer(id.clone(), orig.clone(), window, cx))
            }))
            .children((!peer.trusted).then(|| {
                let id = peer.id.clone();
                button(("ferry-pair", i), p, t!("Eşleştir"), move |_, cx| pair(id.clone(), cx))
            }))
            .into_any_element();
        v.push(peer_card(p, if peer.trusted { L::ShieldCheck } else { L::Monitor }, &shown, true, Some(desc.as_str()), control));
    }

    let mut trusted = nearby.map(|n| n.trusted()).unwrap_or_default();
    if !trusted.is_empty() {
        let online_ids: HashSet<&str> = peers.iter().map(|p| p.id.as_str()).collect();
        trusted.sort_by(|a, b| {
            let a_on = online_ids.contains(a.id.as_str());
            let b_on = online_ids.contains(b.id.as_str());
            let a_name = peer_display_name(&a.id, &a.name, &s.ferry_peer_aliases).to_lowercase();
            let b_name = peer_display_name(&b.id, &b.name, &s.ferry_peer_aliases).to_lowercase();
            b_on.cmp(&a_on).then_with(|| a_name.cmp(&b_name)).then_with(|| a.id.cmp(&b.id))
        });
        v.push(section(p, t!("Güvenilir cihazlar")));
        for (i, peer) in trusted.iter().enumerate() {
            let is_online = online_ids.contains(peer.id.as_str());
            let shown = peer_display_name(&peer.id, &peer.name, &s.ferry_peer_aliases);
            let aliased = shown != peer.name;
            let rename_id = peer.id.clone();
            let orig_name = peer.name.clone();
            let forget_id = peer.id.clone();
            let controls = h_flex()
                .gap_2()
                .children(is_online.then(|| {
                    let id = peer.id.clone();
                    let name = shown.clone();
                    button(("ferry-trusted-msg", i), p, t!("Mesaj gönder…"), move |_, cx| open_compose(id.clone(), name.clone(), cx))
                }))
                .child(button(("ferry-rename", i), p, t!("Takma ad…"), move |window, cx| {
                    prompt_rename_peer(rename_id.clone(), orig_name.clone(), window, cx);
                }))
                .child(button(("ferry-forget", i), p, t!("Unut"), move |_, cx| {
                    if let Some(n) = cx.global::<Ferry>().nearby.clone()
                        && let Err(e) = n.forget(forget_id.clone())
                    {
                        log::warn!("ferry: cannot forget a device: {e}");
                    }
                    let id = forget_id.clone();
                    settings::update(cx, |s| {
                        s.ferry_peer_aliases.remove(&id);
                    });
                    cx.refresh_windows();
                }))
                .into_any_element();
            v.push(peer_card(p, L::ShieldCheck, &shown, is_online, aliased.then_some(peer.name.as_str()), controls));
        }
    }
    v
}

pub(crate) fn page_seen(window: AnyWindowHandle, cx: &mut App) {
    if !cx.has_global::<Ferry>() || cx.global::<Ferry>().nearby.is_none() {
        return;
    }
    let vis = cx.global::<Settings>().ferry_visibility;
    let f = cx.global_mut::<Ferry>();
    if let Some(view) = f.viewing.as_mut() {
        view.seen = Instant::now();
        view.window = window;
        if CHOSEN.swap(false, Ordering::Relaxed) {
            view.restore = None;
        }
        return;
    }
    CHOSEN.store(false, Ordering::Relaxed);
    let restore = (vis != FerryVisibility::Everyone).then_some(vis);
    f.viewing = Some(Viewing { window, seen: Instant::now(), restore });
    refresh_firewall_status(cx);
    if restore.is_some() {
        cx.defer(|cx| settings::update(cx, |s| s.ferry_visibility = FerryVisibility::Everyone));
    }
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let over = cx.update(|cx| {
                let Some(view) = cx.has_global::<Ferry>().then(|| cx.global::<Ferry>().viewing.as_ref().map(|v| (v.window, v.seen))).flatten() else {
                    return true;
                };
                let minimized = view.0.update(cx, |_, w, _| rf_win::window::is_minimized(crate::look::window::hwnd_of(w))).unwrap_or(true);
                if minimized || view.1.elapsed() > PAGE_GONE {
                    page_gone(cx);
                    return true;
                }
                let _ = view.0.update(cx, |_, w, _| w.refresh());
                false
            });
            if over {
                break;
            }
        }
    })
    .detach();
}

fn page_gone(cx: &mut App) {
    let Some(view) = cx.global_mut::<Ferry>().viewing.take() else { return };
    let chosen = CHOSEN.swap(false, Ordering::Relaxed);
    if let Some(back) = view.restore
        && !chosen
        && cx.global::<Settings>().ferry_visibility == FerryVisibility::Everyone
    {
        settings::update(cx, |s| s.ferry_visibility = back);
    }
}

fn os_name(os: &str) -> &str {
    match os {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

fn speed_text(peer: &Peer, measuring: bool, last: Option<&SpeedResult>) -> Option<String> {
    let per_s = |bps: u64| format!("{}/s", rf_core::format::size(bps));
    if measuring {
        return Some(t!("hız ölçülüyor…").to_string());
    }
    match last {
        Some(r) if r.ok => return Some(format!("↑ {} · ↓ {} · {} ms", per_s(r.up_bps), per_s(r.down_bps), r.rtt_ms)),
        Some(r) => return Some(format!("{}: {}", t!("Ölçülemedi"), failure_text(r.error.as_deref()))),
        None => {}
    }
    match peer.estimate_source {
        EstimateSource::Measured | EstimateSource::Transfer => Some(format!("~{}", per_s(peer.estimate_bps))),
        EstimateSource::Link => {
            let link = match peer.link_kind {
                LinkKind::Wifi => "Wi-Fi",
                LinkKind::Ethernet => "Ethernet",
                _ => t!("ağ"),
            };
            Some(format!("≈ {} ({link})", per_s(peer.estimate_bps)))
        }
        EstimateSource::Unknown => (peer.rtt_ms > 0).then(|| format!("{} ms", peer.rtt_ms)),
    }
}
