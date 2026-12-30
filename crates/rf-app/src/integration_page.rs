//! Launch actions not covered by the Windows settings in settings_view.

use rf_ui::IconName as L;
use rf_ui::h_flex;
use gpui::*;

use crate::settings::{self, DesktopDblClick, LaunchAction, Settings, WinEHook};
use crate::settings_view::{button, card, dropdown, section};
use crate::t;
use crate::theme::Palette;

fn launch_action_options() -> Vec<(LaunchAction, String)> {
    vec![
        (LaunchAction::FocusOrOpen, t!("Açık pencereyi öne getir").into()),
        (LaunchAction::NewTab, t!("Açık pencerede yeni sekme aç").into()),
        (LaunchAction::NewWindow, t!("Yeni pencere aç").into()),
    ]
}

fn folder_picker_card(
    id: &'static str,
    p: &Palette,
    title: &str,
    current: &str,
    set: fn(&mut Settings, String),
) -> AnyElement {
    let shown = if current.is_empty() {
        t!("Varsayılan (Ana Sayfa / başlangıç oturumu)").to_string()
    } else {
        current.to_string()
    };
    let pick_title = title.to_string();
    let pick_btn = button(id, p, t!("Klasör seç…"), move |_, cx| {
        let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
        let title = pick_title.clone();
        rf_win::sta::run(move |owner| {
            let _ = tx.send(rf_win::dialogs::pick(owner, &title, rf_win::dialogs::Pick::Folder));
        });
        cx.spawn(async move |cx| {
            let Ok(Some(dir)) = rx.await else { return };
            let d = dir.to_string_lossy().to_string();
            cx.update(|cx| settings::update(cx, |s| set(s, d)));
        })
        .detach();
    });
    let control = if current.is_empty() {
        pick_btn
    } else {
        h_flex()
            .gap_2()
            .items_center()
            .child(button((id, 1usize), p, t!("Sıfırla"), move |_, cx| {
                settings::update(cx, |s| set(s, String::new()));
            }))
            .child(pick_btn)
            .into_any_element()
    };
    card(p, L::FolderOpen, title, Some(&shown), control)
}

