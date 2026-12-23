//! Deciding which application is on a call, from plain facts about audio sessions.
//!
//! Everything here works on structs, so the rules run under test on any platform;
//! `windows::call_monitor` only gathers the facts. The rules:
//!
//! 1. A process with an active session on a **capture** endpoint is a candidate, unless
//!    it is Sentinel itself, excluded, or (in `Configured` mode) not listed.
//! 2. Sessions belong to an application, not a process. A browser's microphone is held
//!    by a utility child, and a WebView2 app's by a browser child of the real app, so a
//!    process is resolved to the root of its application first ([`resolve`]).
//! 3. The current application keeps its place while it holds the microphone, so a second
//!    app cannot cut a call in two. It is displaced only by one that is plainly the call:
//!    a listed softphone over an unlisted app, or one that is playing audio while the
//!    current one is not, seen for [`SETTLE_POLLS`] polls.
//! 4. Playing audio normally means the same application. When it is not, a **related**
//!    process (launched by the same program) counts, and so does an **unrelated** one that
//!    started playing after the microphone was taken. Music that was already on does not:
//!    that is dictation over Spotify. Erring towards "playing" is deliberate, because it
//!    only lets the agent's own speech confirm a call; a missed call cannot be recovered.
//!    It does not make that sound the call's: [`CallSignal::plays_itself`] is the
//!    application and its relatives only, and counts from the first poll.
//! 5. What is playing on an endpoint that could not be read is what was last seen there,
//!    until the microphone is let go. Taking it for silence would end a live call, and
//!    mark the borrower's words as somebody else's sound.

use crate::call::{CallApp, CallSignal};
use crate::device::DeviceId;
use sentinel_core::config::{DetectionMode, SoftphoneConfig};
use std::collections::HashMap;

/// An active audio session on some endpoint. System sounds are left out by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSession {
    pub pid: u32,
    pub endpoint: DeviceId,
}

/// The playback side of one moment.
#[derive(Debug, Clone, Default)]
pub struct Renders {
    pub sessions: Vec<ActiveSession>,
    /// Endpoints that are there but could not be asked.
    pub unread: Vec<DeviceId>,
}

/// One row of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    /// Creation time in any monotonic unit, zero if it could not be read. A parent that
    /// is younger than its child is a stranger that inherited a recycled PID.
    pub started: u64,
    pub name: String,
    /// Runs in another Windows session: another signed-in user, or a service.
    pub other_session: bool,
}

pub trait ProcessTable {
    fn process(&mut self, pid: u32) -> Option<Process>;
}

/// Consecutive polls before something other than a new microphone session is believed.
/// Between 0.75 and 1.5 s at the intended poll rate, longer than a notification chime.
const SETTLE_POLLS: u32 = 3;

/// No real process tree is this deep; it only bounds a corrupt one.
const MAX_DEPTH: usize = 32;

/// Holds the microphone without being on a call. Compared by [`canonical`] name.
const NOT_A_CALL: &[&str] = &[
    // Sentinel.
    "sentinelagent",
    "sentinelservice",
    // Windows speech, dictation and accessibility.
    "speechruntime",
    "speechuxwiz",
    "sapisvr",
    "textinputhost",
    "voiceaccess",
    "livecaptions",
    "narrator",
    "cortana",
    "searchhost",
    // Windows itself: the microphone meter in Settings and in the Sound control panel.
    "systemsettings",
    "rundll32",
    "control",
    "sndvol",
    "audiodg",
    "svchost",
    // Recorders.
    "soundrec",
    "soundrecorder",
    "voicerecorder",
    "snippingtool",
    "screenclippinghost",
    "screensketch",
    "gamebar",
    "gamebarftserver",
    "bcastdvr",
    "obs",
    "obs32",
    "obs64",
    "streamlabs obs",
    "streamlabs desktop",
    "audacity",
    "sharex",
    "camtasia",
    "camtasiastudio",
    "camrecorder",
    "nvidia share",
    // Dictation products and dictation inside Office.
    "natspeak",
    "dragonbar",
    "wispr flow",
    "winword",
    "onenote",
    "powerpnt",
    // Audio processors. These open the real microphone on behalf of the application that
    // is on the call, which appears separately, holding their virtual one.
    "krisp",
    "nvidia broadcast",
    "nvidia rtx voice",
    "voicemeeter",
    "voicemeeter8",
    "voicemeeter8x64",
    "voicemeeterpro",
    "voicemeeterpro_x64",
    "steelseriessonar",
];

