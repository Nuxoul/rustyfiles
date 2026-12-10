//! The input language (keyboard layout): which ones the user has, which one the window in front is typing in, and a request to switch;
//! with a Japanese, Chinese or Korean layout, the IME's mode too.
//!
//! WHY (issue 21, a user of the dock: "also i don't see language switcher icon"). Windows' taskbar shows the input language beside the
//! clock ("ENG", "TUR") and switches it on a click. With the dock in the taskbar's place nothing showed it, and a user with two
//! layouts could not tell which one a window was in.
//!
//! WHAT IS READ. The layout is a property of a THREAD: each window types in the layout of the thread that owns it, and Alt+Shift (or
//! Win+Space) changes it for the window in front. So "the current language" is the layout of the foreground window's thread, read
//! with two system calls; with a layout that types through an IME the IME's mode is asked too (THE IME MODE, below). The dock looks a
//! few times a second, and only while the user has more than one layout or one that types through an IME.
//!
//! SWITCHING is the request Windows itself defines for it (`WM_INPUTLANGCHANGEREQUEST`, posted to the window in front, as the
//! language bar does): the window's own thread makes the change. A window of a program that runs as administrator does not take a
//! posted message from this process; its layout then stays as it is, which the indicator goes on showing truthfully.
//!
//! THE IME MODE (issue 453). With a Japanese, Chinese or Korean layout, Windows' taskbar also shows whether the IME is on and how it
//! types ("あ" hiragana, "A" off, "カ" katakana; "中"/"英"; "가"/"A"), and a click turns the IME on or off. With the dock in the taskbar's
//! place nothing showed it, and a user with only the Japanese layout saw no button at all (it was for two layouts or more). The mode is
//! asked of the IME's own window of the keyboard's thread (`ImmGetDefaultIMEWnd`, `WM_IME_CONTROL`), as the language bar's helpers do;
//! the question is sent with a short time limit and gives up on a window that does not answer, so a hung program costs nothing.

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Globalization::{GetLocaleInfoEx, LCIDToLocaleName, LOCALE_SISO639LANGNAME2};
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, GetKeyboardLayoutList, HKL};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_INPUTLANGCHANGEREQUEST};

/// `WM_IME_CONTROL` and its requests (imm.h).
const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_SETCONVERSIONMODE: usize = 0x0002;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IMC_SETOPENSTATUS: usize = 0x0006;
/// The conversion-mode bits that decide the symbol (imm.h).
const IME_CMODE_NATIVE: u32 = 0x0001;
const IME_CMODE_KATAKANA: u32 = 0x0002;
const IME_CMODE_FULLSHAPE: u32 = 0x0008;
/// How long the IME's window may take to answer before the question is given up (ms).
const IME_ASK_MS: u32 = 100;

/// The language families that type through an IME, from the primary language of a layout: Chinese, Japanese, Korean.
fn ime_family(lang: u16) -> Option<u16> {
    let primary = lang & 0x03FF;
    matches!(primary, 0x04 | 0x11 | 0x12).then_some(primary)
}

/// Whether a layout's language types through an IME (Japanese, Chinese, Korean).
pub fn is_ime_language(layout: isize) -> bool {
    ime_family(lang_id(layout)).is_some()
}

/// The symbol Windows' taskbar shows for an IME (pure): `open` is whether the IME is on, `conv` its conversion mode. Empty for a
/// language without an IME.
pub fn ime_symbol(lang: u16, open: bool, conv: u32) -> &'static str {
    let native = open && conv & IME_CMODE_NATIVE != 0;
    let full = conv & IME_CMODE_FULLSHAPE != 0;
    match ime_family(lang) {
        Some(0x11) => match (open, native, conv & IME_CMODE_KATAKANA != 0, full) {
            (false, ..) => "A",
            (true, true, true, true) => "カ",
            (true, true, true, false) => "ｶ",
            (true, true, false, _) => "あ",
            (true, false, _, true) => "Ａ",
            (true, false, _, false) => "A",
        },
        Some(0x12) => if native { "가" } else { "A" },
        Some(_) => if native { "中" } else { "英" },
        None => "",
    }
}

