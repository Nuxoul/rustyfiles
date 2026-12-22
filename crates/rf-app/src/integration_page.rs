//! Settings → Launching & integration (Directory Opus 13 "Launching Opus" layout):
//! 1. Startup (Windows sign-in launch, silent background vs window, session/pages)
//! 2. Shutdown (exit vs stay resident in system tray)
//! 3. From the Win + E hotkey (independent override, action, optional folder)
//! 4. From the taskbar & tray icon (focus vs new tab vs new window)
//! 5. From the desktop (double-click blank Windows desktop space + optional folder)
//! 6. Explorer replacement (default file manager, intercept Explorer windows, Open/Save dialogs)

use gpui_kit::assets::IconName as L;
use gpui_kit::component::h_flex;
use gpui_kit::*;

use crate::settings::{self, DesktopDblClick, DialogPlacement, LaunchAction, Settings, StartupPref, WinEHook};
use crate::settings_view::{button, card, dropdown, expander, section, sub, sw, switch};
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

pub(crate) fn page(p: &Palette, s: &Settings, cx: &mut App) -> Vec<AnyElement> {
    let start_on = rf_win::dialogs::starts_with_windows();
    let start_bg = rf_win::dialogs::starts_with_windows_background();
    let dfm_on = crate::DEFAULT_FM.load(std::sync::atomic::Ordering::Relaxed);
    let dialogs_on = crate::FILE_DIALOGS.load(std::sync::atomic::Ordering::Relaxed);
    let has_dll = std::env::current_exe().is_ok_and(|e| e.with_file_name(rf_win::dialog_reg::DLL_NAME).exists());
    let win_e_hook = s.win_e_hook;

    let mut out: Vec<AnyElement> = Vec::new();

    // ---- 1. Startup --------------------------------------------------------------------------
    crate::settings_view::part_at(out.len(), crate::settings_nav::Sub::GeneralStartup);
    out.push(section(p, t!("Başlatma")));
    out.push(card(
        p,
        L::Power,
        t!("Windows başladığında rustyfiles'ı aç"),
        None,
        switch("start-win", p, start_on, move |window, _| {
            if let Ok(exe) = std::env::current_exe() {
                if let Err(e) = rf_win::dialogs::set_start_with_windows_mode(&exe, !start_on, start_bg) {
                    log::warn!("start with Windows: {e}");
                }
            }
            window.refresh();
        }),
    ));
    if start_on {
        out.push(card(
            p,
            L::PanelBottom,
            t!("Başlangıç kipi"),
            Some(t!("Arka planda başladığında pencere açılmaz; tepsi simgesi ve kısayollar hemen hazır olur.")),
            crate::select_box::select_box(
                "start-win-mode",
                p,
                if start_bg { t!("Arka planda sessiz başlat") } else { t!("Pencereyi aç") },
                move |_| {
                    vec![
                        crate::select_box::Choice::new(t!("Arka planda sessiz başlat"), start_bg, |window, _| {
                            if let Ok(exe) = std::env::current_exe() {
                                let _ = rf_win::dialogs::set_start_with_windows_mode(&exe, true, true);
                            }
                            window.refresh();
                        }),
                        crate::select_box::Choice::new(t!("Pencereyi aç"), !start_bg, |window, _| {
                            if let Ok(exe) = std::env::current_exe() {
                                let _ = rf_win::dialogs::set_start_with_windows_mode(&exe, true, false);
                            }
                            window.refresh();
                        }),
                    ]
                },
            ),
        ));
    }
    let startup_dd = dropdown(
        "startup",
        p,
        s.startup,
        vec![
            (StartupPref::Continue, t!("Kaldığınız yerden devam edin").into()),
            (StartupPref::NewTab, t!("Yeni sekme aç").into()),
            (StartupPref::Pages, t!("Belirli sayfaları aç").into()),
        ],
        |s, v| s.startup = v,
    );
    let pages = s.startup_pages.clone();
    let pp = *p;
    out.push(expander(
        "startup",
        p,
        L::AppWindow,
        t!("Başlangıç ayarları"),
        None,
        Some(startup_dd),
        move || {
            let mut rows: Vec<AnyElement> = pages
                .iter()
                .enumerate()
                .map(|(i, page)| {
                    let shown = if page.is_empty() { t!("Ana Sayfa").to_string() } else { page.clone() };
                    sub(
                        &pp,
                        &shown,
                        None,
                        button(("sp-del", i), &pp, t!("Kaldır"), move |_, cx| {
                            settings::update(cx, |s| {
                                if i < s.startup_pages.len() {
                                    s.startup_pages.remove(i);
                                }
                            })
                        }),
                    )
                })
                .collect();
            rows.push(sub(
                &pp,
                t!("Belirli sayfalar"),
                Some(t!("\"Belirli sayfaları aç\" seçiliyken açılır.")),
                button("sp-use", &pp, t!("Şu an açık sekmeleri kullan"), |_, cx| {
                    settings::update(cx, |s| {
                        s.startup_pages = s.session_tabs.clone();
                        s.startup = StartupPref::Pages;
                    })
                }),
            ));
            rows
        },
        cx,
    ));

    // ---- 2. Shutdown / background residency --------------------------------------------------
    out.push(section(p, t!("Kapanış ve arka plan")));
    out.push(card(
        p,
        L::PanelBottom,
        t!("Son pencere kapatılınca"),
        Some(t!("Arka planda kalmak yeni pencereyi anında açar; Win+E, masaüstü çift tıklaması ve Explorer yakalama pencere yokken de çalışır.")),
        dropdown(
            "shutdown-mode",
            p,
            s.run_in_background,
            vec![
                (false, t!("Uygulamadan çık").into()),
                (true, t!("Arka planda çalışmaya devam et (tepsi simgesi)").into()),
            ],
            |s, v| s.run_in_background = v,
        ),
    ));
    out.push(card(
        p,
        L::EyeOff,
        t!("Hide system tray icon"),
        Some(t!("Keep running in the background without showing an icon in the notification area")),
        sw("hide-tray-icon", p, s.hide_tray_icon, |s, v| s.hide_tray_icon = v),
    ));
    let needs_bg = s.win_e_hook != WinEHook::Off
        || s.launch_desktop_double_click != DesktopDblClick::Off
        || s.catch_explorer_windows
        || start_on;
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

    // ---- 3. From the Win + E hotkey ----------------------------------------------------------
    crate::settings_view::part_at(out.len(), crate::settings_nav::Sub::Integration);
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

    // ---- 4. From the taskbar & tray icon -----------------------------------------------------
    out.push(section(p, t!("Görev çubuğu ve tepsi simgesinden")));
    out.push(card(
        p,
        L::AppWindow,
        t!("Simgeye tıklandığında"),
        Some(t!("Sabitlenmiş görev çubuğu simgesi, Başlat kısayolu ya da tepsi simgesi rustyfiles açıkken tıklandığında.")),
        dropdown("taskbar-action", p, s.taskbar_action, launch_action_options(), |s, v| s.taskbar_action = v),
    ));

    // ---- 5. From the desktop -----------------------------------------------------------------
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

    // ---- 6. Explorer replacement -------------------------------------------------------------
    out.push(section(p, t!("Dosya Gezgini değiştirme")));
    out.push(card(
        p,
        L::AppWindow,
        t!("Varsayılan dosya yöneticisi olarak ayarla"),
        Some(t!("Klasörler ve Win+E rustyfiles ile açılır. Yalnızca bu kullanıcı için; istediğiniz an geri alınır.")),
        switch("dfm", p, dfm_on, move |_, cx| {
            let exe = std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .spawn(async move {
                        let classes = rf_win::default_fm::CLASSES;
                        let r = if dfm_on {
                            rf_win::default_fm::disable(classes)
                        } else {
                            rf_win::default_fm::enable(&exe, classes)
                        };
                        if let Err(e) = r {
                            log::warn!("default file manager: {e:#}");
                        }
                        // Respect an explicit Win+E override (Always / Off) after toggling default FM.
                        match win_e_hook {
                            WinEHook::Off => {
                                let _ = rf_win::default_fm::set_win_e_registry(&exe, false, classes);
                            }
                            WinEHook::Always => {
                                let _ = rf_win::default_fm::set_win_e_registry(&exe, true, classes);
                            }
                            WinEHook::Auto => {}
                        }
                        crate::DEFAULT_FM.store(rf_win::default_fm::is_enabled(classes), std::sync::atomic::Ordering::Relaxed);
                    })
                    .await;
                cx.update(|cx| {
                    crate::shell::keylayer::sync_main(cx);
                    cx.refresh_windows();
                });
            })
            .detach();
        }),
    ));
    if let Some(other) = rf_win::default_fm::other_folder_handler(rf_win::default_fm::CLASSES) {
        let who = other.program.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| other.command.clone());
        let mut text = t!("{program} klasörleri açan program olarak kayıtlı: Windows klasörleri onunla açar, rustyfiles'ın varsayılan dosya yöneticisi ayarı geçerli olmaz.").replace("{program}", &who);
        if !other.program_exists {
            text.push(' ');
            text.push_str(t!("Bu program artık bulunamıyor, bu yüzden klasörler açılmıyor olabilir (\"Uygulama bulunamadı\")."));
        }
        let take = button("dfm-take-over", p, t!("Yine de rustyfiles kullansın"), move |_, cx| {
            let exe = std::env::current_exe().map(|e| e.display().to_string()).unwrap_or_default();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .spawn(async move {
                        let classes = rf_win::default_fm::CLASSES;
                        let r = rf_win::default_fm::enable(&exe, classes).and_then(|_| rf_win::default_fm::take_over_folders(&exe, classes));
                        if let Err(e) = r {
                            log::warn!("default file manager, taking over: {e:#}");
                        }
                        if win_e_hook == WinEHook::Off {
                            let _ = rf_win::default_fm::set_win_e_registry(&exe, false, classes);
                        }
                        crate::DEFAULT_FM.store(rf_win::default_fm::is_enabled(classes), std::sync::atomic::Ordering::Relaxed);
                    })
                    .await;
                cx.update(|cx| {
                    crate::shell::keylayer::sync_main(cx);
                    cx.refresh_windows();
                });
            })
            .detach();
        });
        out.push(card(p, L::TriangleAlert, t!("Klasörleri başka bir program açıyor"), Some(&text), take));
    }
    out.push(card(
        p,
        L::AppWindow,
        t!("Diğer programlardan açılan klasörler yeni pencerede açılsın"),
        Some(t!("Win+E, masaüstü ya da başka bir program bir klasör açtığında açık pencerede yeni sekme yerine yeni bir pencere açılır.")),
        sw("launch-newwin", p, s.launch_in_new_window, |s, v| s.launch_in_new_window = v),
    ));
    out.push(card(
        p,
        L::ExternalLink,
        t!("Başka programların açtığı Explorer pencereleri"),
        Some(t!("Bir program (örneğin bir indirme yöneticisi) Explorer'ı kendisi açarsa pencere kapanır ve aynı yer rustyfiles'ta açılır. rustyfiles çalışırken geçerlidir.")),
        sw("catch-explorer", p, s.catch_explorer_windows, |s, v| {
            s.catch_explorer_windows = v;
            if v {
                s.run_in_background = true;
            }
        }),
    ));
    if dfm_on {
        crate::settings_view::part_at(out.len(), crate::settings_nav::Sub::FilesArchives);
        out.push(card(
            p,
            L::FileArchive,
            t!("Arşivleri rustyfiles ile aç"),
            Some(t!("Zip, 7z, rar, tar için varsayılan uygulama Windows'ta seçilir. Açılan sayfada rustyfiles'ı varsayılan yapın.")),
            button("dfm-arch", p, t!("Varsayılan uygulamalar"), |_, _| {
                let page = format!("ms-settings:defaultapps?registeredAppUser={}", rf_win::default_fm::APP_NAME);
                if let Err(e) = rf_win::shell::open(std::path::Path::new(&page)) {
                    log::warn!("default apps page: {e:#}");
                }
            }),
        ));
        crate::settings_view::part_at(out.len(), crate::settings_nav::Sub::Integration);
    }
    // (issue 4165: Smart App Control blocks the unsigned dialog DLL inside browsers, so the card says so while it is on)
    let dialogs_desc: String = {
        let base = if has_dll {
            t!("Uygulamaların dosya açma, kaydetme ve klasör seçme pencereleri rustyfiles ile açılır. Pencereye kendi seçeneklerini ekleyen uygulamalarda Windows'un penceresi açılır. Açık uygulamalarda, yeniden başlatınca geçerli olur.")
        } else {
            t!("rustyfiles_dialog.dll bulunamadı: rustyfiles'ı kurulum betiğiyle kurun.")
        };
        if rf_win::smart_app_control::is_on() {
            format!("{base} {}", t!("Akıllı Uygulama Denetimi açık: rustyfiles imzalanana kadar tarayıcılarda indirmeler engellenebilir."))
        } else {
            base.to_string()
        }
    };
    out.push(card(
        p,
        L::FolderOpen,
        t!("Aç / Kaydet pencerelerinde rustyfiles"),
        Some(dialogs_desc.as_str()),
        switch("dlg", p, dialogs_on, move |_, cx| {
            if !has_dll && !dialogs_on {
                return;
            }
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .spawn(async move {
                        let classes = rf_win::dialog_reg::CLASSES;
                        let r = if dialogs_on {
                            rf_win::dialog_reg::disable(classes)
                        } else {
                            crate::dialog_registration(crate::DialogReg::Enable).map(|_| ())
                        };
                        if let Err(e) = r {
                            log::warn!("file dialogs: {e:#}");
                        }
                        crate::FILE_DIALOGS.store(rf_win::dialog_reg::is_enabled(classes), std::sync::atomic::Ordering::Relaxed);
                    })
                    .await;
                cx.update(|cx| cx.refresh_windows());
            })
            .detach();
        }),
    ));
    out.push(card(
        p,
        L::Sparkles,
        t!("Aç / Kaydet penceresinde de HyperGlass"),
        Some(t!("Kapalıyken pencere mattır: arkasındaki program görünmez, yazılar okunaklı kalır. Açıkken ana pencerenin malzemesi kullanılır.")),
        sw("picker-glass", p, s.picker_see_through, |s, v| s.picker_see_through = v),
    ));
    out.push(card(
        p,
        L::PanelLeft,
        t!("Aç / Kaydet penceresinde kenar çubuğu açık"),
        Some(t!("Kapalıyken kenar çubuğu bir simge şerididir, üstüne gelince açılır. Pencerede kenarını sürükleyerek de değişir.")),
        sw("picker-sidebar", p, !s.picker_sidebar_rail, |s, v| s.picker_sidebar_rail = !v),
    ));
    // issue 1022: the dialog used to open on the primary monitor even when the app was on a secondary one
    out.push(card(
        p,
        L::Monitor,
        t!("Aç / Kaydet penceresinin konumu"),
        Some(t!("Diğer programların Aç / Kaydet penceresi programın olduğu ekranda açılır; konumu buradan seçilir.")),
        dropdown(
            "dialog-placement",
            p,
            s.dialog_placement,
            vec![
                (DialogPlacement::Center, t!("Ekranın ortası").into()),
                (DialogPlacement::TopLeft, t!("Sol üst köşe").into()),
            ],
            |s, v| s.dialog_placement = v,
        ),
    ));
    for (i, (app, dir)) in s.dialog_folders.iter().enumerate() {
        let key = app.clone();
        out.push(card(
            p,
            L::Pin,
            app.trim_end_matches(".exe"),
            Some(&format!("{} {dir}", t!("Aç / Kaydet penceresi hep bu klasörde açılır:"))),
            button(("dlg-folder", i), p, t!("Kaldır"), move |_, cx| {
                let key = key.clone();
                crate::settings::update(cx, move |s| {
                    s.dialog_folders.remove(&key);
                });
            }),
        ));
    }
    {
        let apps = s.dialog_windows_apps.clone();
        let pp = *p;
        let add = button("dlg-windows-add", p, t!("Program ekle…"), |_, cx| {
            let (tx, rx) = futures::channel::oneshot::channel::<Option<std::path::PathBuf>>();
            let title = t!("Windows'un Aç / Kaydet penceresini alacak program").to_string();
            let label = t!("Programlar").to_string();
            rf_win::sta::run(move |owner| {
                let _ = tx.send(rf_win::dialogs::pick(owner, &title, rf_win::dialogs::Pick::File { filters: &[(&label, "*.exe")] }));
            });
            cx.spawn(async move |cx| {
                let Ok(Some(exe)) = rx.await else { return };
                let Some(key) = exe.file_name().map(|n| n.to_string_lossy().trim().to_lowercase()).filter(|k| !k.is_empty()) else { return };
                cx.update(|cx| {
                    settings::update(cx, move |s| {
                        if !s.dialog_windows_apps.contains(&key) {
                            s.dialog_windows_apps.push(key);
                            s.dialog_windows_apps.sort();
                        }
                    })
                });
            })
            .detach();
        });
        out.push(expander(
            "dlg-windows-apps",
            p,
            L::AppWindow,
            t!("Windows'un Aç / Kaydet penceresini alan programlar"),
            None,
            Some(add),
            move || {
                apps.iter()
                    .enumerate()
                    .map(|(i, app)| {
                        let key = app.clone();
                        sub(
                            &pp,
                            app.trim_end_matches(".exe"),
                            Some(t!("Bu programda Windows'un Aç / Kaydet penceresi açılır.")),
                            button(("dlg-windows", i), &pp, t!("Kaldır"), move |_, cx| {
                                let key = key.clone();
                                crate::settings::update(cx, move |s| s.dialog_windows_apps.retain(|a| *a != key));
                            }),
                        )
                    })
                    .collect()
            },
            cx,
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
