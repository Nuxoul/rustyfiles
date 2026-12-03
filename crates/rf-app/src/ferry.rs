//! Ferry, the Windows side: sending files to rustyfiles on the network's other devices, and taking theirs. The network part is
//! `crates/rf-nearby` (shared with the macOS app); this is the service in the main process, the Status Center cards for the transfers,
//! the small window that asks about an offer or a pairing code, the "Send with Ferry" menu and the Settings page.
//!
//! Off until the user turns it on (Settings > Ferry): it listens on a network port, and Windows' firewall may ask about that. It runs
//! while rustyfiles runs (a window open, or in the notification area).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_nearby::{Config, EstimateSource, LinkKind, NearbyListener, NetStatus, Nearby, Offer, Peer, SpeedResult, TransferResult, Visibility};

use crate::fluent_menu::{Item, MenuIcon};
use crate::settings::{self, FerryVisibility, Settings};
use crate::t;
use crate::theme::{self, Palette};

/// "Everyone" lasts this long, then the crate falls back to trusted devices.
const EVERYONE_MINUTES: u32 = 10;
/// An unanswered question goes away a little after the other side stops waiting (the crate waits three minutes).
const QUESTION_LIFE: Duration = Duration::from_secs(185);
/// How long a completed "files received" card stays visible in the bottom-right corner before auto-closing.
const ARRIVAL_LIFE: Duration = Duration::from_secs(10);
/// Minimum interval between progress repaints on the bottom-right receiving card.
const PROGRESS_DRAW_GAP: Duration = Duration::from_millis(80);
/// Minimum gap between notification chimes so a sub-second transfer chimes once rather than twice.
const CHIME_DEBOUNCE: Duration = Duration::from_millis(1500);
const WINDOW_W: f32 = 380.;
const WINDOW_H: f32 = 176.;

/// What the crate says, carried to the UI thread.
enum Ev {
    Peers(Vec<Peer>),
    Offer(Offer),
    Receiving(Offer),
    Progress(u64, u64, u64),
    Finished(u64, TransferResult),
    Code(String, String),
    Paired(String),
    Visibility(Visibility),
    Status(NetStatus),
    /// A click on one of our toasts: its argument (`ferry:yes:<key>`, `ferry:no:<key>`, `ferry:show:<key>`, `ferry:open:<path>`).
    #[allow(dead_code)]
    Toast(String),
    Speed(String, SpeedResult),
}

struct Listener(mpsc::UnboundedSender<Ev>);

impl NearbyListener for Listener {
    fn peers_changed(&self, peers: Vec<Peer>) {
        let _ = self.0.unbounded_send(Ev::Peers(peers));
    }
    fn offer(&self, offer: Offer) {
        let _ = self.0.unbounded_send(Ev::Offer(offer));
    }
    fn receiving(&self, offer: Offer) {
        let _ = self.0.unbounded_send(Ev::Receiving(offer));
    }
    fn progress(&self, transfer: u64, done: u64, total: u64) {
        let _ = self.0.unbounded_send(Ev::Progress(transfer, done, total));
    }
    fn finished(&self, transfer: u64, result: TransferResult) {
        let _ = self.0.unbounded_send(Ev::Finished(transfer, result));
    }
    fn pairing_code(&self, peer: String, code: String) {
        let _ = self.0.unbounded_send(Ev::Code(peer, code));
    }
    fn paired(&self, peer: String, _ok: bool) {
        let _ = self.0.unbounded_send(Ev::Paired(peer));
    }
    fn speed_measured(&self, peer: String, result: SpeedResult) {
        let _ = self.0.unbounded_send(Ev::Speed(peer, result));
    }
    fn visibility_changed(&self, visibility: Visibility) {
        let _ = self.0.unbounded_send(Ev::Visibility(visibility));
    }
    fn status(&self, status: NetStatus) {
        let _ = self.0.unbounded_send(Ev::Status(status));
    }
}

/// A transfer's news for its Status Center card's worker thread.
enum Step {
    Progress(u64, u64),
    End(TransferResult),
}

/// Something the user is asked about.
#[derive(Clone)]
enum Question {
    Offer(Offer),
    Pair { peer: String, name: String, code: String },
}

impl Question {
    fn key(&self) -> String {
        match self {
            Question::Offer(o) => format!("offer-{}", o.id),
            Question::Pair { peer, .. } => format!("pair-{peer}"),
        }
    }
}

/// What it was started with: a change of any of these starts it anew (the crate takes them once).
/// `auto_accept_trusted` and visibility are updated live on the running [`Nearby`] instance.
#[derive(Clone, PartialEq)]
struct Started {
    name: String,
    inbox: String,
}

/// An active incoming file transfer currently shown in the bottom-right Ferry HUD card.
#[derive(Clone, Debug)]
struct ActiveReceive {
    transfer: u64,
    from_name: String,
    summary: String,
    done: u64,
    total: u64,
    last_draw: std::time::Instant,
}

/// A completed incoming file arrival shown in the bottom-right Ferry HUD card with a one-click reveal button.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ArrivalNotice {
    id: u64,
    from_name: String,
    summary: String,
    folder_label: String,
    first_path: String,
}

/// What the bottom-right Ferry popup window currently displays (in priority order).
#[derive(Clone)]
enum PopupCard {
    Question(Question),
    Receiving(ActiveReceive),
    Arrived(ArrivalNotice),
}

#[derive(Default)]
pub struct Ferry {
    nearby: Option<Arc<Nearby>>,
    started: Option<Started>,
    peers: Vec<Peer>,
    /// Why discovery or the whole service could not start, for the Settings page.
    problem: Option<String>,
    transfers: HashMap<u64, std::sync::mpsc::Sender<Step>>,
    /// The transfers coming in, with the name of the device they come from.
    incoming: HashMap<u64, String>,
    /// Active incoming transfers displayed in the bottom-right HUD card with live progress.
    active_receives: Vec<ActiveReceive>,
    /// Completed incoming arrivals displayed in the bottom-right HUD card until clicked or timed out.
    arrivals: Vec<ArrivalNotice>,
    next_arrival: u64,
    /// Last notification chime time (prevents double-chime on instant transfers).
    last_chime: Option<std::time::Instant>,
    questions: Vec<Question>,
    /// The questions asked in a toast (by key); kept for cleanup if any legacy toast was posted.
    in_toast: std::collections::HashSet<String>,
    window: Option<WindowHandle<QuestionView>>,
    events: Option<mpsc::UnboundedSender<Ev>>,
    /// Settings > Ferry is on screen: see [`page_seen`].
    viewing: Option<Viewing>,
    /// The speed tests running now (by device), and the last result with each device in this run.
    measuring: std::collections::HashSet<String>,
    speeds: HashMap<String, SpeedResult>,
    /// Each question's asking (by key), so that the three-minute end of an earlier one with the same key does not take a newer one
    /// away (issue 398: pairing again within three minutes, the panel went at the first try's end).
    asked: HashMap<String, u64>,
    next_ask: u64,
    /// Cached Windows Defender Firewall status for the running `rustyfiles.exe` binary.
    firewall: Option<rf_win::firewall::FerryFirewallState>,
    /// True while an elevated `netsh` firewall allow operation is in progress.
    firewall_busy: bool,
}

/// Settings > Ferry on screen, in `window`, last drawn at `seen`; `restore` is the visibility to go back to when it goes.
struct Viewing {
    window: AnyWindowHandle,
    seen: std::time::Instant,
    restore: Option<FerryVisibility>,
}

/// The user picked a visibility in the list: a choice that stays when the page goes.
static CHOSEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The page counts as gone when it was not drawn for this long (its window is redrawn every two seconds while it is open).
const PAGE_GONE: Duration = Duration::from_secs(5);

