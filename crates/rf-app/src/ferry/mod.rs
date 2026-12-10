//! Ferry, the Windows side: peer discovery, encrypted file transfers, and encrypted text messaging.
//!
//! Submodules by concern:
//! - [`mod`]: global `Ferry` state, event loop, file/text sending, context menus, aliases & firewall
//! - [`popup`]: bottom-right queued multi-card HUD (offers, live progress, click-to-open arrivals, selectable copy & inline reply text messages)
//! - [`compose`]: multi-line compose dialog for sending a text message to a peer
//! - [`settings_page`]: Settings > Ferry UI

mod compose;
mod popup;
mod settings_page;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName as L;
use gpui_kit::*;
use rf_nearby::{Config, LinkKind, MessageResult, Nearby, NearbyListener, NetStatus, Offer, Peer, SpeedResult, TextMessage, TransferResult, Visibility};

use crate::fluent_menu::{Item, MenuIcon};
use crate::settings::{self, FerryVisibility, Settings};
use crate::t;

pub(crate) use settings_page::{page, page_seen};

/// "Everyone" lasts this long, then the crate falls back to trusted devices.
const EVERYONE_MINUTES: u32 = 10;
/// An unanswered question goes away a little after the other side stops waiting (the crate waits three minutes).
const QUESTION_LIFE: Duration = Duration::from_secs(185);
/// Minimum idle life for a completed file arrival card before auto-closing (paused while hovered or replying).
const ARRIVAL_LIFE: Duration = Duration::from_secs(20);
/// Maximum queued completed arrivals kept simultaneously so rapid transfers never overwrite recent notices.
const MAX_ARRIVALS: usize = 20;
/// Maximum queued received text messages kept simultaneously in the bottom-right queue.
const MAX_TEXT_MESSAGES: usize = 30;
/// Minimum interval between progress repaints on the bottom-right receiving card.
const PROGRESS_DRAW_GAP: Duration = Duration::from_millis(80);
/// Minimum gap between notification chimes so a sub-second transfer chimes once rather than twice.
const CHIME_DEBOUNCE: Duration = Duration::from_millis(1500);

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
    #[allow(dead_code)]
    Toast(String),
    Speed(String, SpeedResult),
    TextMessage(TextMessage),
    MessageSent(u64, String, MessageResult),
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
    fn text_message(&self, message: TextMessage) {
        let _ = self.0.unbounded_send(Ev::TextMessage(message));
    }
    fn message_sent(&self, id: u64, peer: String, result: MessageResult) {
        let _ = self.0.unbounded_send(Ev::MessageSent(id, peer, result));
    }
}

/// A transfer's news for its Status Center card's worker thread.
enum Step {
    Progress(u64, u64),
    End(TransferResult),
}

/// Something the user is asked about.
#[derive(Clone)]
pub(super) enum Question {
    Offer(Offer),
    Pair { peer: String, name: String, code: String },
}

