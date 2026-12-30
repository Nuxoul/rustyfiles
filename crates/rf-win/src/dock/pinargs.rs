//! Which pin a running program belongs to when several pins start the same program and only their arguments differ.
//!
//! WHY (issue 7732): AutoCAD and Advance Steel are both `acad.exe`, started with other arguments. Each process gives itself an
//! AppUserModelID, so their windows are grouped apart, but the shortcuts carry none. A pin made from one was then matched by its
//! program alone, which fits both groups, and the first of the two pins took the other product's windows.
//!
//! So the arguments a pin starts its program with are compared with the ones the running process was started with. That is only done
//! for pins that share a program, and only a match counts: a program opened with a document, or by another program, has arguments no
//! pin names, and is matched as before.
//!
//! The arguments of other programs can hold private things. They are compared here and not kept, logged or passed on.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use super::model::{Launch, PinnedApp, pin_matches};
use crate::tasklist::Task;

/// What a pin starts, and the id of the running group that was started that way.
pub type Claims = Vec<(Launch, String)>;

/// The groups that were started by one of several pins of the same program. Blocks (it asks the processes, and reads the shortcuts
/// the first time): call off the interface thread. Nearly always there is nothing to ask: no two pins share a program.
pub fn claims(pins: &[PinnedApp], groups: &[(String, Vec<Task>)]) -> Claims {
    claims_with(pins, groups, pin_args, |pid| {
        let line = super::identity::command_line_of(pid)?;
        // (the first word is the program)
        Some(super::launch::split(&line).into_iter().skip(1).collect())
    })
}

/// The pins, each with the id of the group it started. [`super::model::merge`] then gives it those windows and no others.
pub fn with_ids<'a>(pins: Cow<'a, [PinnedApp]>, claims: &Claims) -> Cow<'a, [PinnedApp]> {
    if claims.is_empty() {
        return pins;
    }
    let mut pins = pins.into_owned();
    for p in pins.iter_mut().filter(|p| p.aumid.is_none()) {
        p.aumid = claims.iter().find(|(launch, _)| *launch == p.launch).map(|(_, id)| id.clone());
    }
    pins.into()
}