impl Global for Ferry {}

/// At start, in the main process only: Ferry follows the settings from here on ([`apply`], called by every settings change).
pub fn init(cx: &mut App) {
    let (tx, mut rx) = mpsc::unbounded::<Ev>();
    cx.set_global(Ferry { events: Some(tx), ..Default::default() });
    cx.spawn(async move |cx| {
        while let Some(ev) = rx.next().await {
            cx.update(|cx| on_event(ev, cx));
        }
    })
    .detach();
    // "everyone" never outlives a run: it is a ten-minute state
    if cx.global::<Settings>().ferry_visibility == FerryVisibility::Everyone {
        settings::update(cx, |s| s.ferry_visibility = FerryVisibility::Trusted);
    }
    apply(cx);
}

/// Brings the service in line with the settings: starts or stops it, starts it anew when its name or folder changed, sets who sees
/// this PC. Cheap when nothing changed.
pub fn apply(cx: &mut App) {
    if cx.try_global::<Ferry>().is_none() {
        return;
    }
    let s = cx.global::<Settings>();
    let want = s.ferry_enabled.then(|| Started { name: name_of(s), inbox: inbox_of(s).to_string_lossy().into_owned() });
    let auto_accept_trusted = s.ferry_auto_accept_trusted;
    let vis = match s.ferry_visibility {
        FerryVisibility::Off => Visibility::Off,
        FerryVisibility::Trusted => Visibility::Trusted,
        FerryVisibility::Everyone => Visibility::Everyone,
    };
    if cx.global::<Ferry>().started != want {
        stop(cx);
        if let Some(w) = want {
            start(w, auto_accept_trusted, cx);
        }
        cx.refresh_windows();
    }
    if let Some(n) = cx.global::<Ferry>().nearby.clone() {
        if n.visibility() != vis {
            n.set_visibility(vis);
        }
        if n.auto_accept_trusted() != auto_accept_trusted {
            n.set_auto_accept_trusted(auto_accept_trusted);
        }
    }
}

fn start(w: Started, auto_accept_trusted: bool, cx: &mut App) {
    let Some(tx) = cx.global::<Ferry>().events.clone() else { return };
    let Some(dir) = settings::app_dir().map(|d| d.join("ferry")) else { return };
    let config = Config {
        name: w.name.clone(),
        os: "windows".into(),
        state_dir: dir.to_string_lossy().into_owned(),
        inbox: w.inbox.clone(),
        auto_accept_trusted,
        port: 0,
        discovery: true,
        everyone_minutes: EVERYONE_MINUTES,
        local_only: false,
    };
    let f = cx.global_mut::<Ferry>();
    f.started = Some(w);
    match Nearby::start(config, Arc::new(Listener(tx))) {
        Ok(n) => {
            f.nearby = Some(n);
            f.problem = None;
            watch_link(cx);
            refresh_firewall_status(cx);
        }
        Err(e) => {
            log::warn!("ferry: cannot start: {e}");
            f.problem = Some(e.to_string());
        }
    }
}

fn stop(cx: &mut App) {
    let f = cx.global_mut::<Ferry>();
    f.started = None;
    f.peers.clear();
    f.problem = None;
    f.questions.clear();
    for key in f.in_toast.drain() {
        rf_win::toast_post::remove(crate::installer::APP_ID, &key);
    }
    f.incoming.clear();
    f.active_receives.clear();
    f.arrivals.clear();
    f.viewing = None;
    // (the cards' workers see their channel go and end as cancelled)
    f.transfers.clear();
    let window = f.window.take();
    if let Some(n) = f.nearby.take() {
        // stopping waits for the runtime: not on the UI thread
        std::thread::spawn(move || n.stop());
    }
    if let Some(w) = window {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
}

fn name_of(s: &Settings) -> String {
    let name = s.ferry_name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}

fn inbox_of(s: &Settings) -> PathBuf {
    let custom = s.ferry_inbox.trim();
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_default()
}

/// Returns the user's custom nickname for `peer_id` when set and non-empty, otherwise the device's advertised name.
pub(crate) fn peer_display_name(
    peer_id: &str,
    advertised_name: &str,
    aliases: &std::collections::BTreeMap<String, String>,
) -> String {
    aliases
        .get(peer_id)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| advertised_name.to_string())
}

/// Sets or clears a local nickname for `peer_id`. Blank input removes the override so the device's own name is shown.
pub(crate) fn set_peer_alias(aliases: &mut std::collections::BTreeMap<String, String>, peer_id: &str, raw_alias: &str) {
    let trimmed = raw_alias.trim();
    if trimmed.is_empty() {
        aliases.remove(peer_id);
    } else {
        aliases.insert(peer_id.to_string(), trimmed.to_string());
    }
}

fn display_name_for(peer_id: &str, advertised_name: &str, cx: &App) -> String {
    cx.try_global::<Settings>()
        .map(|s| peer_display_name(peer_id, advertised_name, &s.ferry_peer_aliases))
        .unwrap_or_else(|| advertised_name.to_string())
}

fn prompt_rename_peer(peer_id: String, original_name: String, window: &mut Window, cx: &mut App) {
    let current = cx.global::<Settings>().ferry_peer_aliases.get(&peer_id).cloned().unwrap_or_default();
    let ok = crate::prompt::Button::new(t!("Kaydet"), crate::prompt::Kind::Primary, move |text, _, cx| {
        let text = text.unwrap_or_default();
        let id = peer_id.clone();
        settings::update(cx, |s| set_peer_alias(&mut s.ferry_peer_aliases, &id, &text));
        Ok(())
    });
    crate::prompt::show(
        t!("Cihaz takma adı"),
        Some(t!("Yalnız bu bilgisayarda görünür. Boş bırakırsanız cihazın kendi adı kullanılır.").to_string()),
        Some((current, original_name)),
        vec![ok, crate::prompt::Button::cancel()],
        window,
        cx,
    );
}

/// Whether Ferry runs (the menu offers it only then).
pub(crate) fn running(cx: &App) -> bool {
    cx.try_global::<Ferry>().is_some_and(|f| f.nearby.is_some())
}