pub(crate) fn page(p: &Palette, s: &Settings, _cx: &mut App) -> Vec<AnyElement> {
    let mut out = Vec::new();
    let needs_bg = s.win_e_hook != WinEHook::Off || s.launch_desktop_double_click != DesktopDblClick::Off || s.catch_explorer_windows;
    if !s.run_in_background && needs_bg {
        out.push(card(
            p,
            L::TriangleAlert,
            t!("Arka planda çalışma kapalı"),
            Some(t!("Son pencereyi kapattığınızda uygulama çıkar ve Win+E, masaüstü çift tıklaması ile Explorer yakalama durur.")),
            button("enable-bg-now", p, t!("Arka planda çalıştırmayı aç"), |_, cx| {
                settings::update(cx, |s| s.run_in_background = true);
            }),
        ));
    }

    out.push(section(p, t!("Win + E kısayolundan")));
    out.push(card(
        p,
        L::Keyboard,
        t!("Win + E ile rustyfiles'ı aç"),
        Some(t!("Varsayılan dosya yöneticisi olmadan da Win+E kısayolunu yakalayabilir ya da Windows Dosya Gezgini'ne bırakabilirsiniz.")),
        dropdown(
            "win-e-hook",
            p,
            s.win_e_hook,
            vec![
                (WinEHook::Auto, t!("Varsayılan dosya yöneticisini izle").into()),
                (WinEHook::Always, t!("Her zaman rustyfiles'ı aç").into()),
                (WinEHook::Off, t!("Kapalı (Dosya Gezgini)").into()),
            ],
            |s, v| {
                s.win_e_hook = v;
                if v == WinEHook::Always {
                    s.run_in_background = true;
                }
            },
        ),
    ));
    if s.win_e_hook != WinEHook::Off {
        out.push(card(
            p,
            L::Zap,
            t!("Win + E davranışı"),
            Some(t!("Açık bir rustyfiles penceresi zaten varken Win+E basıldığında ne yapılacağı.")),
            dropdown("win-e-action", p, s.win_e_action, launch_action_options(), |s, v| s.win_e_action = v),
        ));
        out.push(folder_picker_card("win-e-folder", p, t!("Win + E klasörü"), &s.win_e_folder, |s, v| s.win_e_folder = v));
    }

    out.push(section(p, t!("Görev çubuğu ve tepsi simgesinden")));
    out.push(card(
        p,
        L::AppWindow,
        t!("Simgeye tıklandığında"),
        Some(t!("Sabitlenmiş görev çubuğu simgesi, Başlat kısayolu ya da tepsi simgesi rustyfiles açıkken tıklandığında.")),
        dropdown("taskbar-action", p, s.taskbar_action, launch_action_options(), |s, v| s.taskbar_action = v),
    ));

    out.push(section(p, t!("Masaüstünden")));
    out.push(card(
        p,
        L::Monitor,
        t!("Masaüstü boş alanına çift tıklayınca"),
        Some(t!("Windows masaüstündeki boş bir alana çift tıklayarak rustyfiles'ı açar. Masaüstü simgeleri her zamanki gibi çalışır.")),
        dropdown(
            "desktop-dblclick",
            p,
            s.launch_desktop_double_click,
            vec![
                (DesktopDblClick::Off, t!("Kapalı").into()),
                (DesktopDblClick::FocusOrOpen, t!("Açık pencereyi öne getir").into()),
                (DesktopDblClick::NewTab, t!("Açık pencerede yeni sekme aç").into()),
                (DesktopDblClick::NewWindow, t!("Yeni pencere aç").into()),
            ],
            |s, v| {
                s.launch_desktop_double_click = v;
                if v != DesktopDblClick::Off {
                    s.run_in_background = true;
                }
            },
        ),
    ));
    if s.launch_desktop_double_click != DesktopDblClick::Off {
        out.push(folder_picker_card(
            "desktop-dblclick-folder",
            p,
            t!("Masaüstü çift tıklama klasörü"),
            &s.launch_desktop_double_click_folder,
            |s, v| s.launch_desktop_double_click_folder = v,
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use crate::settings::{DesktopDblClick, LaunchAction, Settings, WinEHook};

    #[test]
    fn launch_and_integration_settings_default_and_round_trip() {
        let d = Settings::default();
        assert!(d.run_in_background);
        assert!(d.compact_window);
        assert!(d.sidebar_tree);
        assert!(d.tabs_fit_names);
        assert!(!d.preview_open);
        assert!(d.catch_explorer_windows);
        assert!(!d.auto_update);
        assert_eq!(d.win_e_hook, WinEHook::Always);
        assert_eq!(d.win_e_action, LaunchAction::FocusOrOpen);
        assert!(d.win_e_folder.is_empty());
        assert_eq!(d.taskbar_action, LaunchAction::FocusOrOpen);
        assert_eq!(d.launch_desktop_double_click, DesktopDblClick::FocusOrOpen);
        assert!(d.launch_desktop_double_click_folder.is_empty());
        assert_eq!(DesktopDblClick::Off.as_launch_action(), None);
        assert_eq!(DesktopDblClick::FocusOrOpen.as_launch_action(), Some(LaunchAction::FocusOrOpen));
        assert_eq!(DesktopDblClick::NewTab.as_launch_action(), Some(LaunchAction::NewTab));
        assert_eq!(DesktopDblClick::NewWindow.as_launch_action(), Some(LaunchAction::NewWindow));

        let custom = Settings {
            win_e_hook: WinEHook::Off,
            win_e_action: LaunchAction::NewTab,
            win_e_folder: r"D:\Code".into(),
            taskbar_action: LaunchAction::NewWindow,
            launch_desktop_double_click: DesktopDblClick::Off,
            launch_desktop_double_click_folder: r"C:\Users".into(),
            ..d
        };
        let text = toml::to_string(&custom).unwrap();
        let back: Settings = toml::from_str(&text).unwrap();
        assert_eq!(back.win_e_hook, WinEHook::Off);
        assert_eq!(back.win_e_action, LaunchAction::NewTab);
        assert_eq!(back.win_e_folder, r"D:\Code");
        assert_eq!(back.taskbar_action, LaunchAction::NewWindow);
        assert_eq!(back.launch_desktop_double_click, DesktopDblClick::Off);
        assert_eq!(back.launch_desktop_double_click_folder, r"C:\Users");
    }
}