impl Question {
    pub(super) fn key(&self) -> String {
        match self {
            Question::Offer(o) => format!("offer-{}", o.id),
            Question::Pair { peer, .. } => format!("pair-{peer}"),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Started {
    name: String,
    inbox: String,
}

/// An active incoming file transfer currently shown in the bottom-right Ferry queue.
#[derive(Clone, Debug)]
pub(super) struct ActiveReceive {
    pub transfer: u64,
    pub from_name: String,
    pub summary: String,
    pub done: u64,
    pub total: u64,
    pub last_draw: Instant,
}

/// A completed incoming file arrival shown in the bottom-right Ferry queue (click card to open & select file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ArrivalNotice {
    pub id: u64,
    pub from_name: String,
    pub summary: String,
    pub folder_label: String,
    pub first_path: String,
}

/// A received UTF-8 text message shown in the bottom-right Ferry queue (selectable copy + inline reply).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TextNotice {
    pub id: u64,
    pub from_id: String,
    pub from_name: String,
    pub trusted: bool,
    pub text: String,
    pub time_label: String,
}

/// One card in the bottom-right queued HUD stack.
#[derive(Clone)]
pub(super) enum PopupCard {
    Question(Question),
    Receiving(ActiveReceive),
    Text(TextNotice),
    Arrived(ArrivalNotice),
}

/// Settings > Ferry on screen, in `window`, last drawn at `seen`; `restore` is the visibility to go back to when it goes.
pub(super) struct Viewing {
    pub window: AnyWindowHandle,
    pub seen: Instant,
    pub restore: Option<FerryVisibility>,
}

#[derive(Default)]
pub struct Ferry {
    pub(super) nearby: Option<Arc<Nearby>>,
    started: Option<Started>,
    pub(super) peers: Vec<Peer>,
    pub(super) problem: Option<String>,
    transfers: HashMap<u64, std::sync::mpsc::Sender<Step>>,
    /// Pending outgoing text messages tracked in Status Center (or inline reply callback).
    pending_messages: HashMap<u64, std::sync::mpsc::Sender<MessageResult>>,
    incoming: HashMap<u64, String>,
    pub(super) active_receives: Vec<ActiveReceive>,
    pub(super) arrivals: Vec<ArrivalNotice>,
    pub(super) text_messages: Vec<TextNotice>,
    next_notice: u64,
    last_chime: Option<Instant>,
    pub(super) questions: Vec<Question>,
    pub(super) in_toast: HashSet<String>,
    window: Option<WindowHandle<popup::FerryHudView>>,
    pub(super) hud_hovered: bool,
    pub(super) hud_replying: bool,
    events: Option<mpsc::UnboundedSender<Ev>>,
    pub(super) viewing: Option<Viewing>,
    pub(super) measuring: HashSet<String>,
    pub(super) speeds: HashMap<String, SpeedResult>,
    asked: HashMap<String, u64>,
    next_ask: u64,
    pub(super) firewall: Option<rf_win::firewall::FerryFirewallState>,
    pub(super) firewall_busy: bool,
}

impl Global for Ferry {}

pub fn init(cx: &mut App) {
    let (tx, mut rx) = mpsc::unbounded::<Ev>();
    cx.set_global(Ferry { events: Some(tx), ..Default::default() });
    cx.spawn(async move |cx| {
        while let Some(ev) = rx.next().await {
            cx.update(|cx| on_event(ev, cx));
        }
    })
    .detach();
    if cx.global::<Settings>().ferry_visibility == FerryVisibility::Everyone {
        settings::update(cx, |s| s.ferry_visibility = FerryVisibility::Trusted);
    }
    apply(cx);
}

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
    f.text_messages.clear();
    f.pending_messages.clear();
    f.viewing = None;
    f.transfers.clear();
    let window = f.window.take();
    if let Some(n) = f.nearby.take() {
        std::thread::spawn(move || n.stop());
    }
    if let Some(w) = window {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
}

pub(super) fn name_of(s: &Settings) -> String {
    let name = s.ferry_name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}

pub(super) fn inbox_of(s: &Settings) -> PathBuf {
    let custom = s.ferry_inbox.trim();
    if !custom.is_empty() {
        return PathBuf::from(custom);
    }
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_default()
}

pub(crate) fn peer_display_name(peer_id: &str, advertised_name: &str, aliases: &BTreeMap<String, String>) -> String {
    aliases
        .get(peer_id)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| advertised_name.to_string())
}

pub(crate) fn set_peer_alias(aliases: &mut BTreeMap<String, String>, peer_id: &str, raw_alias: &str) {
    let trimmed = raw_alias.trim();
    if trimmed.is_empty() {
        aliases.remove(peer_id);
    } else {
        aliases.insert(peer_id.to_string(), trimmed.to_string());
    }
}

pub(super) fn display_name_for(peer_id: &str, advertised_name: &str, cx: &App) -> String {
    cx.try_global::<Settings>()
        .map(|s| peer_display_name(peer_id, advertised_name, &s.ferry_peer_aliases))
        .unwrap_or_else(|| advertised_name.to_string())
}