fn on_event(ev: Ev, cx: &mut App) {
    match ev {
        Ev::Peers(peers) => {
            cx.global_mut::<Ferry>().peers = peers;
            cx.refresh_windows();
        }
        Ev::Offer(mut offer) => {
            offer.from_name = display_name_for(&offer.from_id, &offer.from_name, cx);
            ask(Question::Offer(offer), cx);
        }
        Ev::Receiving(mut offer) => {
            offer.from_name = display_name_for(&offer.from_id, &offer.from_name, cx);
            let dest = inbox_of(cx.global::<Settings>());
            cx.global_mut::<Ferry>().incoming.insert(offer.transfer, offer.from_name.clone());
            incoming_started(&offer, cx);
            track(cx, offer.transfer, format!("{}: {}", t!("Ferry ile alınıyor"), offer.from_name), Some(dest));
        }
        Ev::Progress(transfer, done, total) => {
            let mut should_redraw = false;
            {
                let f = cx.global_mut::<Ferry>();
                if let Some(tx) = f.transfers.get(&transfer) {
                    let _ = tx.send(Step::Progress(done, total));
                }
                if let Some(rx) = f.active_receives.iter_mut().find(|r| r.transfer == transfer) {
                    rx.done = done;
                    if total > 0 {
                        rx.total = total;
                    }
                    if rx.last_draw.elapsed() >= PROGRESS_DRAW_GAP || (total > 0 && done >= total) {
                        rx.last_draw = std::time::Instant::now();
                        should_redraw = true;
                    }
                }
            }
            if should_redraw {
                sync_window(cx);
            }
        }
        Ev::Finished(transfer, result) => {
            let from = {
                let f = cx.global_mut::<Ferry>();
                f.active_receives.retain(|r| r.transfer != transfer);
                f.incoming.remove(&transfer)
            };
            if let Some(from) = from
                && result.ok
            {
                arrived(transfer, from, result.paths.clone(), cx);
            } else {
                sync_window(cx);
            }
            if let Some(tx) = cx.global_mut::<Ferry>().transfers.remove(&transfer) {
                let _ = tx.send(Step::End(result));
            }
        }
        Ev::Toast(arg) => on_toast(&arg, cx),
        Ev::Speed(peer, result) => {
            let f = cx.global_mut::<Ferry>();
            f.measuring.remove(&peer);
            f.speeds.insert(peer, result);
            cx.refresh_windows();
        }
        Ev::Code(peer, code) => {
            let raw = cx.global::<Ferry>().peers.iter().find(|p| p.id == peer).map(|p| p.name.clone()).unwrap_or_else(|| peer.clone());
            let name = display_name_for(&peer, &raw, cx);
            ask(Question::Pair { peer, name, code }, cx);
        }
        Ev::Paired(peer) => {
            forget_question(&Question::Pair { peer, name: String::new(), code: String::new() }.key(), cx);
            // A pairing is over: no pairing question stays, whatever device it named (issue 394: the panel stayed on the screen
            // after a pairing that worked). Two pairings at once are not a thing a user does.
            let keys: Vec<String> = cx.global::<Ferry>().questions.iter().filter(|q| matches!(q, Question::Pair { .. })).map(Question::key).collect();
            for key in keys {
                forget_question(&key, cx);
            }
            cx.refresh_windows();
        }
        Ev::Visibility(v) => {
            // (the ten-minute fall-back is not undone when the page goes)
            if let Some(view) = cx.global_mut::<Ferry>().viewing.as_mut() {
                view.restore = None;
            }
            let vis = match v {
                Visibility::Off => FerryVisibility::Off,
                Visibility::Trusted => FerryVisibility::Trusted,
                Visibility::Everyone => FerryVisibility::Everyone,
            };
            settings::update(cx, |s| s.ferry_visibility = vis);
        }
        Ev::Status(status) => {
            cx.global_mut::<Ferry>().problem = match status {
                NetStatus::Ready => None,
                NetStatus::DiscoveryUnavailable { reason } => Some(reason),
            };
            cx.refresh_windows();
        }
    }
}

/// A Status Center card for a transfer: its progress, its end, and its cancel button stopping the transfer.
fn track(cx: &mut App, transfer: u64, title: String, dest: Option<PathBuf>) {
    let Some(nearby) = cx.global::<Ferry>().nearby.clone() else { return };
    let (tx, rx) = std::sync::mpsc::channel::<Step>();
    cx.global_mut::<Ferry>().transfers.insert(transfer, tx);
    let id = crate::status_center::start_with_id(
        cx,
        title,
        move |tracker| {
            let mut cancelled = false;
            loop {
                match rx.recv_timeout(Duration::from_millis(150)) {
                    Ok(Step::Progress(done, total)) => {
                        tracker.bytes.set(done, total);
                        let part = if total == 0 { 0 } else { (done.min(total) * 1000 / total) as u32 };
                        (tracker.on_progress)(1000, part, None);
                    }
                    Ok(Step::End(r)) if r.ok => return Ok(true),
                    Ok(Step::End(r)) if r.cancelled || cancelled => return Ok(false),
                    Ok(Step::End(r)) => return Err(anyhow::anyhow!("{}", failure_text(r.error.as_deref()))),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if !cancelled && tracker.cancel.load(Ordering::Relaxed) {
                            cancelled = true;
                            nearby.cancel(transfer);
                        }
                    }
                    // (Ferry stopped meanwhile)
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
                }
            }
        },
        None,
    );
    if dest.is_some() {
        crate::status_center::set_extras(cx, id, None, dest, None);
    }
}

/// The crate's reasons are English sentences for logs: the ones a user meets get words of the interface.
fn failure_text(error: Option<&str>) -> String {
    let e = error.unwrap_or_default();
    let has = |s: &str| e.contains(s);
    if has("only takes files from its trusted devices") {
        t!("O cihaz yalnızca güvenilir cihazlarından dosya alıyor. Önce eşleştirin.").to_string()
    } else if has("declined") {
        t!("Karşı taraf reddetti.").to_string()
    } else if has("did not answer") || has("no answer") || has("timed out") {
        if let Some(addr) = e.strip_suffix(" did not answer").filter(|s| s.parse::<std::net::SocketAddr>().is_ok()) {
            format!("{addr} · {}", t!("Cihaz yanıt vermedi."))
        } else {
            t!("Cihaz yanıt vermedi.").to_string()
        }
    } else if has("busy with another speed test") {
        t!("O cihazla az önce hız ölçüldü; birkaç saniye sonra yeniden deneyin.").to_string()
    } else if has("busy with other offers") {
        t!("O cihazda yanıt bekleyen bir teklifiniz zaten var.").to_string()
    } else if has("arrived damaged") {
        t!("Bir dosya bozuk geldi. Yeniden gönderin: kalan kısım kaldığı yerden gelir.").to_string()
    } else if e.is_empty() {
        t!("Aktarım yarıda kaldı.").to_string()
    } else {
        e.to_string()
    }
}

// ------------------------------------------------------------------------------------------------------------------ questions

/// Plays the Windows notification sound, debounced so a very fast transfer chimes once rather than twice.
fn chime(cx: &mut App) {
    let play = {
        let f = cx.global_mut::<Ferry>();
        let due = f.last_chime.is_none_or(|t| t.elapsed() >= CHIME_DEBOUNCE);
        if due {
            f.last_chime = Some(std::time::Instant::now());
        }
        due
    };
    if play {
        rf_win::sound::notify();
    }
}

/// Human-readable summary of an offer's items ("photo.jpg", or "photo.jpg and 3 items"). Pure.
fn offer_summary(names: &[String], file_count: u64) -> String {
    match names.len() {
        0 => crate::i18n::items(file_count as usize),
        1 => names[0].clone(),
        n => format!("{} {} {}", names[0], t!("ve"), crate::i18n::items(n - 1)),
    }
}

/// Human-readable summary and destination folder label for received file paths. Pure.
fn arrival_summary(paths: &[String]) -> (String, String) {
    let first = paths.first().map(String::as_str).unwrap_or_default();
    let p = std::path::Path::new(first);
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| first.to_string());
    let what = if paths.len() <= 1 {
        name
    } else {
        format!("{name} {} {}", t!("ve"), crate::i18n::items(paths.len() - 1))
    };
    let folder = p.parent().map(|d| d.display().to_string()).unwrap_or_default();
    (what, folder)
}

/// Transfer completion percentage (0..=100), or `None` when total byte count is unknown. Pure.
fn progress_percent(done: u64, total: u64) -> Option<u8> {
    (total > 0).then(|| ((done.min(total).saturating_mul(100)) / total).min(100) as u8)
}

/// Picks the next card to display in the bottom-right Ferry popup (Questions > Active receives > Arrivals).
fn pick_popup_card(f: &Ferry) -> Option<(PopupCard, usize)> {
    let qs: Vec<Question> = f.questions.iter().filter(|q| !f.in_toast.contains(&q.key())).cloned().collect();
    let total = qs.len() + f.active_receives.len() + f.arrivals.len();
    if let Some(q) = qs.into_iter().next() {
        return Some((PopupCard::Question(q), total.saturating_sub(1)));
    }
    if let Some(rx) = f.active_receives.first().cloned() {
        return Some((PopupCard::Receiving(rx), total.saturating_sub(1)));
    }
    if let Some(arr) = f.arrivals.last().cloned() {
        return Some((PopupCard::Arrived(arr), total.saturating_sub(1)));
    }
    None
}