/// Sends a `WM_IME_CONTROL` request to the IME window of `focus`; `None` when there is none or it did not answer in time.
fn ime_ask(focus: HWND, request: usize, value: isize) -> Option<usize> {
    unsafe {
        let ime = ImmGetDefaultIMEWnd(focus);
        if ime.0.is_null() {
            return None;
        }
        let mut out = 0usize;
        let ok = SendMessageTimeoutW(ime, WM_IME_CONTROL, WPARAM(request), LPARAM(value), SMTO_ABORTIFHUNG | SMTO_BLOCK, IME_ASK_MS, Some(&mut out));
        (ok.0 != 0).then_some(out)
    }
}

/// The IME symbol of the keyboard's window `focus` that types in `layout`; empty when its language has no IME or the IME did not
/// answer (a program that runs as administrator, or a hung one: the indicator then shows the language's name).
fn ime_of(focus: isize, layout: isize) -> (String, Option<ImeMode>) {
    let lang = lang_id(layout);
    let Some(family) = ime_family(lang) else { return (String::new(), None) };
    let hwnd = HWND(focus as *mut _);
    let Some(open) = ime_ask(hwnd, IMC_GETOPENSTATUS, 0) else { return (String::new(), None) };
    let conv = ime_ask(hwnd, IMC_GETCONVERSIONMODE, 0).unwrap_or(0) as u32;
    // (the mode's name is a Japanese IME's; a Chinese or Korean one has its own modes)
    (ime_symbol(lang, open != 0, conv).to_string(), (family == 0x11).then(|| ime_mode(open != 0, conv)))
}

/// The input modes of a Japanese IME, as its own menu and Windows' list them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImeMode {
    Hiragana,
    FullKatakana,
    FullAlpha,
    HalfKatakana,
    HalfAlpha,
    /// The IME is off: keys type as the layout has them.
    Direct,
}

impl ImeMode {
    pub const ALL: [ImeMode; 6] = [ImeMode::Hiragana, ImeMode::FullKatakana, ImeMode::FullAlpha, ImeMode::HalfKatakana, ImeMode::HalfAlpha, ImeMode::Direct];

    /// The conversion-mode bits of the mode (native, katakana, full shape); `None` for [`ImeMode::Direct`], which is the IME off.
    fn bits(self) -> Option<u32> {
        match self {
            ImeMode::Hiragana => Some(IME_CMODE_NATIVE | IME_CMODE_FULLSHAPE),
            ImeMode::FullKatakana => Some(IME_CMODE_NATIVE | IME_CMODE_KATAKANA | IME_CMODE_FULLSHAPE),
            ImeMode::FullAlpha => Some(IME_CMODE_FULLSHAPE),
            ImeMode::HalfKatakana => Some(IME_CMODE_NATIVE | IME_CMODE_KATAKANA),
            ImeMode::HalfAlpha => Some(0),
            ImeMode::Direct => None,
        }
    }
}

/// The mode of a Japanese IME from its open status and conversion mode (pure).
pub fn ime_mode(open: bool, conv: u32) -> ImeMode {
    if !open {
        return ImeMode::Direct;
    }
    let bits = conv & (IME_CMODE_NATIVE | IME_CMODE_KATAKANA | IME_CMODE_FULLSHAPE);
    ImeMode::ALL.into_iter().find(|m| m.bits() == Some(bits)).unwrap_or(if conv & IME_CMODE_NATIVE != 0 { ImeMode::Hiragana } else { ImeMode::HalfAlpha })
}

/// The conversion mode that puts an IME in `mode` from `conv`, keeping its other bits (romaji input, for one). Pure.
pub fn with_mode(conv: u32, mode: ImeMode) -> Option<u32> {
    mode.bits().map(|b| (conv & !(IME_CMODE_NATIVE | IME_CMODE_KATAKANA | IME_CMODE_FULLSHAPE)) | b)
}