/// [`claims`] with the reading of a pin's and of a process's arguments given. Pure.
fn claims_with(
    pins: &[PinnedApp],
    groups: &[(String, Vec<Task>)],
    pin_args: impl Fn(&Launch) -> Option<Vec<String>>,
    process_args: impl Fn(u32) -> Option<Vec<String>>,
) -> Claims {
    let shares = |p: &PinnedApp| p.exe.is_some() && pins.iter().filter(|o| o.exe == p.exe).count() > 1;
    let sharing: Vec<&PinnedApp> = pins.iter().filter(|p| p.aumid.is_none() && shares(p)).collect();
    if sharing.is_empty() {
        return Vec::new();
    }
    // how many arguments a pin and a group have in common, the pin and the group
    let mut found: Vec<(usize, &Launch, &str)> = Vec::new();
    for (key, tasks) in groups {
        // (a group named after its program can hold windows of both pins, and one with a pin of its own is not in question)
        let theirs: Vec<&&PinnedApp> = sharing.iter().filter(|p| p.exe.as_deref() != Some(key.as_str()) && pin_matches(p, key, tasks)).collect();
        if theirs.is_empty() || pins.iter().any(|p| p.aumid.as_deref() == Some(key.as_str())) {
            continue;
        }
        let mut pids: Vec<u32> = tasks.iter().map(|t| t.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        let started: Vec<Vec<String>> = pids.into_iter().filter_map(&process_args).collect();
        for p in theirs {
            let Some(args) = pin_args(&p.launch) else { continue };
            if started.iter().any(|s| started_by(&args, s)) {
                found.push((args.len(), &p.launch, key));
            }
        }
    }
    // the pin that says most about how it starts goes first; the sort keeps the pins' own order among equals
    found.sort_by_key(|(n, ..)| std::cmp::Reverse(*n));
    let mut out = Claims::new();
    for (_, launch, key) in found {
        if !out.iter().any(|(l, k)| l == launch || k == key) {
            out.push((launch.clone(), key.to_string()));
        }
    }
    out
}

/// Whether a process with the arguments `process` was started by a pin with the arguments `pin`: the same ones, or those and more (a
/// file dropped on the pin comes after its own). A pin without arguments only started a process without any.
fn started_by(pin: &[String], process: &[String]) -> bool {
    if pin.is_empty() { process.is_empty() } else { process.starts_with(pin) }
}

/// The arguments a pin starts its program with. A shortcut is read once, and again when its file has changed.
fn pin_args(launch: &Launch) -> Option<Vec<String>> {
    type Read = (Option<SystemTime>, Option<Vec<String>>);
    static LINKS: Mutex<Option<HashMap<PathBuf, Read>>> = Mutex::new(None);
    let changed = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match launch {
        Launch::Exe { args, .. } => Some(super::launch::split(args)),
        Launch::Packaged(_) => None,
        Launch::Link(path) => {
            let now = changed(path);
            let known = LINKS.lock().ok()?.as_ref().and_then(|m| m.get(path)).filter(|(at, _)| *at == now).map(|(_, args)| args.clone());
            if let Some(args) = known {
                return args;
            }
            // (read outside the lock: a shortcut can lie on a slow disk)
            let args = super::pins::read_link(path).map(|f| super::launch::split(&f.args));
            LINKS.lock().ok()?.get_or_insert_with(HashMap::new).insert(path.clone(), (now, args.clone()));
            args
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{DockItem, IconSource, merge};
    use super::*;

    const ACAD: &str = r"c:\autocad\acad.exe";
    const ACAD_ID: &str = "autodesk.autocad.acad.26.0";
    const STEEL_ID: &str = "autodesk.autocad.advs.26.0";

    fn words(args: &str) -> Vec<String> {
        args.split_whitespace().map(str::to_string).collect()
    }

    fn pin(name: &str, args: &str) -> PinnedApp {
        PinnedApp { name: name.into(), aumid: None, exe: Some(ACAD.into()), launch: Launch::Exe { path: ACAD.into(), args: args.into() }, icon: IconSource::File(ACAD.into()) }
    }

    fn group(id: &str, pid: u32) -> (String, Vec<Task>) {
        let app_id = (id != ACAD).then(|| id.to_string());
        (id.into(), vec![Task { hwnd: pid as isize, title: String::new(), pid, exe: Some(ACAD.into()), app_id, minimized: false, relaunch: None }])
    }

    /// The claims when each process was started with these arguments.
    fn claimed(pins: &[PinnedApp], groups: &[(String, Vec<Task>)], started: &[(u32, &str)]) -> Claims {
        let pin_args = |l: &Launch| if let Launch::Exe { args, .. } = l { Some(words(args)) } else { None };
        claims_with(pins, groups, pin_args, |pid| started.iter().find(|(p, _)| *p == pid).map(|(_, args)| words(args)))
    }

    /// The windows each pin shows, by the pin's name.
    fn shown(pins: &[PinnedApp], groups: Vec<(String, Vec<Task>)>, claims: &Claims) -> Vec<(String, Vec<isize>)> {
        let items = merge(&with_ids(pins.into(), claims), groups, 0);
        items.into_iter().filter_map(|i| if let DockItem::App(a) = i { a.pinned.then_some((a.name, a.windows)) } else { None }).collect()
    }

    fn products() -> Vec<PinnedApp> {
        vec![pin("AutoCAD", "/product ACAD /language en-US"), pin("Advance Steel", "/language en-US /product ADVS /p <<ADVS>>")]
    }

    #[test]
    fn pins_of_one_program_get_the_windows_they_started() {
        let pins = products();
        let steel = (2, "/language en-US /product ADVS /p <<ADVS>>");
        // only the second product runs: the first pin stays idle
        let groups = vec![group(STEEL_ID, 2)];
        let claims = claimed(&pins, &groups, &[steel]);
        assert_eq!(shown(&pins, groups, &claims), vec![("AutoCAD".to_string(), vec![]), ("Advance Steel".to_string(), vec![2])]);
        // both run, the second one listed first
        let groups = vec![group(STEEL_ID, 2), group(ACAD_ID, 1)];
        let claims = claimed(&pins, &groups, &[steel, (1, "/product ACAD /language en-US")]);
        assert_eq!(shown(&pins, groups, &claims), vec![("AutoCAD".to_string(), vec![1]), ("Advance Steel".to_string(), vec![2])]);
    }

    #[test]
    fn a_window_no_pin_started_goes_to_the_pin_that_is_left() {
        // AutoCAD was opened with a drawing, so its arguments are no pin's
        let pins = products();
        let groups = vec![group(STEEL_ID, 2), group(ACAD_ID, 1)];
        let claims = claimed(&pins, &groups, &[(2, "/language en-US /product ADVS /p <<ADVS>>"), (1, r"C:\plans\house.dwg")]);
        assert_eq!(claims.len(), 1);
        assert_eq!(shown(&pins, groups, &claims), vec![("AutoCAD".to_string(), vec![1]), ("Advance Steel".to_string(), vec![2])]);
    }

    #[test]
    fn a_process_that_does_not_tell_its_arguments_is_matched_by_its_program() {
        let pins = products();
        let groups = vec![group(STEEL_ID, 2)];
        let claims = claimed(&pins, &groups, &[]);
        assert!(claims.is_empty());
        assert_eq!(shown(&pins, groups, &claims)[0], ("AutoCAD".to_string(), vec![2]), "As before: the first pin of the program");
    }

    #[test]
    fn nothing_is_asked_when_no_two_pins_share_a_program() {
        let asked = |_: u32| -> Option<Vec<String>> { panic!("A process was asked for its arguments") };
        let groups = [group(STEEL_ID, 2)];
        assert!(claims_with(&products()[..1], &groups, |_| Some(Vec::new()), asked).is_empty());
        // windows without an id of their own are one group for both pins
        assert!(claims_with(&products(), &[group(ACAD, 1)], |_| Some(Vec::new()), asked).is_empty());
    }

    #[test]
    fn the_pin_with_more_matching_arguments_wins() {
        let pins = [pin("Plain", ""), pin("Work", "--profile work"), pin("Work, safe", "--profile work --safe")];
        let groups = [group("app.work", 1), group("app.plain", 2)];
        let started = [(1, r"--profile work --safe C:\a.txt"), (2, "")];
        let claims = claimed(&pins, &groups, &started);
        assert_eq!(claims, vec![(pins[2].launch.clone(), "app.work".to_string()), (pins[0].launch.clone(), "app.plain".to_string())]);
    }

    #[test]
    fn this_process_tells_the_arguments_it_was_started_with() {
        let line = super::super::identity::command_line_of(std::process::id()).expect("Windows gives a program its own command line");
        let args: Vec<String> = super::super::launch::split(&line).into_iter().skip(1).collect();
        assert_eq!(args, std::env::args().skip(1).collect::<Vec<_>>());
    }
}