/// Asks in the bottom-right Ferry popup window (reliable regardless of Windows Toast AUMID or Focus Assist).
fn ask(q: Question, cx: &mut App) {
    let key = q.key();
    let f = cx.global_mut::<Ferry>();
    f.questions.retain(|x| x.key() != key);
    f.questions.push(q);
    f.next_ask += 1;
    let this = f.next_ask;
    f.asked.insert(key.clone(), this);
    chime(cx);
    sync_window(cx);
    // the other side stops waiting after three minutes: the question goes with it (only this asking of it)
    cx.spawn(async move |cx| {
        cx.background_executor().timer(QUESTION_LIFE).await;
        cx.update(|cx| {
            if cx.has_global::<Ferry>() && cx.global::<Ferry>().asked.get(&key) == Some(&this) {
                forget_question(&key, cx);
            }
        });
    })
    .detach();
}

fn answer(q: &Question, yes: bool, cx: &mut App) {
    forget_question(&q.key(), cx);
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    match q {
        Question::Offer(o) if yes => {
            let dest = inbox_of(cx.global::<Settings>());
            n.accept(o.id, dest.to_string_lossy().into_owned());
            {
                let f = cx.global_mut::<Ferry>();
                f.incoming.insert(o.transfer, o.from_name.clone());
                f.active_receives.retain(|r| r.transfer != o.transfer);
                f.active_receives.push(ActiveReceive {
                    transfer: o.transfer,
                    from_name: o.from_name.clone(),
                    summary: offer_summary(&o.names, o.file_count),
                    done: 0,
                    total: o.total_bytes,
                    last_draw: std::time::Instant::now(),
                });
            }
            sync_window(cx);
            track(cx, o.transfer, format!("{}: {}", t!("Ferry ile alınıyor"), o.from_name), Some(dest));
        }
        Question::Offer(o) => n.reject(o.id),
        Question::Pair { peer, .. } => n.confirm_pairing(peer.clone(), yes),
    }
}

fn cancel_receive(transfer: u64, cx: &mut App) {
    let nearby = {
        let f = cx.global_mut::<Ferry>();
        f.active_receives.retain(|r| r.transfer != transfer);
        f.nearby.clone()
    };
    if let Some(n) = nearby {
        n.cancel(transfer);
    }
    sync_window(cx);
}

fn dismiss_arrival(id: u64, cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    cx.global_mut::<Ferry>().arrivals.retain(|a| a.id != id);
    sync_window(cx);
}

fn open_arrival(id: u64, path: String, cx: &mut App) {
    dismiss_arrival(id, cx);
    crate::workspace::route_ipc_shown(format!("{}{path}", crate::workspace::SELECT_PREFIX), cx);
}

/// A question is no longer asked (answered, given up, or out of time): out of the window, and its toast taken away.
fn forget_question(key: &str, cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    let f = cx.global_mut::<Ferry>();
    f.questions.retain(|x| x.key() != key);
    f.asked.remove(key);
    if f.in_toast.remove(key) {
        rf_win::toast_post::remove(crate::installer::APP_ID, key);
    }
    sync_window(cx);
}

/// What a question says: its title, its lines, a pairing's code, and its two answers.
fn texts(q: &Question) -> (String, Vec<String>, Option<String>, &'static str, &'static str) {
    match q {
        Question::Offer(o) => {
            // "photo.jpg", or "photo.jpg and 3 items" (the top-level names: a folder counts once)
            let what = match o.names.len() {
                0 => crate::i18n::items(o.file_count as usize),
                1 => o.names[0].clone(),
                n => format!("{} {} {}", o.names[0], t!("ve"), crate::i18n::items(n - 1)),
            };
            let mut lines = vec![format!("{} · {}", what, rf_core::format::size(o.total_bytes))];
            // (a device that was never paired can call itself anything)
            if !o.trusted {
                lines.push(t!("Eşleşmemiş cihaz: adı doğrulanamaz").to_string());
            }
            (format!("{} {}", o.from_name, t!("dosya göndermek istiyor")), lines, None, t!("Reddet"), t!("Kabul et"))
        }
        Question::Pair { name, code, .. } => (
            format!("{}: {name}", t!("Eşleştir")),
            vec![t!("İki cihazda da aynı kodun göründüğünden emin olun. Eşleşen cihazlar birbirine sormadan dosya gönderebilir.").to_string()],
            Some(format!("{} {}", &code[..3.min(code.len())], &code[3.min(code.len())..])),
            t!("İptal"),
            t!("Eşleştir"),
        ),
    }
}

/// Windows shows our toasts only for the installed app: its Start menu shortcut carries the AppUserModelID. A build from the source
/// tree or the portable zip has none, and a toast would vanish without a word: those ask in the window.
#[allow(dead_code)]
fn toasts_usable() -> bool {
    dirs::data_dir().is_some_and(|d| d.join(r"Microsoft\Windows\Start Menu\Programs\rustyfiles.lnk").exists())
}

#[allow(dead_code)]
fn toast_question(q: &Question, cx: &App) -> bool {
    if !toasts_usable() {
        return false;
    }
    let Some(tx) = cx.global::<Ferry>().events.clone() else { return false };
    let key = q.key();
    let (title, lines, code, no, yes) = texts(q);
    let mut all: Vec<String> = code.map(|c| format!("{} {c}", t!("Kod:"))).into_iter().collect();
    all.extend(lines);
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    let buttons = [
        rf_win::toast_post::Button { label: no.to_string(), argument: format!("ferry:no:{key}") },
        rf_win::toast_post::Button { label: yes.to_string(), argument: format!("ferry:yes:{key}") },
    ];
    let toast = rf_win::toast_post::Toast { tag: &key, title: &title, lines: &refs, launch: &format!("ferry:show:{key}"), buttons: &buttons, stays: true };
    match rf_win::toast_post::show(crate::installer::APP_ID, &toast, move |arg| {
        let _ = tx.unbounded_send(Ev::Toast(arg));
    }) {
        Ok(()) => true,
        Err(e) => {
            log::info!("ferry: no toast ({e}); asking in the window");
            false
        }
    }
}

fn on_toast(arg: &str, cx: &mut App) {
    let mut parts = arg.splitn(3, ':');
    let (Some("ferry"), Some(kind), Some(rest)) = (parts.next(), parts.next(), parts.next()) else { return };
    match kind {
        "yes" | "no" => {
            let q = cx.global::<Ferry>().questions.iter().find(|q| q.key() == rest).cloned();
            if let Some(q) = q {
                answer(&q, kind == "yes", cx);
            }
        }
        // a click on the question's toast itself: it goes away, so the question moves to the window
        "show" => {
            cx.global_mut::<Ferry>().in_toast.remove(rest);
            sync_window(cx);
        }
        "open" => {
            crate::workspace::route_ipc_shown(format!("{}{rest}", crate::workspace::SELECT_PREFIX), cx);
        }
        _ => {}
    }
}

/// A trusted device's files started coming in without a question: opens the bottom-right receiving card
/// with live progress and plays the notification chime so the receiver immediately sees the transfer.
fn incoming_started(offer: &Offer, cx: &mut App) {
    {
        let f = cx.global_mut::<Ferry>();
        f.active_receives.retain(|r| r.transfer != offer.transfer);
        f.active_receives.push(ActiveReceive {
            transfer: offer.transfer,
            from_name: offer.from_name.clone(),
            summary: offer_summary(&offer.names, offer.file_count),
            done: 0,
            total: offer.total_bytes,
            last_draw: std::time::Instant::now(),
        });
    }
    chime(cx);
    sync_window(cx);
}