/// Browser engines embedded in other applications. The application is whoever hosts them.
const EMBEDDED_ENGINES: &[&str] =
    &["msedgewebview2", "cefsharp.browsersubprocess", "qtwebengineprocess", "jcef_helper"];

/// Programs that start unrelated programs. Having one as a common ancestor means nothing;
/// browsers are here because they launch softphones from `tel:` and `zoommtg:` links.
const LAUNCHERS: &[&str] = &[
    "explorer",
    "svchost",
    "services",
    "wininit",
    "winlogon",
    "userinit",
    "sihost",
    "runtimebroker",
    "applicationframehost",
    "taskeng",
    "startmenuexperiencehost",
    "searchhost",
    "cmd",
    "powershell",
    "pwsh",
    "conhost",
    "windowsterminal",
    "sentinelagent",
    "sentinelservice",
    "chrome",
    "msedge",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
];

/// Lower-case file name without `.exe`, so tenant config may say `Chrome`,
/// `chrome.exe` or a full path.
fn canonical(name: &str) -> String {
    let name = name.trim();
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name).to_ascii_lowercase();
    file.strip_suffix(".exe").map(str::to_string).unwrap_or(file)
}

/// The application a process belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// Topmost process of the application.
    pub root: u32,
    pub name: String,
    /// `root` and its ancestors, up to the first launcher.
    lineage: Vec<u32>,
}

/// Find the application `pid` belongs to: the topmost ancestor with the same executable
/// name, stepping from an embedded browser engine to the program hosting it.
pub fn resolve(pid: u32, procs: &mut dyn ProcessTable) -> Option<App> {
    let mut top = topmost_same_name(procs.process(pid)?, procs);
    if is_in(&top.name, EMBEDDED_ENGINES) {
        if let Some(host) = parent_of(&top, procs) {
            if !is_in(&host.name, LAUNCHERS) || is_own_name(&host.name) {
                top = topmost_same_name(host, procs);
            }
        }
    }
    let mut lineage = vec![top.pid];
    let mut at = top.clone();
    while lineage.len() < MAX_DEPTH {
        match parent_of(&at, procs) {
            Some(p) if !is_in(&p.name, LAUNCHERS) && !lineage.contains(&p.pid) => {
                lineage.push(p.pid);
                at = p;
            }
            _ => break,
        }
    }
    Some(App { root: top.pid, name: top.name, lineage })
}

fn topmost_same_name(start: Process, procs: &mut dyn ProcessTable) -> Process {
    let mut top = start;
    for _ in 0..MAX_DEPTH {
        match parent_of(&top, procs) {
            Some(p) if p.name.eq_ignore_ascii_case(&top.name) => top = p,
            _ => break,
        }
    }
    top
}

fn parent_of(child: &Process, procs: &mut dyn ProcessTable) -> Option<Process> {
    if child.parent == 0 || child.parent == child.pid {
        return None;
    }
    let parent = procs.process(child.parent)?;
    let recycled = parent.started != 0 && child.started != 0 && parent.started > child.started;
    (!recycled).then_some(parent)
}

fn is_in(name: &str, list: &[&str]) -> bool {
    list.contains(&canonical(name).as_str())
}

fn is_own_name(name: &str) -> bool {
    matches!(canonical(name).as_str(), "sentinelagent" | "sentinelservice")
}

/// A process already looked up, with the verdict on it.
#[derive(Debug, Clone)]
struct Known {
    app: App,
    /// Could be the call. Sentinel, excluded and unlisted applications cannot.
    candidate: bool,
    /// Its playback may count as someone's far channel.
    may_render: bool,
    /// Position in `process_names`; `usize::MAX` when not listed.
    preference: usize,
}