/// The window with the keyboard in the window in front, when it types through a Japanese IME that answers, and the IME's mode
/// now. The dock's menu asks this at the right click, before the menu (which takes the keyboard) is in front.
pub fn japanese_ime_of_foreground() -> Option<(isize, ImeMode)> {
    let (focus, layout) = of_foreground()?;
    if ime_family(lang_id(layout)) != Some(0x11) {
        return None;
    }
    let hwnd = HWND(focus as *mut _);
    let open = ime_ask(hwnd, IMC_GETOPENSTATUS, 0)?;
    let conv = ime_ask(hwnd, IMC_GETCONVERSIONMODE, 0).unwrap_or(0) as u32;
    Some((focus, ime_mode(open != 0, conv)))
}

/// Puts the IME of the window `focus` in `mode` (on, then the conversion mode; or off for direct input). Sends with a short time
/// limit; call it off the interface thread.
pub fn set_ime_mode(focus: isize, mode: ImeMode) -> bool {
    let hwnd = HWND(focus as *mut _);
    let conv = ime_ask(hwnd, IMC_GETCONVERSIONMODE, 0).unwrap_or(0) as u32;
    match with_mode(conv, mode) {
        None => ime_ask(hwnd, IMC_SETOPENSTATUS, 0).is_some(),
        Some(new) => ime_ask(hwnd, IMC_SETOPENSTATUS, 1).is_some() && ime_ask(hwnd, IMC_SETCONVERSIONMODE, new as isize).is_some(),
    }
}

/// What a click on the IME's symbol changes (pure): a Japanese IME is turned on or off (あ ↔ A); a Chinese or Korean IME stays on and
/// goes between its own letters and the Latin ones (中 ↔ 英, 가 ↔ A), as a click on Windows' own symbol does, since those IMEs are
/// used on and switched inside. `(open, conversion mode)` after the click, from the ones before it.
pub fn toggled(lang: u16, open: bool, conv: u32) -> (bool, u32) {
    match ime_family(lang) {
        Some(0x11) | None => (!open, conv),
        Some(_) if !open => (true, conv | IME_CMODE_NATIVE),
        Some(_) => (true, conv ^ IME_CMODE_NATIVE),
    }
}

/// The click on the IME's symbol for the window with the keyboard in the window in front ([`toggled`]). `false` when that window
/// types in a language without an IME, or its IME did not take the request. Sends with a short time limit; call it off the
/// interface thread.
pub fn toggle_foreground_ime() -> bool {
    let Some((focus, layout)) = of_foreground() else { return false };
    let lang = lang_id(layout);
    if ime_family(lang).is_none() {
        return false;
    }
    let hwnd = HWND(focus as *mut _);
    let Some(open) = ime_ask(hwnd, IMC_GETOPENSTATUS, 0) else { return false };
    let conv = ime_ask(hwnd, IMC_GETCONVERSIONMODE, 0).unwrap_or(0) as u32;
    let (open_after, conv_after) = toggled(lang, open != 0, conv);
    let opened = open_after == (open != 0) || ime_ask(hwnd, IMC_SETOPENSTATUS, isize::from(open_after)).is_some();
    opened && (conv_after == conv || ime_ask(hwnd, IMC_SETCONVERSIONMODE, conv_after as isize).is_some())
}

/// The language part of a layout handle (its low word).
pub fn lang_id(layout: isize) -> u16 {
    (layout as usize & 0xFFFF) as u16
}

/// The layouts the user has installed, in the system's order.
pub fn layouts() -> Vec<isize> {
    unsafe {
        let n = GetKeyboardLayoutList(None);
        if n <= 0 {
            return Vec::new();
        }
        let mut list = vec![HKL::default(); n as usize];
        let got = GetKeyboardLayoutList(Some(&mut list));
        list.truncate(got.max(0) as usize);
        list.into_iter().map(|h| h.0 as isize).collect()
    }
}