/// Files came in: each is marked as come from another computer (SmartScreen asks before a program among them runs),
/// and a bottom-right arrival card appears with a one-click "Show in folder" button (auto-closes after 10 seconds).
fn arrived(_transfer: u64, from: String, paths: Vec<String>, cx: &mut App) {
    let referrer = format!("ferry://{from}");
    let marked = paths.clone();
    std::thread::spawn(move || {
        for p in &marked {
            mark_tree(std::path::Path::new(p), &referrer);
        }
    });
    let Some(first) = paths.first().cloned() else {
        sync_window(cx);
        return;
    };
    let (summary, folder_label) = arrival_summary(&paths);
    let id = {
        let f = cx.global_mut::<Ferry>();
        f.next_arrival += 1;
        let id = f.next_arrival;
        f.arrivals.push(ArrivalNotice {
            id,
            from_name: from,
            summary,
            folder_label,
            first_path: first,
        });
        if f.arrivals.len() > 5 {
            f.arrivals.remove(0);
        }
        id
    };
    chime(cx);
    sync_window(cx);
    cx.spawn(async move |cx| {
        cx.background_executor().timer(ARRIVAL_LIFE).await;
        cx.update(|cx| dismiss_arrival(id, cx));
    })
    .detach();
}

/// Marks a received file, or every file in a received folder (links are not followed).
fn mark_tree(path: &std::path::Path, from: &str) {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.is_dir() {
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten() {
                mark_tree(&e.path(), from);
            }
        }
    } else if meta.is_file()
        && let Err(e) = rf_win::fileinfo::mark_downloaded(path, from)
    {
        log::info!("ferry: cannot mark {}: {e}", path.display());
    }
}

/// The bottom-right Ferry HUD window: open while any question, active receive, or arrival notice is pending.
fn sync_window(cx: &mut App) {
    let Some(f) = cx.try_global::<Ferry>() else { return };
    let empty = pick_popup_card(f).is_none();
    let window = f.window;
    // (an answer comes from a click IN the window, while the window is busy and cannot be updated: the update failed, the handle
    // was dropped all the same, and the empty window stayed on the screen with nothing to close it, issue 394; so it is done next)
    match (empty, window) {
        (true, Some(w)) => {
            cx.global_mut::<Ferry>().window = None;
            cx.defer(move |cx| {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            });
        }
        (false, Some(w)) => {
            cx.defer(move |cx| {
                if w.update(cx, |_, _, cx| cx.notify()).is_err() && cx.try_global::<Ferry>().is_some_and(|f| f.window == Some(w)) {
                    cx.global_mut::<Ferry>().window = None;
                    open_window(cx);
                }
            });
        }
        (false, None) => open_window(cx),
        (true, None) => {}
    }
}

/// At the bottom right of the main screen, over the other windows, without taking the keyboard from the app in front.
fn open_window(cx: &mut App) {
    let Some(display) = cx.primary_display() else { return };
    let area = display.visible_bounds();
    let origin = point(area.origin.x + area.size.width - px(WINDOW_W + 16.), area.origin.y + area.size.height - px(WINDOW_H + 16.));
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, size(px(WINDOW_W), px(WINDOW_H))))),
        display_id: Some(display.id()),
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        // the app's own popup look: on HyperGlass when that is the backdrop (as the quick search), else Windows' acrylic; the popup
        // menus' material when one is chosen (issue 380)
        window_background: match cx.global::<Settings>().menu_material.for_panel(glassy(cx), false, crate::settings::materials_available()) {
            Some((_, bg, _)) => bg,
            None => crate::theme::popup_material(glassy(cx)),
        },
        ..Default::default()
    };
    let glass = match cx.global::<Settings>().menu_material.for_panel(glassy(cx), false, crate::settings::materials_available()) {
        Some((liquid, _, _)) => liquid,
        None => glassy(cx),
    };
    match cx.open_window(opts, move |window, cx| {
        let hwnd = crate::look::window::hwnd_of(window);
        rf_win::window::set_dark_mode(hwnd, Palette::for_window(window).dark);
        cx.new(|cx| QuestionView::new(glass, window, cx))
    }) {
        Ok(w) => cx.global_mut::<Ferry>().window = Some(w),
        Err(e) => log::warn!("ferry: question window: {e:#}"),
    }
}

/// HyperGlass is the app's backdrop (and this Windows has the materials it is drawn with).
fn glassy(cx: &App) -> bool {
    crate::settings::materials_available() && cx.try_global::<Settings>().is_some_and(|s| s.backdrop_in_use() == crate::settings::BackdropPref::Glass)
}

struct QuestionView {
    glass: Option<crate::glass_watch::PopupGlass>,
    _glass_watch: Option<Task<()>>,
}

impl QuestionView {
    fn new(glassy: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let glass = glassy.then(|| crate::glass_watch::PopupGlass::start_panel(crate::look::window::hwnd_of(window), Palette::for_window(window).dark));
        let watch = glass.is_some().then(|| crate::glass_watch::watch(cx, |this: &mut Self| this.glass.as_mut()));
        QuestionView { glass, _glass_watch: watch }
    }
}