pub(super) fn prompt_rename_peer(peer_id: String, original_name: String, window: &mut Window, cx: &mut App) {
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
                        rx.last_draw = Instant::now();
                        should_redraw = true;
                    }
                }
            }
            if should_redraw {
                popup::sync_window(cx);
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
                popup::sync_window(cx);
            }
            if let Some(tx) = cx.global_mut::<Ferry>().transfers.remove(&transfer) {
                let _ = tx.send(Step::End(result));
            }
        }
        Ev::TextMessage(msg) => {
            on_text_message(msg, cx);
        }
        Ev::MessageSent(id, _peer, result) => {
            if let Some(tx) = cx.global_mut::<Ferry>().pending_messages.remove(&id) {
                let _ = tx.send(result);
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
            let keys: Vec<String> = cx.global::<Ferry>().questions.iter().filter(|q| matches!(q, Question::Pair { .. })).map(Question::key).collect();
            for key in keys {
                forget_question(&key, cx);
            }
            cx.refresh_windows();
        }
        Ev::Visibility(v) => {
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

fn on_text_message(msg: TextMessage, cx: &mut App) {
    let from_name = display_name_for(&msg.from_id, &msg.from_name, cx);
    let time_label = chrono::Local::now().format("%H:%M").to_string();
    {
        let f = cx.global_mut::<Ferry>();
        f.next_notice += 1;
        let id = f.next_notice;
        f.text_messages.push(TextNotice {
            id,
            from_id: msg.from_id,
            from_name,
            trusted: msg.trusted,
            text: msg.text,
            time_label,
        });
        if f.text_messages.len() > MAX_TEXT_MESSAGES {
            f.text_messages.remove(0);
        }
    }
    chime(cx);
    popup::sync_window(cx);
}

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

pub(super) fn failure_text(error: Option<&str>) -> String {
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

fn chime(cx: &mut App) {
    let play = {
        let f = cx.global_mut::<Ferry>();
        let due = f.last_chime.is_none_or(|t| t.elapsed() >= CHIME_DEBOUNCE);
        if due {
            f.last_chime = Some(Instant::now());
        }
        due
    };
    if play {
        rf_win::sound::notify();
    }
}

pub(super) fn offer_summary(names: &[String], file_count: u64) -> String {
    match names.len() {
        0 => crate::i18n::items(file_count as usize),
        1 => names[0].clone(),
        n => format!("{} {} {}", names[0], t!("ve"), crate::i18n::items(n - 1)),
    }
}

pub(super) fn arrival_summary(paths: &[String]) -> (String, String) {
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

pub(super) fn progress_percent(done: u64, total: u64) -> Option<u8> {
    (total > 0).then(|| ((done.min(total).saturating_mul(100)) / total).min(100) as u8)
}

/// Collects ALL queued cards currently displayed in the bottom-right Ferry HUD stack.
/// Priority order from top to bottom: pending Questions -> Active receives -> Received Text messages -> File arrivals.
/// Nothing is overwritten when multiple messages or files arrive rapidly.
pub(super) fn collect_popup_cards(f: &Ferry) -> Vec<PopupCard> {
    let mut cards = Vec::with_capacity(
        f.questions.len() + f.active_receives.len() + f.text_messages.len() + f.arrivals.len(),
    );
    for q in &f.questions {
        if !f.in_toast.contains(&q.key()) {
            cards.push(PopupCard::Question(q.clone()));
        }
    }
    for rx in &f.active_receives {
        cards.push(PopupCard::Receiving(rx.clone()));
    }
    for msg in &f.text_messages {
        cards.push(PopupCard::Text(msg.clone()));
    }
    for arr in &f.arrivals {
        cards.push(PopupCard::Arrived(arr.clone()));
    }
    cards
}

fn ask(q: Question, cx: &mut App) {
    let key = q.key();
    let f = cx.global_mut::<Ferry>();
    f.questions.retain(|x| x.key() != key);
    f.questions.push(q);
    f.next_ask += 1;
    let this = f.next_ask;
    f.asked.insert(key.clone(), this);
    chime(cx);
    popup::sync_window(cx);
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

pub(super) fn answer(q: &Question, yes: bool, cx: &mut App) {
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
                    last_draw: Instant::now(),
                });
            }
            popup::sync_window(cx);
            track(cx, o.transfer, format!("{}: {}", t!("Ferry ile alınıyor"), o.from_name), Some(dest));
        }
        Question::Offer(o) => n.reject(o.id),
        Question::Pair { peer, .. } => n.confirm_pairing(peer.clone(), yes),
    }
}

pub(super) fn cancel_receive(transfer: u64, cx: &mut App) {
    let nearby = {
        let f = cx.global_mut::<Ferry>();
        f.active_receives.retain(|r| r.transfer != transfer);
        f.nearby.clone()
    };
    if let Some(n) = nearby {
        n.cancel(transfer);
    }
    popup::sync_window(cx);
}

pub(super) fn dismiss_arrival(id: u64, cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    cx.global_mut::<Ferry>().arrivals.retain(|a| a.id != id);
    popup::sync_window(cx);
}

pub(super) fn dismiss_text_message(id: u64, cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    cx.global_mut::<Ferry>().text_messages.retain(|m| m.id != id);
    popup::sync_window(cx);
}

/// Clears all completed file arrival notices and received text messages from the bottom-right queue.
pub(super) fn dismiss_all_notices(cx: &mut App) {
    if !cx.has_global::<Ferry>() {
        return;
    }
    let f = cx.global_mut::<Ferry>();
    f.arrivals.clear();
    f.text_messages.clear();
    popup::sync_window(cx);
}