/// The window that has the keyboard in the window in front, and the layout ITS thread types in. `None` when no window is in front for
/// the moment.
///
/// WHY THE KEYBOARD'S WINDOW (issue 138: the indicator showed another language than Windows' own, and "sometimes when you click the
/// language button, it switches language but does not update the name"). The window in front is not always the one that types: a
/// Store app's frame (`ApplicationFrameWindow`) belongs to a thread of the frame host, and a program may type in a window of another
/// thread. Its layout was read, and the request was posted, to the frame's thread, which neither showed nor took the real language.
/// `GetGUIThreadInfo` names the window with the keyboard focus, as Windows' indicator follows it.
pub fn of_foreground() -> Option<(isize, isize)> {
    use windows::Win32::UI::WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo};
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let fg_tid = GetWindowThreadProcessId(fg, None);
        if fg_tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let focus = if GetGUIThreadInfo(fg_tid, &mut info).is_ok() && !info.hwndFocus.0.is_null() { info.hwndFocus } else { fg };
        let tid = match GetWindowThreadProcessId(focus, None) {
            0 => fg_tid,
            t => t,
        };
        let hkl = GetKeyboardLayout(tid);
        (!hkl.0.is_null()).then_some((focus.0 as isize, hkl.0 as isize))
    }
}

/// The short name Windows' own indicator writes for a layout's language: the three letters of ISO 639-2 in capitals ("ENG", "TUR",
/// "DEU"). When Windows has no such name for the language, the first letters of its locale name ("EN"); never empty for a layout
/// that names a language.
pub fn code(layout: isize) -> String {
    let lang = lang_id(layout);
    if lang == 0 {
        return String::new();
    }
    let mut name = [0u16; 85];
    let n = unsafe { LCIDToLocaleName(u32::from(lang), Some(&mut name), 0) };
    if n <= 1 {
        return String::new();
    }
    let mut out = [0u16; 16];
    let m = unsafe { GetLocaleInfoEx(windows::core::PCWSTR(name.as_ptr()), LOCALE_SISO639LANGNAME2, Some(&mut out)) };
    let three = if m > 1 { String::from_utf16_lossy(&out[..m as usize - 1]) } else { String::new() };
    short_code(&three, &String::from_utf16_lossy(&name[..n as usize - 1]))
}

/// [`code`] from what Windows said (pure): the ISO name when there is one, else the language part of the locale name.
pub fn short_code(iso3: &str, locale_name: &str) -> String {
    let iso = iso3.trim();
    let text = if iso.is_empty() { locale_name.split(['-', '_']).next().unwrap_or("").trim() } else { iso };
    text.chars().take(3).collect::<String>().to_uppercase()
}

/// The layout after `current` in `list`, round and round; the first when `current` is not among them. `None` when there is nothing
/// to switch to (fewer than two layouts).
pub fn next_layout(list: &[isize], current: isize) -> Option<isize> {
    if list.len() < 2 {
        return None;
    }
    let at = list.iter().position(|l| *l == current);
    Some(match at {
        Some(i) => list[(i + 1) % list.len()],
        None => list[0],
    })
}

/// What the indicator shows now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Current {
    /// How many layouts the user has (the input language's button is for two or more).
    pub layouts: usize,
    /// The short name of the layout the window in front types in; empty when there is no window in front or no name.
    pub code: String,
    /// One of the user's layouts types through an IME (Japanese, Chinese, Korean): the IME's mode is shown even with one layout.
    pub has_ime: bool,
    /// The window in front types in a layout whose language types through an IME.
    pub ime_layout: bool,
    /// No window has the keyboard in front (the desktop was clicked): Windows' taskbar then shows the IME's mode as a cross.
    pub no_window: bool,
    /// The IME's symbol for the window in front ("あ", "A", "中"); empty when its layout has no IME or the IME did not answer.
    pub ime: String,
    /// A Japanese IME's mode for the window in front, by which the symbol's tip names it; `None` for another IME or none.
    pub mode: Option<ImeMode>,
}

impl Current {
    /// Whether there is something to show, so the window in front is read: two layouts or more (the input language), or a layout
    /// with an IME (the IME's mode).
    pub fn shown(&self) -> bool {
        self.languages() || self.has_ime
    }

    /// Whether the input language's button is shown: there is another layout to switch to.
    pub fn languages(&self) -> bool {
        self.layouts >= 2
    }
}