impl Render for QuestionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let next = cx.try_global::<Ferry>().and_then(pick_popup_card);
        let Some((card, waiting)) = next else {
            // nothing left to show: the window goes, whatever lost it (it stayed on the screen, empty, issue 394)
            let me = window.window_handle().window_id();
            if cx.try_global::<Ferry>().is_some_and(|f| f.window.is_some_and(|w| w.window_id() == me)) {
                cx.global_mut::<Ferry>().window = None;
            }
            window.remove_window();
            return div().into_any_element();
        };
        // over glass a wash, or the plain fill until the glass runs (never a see-through window with nothing behind it)
        // (a solid popup material: the window is opaque, so the panel paints its own card)
        let opaque = cx.global::<Settings>().menu_material.for_panel(false, false, crate::settings::materials_available()).is_some_and(|(_, _, o)| o);
        let fill = if opaque { Some(p.card_bg) } else { self.glass.as_ref().map(|g| crate::glass_watch::panel_fill(p.dark, g.fallback())).or_else(|| crate::theme::popup_fill(&p)) };

        let content = match card {
            PopupCard::Question(q) => {
                let (title, lines, code, no, yes) = texts(&q);
                let (qn, qy, qx) = (q.clone(), q.clone(), q);
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(L::Send).size(px(16.)).text_color(p.accent))
                            .child(div().text_xs().text_color(p.text_secondary).child("Ferry"))
                            .children((waiting > 0).then(|| div().ml_auto().text_xs().text_color(p.text_secondary).child(format!("+{waiting}"))))
                            // (it can always be closed: as its "no", issue 394)
                            .child(
                                div()
                                    .id("ferry-close")
                                    .when(waiting == 0, |d| d.ml_auto())
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(crate::theme::RADIUS_SM)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.hover))
                                    .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Kapat")).build(w, cx))
                                    .child(Icon::new(L::X).size(px(14.)).text_color(p.text_secondary))
                                    .on_click(move |_, _, cx| answer(&qx, false, cx)),
                            ),
                    )
                    .child(div().mt_1().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
                    .children(lines.into_iter().map(|line| div().text_xs().text_color(p.text_secondary).whitespace_normal().child(line)))
                    .children(code.map(|c| div().mt_1().text_2xl().font_weight(FontWeight::BOLD).child(c)))
                    .child(
                        h_flex()
                            .mt_3()
                            .gap_2()
                            .justify_end()
                            .child(crate::settings_view::button("ferry-no", &p, no, move |_, cx| answer(&qn, false, cx)))
                            .child(primary("ferry-yes", &p, yes, move |_, cx| answer(&qy, true, cx))),
                    )
            }
            PopupCard::Receiving(rx) => {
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
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(L::Download).size(px(16.)).text_color(p.accent))
                            .child(div().text_xs().text_color(p.text_secondary).child("Ferry"))
                            .children((waiting > 0).then(|| div().ml_auto().text_xs().text_color(p.text_secondary).child(format!("+{waiting}"))))
                            .child(
                                div()
                                    .id("ferry-rx-cancel-x")
                                    .when(waiting == 0, |d| d.ml_auto())
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(crate::theme::RADIUS_SM)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.hover))
                                    .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("İptal")).build(w, cx))
                                    .child(Icon::new(L::X).size(px(14.)).text_color(p.text_secondary))
                                    .on_click(move |_, _, cx| cancel_receive(transfer, cx)),
                            ),
                    )
                    .child(div().mt_1().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
                    .child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(progress_line))
                    .child(
                        div()
                            .mt_2()
                            .w_full()
                            .h(px(6.))
                            .rounded_full()
                            .bg(p.hover)
                            .overflow_hidden()
                            .child(div().h_full().w(relative(bar_frac)).rounded_full().bg(p.accent)),
                    )
                    .child(
                        h_flex()
                            .mt_3()
                            .gap_2()
                            .justify_end()
                            .child(crate::settings_view::button("ferry-rx-cancel", &p, t!("İptal"), move |_, cx| cancel_receive(transfer, cx))),
                    )
            }
            PopupCard::Arrived(arr) => {
                let id = arr.id;
                let path = arr.first_path.clone();
                let title = format!("{} {}", arr.from_name, t!("dosya gönderdi"));
                let ok_color: Hsla = if p.dark { rgb(0x6ccb5f).into() } else { rgb(0x0f7b0f).into() };
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(L::CircleCheck).size(px(16.)).text_color(ok_color))
                            .child(div().text_xs().text_color(p.text_secondary).child("Ferry"))
                            .children((waiting > 0).then(|| div().ml_auto().text_xs().text_color(p.text_secondary).child(format!("+{waiting}"))))
                            .child(
                                div()
                                    .id("ferry-arr-close-x")
                                    .when(waiting == 0, |d| d.ml_auto())
                                    .size(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(crate::theme::RADIUS_SM)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(p.hover))
                                    .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new(t!("Kapat")).build(w, cx))
                                    .child(Icon::new(L::X).size(px(14.)).text_color(p.text_secondary))
                                    .on_click(move |_, _, cx| dismiss_arrival(id, cx)),
                            ),
                    )
                    .child(div().mt_1().text_sm().font_weight(FontWeight::SEMIBOLD).whitespace_normal().child(title))
                    .child(div().text_xs().text_color(p.text).whitespace_normal().child(arr.summary))
                    .when(!arr.folder_label.is_empty(), |d| {
                        d.child(div().text_xs().text_color(p.text_secondary).whitespace_normal().child(arr.folder_label))
                    })
                    .child(
                        h_flex()
                            .mt_3()
                            .gap_2()
                            .justify_end()
                            .child(crate::settings_view::button("ferry-arr-close", &p, t!("Kapat"), move |_, cx| dismiss_arrival(id, cx)))
                            .child(primary("ferry-arr-open", &p, t!("Klasörde göster"), move |_, cx| open_arrival(id, path.clone(), cx))),
                    )
            }
        };
        // the window is as tall as what it says, growing upwards (its bottom stays above the taskbar)
        let vh = window.viewport_size().height;
        div()
            .size_full()
            .when_some(fill, |d, f| d.bg(f))
            .text_color(p.text)
            .child(
                div().relative().w_full().child(content).child(
                    canvas(
                        move |b, window, _| {
                            let h = b.size.height.ceil();
                            if (f32::from(h) - f32::from(vh)).abs() > 1. {
                                window.on_next_frame(move |w, _| {
                                    let hwnd = crate::look::window::hwnd_of(w);
                                    let new_h = (f32::from(h) * w.scale_factor()).round() as i32;
                                    if let Some((r, _)) = rf_win::window::rect(hwnd) {
                                        rf_win::window::place_quietly(hwnd, [r[0], r[3] - new_h, r[2], r[3]]);
                                    }
                                });
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                ),
            )
            .into_any_element()
    }
}

fn primary(id: &'static str, p: &Palette, label: &str, run: impl Fn(&mut Window, &mut App) + 'static) -> AnyElement {
    div()
        .id(id)
        .h(px(32.))
        .px_4()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .bg(p.accent)
        .text_color(p.accent_text)
        .text_sm()
        .cursor_pointer()
        .tab_index(0)
        .hover(|s| s.opacity(0.9))
        .active(|s| s.opacity(0.8))
        .child(label.to_string())
        .on_click(move |_, window, cx| run(window, cx))
        .into_any_element()
}

// ------------------------------------------------------------------------------------------------------------------ sending

/// Status dot colors for Settings cards (high-contrast green for online, red for offline).
fn status_dot_color(online: bool, dark: bool) -> Hsla {
    if online {
        if dark { rgb(0x4ade80).into() } else { rgb(0x16a34a).into() }
    } else if dark {
        rgb(0xf87171).into()
    } else {
        rgb(0xdc2626).into()
    }
}

/// Theme-neutral vibrant status dot for menus (good contrast on both light and dark surfaces).
fn menu_status_dot_color(online: bool) -> Hsla {
    if online { rgb(0x22c55e).into() } else { rgb(0xef4444).into() }
}

/// A peer entry for the right-click "Send with Ferry" submenu: online discovered peers merged with offline trusted peers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuPeer {
    pub peer: Peer,
    pub display_name: String,
    pub online: bool,
}

/// Merges currently discovered online peers with all saved trusted peers so offline trusted devices remain visible with their
/// offline status dot. Order: online trusted -> online unpaired -> offline trusted (each group sorted by display name).
pub(crate) fn build_menu_peers(
    online_peers: &[Peer],
    trusted_peers: &[Peer],
    aliases: &std::collections::BTreeMap<String, String>,
) -> Vec<MenuPeer> {
    let online_ids: std::collections::HashSet<&str> = online_peers.iter().map(|p| p.id.as_str()).collect();
    let mut rows: Vec<MenuPeer> = online_peers
        .iter()
        .map(|p| MenuPeer {
            display_name: peer_display_name(&p.id, &p.name, aliases),
            peer: p.clone(),
            online: true,
        })
        .collect();
    for t in trusted_peers {
        if !online_ids.contains(t.id.as_str()) {
            rows.push(MenuPeer {
                display_name: peer_display_name(&t.id, &t.name, aliases),
                peer: t.clone(),
                online: false,
            });
        }
    }
    rows.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| b.peer.trusted.cmp(&a.peer.trusted))
            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
            .then_with(|| a.peer.id.cmp(&b.peer.id))
    });
    rows
}