#[derive(Debug, Clone)]
struct Current {
    app: App,
    mic_endpoint: DeviceId,
    /// Kept once known: a momentary stop must not make the far channel lose its device.
    render_endpoint: Option<DeviceId>,
    /// Applications already playing when this one took the microphone.
    playing_before: Vec<u32>,
    /// Another application playing on this one's behalf, and for how many polls.
    companion: Option<(u32, u32)>,
    /// What tier A must target: `app.root`, or an ancestor that also covers a companion.
    capture_root: u32,
}

/// Chooses the application on a call, carrying what it needs from poll to poll.
pub struct CallWatch {
    own_pid: u32,
    mode: DetectionMode,
    listed: Vec<String>,
    excluded: Vec<String>,
    known: HashMap<u32, Known>,
    current: Option<Current>,
    challenger: Option<(u32, u32)>,
    /// What was playing at the last poll.
    renders: Vec<ActiveSession>,
}

impl CallWatch {
    pub fn new(cfg: &SoftphoneConfig, own_pid: u32) -> Self {
        let mut w = CallWatch {
            own_pid,
            mode: DetectionMode::default(),
            listed: Vec::new(),
            excluded: Vec::new(),
            known: HashMap::new(),
            current: None,
            challenger: None,
            renders: Vec::new(),
        };
        w.set_config(cfg);
        w
    }

    pub fn set_config(&mut self, cfg: &SoftphoneConfig) {
        let names = |v: &[String]| -> Vec<String> {
            v.iter().map(|n| canonical(n)).filter(|n| !n.is_empty()).collect()
        };
        self.mode = cfg.detection;
        self.listed = names(&cfg.process_names);
        self.excluded = names(&cfg.excluded_process_names);
        self.known.clear();
    }

    /// Evaluate one moment. `renders` is called only when something holds the microphone,
    /// so an idle desktop never pays for enumerating playback.
    pub fn poll(
        &mut self,
        mics: &[ActiveSession],
        procs: &mut dyn ProcessTable,
        renders: impl FnOnce() -> Renders,
    ) -> CallSignal {
        let mut candidates: Vec<(Known, DeviceId)> = Vec::new();
        for s in mics {
            let Some(k) = self.lookup(s.pid, procs) else { continue };
            if k.candidate {
                candidates.push((k, s.endpoint.clone()));
            }
        }
        if candidates.is_empty() {
            self.current = None;
            self.challenger = None;
            self.renders.clear();
            self.known.retain(|pid, _| mics.iter().any(|s| s.pid == *pid));
            return CallSignal::default();
        }

        let Renders { sessions: mut renders, unread } = renders();
        self.renders.retain(|s| unread.contains(&s.endpoint) && !renders.contains(s));
        renders.append(&mut self.renders);
        self.renders.clone_from(&renders);
        let playing: Vec<(App, DeviceId)> = renders
            .iter()
            .filter_map(|s| {
                let k = self.lookup(s.pid, procs)?;
                k.may_render.then(|| (k.app, s.endpoint.clone()))
            })
            .collect();
        // A PID that has no session any more may be reused, so nothing about it is kept.
        self.known.retain(|pid, _| mics.iter().chain(&renders).any(|s| s.pid == *pid));

        self.choose(&candidates, &playing);
        self.signal(&candidates, &playing)
    }

    fn lookup(&mut self, pid: u32, procs: &mut dyn ProcessTable) -> Option<Known> {
        if let Some(k) = self.known.get(&pid) {
            return Some(k.clone());
        }
        let process = procs.process(pid)?;
        let app = resolve(pid, procs)?;
        let names = [canonical(&process.name), canonical(&app.name)];
        let position = |list: &[String]| list.iter().position(|n| names.contains(n));

        // By root, not by ancestry: the browser Sentinel opened for sign-in is its child
        // and is exactly where a browser dialer will run.
        let ours = app.root == self.own_pid || is_own_name(&app.name);
        let listed = position(&self.listed);
        // Tenant config decides over the built-in list, in both directions.
        let excluded = position(&self.excluded).is_some()
            || (listed.is_none() && names.iter().any(|n| NOT_A_CALL.contains(&n.as_str())));
        let known = Known {
            candidate: !ours
                && !process.other_session
                && !excluded
                && (self.mode == DetectionMode::AnyApplication || listed.is_some()),
            may_render: !ours && !process.other_session,
            preference: listed.unwrap_or(usize::MAX),
            app,
        };
        self.known.insert(pid, known.clone());
        Some(known)
    }