pub(super) fn open_arrival(id: u64, path: String, cx: &mut App) {
    dismiss_arrival(id, cx);
    // Defer routing until after `popup::sync_window`'s deferred `remove_window()` runs so tearing
    // down the Ferry popup cannot drop or steal foreground activation from the main window.
    cx.defer(move |cx| {
        crate::workspace::route_ipc_shown(format!("{}{path}", crate::workspace::SELECT_PREFIX), cx);
    });
}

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
    popup::sync_window(cx);
}

pub(super) fn texts(q: &Question) -> (String, Vec<String>, Option<String>, &'static str, &'static str) {
    match q {
        Question::Offer(o) => {
            let what = match o.names.len() {
                0 => crate::i18n::items(o.file_count as usize),
                1 => o.names[0].clone(),
                n => format!("{} {} {}", o.names[0], t!("ve"), crate::i18n::items(n - 1)),
            };
            let mut lines = vec![format!("{} · {}", what, rf_core::format::size(o.total_bytes))];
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
        "show" => {
            cx.global_mut::<Ferry>().in_toast.remove(rest);
            popup::sync_window(cx);
        }
        "open" => {
            crate::workspace::route_ipc_shown(format!("{}{rest}", crate::workspace::SELECT_PREFIX), cx);
        }
        _ => {}
    }
}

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
            last_draw: Instant::now(),
        });
    }
    chime(cx);
    popup::sync_window(cx);
}

fn arrived(_transfer: u64, from: String, paths: Vec<String>, cx: &mut App) {
    let referrer = format!("ferry://{from}");
    let marked = paths.clone();
    std::thread::spawn(move || {
        for p in &marked {
            mark_tree(std::path::Path::new(p), &referrer);
        }
    });
    let Some(first) = paths.first().cloned() else {
        popup::sync_window(cx);
        return;
    };
    let (summary, folder_label) = arrival_summary(&paths);
    let id = {
        let f = cx.global_mut::<Ferry>();
        f.next_notice += 1;
        let id = f.next_notice;
        f.arrivals.push(ArrivalNotice {
            id,
            from_name: from,
            summary,
            folder_label,
            first_path: first,
        });
        if f.arrivals.len() > MAX_ARRIVALS {
            f.arrivals.remove(0);
        }
        id
    };
    chime(cx);
    popup::sync_window(cx);
    schedule_arrival_dismiss(id, cx);
}

/// Auto-closes an arrival notice after `ARRIVAL_LIFE`, deferring while the user hovers the popup or types a reply.
fn schedule_arrival_dismiss(id: u64, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(ARRIVAL_LIFE).await;
            let done = cx.update(|cx| {
                let Some(f) = cx.try_global::<Ferry>() else { return true };
                if !f.arrivals.iter().any(|a| a.id == id) {
                    return true;
                }
                if f.hud_hovered || f.hud_replying {
                    return false;
                }
                dismiss_arrival(id, cx);
                true
            });
            if done {
                break;
            }
        }
    })
    .detach();
}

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

// ------------------------------------------------------------------------------------------------------------------ sending & menus

pub(super) fn status_dot_color(online: bool, dark: bool) -> Hsla {
    if online {
        if dark { rgb(0x4ade80).into() } else { rgb(0x16a34a).into() }
    } else if dark {
        rgb(0xf87171).into()
    } else {
        rgb(0xdc2626).into()
    }
}