/// The "Send with Ferry" submenu for `paths`: online peers (green dot) + offline trusted peers (red dot),
/// quick auto-accept toggle, and the shortcut to Settings > Ferry.
pub(crate) fn menu_items(paths: &[PathBuf], cx: &App) -> Vec<Item> {
    let (online_peers, trusted_peers) = cx
        .try_global::<Ferry>()
        .map(|f| (f.peers.clone(), f.nearby.as_ref().map(|n| n.trusted()).unwrap_or_default()))
        .unwrap_or_default();
    let empty_aliases = std::collections::BTreeMap::new();
    let (aliases, auto_accept) = cx
        .try_global::<Settings>()
        .map(|s| (&s.ferry_peer_aliases, s.ferry_auto_accept_trusted))
        .unwrap_or((&empty_aliases, false));

    let rows = build_menu_peers(&online_peers, &trusted_peers, aliases);
    let mut v: Vec<Item> = rows
        .into_iter()
        .map(|row| {
            let icon = MenuIcon::Lucide(if row.peer.trusted { L::ShieldCheck } else { L::Monitor });
            let dot = menu_status_dot_color(row.online);
            let status = if row.online { t!("Çevrimiçi") } else { t!("Çevrimdışı") };
            if row.online {
                let paths = paths.to_vec();
                let peer = row.peer;
                Item::action(row.display_name, icon, move |_, cx| send(&peer, paths.clone(), cx)).dot(dot).hint(status)
            } else {
                Item::action(row.display_name, icon, |_, _| {}).dot(dot).hint(status).enabled(false)
            }
        })
        .collect();
    if v.is_empty() {
        v.push(Item::action(t!("Yakında cihaz yok"), MenuIcon::Lucide(L::Wifi), |_, _| {}).enabled(false));
    }
    v.push(Item::Separator);
    v.push(
        Item::action(t!("Otomatik kabul et"), MenuIcon::Lucide(L::Download), move |_, cx| {
            settings::update(cx, |s| s.ferry_auto_accept_trusted = !auto_accept);
        })
        .checked(auto_accept)
        .hint(if auto_accept { t!("Açık") } else { t!("Kapalı") }),
    );
    v.push(Item::action(t!("Ferry ayarları…"), MenuIcon::Lucide(L::Settings), |_, cx| open_settings(cx)));
    v
}

pub(crate) fn open_settings(cx: &mut App) {
    crate::settings_view::open_page(crate::settings_view::Page::Ferry, cx);
    crate::workspace::show_settings(cx);
}

fn send(peer: &Peer, paths: Vec<PathBuf>, cx: &mut App) {
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    let shown = display_name_for(&peer.id, &peer.name, cx);
    match n.send(peer.id.clone(), paths.iter().map(|p| p.to_string_lossy().into_owned()).collect()) {
        Ok(transfer) => track(cx, transfer, format!("{}: {}", t!("Ferry ile gönderiliyor"), shown), None),
        Err(e) => log::warn!("ferry: cannot send to {}: {e}", shown),
    }
}

// ------------------------------------------------------------------------------------------------------------------ settings

/// Settings card for a Ferry device with an inline green (online) or red (offline) status indicator beside its name.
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
                        .child(Icon::new(icon).size(px(18.)).flex_shrink_0().text_color(if online { p.text } else { p.text_secondary }))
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
    use crate::settings_view::{button, card, dropdown, section, switch};
    let on = s.ferry_enabled;
    let mut v = vec![card(
        p,
        L::Send,
        t!("Ferry'yi kullan"),
        Some(t!("Aynı ağdaki rustyfiles'lar birbirini bulur; dosyalar şifreli olarak doğrudan cihazdan cihaza gider, sunucu ya da hesap yok. Açınca Windows Güvenlik Duvarı rustyfiles'ın ağı kullanmasına izin vermenizi isteyebilir: özel ağlar için izin verin.")),
        switch("ferry-on", p, on, move |_, cx| settings::update(cx, |s| s.ferry_enabled = !on)),
    )];
    if !on {
        return v;
    }
    let (nearby, peers, problem, firewall, firewall_busy) = cx
        .try_global::<Ferry>()
        .map(|f| (f.nearby.clone(), f.peers.clone(), f.problem.clone(), f.firewall, f.firewall_busy))
        .unwrap_or_default();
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
    v.push(card(
        p,
        L::ShieldCheck,
        t!("Otomatik kabul et"),
        Some(t!("Eşleştirdiğiniz cihazların gönderdikleri doğrudan Gelen dosyalar klasörüne iner; diğer cihazlar her seferinde sorulur.")),
        switch("ferry-auto", p, auto, move |_, cx| settings::update(cx, |s| s.ferry_auto_accept_trusted = !auto)),
    ));
    v.push(card(
        p,
        L::Eye,
        t!("Bu bilgisayarı kimler görebilir"),
        Some(t!("Herkes seçeneği 10 dakika sürer, sonra yalnız güvenilir cihazlara döner. Eşleşmemiş bir cihazdan dosya almak ya da onunla eşleşmek için Herkes seçili olmalı.")),
        dropdown(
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
        ),
    ));
    let name = name_of(s);
    let local_endpoint = nearby.as_ref().and_then(|n| n.local_addrs().into_iter().next());
    let name_desc = match local_endpoint {
        Some(ep) => format!("{name} · {ep}"),
        None => name,
    };
    v.push(card(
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
    ));
    let inbox = inbox_of(s).to_string_lossy().into_owned();
    let custom = !s.ferry_inbox.trim().is_empty();
    v.push(card(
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
    ));

    v.push(section(p, t!("Yakındaki cihazlar")));
    let everyone = s.ferry_visibility == FerryVisibility::Everyone;
    v.push(card(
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
    ));
    if peers.is_empty() {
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
        let id = peer.id.clone();
        let control = h_flex()
            .gap_2()
            .child(button(("ferry-speed", i), p, if measuring { t!("Ölçülüyor…") } else { t!("Hızı ölç") }, move |_, cx| measure(id.clone(), cx)))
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
        let online_ids: std::collections::HashSet<&str> = peers.iter().map(|p| p.id.as_str()).collect();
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

/// Settings > Ferry was drawn in `window`. While it is on screen this PC is seen by everyone, the way a Mac is while Finder's AirDrop
/// window is open (on both platforms): the first drawing remembers the visibility and sets Everyone, and when the
/// page has not been drawn for [`PAGE_GONE`] (left, another tab, the window closed or minimized) the remembered value comes back, if
/// it is still Everyone. A choice in the list, or the ten-minute fall-back, is kept instead.
pub(crate) fn page_seen(window: AnyWindowHandle, cx: &mut App) {
    if !cx.has_global::<Ferry>() || cx.global::<Ferry>().nearby.is_none() {
        return;
    }
    let vis = cx.global::<Settings>().ferry_visibility;
    let f = cx.global_mut::<Ferry>();
    if let Some(view) = f.viewing.as_mut() {
        view.seen = std::time::Instant::now();
        view.window = window;
        if CHOSEN.swap(false, Ordering::Relaxed) {
            view.restore = None;
        }
        return;
    }
    CHOSEN.store(false, Ordering::Relaxed);
    let restore = (vis != FerryVisibility::Everyone).then_some(vis);
    f.viewing = Some(Viewing { window, seen: std::time::Instant::now(), restore });
    refresh_firewall_status(cx);
    if restore.is_some() {
        // (not while the page is drawn)
        cx.defer(|cx| settings::update(cx, |s| s.ferry_visibility = FerryVisibility::Everyone));
    }
    // the heartbeat: the page's window is redrawn now and then, and the page that is no longer drawn is gone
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

/// The speed part of a device's line: the test running, its result, or the estimate (measured or from a transfer: "~48 MB/s"; from
/// the two links: "≈ 52 MB/s (Wi-Fi)"), else the round trip.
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

fn measure(peer_id: String, cx: &mut App) {
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    if cx.global::<Ferry>().measuring.contains(&peer_id) {
        return;
    }
    match n.measure_speed(peer_id.clone()) {
        Ok(_) => {
            let f = cx.global_mut::<Ferry>();
            f.speeds.remove(&peer_id);
            f.measuring.insert(peer_id);
            cx.refresh_windows();
        }
        Err(e) => log::warn!("ferry: cannot measure: {e}"),
    }
}

/// Tells the crate this PC's network link and keeps telling it while Ferry runs (a Wi-Fi rate drifts; the crate announces a real
/// change only). Read every 30 seconds, off the UI thread: one routing-table look and one interface row.
fn watch_link(cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            let link = cx.background_executor().spawn(async { rf_win::network::lan_link() }).await;
            let running = cx.update(|cx| {
                let Some(n) = cx.has_global::<Ferry>().then(|| cx.global::<Ferry>().nearby.clone()).flatten() else { return false };
                let (kind, mbps) = match link {
                    Some((rf_win::network::LinkType::Wifi, m)) => (LinkKind::Wifi, m),
                    Some((rf_win::network::LinkType::Ethernet, m)) => (LinkKind::Ethernet, m),
                    Some((rf_win::network::LinkType::Other, m)) => (LinkKind::Other, m),
                    None => (LinkKind::Unknown, 0),
                };
                n.set_link(kind, mbps);
                true
            });
            if !running {
                break;
            }
            cx.background_executor().timer(Duration::from_secs(30)).await;
        }
    })
    .detach();
}