    fn choose(&mut self, candidates: &[(Known, DeviceId)], playing: &[(App, DeviceId)]) {
        let plays = |root: u32| playing.iter().any(|(a, _)| a.root == root);
        // `min_by_key` keeps the first of equals, so the order is stable.
        let best = |of: &mut dyn Iterator<Item = &(Known, DeviceId)>| {
            of.min_by_key(|(k, _)| (k.preference, !plays(k.app.root))).cloned()
        };

        let held = self
            .current
            .as_ref()
            .and_then(|c| candidates.iter().find(|(k, _)| k.app.root == c.app.root));
        let Some((held, _)) = held else {
            self.challenger = None;
            if let Some((k, endpoint)) = best(&mut candidates.iter()) {
                self.adopt(k.app, endpoint, playing);
            }
            return;
        };

        let better = best(&mut candidates.iter().filter(|(k, _)| {
            let r = k.app.root;
            r != held.app.root
                && plays(r)
                && ((k.preference != usize::MAX && held.preference == usize::MAX)
                    || (!plays(held.app.root) && k.preference <= held.preference))
        }));
        self.challenger = better.as_ref().map(|(k, _)| match self.challenger {
            Some((root, n)) if root == k.app.root => (root, n + 1),
            _ => (k.app.root, 1),
        });
        if let (Some((k, endpoint)), Some((_, n))) = (better, self.challenger) {
            if n >= SETTLE_POLLS {
                self.challenger = None;
                self.adopt(k.app, endpoint, playing);
            }
        }
    }

    fn adopt(&mut self, app: App, mic_endpoint: DeviceId, playing: &[(App, DeviceId)]) {
        self.current = Some(Current {
            capture_root: app.root,
            app,
            mic_endpoint,
            render_endpoint: None,
            playing_before: playing.iter().map(|(a, _)| a.root).collect(),
            companion: None,
        });
    }