/// Reads [`Current`]. A few system calls; the IME's mode is asked with a short time limit (`IME_ASK_MS`), so call it off the
/// interface thread.
pub fn current() -> Current {
    let list = layouts();
    let has_ime = list.iter().any(|l| is_ime_language(*l));
    let mut now = Current { layouts: list.len(), has_ime, ..Default::default() };
    let front = if now.shown() { of_foreground() } else { None };
    now.no_window = now.shown() && front.is_none();
    if let Some((focus, layout)) = front {
        now.code = code(layout);
        (now.ime, now.mode) = ime_of(focus, layout);
        now.ime_layout = is_ime_language(layout);
    }
    now
}

/// Asks the window with the keyboard in the window in front to type in the next layout. The short name of that layout when the
/// request was posted (the window's thread then switches; a window that does not take the message stays as it is, and the next
/// reading shows that).
pub fn switch_foreground_to_next() -> Option<String> {
    let (hwnd, layout) = of_foreground()?;
    let next = next_layout(&layouts(), layout)?;
    unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_INPUTLANGCHANGEREQUEST, WPARAM(0), LPARAM(next)) }.ok()?;
    Some(code(next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_language_is_the_low_word_of_the_layout() {
        // Turkish Q: 0x041F041F; US English with the Turkish F layout loaded for it: 0xF0140409 (sign-extended on 64 bit)
        assert_eq!(lang_id(0x041F_041F), 0x041F);
        assert_eq!(lang_id(0xFFFF_FFFF_F014_0409_u64 as isize), 0x0409);
        assert_eq!(lang_id(0), 0);
    }

    #[test]
    fn the_short_name_is_three_capitals_and_falls_back_to_the_locale() {
        assert_eq!(short_code("eng", "en-US"), "ENG");
        assert_eq!(short_code("tur", "tr-TR"), "TUR");
        assert_eq!(short_code("", "tr-TR"), "TR");
        assert_eq!(short_code("  ", "sr-Cyrl-RS"), "SR");
        assert_eq!(short_code("", ""), "");
        assert_eq!(short_code("longer", "x"), "LON", "never wider than the button");
    }

    #[test]
    fn switching_goes_round_the_layouts_and_needs_two() {
        let (tr, en, de) = (0x041F_041F, 0x0409_0409, 0x0407_0407);
        assert_eq!(next_layout(&[tr, en, de], tr), Some(en));
        assert_eq!(next_layout(&[tr, en, de], de), Some(tr));
        assert_eq!(next_layout(&[tr, en], 0x1234), Some(tr), "a layout that is not in the list: the first");
        assert_eq!(next_layout(&[tr], tr), None);
        assert_eq!(next_layout(&[], tr), None);
    }

    /// On the PC the tests run on: the list is read, every layout in it has a short name, and reading the indicator does not fail
    /// whatever is in front.
    #[test]
    fn the_real_layouts_have_names() {
        let list = layouts();
        assert!(!list.is_empty(), "a Windows session has at least one layout");
        for l in &list {
            let c = code(*l);
            assert!((2..=3).contains(&c.chars().count()) && c == c.to_uppercase(), "{l:#x}: {c:?}");
        }
        let now = current();
        assert_eq!(now.layouts, list.len());
        assert!(now.code.chars().count() <= 3);
        assert!(now.shown() || now.code.is_empty(), "with one layout without an IME there is nothing to show");
        assert!(now.ime.is_empty() || now.has_ime);
    }

    #[test]
    fn the_ime_symbol_is_the_one_windows_shows() {
        let (ja, ko, zh_cn, zh_tw, en) = (0x0411, 0x0412, 0x0804, 0x0404, 0x0409);
        // (MS-IME's usual modes: hiragana is native + full shape; katakana adds the katakana bit)
        assert_eq!(ime_symbol(ja, false, 0x09), "A", "IME off");
        assert_eq!(ime_symbol(ja, true, 0x09), "あ");
        assert_eq!(ime_symbol(ja, true, 0x0B), "カ");
        assert_eq!(ime_symbol(ja, true, 0x03), "ｶ");
        assert_eq!(ime_symbol(ja, true, 0x08), "Ａ");
        assert_eq!(ime_symbol(ja, true, 0x00), "A");
        assert_eq!(ime_symbol(ko, true, 0x01), "가");
        assert_eq!(ime_symbol(ko, false, 0x01), "A");
        assert_eq!(ime_symbol(zh_cn, true, 0x01), "中");
        assert_eq!(ime_symbol(zh_tw, true, 0x00), "英");
        assert_eq!(ime_symbol(en, true, 0x01), "", "no IME for English");
        assert!(is_ime_language(0xE001_0411_u32 as isize) && !is_ime_language(0x0409_0409));
    }

    #[test]
    fn the_japanese_modes_read_and_set_keep_the_other_bits() {
        assert_eq!(ime_mode(false, 0x19), ImeMode::Direct);
        assert_eq!(ime_mode(true, 0x19), ImeMode::Hiragana, "romaji (0x10) is not a mode of its own");
        assert_eq!(ime_mode(true, 0x0B), ImeMode::FullKatakana);
        assert_eq!(ime_mode(true, 0x08), ImeMode::FullAlpha);
        assert_eq!(ime_mode(true, 0x03), ImeMode::HalfKatakana);
        assert_eq!(ime_mode(true, 0x00), ImeMode::HalfAlpha);
        for m in ImeMode::ALL {
            match with_mode(0x19, m) {
                Some(c) => {
                    assert_eq!(ime_mode(true, c), m, "{m:?} round trip");
                    assert_eq!(c & 0x10, 0x10, "{m:?} keeps romaji input");
                }
                None => assert_eq!(m, ImeMode::Direct),
            }
        }
    }

    #[test]
    fn a_click_turns_a_japanese_ime_off_and_switches_chinese_and_korean_inside() {
        let (ja, ko, zh) = (0x0411, 0x0412, 0x0804);
        assert_eq!(toggled(ja, true, 0x19), (false, 0x19), "あ → A: the IME off");
        assert_eq!(toggled(ja, false, 0x19), (true, 0x19));
        assert_eq!(toggled(ko, true, 0x01), (true, 0x00), "가 → A: still on");
        assert_eq!(toggled(ko, true, 0x00), (true, 0x01));
        assert_eq!(toggled(zh, true, 0x09), (true, 0x08), "中 → 英, keeping full shape");
        assert_eq!(toggled(zh, false, 0x00), (true, 0x01), "an IME that was off: on, in its own letters");
        for (l, o, c) in [(ko, true, 0x01), (zh, true, 0x00), (zh, false, 0x08)] {
            let (o2, c2) = toggled(l, o, c);
            assert_ne!(ime_symbol(l, o, c), ime_symbol(l, o2, c2), "{l:#x}: the symbol changes");
        }
    }

    #[test]
    fn one_layout_with_an_ime_shows_the_mode_but_has_nothing_to_switch_to() {
        let ja = Current { layouts: 1, code: "JPN".into(), has_ime: true, ime_layout: true, no_window: false, ime: "あ".into(), mode: Some(ImeMode::Hiragana) };
        assert!(ja.shown() && !ja.languages());
        assert!(Current { layouts: 2, ..ja.clone() }.languages(), "two layouts: the input language's button, as before");
        assert!(!Current { layouts: 1, ..Default::default() }.shown(), "one layout without an IME: nothing to show");
        assert!(Current { layouts: 2, ..Default::default() }.shown());
    }
}

#[cfg(test)]
mod manual {
    /// The keyboard's window in the window in front and its language, as the dock reads them (nothing is switched).
    #[test]
    #[ignore]
    fn manual_read_the_language_of_the_window_in_front() {
        let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize;
        let got = super::of_foreground();
        println!("front {fg:#x}, keyboard's window and layout {got:x?}, code {:?}, layouts {}", got.map(|(_, l)| super::code(l)), super::layouts().len());
        assert!(got.is_some_and(|(_, l)| !super::code(l).is_empty()));
    }
}