fn pair(peer_id: String, cx: &mut App) {
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    if let Err(e) = n.pair(peer_id) {
        log::warn!("ferry: cannot pair: {e}");
    }
}

/// Checks Windows Defender Firewall inbound UDP rules for the running executable off the UI thread.
fn refresh_firewall_status(cx: &mut App) {
    let Ok(exe) = std::env::current_exe() else { return };
    cx.spawn(async move |cx| {
        let state = cx.background_executor().spawn(async move { rf_win::firewall::ferry_status(&exe) }).await;
        let _ = cx.update(|cx| {
            if cx.has_global::<Ferry>() {
                let f = cx.global_mut::<Ferry>();
                if f.firewall != Some(state) {
                    f.firewall = Some(state);
                    cx.refresh_windows();
                }
            }
        });
    })
    .detach();
}

/// Runs one elevated `netsh` command (UAC) to clear blocking rules and allow inbound Ferry UDP on all profiles.
fn allow_firewall(cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    let f = cx.global_mut::<Ferry>();
    if f.firewall_busy {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    f.firewall_busy = true;
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        let (outcome, state) = cx
            .background_executor()
            .spawn(async move {
                let outcome = rf_win::firewall::allow_ferry(&exe);
                let state = rf_win::firewall::ferry_status(&exe);
                (outcome, state)
            })
            .await;
        let _ = cx.update(|cx| {
            if cx.has_global::<Ferry>() {
                let f = cx.global_mut::<Ferry>();
                f.firewall_busy = false;
                f.firewall = Some(state);
            }
            if outcome == rf_win::firewall::Outcome::Failed {
                log::warn!("ferry: failed to add Windows Firewall allow rule");
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    // (not `super::*`: gpui's own `test` attribute would come in with it)
    use super::{Question, failure_text, texts};
    use rf_nearby::Offer;

    fn offer(trusted: bool, names: &[&str]) -> Offer {
        Offer {
            id: 7,
            transfer: 8,
            from_id: "abc".into(),
            from_name: "Mac".into(),
            from_os: "macos".into(),
            trusted,
            names: names.iter().map(|n| n.to_string()).collect(),
            file_count: 3,
            total_bytes: 2048,
        }
    }

    #[test]
    fn an_unpaired_device_is_said_to_be_unverified() {
        let (_, lines, code, _, _) = texts(&Question::Offer(offer(false, &["photo.jpg"])));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("photo.jpg"));
        assert!(code.is_none());
        let (_, lines, _, _, _) = texts(&Question::Offer(offer(true, &["photo.jpg", "docs"])));
        assert_eq!(lines.len(), 1, "a paired device needs no warning: {lines:?}");
        assert!(lines[0].starts_with("photo.jpg "), "{lines:?}");
    }

    #[test]
    fn a_pairing_shows_its_code_in_two_halves() {
        let q = Question::Pair { peer: "p".into(), name: "Mac".into(), code: "012345".into() };
        let (_, _, code, _, _) = texts(&q);
        assert_eq!(code.as_deref(), Some("012 345"));
        assert_eq!(q.key(), "pair-p");
    }

    #[test]
    fn crate_reasons_get_interface_words() {
        for reason in ["the device is busy with other offers", "the device only takes files from its trusted devices", "declined", "x did not answer"] {
            assert_ne!(failure_text(Some(reason)), reason, "{reason}");
        }
        assert_eq!(failure_text(Some("something new")), "something new");
    }

    #[test]
    fn receiver_hud_progress_and_card_priority() {
        use super::{ActiveReceive, ArrivalNotice, Ferry, PopupCard, arrival_summary, pick_popup_card, progress_percent};
        assert_eq!(progress_percent(0, 0), None);
        assert_eq!(progress_percent(500, 1000), Some(50));
        assert_eq!(progress_percent(1500, 1000), Some(100));

        let (what, folder) = arrival_summary(&[r"C:\Users\me\Downloads\clip.mp4".into()]);
        assert_eq!(what, "clip.mp4");
        assert_eq!(folder, r"C:\Users\me\Downloads");

        let mut f = Ferry::default();
        assert!(pick_popup_card(&f).is_none());

        f.arrivals.push(ArrivalNotice {
            id: 1,
            from_name: "Laptop".into(),
            summary: "clip.mp4".into(),
            folder_label: r"C:\Downloads".into(),
            first_path: r"C:\Downloads\clip.mp4".into(),
        });
        assert!(matches!(pick_popup_card(&f), Some((PopupCard::Arrived(_), 0))));

        f.active_receives.push(ActiveReceive {
            transfer: 42,
            from_name: "Laptop".into(),
            summary: "big.zip".into(),
            done: 50,
            total: 100,
            last_draw: std::time::Instant::now(),
        });
        assert!(matches!(pick_popup_card(&f), Some((PopupCard::Receiving(_), 1))));

        f.questions.push(Question::Offer(offer(false, &["a.txt"])));
        assert!(matches!(pick_popup_card(&f), Some((PopupCard::Question(_), 2))));
    }

    #[test]
    fn peer_aliases_override_name_and_blank_restores_original() {
        use super::{peer_display_name, set_peer_alias};
        let mut aliases = std::collections::BTreeMap::new();
        assert_eq!(peer_display_name("dev-1", "DESKTOP-XYZ", &aliases), "DESKTOP-XYZ");

        set_peer_alias(&mut aliases, "dev-1", "  办公室电脑  ");
        assert_eq!(peer_display_name("dev-1", "DESKTOP-XYZ", &aliases), "办公室电脑");
        assert_eq!(peer_display_name("dev-2", "MacBook", &aliases), "MacBook");

        set_peer_alias(&mut aliases, "dev-1", "   ");
        assert!(!aliases.contains_key("dev-1"));
        assert_eq!(peer_display_name("dev-1", "DESKTOP-XYZ", &aliases), "DESKTOP-XYZ");
    }

    #[test]
    fn menu_peers_merges_online_and_offline_trusted_devices_with_aliases() {
        use super::build_menu_peers;
        use rf_nearby::Peer;

        let mk = |id: &str, name: &str, trusted: bool| Peer {
            id: id.into(),
            name: name.into(),
            trusted,
            ..Default::default()
        };
        let online = vec![mk("t-on", "PC-A", true), mk("u-on", "Guest-Mac", false)];
        let trusted = vec![mk("t-off", "PC-B", true), mk("t-on", "PC-A", true)];
        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("t-on".into(), "老詹".into());
        aliases.insert("t-off".into(), "办公室电脑".into());

        let rows = build_menu_peers(&online, &trusted, &aliases);
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].peer.id.as_str(), rows[0].display_name.as_str(), rows[0].online, rows[0].peer.trusted), ("t-on", "老詹", true, true));
        assert_eq!((rows[1].peer.id.as_str(), rows[1].display_name.as_str(), rows[1].online, rows[1].peer.trusted), ("u-on", "Guest-Mac", true, false));
        assert_eq!((rows[2].peer.id.as_str(), rows[2].display_name.as_str(), rows[2].online, rows[2].peer.trusted), ("t-off", "办公室电脑", false, true));
    }
}