fn menu_status_dot_color(online: bool) -> Hsla {
    if online { rgb(0x22c55e).into() } else { rgb(0xef4444).into() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuPeer {
    pub peer: Peer,
    pub display_name: String,
    pub online: bool,
}

pub(crate) fn build_menu_peers(
    online_peers: &[Peer],
    trusted_peers: &[Peer],
    aliases: &BTreeMap<String, String>,
) -> Vec<MenuPeer> {
    let online_ids: HashSet<&str> = online_peers.iter().map(|p| p.id.as_str()).collect();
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

fn current_menu_peers(cx: &App) -> (Vec<MenuPeer>, bool) {
    let (online_peers, trusted_peers) = cx
        .try_global::<Ferry>()
        .map(|f| (f.peers.clone(), f.nearby.as_ref().map(|n| n.trusted()).unwrap_or_default()))
        .unwrap_or_default();
    let empty_aliases = BTreeMap::new();
    let (aliases, auto_accept) = cx
        .try_global::<Settings>()
        .map(|s| (&s.ferry_peer_aliases, s.ferry_auto_accept_trusted))
        .unwrap_or((&empty_aliases, false));
    (build_menu_peers(&online_peers, &trusted_peers, aliases), auto_accept)
}

/// The "Send with Ferry" submenu for `paths` (files + quick link to send a text message).
pub(crate) fn menu_items(paths: &[PathBuf], cx: &App) -> Vec<Item> {
    let (rows, auto_accept) = current_menu_peers(cx);
    let mut v: Vec<Item> = rows
        .iter()
        .map(|row| {
            let icon = MenuIcon::Lucide(if row.peer.trusted { L::ShieldCheck } else { L::Monitor });
            let dot = menu_status_dot_color(row.online);
            let status = if row.online { t!("Çevrimiçi") } else { t!("Çevrimdışı") };
            if row.online {
                let paths = paths.to_vec();
                let peer = row.peer.clone();
                Item::action(row.display_name.clone(), icon, move |_, cx| send(&peer, paths.clone(), cx)).dot(dot).hint(status)
            } else {
                Item::action(row.display_name.clone(), icon, |_, _| {}).dot(dot).hint(status).enabled(false)
            }
        })
        .collect();
    if v.is_empty() {
        v.push(Item::action(t!("Yakında cihaz yok"), MenuIcon::Lucide(L::Wifi), |_, _| {}).enabled(false));
    }
    v.push(Item::Separator);
    v.push(Item::sub(t!("Metin mesajı gönder"), MenuIcon::Lucide(L::MessageSquare), message_peer_items(&rows)));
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

/// Submenu for sending a Ferry text message (used in folder background right-click menu).
pub(crate) fn message_menu_items(cx: &App) -> Vec<Item> {
    let (rows, _) = current_menu_peers(cx);
    let mut v = message_peer_items(&rows);
    v.push(Item::Separator);
    v.push(Item::action(t!("Ferry ayarları…"), MenuIcon::Lucide(L::Settings), |_, cx| open_settings(cx)));
    v
}

fn message_peer_items(rows: &[MenuPeer]) -> Vec<Item> {
    let mut v: Vec<Item> = rows
        .iter()
        .map(|row| {
            let icon = MenuIcon::Lucide(if row.peer.trusted { L::ShieldCheck } else { L::Monitor });
            let dot = menu_status_dot_color(row.online);
            let status = if row.online { t!("Çevrimiçi") } else { t!("Çevrimdışı") };
            if row.online {
                let peer_id = row.peer.id.clone();
                let peer_name = row.display_name.clone();
                Item::action(row.display_name.clone(), icon, move |_, cx| {
                    compose::open_compose_window(peer_id.clone(), peer_name.clone(), cx);
                })
                .dot(dot)
                .hint(status)
            } else {
                Item::action(row.display_name.clone(), icon, |_, _| {}).dot(dot).hint(status).enabled(false)
            }
        })
        .collect();
    if v.is_empty() {
        v.push(Item::action(t!("Yakında cihaz yok"), MenuIcon::Lucide(L::Wifi), |_, _| {}).enabled(false));
    }
    v
}

pub(crate) fn open_compose(peer_id: String, peer_name: String, cx: &mut App) {
    compose::open_compose_window(peer_id, peer_name, cx);
}

pub(crate) fn open_settings(cx: &mut App) {
    crate::settings_view::open_page(crate::settings_view::Page::Ferry, cx);
    crate::workspace::show_settings(cx);
}

/// The devices seen nearby right now, for the classic menu's second menu (`FolderView::ferry_menu`).
pub(crate) fn peers(cx: &App) -> Vec<Peer> {
    cx.try_global::<Ferry>().map(|f| f.peers.clone()).unwrap_or_default()
}

pub(crate) fn send(peer: &Peer, paths: Vec<PathBuf>, cx: &mut App) {
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    let shown = display_name_for(&peer.id, &peer.name, cx);
    match n.send(peer.id.clone(), paths.iter().map(|p| p.to_string_lossy().into_owned()).collect()) {
        Ok(transfer) => track(cx, transfer, format!("{}: {}", t!("Ferry ile gönderiliyor"), shown), None),
        Err(e) => log::warn!("ferry: cannot send to {}: {e}", shown),
    }
}

/// Sends a UTF-8 text message to `peer_id`, tracking delivery in the Status Center and returning immediate launch errors.
pub(super) fn send_text_message(peer_id: String, peer_name: String, text: String, cx: &mut App) -> Result<(), String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(t!("Mesaj boş olamaz").to_string());
    }
    let Some(nearby) = cx.try_global::<Ferry>().and_then(|f| f.nearby.clone()) else {
        return Err(t!("Ferry çalışmıyor").to_string());
    };
    let mid = match nearby.send_message(peer_id, text) {
        Ok(id) => id,
        Err(_) => return Err(t!("Cihaz şu anda çevrimdışı").to_string()),
    };
    let (tx, rx) = std::sync::mpsc::channel::<MessageResult>();
    cx.global_mut::<Ferry>().pending_messages.insert(mid, tx);
    let title = format!("{}: {peer_name}", t!("Mesaj gönderiliyor"));
    crate::status_center::start(cx, title, move |_| match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(r) if r.ok => Ok(true),
        Ok(r) => Err(anyhow::anyhow!("{}", failure_text(r.error.as_deref()))),
        Err(_) => Err(anyhow::anyhow!("{}", t!("Cihaz yanıt vermedi."))),
    });
    Ok(())
}

pub(super) fn measure(peer_id: String, cx: &mut App) {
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

pub(super) fn pair(peer_id: String, cx: &mut App) {
    let Some(n) = cx.global::<Ferry>().nearby.clone() else { return };
    if let Err(e) = n.pair(peer_id) {
        log::warn!("ferry: cannot pair: {e}");
    }
}

pub(super) fn refresh_firewall_status(cx: &mut App) {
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

pub(super) fn allow_firewall(cx: &mut App) {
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
    use super::{ActiveReceive, ArrivalNotice, Ferry, PopupCard, Question, TextNotice, arrival_summary, build_menu_peers, collect_popup_cards, failure_text, peer_display_name, progress_percent, set_peer_alias, texts};
    use rf_nearby::{Offer, Peer};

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
    fn popup_queue_preserves_multiple_messages_and_files_without_overwriting() {
        assert_eq!(progress_percent(0, 0), None);
        assert_eq!(progress_percent(500, 1000), Some(50));
        assert_eq!(progress_percent(1500, 1000), Some(100));

        let (what, folder) = arrival_summary(&[r"C:\Users\me\Downloads\clip.mp4".into()]);
        assert_eq!(what, "clip.mp4");
        assert_eq!(folder, r"C:\Users\me\Downloads");

        let mut f = Ferry::default();
        assert!(collect_popup_cards(&f).is_empty());

        f.arrivals.push(ArrivalNotice {
            id: 1,
            from_name: "Laptop".into(),
            summary: "clip.mp4".into(),
            folder_label: r"C:\Downloads".into(),
            first_path: r"C:\Downloads\clip.mp4".into(),
        });
        f.arrivals.push(ArrivalNotice {
            id: 2,
            from_name: "Laptop".into(),
            summary: "notes.pdf".into(),
            folder_label: r"C:\Downloads".into(),
            first_path: r"C:\Downloads\notes.pdf".into(),
        });
        f.text_messages.push(TextNotice {
            id: 3,
            from_id: "peer-1".into(),
            from_name: "老詹".into(),
            trusted: true,
            text: "第一条消息".into(),
            time_label: "15:01".into(),
        });
        f.text_messages.push(TextNotice {
            id: 4,
            from_id: "peer-1".into(),
            from_name: "老詹".into(),
            trusted: true,
            text: "第二条消息".into(),
            time_label: "15:01".into(),
        });
        f.active_receives.push(ActiveReceive {
            transfer: 42,
            from_name: "Laptop".into(),
            summary: "big.zip".into(),
            done: 50,
            total: 100,
            last_draw: std::time::Instant::now(),
        });
        f.questions.push(Question::Offer(offer(false, &["a.txt"])));

        let cards = collect_popup_cards(&f);
        assert_eq!(cards.len(), 6, "all 6 cards must remain in queue simultaneously");
        assert!(matches!(cards[0], PopupCard::Question(_)));
        assert!(matches!(cards[1], PopupCard::Receiving(_)));
        assert!(matches!(cards[2], PopupCard::Text(ref m) if m.id == 3));
        assert!(matches!(cards[3], PopupCard::Text(ref m) if m.id == 4));
        assert!(matches!(cards[4], PopupCard::Arrived(ref a) if a.id == 1));
        assert!(matches!(cards[5], PopupCard::Arrived(ref a) if a.id == 2));
    }

    #[test]
    fn peer_aliases_override_name_and_blank_restores_original() {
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