    fn signal(
        &mut self,
        candidates: &[(Known, DeviceId)],
        playing: &[(App, DeviceId)],
    ) -> CallSignal {
        let Some(cur) = self.current.as_mut() else { return CallSignal::default() };

        // An application can hold two microphones while it switches; stay on the first.
        let mut mics = candidates.iter().filter(|(k, _)| k.app.root == cur.app.root);
        if !mics.clone().any(|(_, e)| *e == cur.mic_endpoint) {
            if let Some((_, e)) = mics.next() {
                cur.mic_endpoint = e.clone();
            }
        }

        cur.playing_before.retain(|r| playing.iter().any(|(a, _)| a.root == *r));
        let related = |a: &App| a.lineage.iter().any(|p| cur.app.lineage.contains(p));
        // Unlike a companion, not settled: a wrong guess here is a relative's chime.
        let plays_itself = playing.iter().any(|(a, _)| a.root == cur.app.root || related(a));
        let source = if playing.iter().any(|(a, _)| a.root == cur.app.root) {
            cur.companion = None;
            Some(cur.app.root)
        } else {
            let apps = || playing.iter().map(|(a, _)| a);
            let found = apps()
                .find(|a| cur.companion.is_some_and(|(r, _)| r == a.root))
                .or_else(|| apps().find(|a| related(a)))
                .or_else(|| apps().find(|a| !cur.playing_before.contains(&a.root)));
            let polls = match (found, cur.companion) {
                (Some(a), Some((r, n))) if r == a.root => n.saturating_add(1),
                _ => 1,
            };
            cur.companion = found.map(|a| (a.root, polls));
            found.filter(|_| polls >= SETTLE_POLLS).map(|a| {
                // Widen tier A to cover both processes, and never narrow it again: a
                // target that flips would restart the far channel.
                let depth = |p: u32| cur.app.lineage.iter().position(|q| *q == p);
                let common = cur.app.lineage.iter().copied().find(|p| a.lineage.contains(p));
                if let Some(common) = common.filter(|&p| depth(p) > depth(cur.capture_root)) {
                    cur.capture_root = common;
                }
                a.root
            })
        };

        if let Some(root) = source {
            let mut on = playing.iter().filter(|(a, _)| a.root == root).map(|(_, e)| e);
            if !on.clone().any(|e| Some(e) == cur.render_endpoint.as_ref()) {
                cur.render_endpoint = on.next().cloned();
            }
        }

        CallSignal {
            app: Some(CallApp {
                pid: cur.capture_root,
                process_name: cur.app.name.clone(),
                mic_endpoint: cur.mic_endpoint.clone(),
                render_endpoint: cur.render_endpoint.clone(),
            }),
            rendering: source.is_some(),
            plays_itself,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: u32 = 900;

    #[derive(Default)]
    struct Table {
        rows: Vec<Process>,
        lookups: usize,
    }

    impl ProcessTable for Table {
        fn process(&mut self, pid: u32) -> Option<Process> {
            self.lookups += 1;
            self.rows.iter().find(|p| p.pid == pid).cloned()
        }
    }

    struct Rig {
        watch: CallWatch,
        table: Table,
    }

    impl Rig {
        fn new(cfg: SoftphoneConfig) -> Self {
            let mut r = Rig { watch: CallWatch::new(&cfg, OWN), table: Table::default() };
            r.proc(4, 0, "explorer.exe").proc(OWN, 4, "SentinelAgent.exe");
            r
        }
        /// PIDs double as creation times: a higher PID started later.
        fn proc(&mut self, pid: u32, parent: u32, name: &str) -> &mut Self {
            self.table.rows.push(Process {
                pid,
                parent,
                started: pid as u64,
                name: name.into(),
                other_session: false,
            });
            self
        }
        fn poll(&mut self, mics: &[u32], renders: &[u32]) -> CallSignal {
            let on = |pids: &[u32], ep: &str| -> Vec<ActiveSession> {
                pids.iter().map(|&pid| ActiveSession { pid, endpoint: ep.into() }).collect()
            };
            let r = on(renders, "headphones");
            self.watch.poll(&on(mics, "mic"), &mut self.table, || Renders {
                sessions: r,
                ..Renders::default()
            })
        }
        /// Poll until anything that needs to settle has.
        fn settled(&mut self, mics: &[u32], renders: &[u32]) -> CallSignal {
            for _ in 1..SETTLE_POLLS {
                self.poll(mics, renders);
            }
            self.poll(mics, renders)
        }
    }

    fn rig() -> Rig {
        Rig::new(SoftphoneConfig::default())
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn who(s: &CallSignal) -> (&str, u32) {
        s.app.as_ref().map(|a| (a.process_name.as_str(), a.pid)).unwrap_or(("", 0))
    }

    #[test]
    fn a_browser_call_resolves_to_the_browser_not_its_audio_child() {
        let mut r = rig();
        r.proc(10, 4, "chrome.exe").proc(11, 10, "chrome.exe").proc(12, 10, "chrome.exe");
        let s = r.poll(&[12], &[12]);
        assert_eq!(who(&s), ("chrome.exe", 10));
        assert!(s.rendering);
        assert_eq!(s.app.unwrap().render_endpoint, Some("headphones".into()));
    }

    #[test]
    fn a_softphone_is_seen_before_it_plays_anything() {
        let mut r = rig();
        r.proc(20, 4, "MicroSIP.exe");
        let s = r.poll(&[20], &[]);
        assert_eq!(who(&s), ("MicroSIP.exe", 20));
        assert!(!s.rendering);
        assert_eq!(s.app.unwrap().render_endpoint, None);
        assert!(r.poll(&[20], &[20]).rendering);
        assert_eq!(r.poll(&[], &[20]), CallSignal::default(), "hung up");
    }

    #[test]
    fn a_webview2_app_is_the_host_not_the_engine() {
        let mut r = rig();
        r.proc(30, 4, "ms-teams.exe")
            .proc(31, 30, "msedgewebview2.exe")
            .proc(32, 31, "msedgewebview2.exe");
        assert_eq!(who(&r.poll(&[32], &[32])), ("ms-teams.exe", 30));
    }

    #[test]
    fn an_engine_hosted_by_the_shell_stands_for_itself() {
        let mut r = rig();
        r.proc(31, 4, "msedgewebview2.exe").proc(32, 31, "msedgewebview2.exe");
        assert_eq!(who(&r.poll(&[32], &[])), ("msedgewebview2.exe", 31));
    }

    #[test]
    fn sentinels_own_streams_are_never_a_call() {
        let mut r = rig();
        r.proc(901, OWN, "msedgewebview2.exe").proc(902, 4, "SentinelAgent.exe");
        for pid in [OWN, 901, 902] {
            assert_eq!(r.poll(&[pid], &[pid]), CallSignal::default(), "pid {pid}");
        }
        // Our loopback stream is an active render session under our own PID.
        r.proc(1000, 4, "MicroSIP.exe");
        assert!(!r.settled(&[1000], &[OWN]).rendering);
    }

    #[test]
    fn the_browser_sentinel_opened_for_sign_in_is_still_a_browser() {
        let mut r = rig();
        r.proc(910, OWN, "chrome.exe").proc(911, 910, "chrome.exe");
        assert_eq!(who(&r.poll(&[911], &[911])), ("chrome.exe", 910));
    }

    #[test]
    fn a_recycled_parent_pid_is_not_an_ancestor() {
        let mut r = rig();
        // 50 is younger than its supposed child 12, so it only inherited the number.
        r.proc(50, 4, "chrome.exe").proc(12, 50, "chrome.exe");
        assert_eq!(who(&r.poll(&[12], &[])), ("chrome.exe", 12));
    }

    #[test]
    fn a_pid_reused_after_its_session_ended_is_looked_up_again() {
        let mut r = rig();
        r.proc(60, 4, "SoundRec.exe");
        assert!(!r.poll(&[60], &[]).mic_active());
        r.poll(&[], &[]);
        r.table.rows.retain(|p| p.pid != 60);
        r.proc(60, 4, "Zoom.exe");
        assert_eq!(who(&r.poll(&[60], &[])), ("Zoom.exe", 60));
    }

    #[test]
    fn a_cyclic_process_table_terminates() {
        let mut r = rig();
        for (pid, parent) in [(70, 71), (71, 70)] {
            r.table.rows.push(Process {
                pid,
                parent,
                started: 0,
                name: "loop.exe".into(),
                other_session: false,
            });
        }
        assert!(r.poll(&[70], &[]).mic_active());
    }

    #[test]
    fn recorders_and_dictation_are_not_calls_in_any_letter_case() {
        let mut r = rig();
        let recorders = ["SPEECHRUNTIME.EXE", "SoundRec.exe", "SnippingTool.exe", "obs64.exe"];
        for (i, name) in recorders.iter().enumerate() {
            let pid = 100 + i as u32;
            r.proc(pid, 4, name);
            assert!(!r.poll(&[pid], &[pid]).mic_active(), "{name}");
        }
    }

    #[test]
    fn tenant_lists_override_the_built_in_one_both_ways() {
        let mut r = Rig::new(SoftphoneConfig {
            process_names: names(&["C:\\Apps\\Krisp.exe", "Dialer"]),
            excluded_process_names: names(&["CHROME", "dialer.exe"]),
            ..Default::default()
        });
        r.proc(10, 4, "chrome.exe").proc(11, 4, "krisp.exe").proc(12, 4, "Dialer.exe");
        assert!(!r.poll(&[10], &[10]).mic_active());
        assert_eq!(who(&r.poll(&[11], &[])).1, 11);
        assert!(!r.poll(&[12], &[12]).mic_active(), "an explicit exclusion wins");
    }

    #[test]
    fn configured_mode_sees_only_the_listed_applications() {
        let cfg = SoftphoneConfig {
            process_names: names(&["zoiper5.exe"]),
            detection: DetectionMode::Configured,
            ..Default::default()
        };
        let mut r = Rig::new(cfg.clone());
        r.proc(10, 4, "chrome.exe").proc(11, 4, "Zoiper5.exe");
        assert!(!r.poll(&[10], &[10]).mic_active());
        assert_eq!(who(&r.poll(&[10, 11], &[10])).1, 11);
        r.watch.set_config(&SoftphoneConfig { process_names: names(&["chrome"]), ..cfg });
        assert_eq!(who(&r.poll(&[10, 11], &[10])).1, 10, "a new policy applies at once");
    }

    #[test]
    fn the_first_choice_follows_the_configured_order_then_who_is_playing() {
        let mut r = Rig::new(SoftphoneConfig {
            process_names: names(&["a.exe", "b.exe"]),
            ..Default::default()
        });
        r.proc(10, 4, "x.exe").proc(11, 4, "b.exe").proc(12, 4, "a.exe").proc(13, 4, "y.exe");
        assert_eq!(who(&r.poll(&[10, 11, 12], &[10])).1, 12);
        r.poll(&[], &[]);
        assert_eq!(who(&r.poll(&[10, 13], &[13])).1, 13);
    }

    #[test]
    fn a_second_application_does_not_interrupt_the_current_call() {
        let mut r = rig();
        r.proc(10, 4, "MicroSIP.exe").proc(11, 4, "chrome.exe");
        r.poll(&[10], &[10]);
        for _ in 0..20 {
            assert_eq!(who(&r.poll(&[11, 10], &[11, 10])).1, 10);
        }
        assert_eq!(who(&r.poll(&[11], &[11])).1, 11, "released, so the other one is next");
    }

    #[test]
    fn a_tab_sitting_on_the_microphone_does_not_hide_a_real_call() {
        let mut r = rig();
        r.proc(10, 4, "chrome.exe").proc(11, 4, "MicroSIP.exe");
        r.poll(&[10], &[]);
        assert_eq!(who(&r.poll(&[10, 11], &[11])).1, 10, "not on the first glimpse");
        assert_eq!(who(&r.settled(&[10, 11], &[11])).1, 11);
    }

    #[test]
    fn a_listed_softphone_takes_over_from_an_unlisted_application() {
        let mut r = Rig::new(SoftphoneConfig {
            process_names: names(&["MicroSIP.exe"]),
            ..Default::default()
        });
        r.proc(10, 4, "chrome.exe").proc(11, 4, "MicroSIP.exe");
        r.poll(&[10], &[10]);
        assert_eq!(who(&r.settled(&[10, 11], &[10, 11])).1, 11);
        // And is not displaced in turn.
        assert_eq!(who(&r.settled(&[10, 11], &[10])).1, 11);
    }

    #[test]
    fn playback_from_a_sibling_process_counts_and_widens_the_capture_target() {
        let mut r = rig();
        r.proc(10, 4, "DialerShell.exe")
            .proc(11, 10, "DialerMic.exe")
            .proc(12, 10, "DialerPlay.exe");
        let s = r.poll(&[11], &[12]);
        assert_eq!(who(&s), ("DialerMic.exe", 11));
        assert!(s.plays_itself, "a borrower's first word does not wait for things to settle");
        let s = r.settled(&[11], &[12]);
        assert!(s.rendering);
        assert_eq!(who(&s), ("DialerMic.exe", 10), "tier A must cover both processes");
        assert_eq!(who(&r.poll(&[11], &[])).1, 10, "and must not flip back");
    }

    #[test]
    fn playback_from_a_stranger_counts_only_if_it_began_after_the_microphone() {
        let mut r = rig();
        r.proc(10, 4, "Dialer.exe").proc(11, 4, "Spotify.exe").proc(12, 4, "Media.exe");
        assert!(!r.settled(&[10], &[11]).rendering, "music that was already playing");
        assert!(!r.poll(&[10], &[11, 12]).rendering, "a single chime");
        let s = r.settled(&[10], &[11, 12]);
        assert!(s.rendering);
        assert_eq!(who(&s).1, 10, "a stranger's process is not captured in its place");
        assert!(!s.plays_itself, "nor is its sound taken for the call's");
        assert!(r.poll(&[10], &[10, 11, 12]).plays_itself);
    }

    #[test]
    fn what_plays_on_an_endpoint_that_cannot_be_read_is_what_did() {
        let mut r = rig();
        r.proc(10, 4, "Dialer.exe").proc(11, 4, "Spotify.exe");
        let on = |pid, ep: &str| ActiveSession { pid, endpoint: ep.into() };
        let mics = [on(10, "mic")];
        let mut poll = |sessions: &[ActiveSession], unread: &[&str]| {
            let renders = Renders {
                sessions: sessions.to_vec(),
                unread: unread.iter().map(|e| (*e).into()).collect(),
            };
            r.watch.poll(&mics, &mut r.table, || renders)
        };
        assert!(poll(&[on(10, "headset"), on(11, "laptop")], &[]).plays_itself);
        for _ in 0..50 {
            let s = poll(&[on(11, "laptop")], &["headset"]);
            assert!(s.plays_itself && s.rendering, "nobody said that it stopped");
        }
        assert!(!poll(&[on(11, "laptop")], &["another"]).plays_itself);
        assert!(!poll(&[on(11, "laptop")], &["headset"]).plays_itself, "it had stopped by then");

        // Nor is Spotify a newcomer for having been out of sight.
        poll(&[], &["laptop"]);
        for _ in 0..SETTLE_POLLS {
            assert!(!poll(&[on(11, "laptop")], &[]).rendering);
        }
    }

    #[test]
    fn a_softphone_launched_from_a_browser_link_is_not_part_of_the_browser() {
        let mut r = rig();
        r.proc(10, 4, "chrome.exe").proc(11, 10, "Zoom.exe").proc(12, 10, "chrome.exe");
        let s = r.settled(&[11], &[12]);
        assert_eq!(who(&s), ("Zoom.exe", 11));
        assert!(!s.rendering);
    }

    #[test]
    fn another_users_microphone_is_not_ours_to_record() {
        let mut r = rig();
        r.proc(10, 4, "Zoom.exe");
        r.table.rows.last_mut().unwrap().other_session = true;
        assert!(!r.poll(&[10], &[10]).mic_active());
    }

    #[test]
    fn endpoints_stay_put_until_the_application_leaves_them() {
        let mut r = rig();
        r.proc(10, 4, "Zoom.exe");
        let at = |ep: &[&str]| -> Vec<ActiveSession> {
            ep.iter().map(|e| ActiveSession { pid: 10, endpoint: (*e).into() }).collect()
        };
        let mut poll = |m: &[&str], p: &[&str]| {
            let renders = Renders { sessions: at(p), ..Renders::default() };
            r.watch.poll(&at(m), &mut r.table, || renders).app.unwrap()
        };
        poll(&["jabra"], &["jabra-out"]);
        let app = poll(&["laptop", "jabra"], &["speakers", "jabra-out"]);
        assert_eq!(app.mic_endpoint, "jabra".into());
        assert_eq!(app.render_endpoint, Some("jabra-out".into()));
        let app = poll(&["laptop"], &[]);
        assert_eq!(app.mic_endpoint, "laptop".into());
        assert_eq!(app.render_endpoint, Some("jabra-out".into()), "kept while silent");
        assert_eq!(poll(&["laptop"], &["speakers"]).render_endpoint, Some("speakers".into()));
    }

    #[test]
    fn an_idle_desktop_costs_no_lookups_and_a_steady_call_none_either() {
        let mut r = rig();
        r.watch.poll(&[], &mut r.table, || panic!("playback enumerated while idle"));
        assert_eq!(r.table.lookups, 0);
        r.proc(10, 4, "chrome.exe").proc(11, 10, "chrome.exe");
        r.poll(&[11], &[11]);
        let after_first = r.table.lookups;
        r.settled(&[11], &[11]);
        assert_eq!(r.table.lookups, after_first);
    }
}
