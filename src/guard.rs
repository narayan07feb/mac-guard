//! The rules: read the Mac, decide what to pause or resume, do it. No UI here.
//!
//! When memory is critical and two or more Gradle builds work at once, the youngest is paused
//! (SIGSTOP) so the oldest finishes first; it is resumed (SIGCONT) once memory stays OK, or after
//! a time limit. One build alone is never paused: that frees nothing. Nothing is ever killed, and
//! the protected processes are never touched.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

pub const CRITICAL_FREE: u32 = 12;
pub const WARN_FREE: u32 = 20;
pub const CRITICAL_SWAP_MB: f64 = 700.0;
pub const WARN_SWAP_MB: f64 = 1500.0;
pub const DISK_LOW_GB: f64 = 8.0;
/// A build using less CPU than this is idle.
pub const BUSY_CPU: f64 = 30.0;
/// Memory must stay OK this long before a resume.
pub const RESUME_AFTER_S: f64 = 15.0;
/// Resume anyway after this, so a Gradle client does not give up.
pub const MAX_PAUSE_S: f64 = 300.0;
pub const REPAUSE_COOLDOWN_S: f64 = 120.0;
pub const NOTIFY_EVERY_S: f64 = 300.0;
/// A Mac app stopped this long (not by the guard) is woken: apps should never stay stopped.
pub const WAKE_AFTER_S: f64 = 20.0;
/// Below this CPU a running build is waiting, not working.
pub const IDLE_CPU: f64 = 5.0;
/// Checks in a row that every running build waits while others are paused: a paused build holds
/// a lock they need (Gradle's shared caches), so the paused ones are resumed.
pub const STALL_CHECKS: u32 = 2;

const PROTECTED: &[&str] = &[
    "uitest",
    "log_watch",
    " adb ",
    "/adb ",
    "WindowServer",
    "launchd",
    "kernel_task",
    "loginwindow",
    "mac-guard",
];

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub cpu: f64,
    pub rss_mb: f64,
    pub age_s: f64,
    /// Stopped by a signal (`ps` state T): frozen until someone sends SIGCONT.
    pub stopped: bool,
    pub command: String,
}

impl Proc {
    pub fn protected(&self) -> bool {
        let c = self.command.to_lowercase();
        self.pid <= 1 || PROTECTED.iter().any(|p| c.contains(&p.to_lowercase()))
    }
    pub fn is_build(&self) -> bool {
        ["GradleDaemon", "GradleWorkerMain", "KotlinCompileDaemon"]
            .iter()
            .any(|k| self.command.contains(k))
            && !self.protected()
    }
    pub fn is_daemon(&self) -> bool {
        self.command.contains("GradleDaemon") && !self.protected()
    }
    /// A Mac app (or one of its helpers) that someone sees on screen.
    pub fn is_app(&self) -> bool {
        self.command.contains(".app/Contents/MacOS/") && !self.protected()
    }
    pub fn is_claude(&self) -> bool {
        let first = self.command.split(' ').next().unwrap_or("");
        first == "claude" || first.ends_with("/claude")
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    Ok,
    Warn,
    Critical,
}

#[derive(Clone, Copy, Debug)]
pub struct Reading {
    pub free_pct: u32,
    pub swap_free_mb: f64,
    pub disk_free_gb: f64,
}

impl Reading {
    pub fn level(&self) -> Level {
        if self.free_pct <= CRITICAL_FREE || self.swap_free_mb < CRITICAL_SWAP_MB {
            Level::Critical
        } else if self.free_pct <= WARN_FREE || self.swap_free_mb < WARN_SWAP_MB {
            Level::Warn
        } else {
            Level::Ok
        }
    }
}

/// What the guard paused, and when.
#[derive(Default, Debug)]
pub struct State {
    pub paused: HashMap<i32, f64>,
    pub resumed: HashMap<i32, f64>,
    pub ok_since: f64,
    pub notified: HashMap<&'static str, f64>,
    /// Apps seen stopped, and since when.
    pub stopped_since: HashMap<i32, f64>,
    /// Checks in a row with builds paused and every running build idle.
    pub stalled: u32,
}

#[derive(Debug, PartialEq)]
pub enum Act {
    Pause(i32, String),
    Resume(i32, String),
    Notify(&'static str, String),
    Wake(i32, String),
}

/// The actions for this moment. Updates `s.ok_since` and forgets paused builds that ended.
pub fn decide(r: Reading, procs: &[Proc], s: &mut State, now: f64) -> Vec<Act> {
    s.paused
        .retain(|pid, _| procs.iter().any(|p| p.pid == *pid));
    let mut acts = Vec::new();
    // a stopped app looks hung to its user: wake it unless the guard paused it on purpose
    let stopped: Vec<&Proc> = procs
        .iter()
        .filter(|p| p.stopped && p.is_app() && !s.paused.contains_key(&p.pid))
        .collect();
    s.stopped_since
        .retain(|pid, _| stopped.iter().any(|p| p.pid == *pid));
    for p in stopped {
        let since = *s.stopped_since.entry(p.pid).or_insert(now);
        if now - since >= WAKE_AFTER_S {
            let app = p.command.split(".app/").next().unwrap_or("");
            let name = app.rsplit('/').next().unwrap_or("app");
            acts.push(Act::Wake(
                p.pid,
                format!("{name} was stopped for {} s", (now - since) as u64),
            ));
            s.stopped_since.remove(&p.pid);
        }
    }
    let level = r.level();
    s.ok_since = if level == Level::Ok {
        if s.ok_since > 0.0 { s.ok_since } else { now }
    } else {
        0.0
    };
    // resume: paused too long, or memory OK long enough (oldest pause first, one at a time)
    let mut paused: Vec<(i32, f64)> = s.paused.iter().map(|(p, t)| (*p, *t)).collect();
    paused.sort_by(|a, b| a.1.total_cmp(&b.1));
    let woken = acts.len();
    // a paused build can hold a lock the running ones wait for: then pausing helps nobody
    let running: Vec<&Proc> = procs
        .iter()
        .filter(|p| p.is_daemon() && !s.paused.contains_key(&p.pid))
        .collect();
    let stalled =
        !paused.is_empty() && !running.is_empty() && running.iter().all(|p| p.cpu < IDLE_CPU);
    s.stalled = if stalled { s.stalled + 1 } else { 0 };
    if s.stalled >= STALL_CHECKS {
        s.stalled = 0;
        for (pid, _) in &paused {
            acts.push(Act::Resume(
                *pid,
                "the running builds wait on it (a shared Gradle lock)".into(),
            ));
        }
        return acts;
    }
    for (pid, at) in paused {
        if now - at >= MAX_PAUSE_S {
            acts.push(Act::Resume(
                pid,
                format!("paused {} s, the limit", (now - at) as u64),
            ));
        } else if level == Level::Ok && now - s.ok_since >= RESUME_AFTER_S {
            acts.push(Act::Resume(pid, "memory is OK again".into()));
            break;
        }
    }
    if acts.len() > woken {
        return acts;
    }
    let mut busy: Vec<&Proc> = procs
        .iter()
        .filter(|p| p.is_daemon() && p.cpu >= BUSY_CPU && !s.paused.contains_key(&p.pid))
        .collect();
    busy.sort_by(|a, b| a.age_s.total_cmp(&b.age_s));
    if level == Level::Critical {
        if busy.len() >= 2 {
            // one build stays running: pausing the last one frees nothing
            let young = busy[0];
            if now - s.resumed.get(&young.pid).copied().unwrap_or(f64::MIN) >= REPAUSE_COOLDOWN_S {
                acts.push(Act::Pause(
                    young.pid,
                    format!(
                        "memory critical ({}% free, swap {} MB): the older build finishes first",
                        r.free_pct, r.swap_free_mb as u64
                    ),
                ));
            }
        } else if let Some(b) = busy.first()
            && s.paused.is_empty()
        {
            acts.push(Act::Notify(
                "one-build",
                format!(
                    "Memory critical: {}% free, swap {} MB left, one build running ({} MB).",
                    r.free_pct, r.swap_free_mb as u64, b.rss_mb as u64
                ),
            ));
        }
    }
    if r.disk_free_gb < DISK_LOW_GB {
        acts.push(Act::Notify(
            "disk",
            format!("Disk almost full: {:.1} GB free.", r.disk_free_gb),
        ));
    }
    acts
}

// ------------------------------------------------------------------ reading the Mac

fn sysctl_u32(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut v: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    let rc = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut u32).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then_some(v)
}

fn swap_free_mb() -> Option<f64> {
    let c = std::ffi::CString::new("vm.swapusage").ok()?;
    let mut v: libc::xsw_usage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::xsw_usage>();
    let rc = unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut libc::xsw_usage).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| v.xsu_avail as f64 / 1_048_576.0)
}

fn disk_free_gb() -> f64 {
    let path = if std::path::Path::new("/System/Volumes/Data").exists() {
        c"/System/Volumes/Data"
    } else {
        c"/"
    };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return f64::MAX;
    }
    s.f_bavail as f64 * s.f_frsize as f64 / 1e9
}

pub fn read_mac() -> Reading {
    Reading {
        free_pct: sysctl_u32("kern.memorystatus_level").unwrap_or(100),
        swap_free_mb: swap_free_mb().unwrap_or(f64::MAX),
        disk_free_gb: disk_free_gb(),
    }
}

/// `ps` elapsed time `[[dd-]hh:]mm:ss` in seconds.
pub fn etime_s(s: &str) -> f64 {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse().unwrap_or(0.0), r),
        None => (0.0, s),
    };
    let mut parts: Vec<f64> = rest.split(':').map(|p| p.parse().unwrap_or(0.0)).collect();
    while parts.len() < 3 {
        parts.insert(0, 0.0);
    }
    days * 86400.0 + parts[0] * 3600.0 + parts[1] * 60.0 + parts[2]
}

pub fn processes() -> Vec<Proc> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,%cpu=,rss=,etime=,stat=,command="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            let cpu = it.next()?.parse().ok()?;
            let rss: f64 = it.next()?.parse().ok()?;
            let age = etime_s(it.next()?);
            let stopped = it.next()?.starts_with('T');
            Some(Proc {
                pid,
                ppid,
                cpu,
                rss_mb: rss / 1024.0,
                age_s: age,
                stopped,
                command: it.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// `pid` and its descendants (a Gradle daemon and its workers).
pub fn tree(pid: i32, procs: &[Proc]) -> Vec<i32> {
    let mut out = Vec::new();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        out.push(p);
        todo.extend(procs.iter().filter(|x| x.ppid == p).map(|x| x.pid));
    }
    out
}

pub fn signal_tree(pid: i32, sig: i32, procs: &[Proc]) {
    for p in tree(pid, procs) {
        unsafe { libc::kill(p, sig) };
    }
}

// ------------------------------------------------------------------ acting

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn log_path() -> PathBuf {
    home().join("Library/Logs/mac-guard.log")
}

fn state_path() -> PathBuf {
    home().join(".mac-guard/paused")
}

pub fn log(msg: &str) {
    use std::io::Write;
    let stamp = Command::new("date")
        .arg("+%F %T")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
    {
        let _ = writeln!(f, "{stamp} {msg}");
    }
}

pub fn notify(text: &str) {
    let script = format!(
        "display notification \"{}\" with title \"mac-guard\"",
        text.replace('\\', "").replace('"', "'")
    );
    let _ = Command::new("osascript").args(["-e", &script]).spawn();
}

/// The paused pids are kept on disk, so a guard that crashed resumes them when it starts.
pub fn save_paused(s: &State) {
    let p = state_path();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let text: String = s.paused.keys().map(|k| format!("{k}\n")).collect();
    let _ = std::fs::write(p, text);
}

pub fn resume_saved() {
    let procs = processes();
    if let Ok(text) = std::fs::read_to_string(state_path()) {
        for pid in text.lines().filter_map(|l| l.parse().ok()) {
            signal_tree(pid, libc::SIGCONT, &procs);
            log(&format!("resumed {pid}: left paused by an earlier run"));
        }
    }
    let _ = std::fs::remove_file(state_path());
}

pub fn apply(acts: &[Act], procs: &[Proc], s: &mut State, now: f64) {
    for a in acts {
        match a {
            Act::Pause(pid, why) => {
                signal_tree(*pid, libc::SIGSTOP, procs);
                s.paused.insert(*pid, now);
                log(&format!("paused {pid}: {why}"));
                notify(&format!("Paused build {pid}: {why}"));
            }
            Act::Resume(pid, why) => {
                signal_tree(*pid, libc::SIGCONT, procs);
                s.paused.remove(pid);
                s.resumed.insert(*pid, now);
                log(&format!("resumed {pid}: {why}"));
                notify(&format!("Resumed build {pid}: {why}"));
            }
            Act::Wake(pid, why) => {
                signal_tree(*pid, libc::SIGCONT, procs);
                log(&format!("woke {pid}: {why}"));
                notify(&format!("Woke a frozen app: {why}"));
            }
            Act::Notify(topic, text) => {
                if now - s.notified.get(topic).copied().unwrap_or(f64::MIN) >= NOTIFY_EVERY_S {
                    s.notified.insert(topic, now);
                    log(text);
                    notify(text);
                }
            }
        }
    }
    save_paused(s);
}

/// The build slot of the Gradle init script: who holds it, how many builds wait. None when idle.
pub fn slot_line() -> Option<String> {
    slot_line_in(&home().join(".mac-guard"))
}

fn slot_line_in(dir: &std::path::Path) -> Option<String> {
    let holder = std::fs::read_to_string(dir.join("slot.holder")).ok();
    let waiting = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("waiting-"))
                .count()
        })
        .unwrap_or(0);
    match (holder, waiting) {
        (None, 0) => None,
        (h, n) => Some(format!(
            "Build slot: {} · {n} waiting",
            h.map_or("free".to_string(), |h| h.trim().to_string())
        )),
    }
}

/// Sends the continue signal to every stopped Mac app (a running one would ignore it). Builds
/// the guard holds stay paused. Returns how many were woken.
pub fn wake_apps(s: &State) -> usize {
    let procs = processes();
    let stopped: Vec<&Proc> = procs
        .iter()
        .filter(|p| p.is_app() && p.stopped && !s.paused.contains_key(&p.pid))
        .collect();
    for p in &stopped {
        unsafe { libc::kill(p.pid, libc::SIGCONT) };
        log(&format!("woke {} by hand", p.pid));
    }
    stopped.len()
}

/// Resumes every build the guard paused.
pub fn resume_all(s: &mut State, why: &str) {
    let procs = processes();
    for pid in s.paused.keys() {
        signal_tree(*pid, libc::SIGCONT, &procs);
        log(&format!("resumed {pid}: {why}"));
    }
    s.paused.clear();
    save_paused(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRIT: Reading = Reading {
        free_pct: 8,
        swap_free_mb: 400.0,
        disk_free_gb: 50.0,
    };
    const OK: Reading = Reading {
        free_pct: 45,
        swap_free_mb: 4000.0,
        disk_free_gb: 50.0,
    };

    fn daemon(pid: i32, age: f64, cpu: f64) -> Proc {
        Proc {
            pid,
            ppid: 1,
            cpu,
            rss_mb: 4000.0,
            age_s: age,
            stopped: false,
            command: "java -cp gradle.jar org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.14"
                .into(),
        }
    }

    fn kinds(acts: &[Act]) -> Vec<String> {
        acts.iter()
            .map(|a| match a {
                Act::Pause(p, _) => format!("pause {p}"),
                Act::Resume(p, _) => format!("resume {p}"),
                Act::Notify(t, _) => format!("notify {t}"),
                Act::Wake(p, _) => format!("wake {p}"),
            })
            .collect()
    }

    #[test]
    fn levels() {
        let r = |f, s| {
            Reading {
                free_pct: f,
                swap_free_mb: s,
                disk_free_gb: 50.0,
            }
            .level()
        };
        assert_eq!(r(12, 9000.0), Level::Critical);
        assert_eq!(r(40, 600.0), Level::Critical, "swap almost gone");
        assert_eq!(r(18, 9000.0), Level::Warn);
        assert_eq!(r(40, 1200.0), Level::Warn);
        assert_eq!(r(40, 9000.0), Level::Ok);
    }

    #[test]
    fn elapsed_times() {
        assert_eq!(etime_s("05:09"), 309.0);
        assert_eq!(etime_s("1:00:00"), 3600.0);
        assert_eq!(
            etime_s("01-05:41:21"),
            86400.0 + 5.0 * 3600.0 + 41.0 * 60.0 + 21.0
        );
    }

    #[test]
    fn two_builds_at_critical_pause_the_younger() {
        let acts = decide(
            CRIT,
            &[daemon(10, 900.0, 300.0), daemon(20, 60.0, 300.0)],
            &mut State::default(),
            1000.0,
        );
        assert_eq!(kinds(&acts), ["pause 20"]);
    }

    #[test]
    fn one_build_is_never_paused_only_reported() {
        let acts = decide(
            CRIT,
            &[daemon(10, 900.0, 300.0)],
            &mut State::default(),
            1000.0,
        );
        assert_eq!(kinds(&acts), ["notify one-build"]);
    }

    #[test]
    fn idle_builds_and_protected_processes_are_left_alone() {
        let mut uitest = daemon(30, 10.0, 400.0);
        uitest.command = "java -jar uitest.jar GradleDaemon".into();
        let procs = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 1.0), uitest];
        assert_eq!(
            kinds(&decide(CRIT, &procs, &mut State::default(), 1000.0)),
            ["notify one-build"]
        );
    }

    #[test]
    fn nothing_happens_when_memory_is_fine() {
        let procs = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 300.0)];
        assert!(decide(OK, &procs, &mut State::default(), 1000.0).is_empty());
    }

    #[test]
    fn resume_only_after_memory_stays_ok() {
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        let procs = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 0.0)];
        assert!(decide(OK, &procs, &mut s, 1010.0).is_empty(), "OK just now");
        let acts = decide(OK, &procs, &mut s, 1010.0 + RESUME_AFTER_S);
        assert_eq!(kinds(&acts), ["resume 20"]);
    }

    #[test]
    fn resume_after_the_pause_limit_even_if_memory_is_low() {
        let mut s = State::default();
        s.paused.insert(20, 0.0);
        let procs = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 0.0)];
        assert_eq!(
            kinds(&decide(CRIT, &procs, &mut s, MAX_PAUSE_S)),
            ["resume 20"]
        );
    }

    #[test]
    fn no_repause_right_after_a_resume() {
        let mut s = State::default();
        s.resumed.insert(20, 1000.0);
        let procs = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 300.0)];
        assert!(decide(CRIT, &procs, &mut s, 1010.0).is_empty());
        assert_eq!(
            kinds(&decide(CRIT, &procs, &mut s, 1000.0 + REPAUSE_COOLDOWN_S)),
            ["pause 20"]
        );
    }

    #[test]
    fn a_paused_build_that_ended_is_forgotten() {
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        decide(CRIT, &[daemon(10, 900.0, 300.0)], &mut s, 1001.0);
        assert!(s.paused.is_empty());
    }

    #[test]
    fn low_disk_is_reported() {
        let r = Reading {
            free_pct: 45,
            swap_free_mb: 4000.0,
            disk_free_gb: 5.0,
        };
        assert_eq!(
            kinds(&decide(r, &[], &mut State::default(), 1000.0)),
            ["notify disk"]
        );
    }

    #[test]
    fn a_stopped_app_is_woken_after_a_while_but_not_a_paused_build() {
        let mut app = daemon(40, 999.0, 0.0);
        app.command = "/Applications/Term.app/Contents/MacOS/Term".into();
        app.stopped = true;
        let mut tool = app.clone();
        tool.pid = 41;
        tool.command = "/usr/bin/python3 tool.py".into();
        let mut build = daemon(20, 60.0, 0.0);
        build.stopped = true;
        build.command = "/Applications/Build.app/Contents/MacOS/java GradleDaemon".into();
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        let procs = [app, tool, build];
        // critical memory: the held build must stay paused
        assert!(
            decide(CRIT, &procs, &mut s, 1000.0).is_empty(),
            "just seen stopped"
        );
        let acts = decide(CRIT, &procs, &mut s, 1000.0 + WAKE_AFTER_S);
        assert_eq!(
            kinds(&acts),
            ["wake 40"],
            "not the plain tool, not the build the guard holds"
        );
        match &acts[0] {
            Act::Wake(_, why) => assert!(why.starts_with("Term was stopped"), "{why}"),
            _ => unreachable!(),
        }
        // a short stop that ended is forgotten
        let mut s = State::default();
        let mut once = procs[0].clone();
        decide(OK, std::slice::from_ref(&once), &mut s, 0.0);
        once.stopped = false;
        decide(OK, std::slice::from_ref(&once), &mut s, 5.0);
        once.stopped = true;
        assert!(
            decide(OK, &[once], &mut s, WAKE_AFTER_S).is_empty(),
            "stopped again just now"
        );
    }

    #[test]
    fn waking_an_app_does_not_skip_the_build_rule() {
        let mut app = daemon(40, 999.0, 0.0);
        app.command = "/Applications/Term.app/Contents/MacOS/Term".into();
        app.stopped = true;
        let procs = [app, daemon(10, 900.0, 300.0), daemon(20, 60.0, 300.0)];
        let mut s = State::default();
        assert!(
            decide(OK, &procs, &mut s, 0.0).is_empty(),
            "app just seen stopped"
        );
        assert_eq!(
            kinds(&decide(CRIT, &procs, &mut s, WAKE_AFTER_S)),
            ["wake 40", "pause 20"]
        );
    }

    #[test]
    fn the_build_slot_line() {
        let dir = std::env::temp_dir().join(format!("mg-slot-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert_eq!(slot_line_in(&dir), None, "idle");
        std::fs::write(dir.join("slot.holder"), "pid 7 :app:minifyReleaseWithR8\n").unwrap();
        std::fs::write(dir.join("waiting-9"), ":app:minifyReleaseWithR8").unwrap();
        assert_eq!(
            slot_line_in(&dir).as_deref(),
            Some("Build slot: pid 7 :app:minifyReleaseWithR8 · 1 waiting")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_builds_are_resumed_when_the_running_ones_wait_on_them() {
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        s.paused.insert(30, 1001.0);
        let idle = [
            daemon(10, 900.0, 1.0),
            daemon(20, 60.0, 0.0),
            daemon(30, 50.0, 0.0),
        ];
        assert!(
            decide(CRIT, &idle, &mut s, 1003.0).is_empty(),
            "one idle check is normal"
        );
        let acts = decide(CRIT, &idle, &mut s, 1006.0);
        assert_eq!(kinds(&acts), ["resume 20", "resume 30"]);
        // the running build working again resets the count
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        let busy = [daemon(10, 900.0, 300.0), daemon(20, 60.0, 0.0)];
        decide(CRIT, &idle[..2], &mut s, 1003.0);
        decide(CRIT, &busy, &mut s, 1006.0);
        assert!(decide(CRIT, &idle[..2], &mut s, 1009.0).is_empty());
    }

    #[test]
    fn claude_sessions_are_recognised() {
        let mut p = daemon(5, 1.0, 0.0);
        p.command = "/Users/x/.local/bin/claude --settings a.json".into();
        assert!(p.is_claude() && !p.is_build());
        p.command = "claude --continue -n session".into();
        assert!(p.is_claude());
        p.command = "/usr/bin/python3 claude_helper.py".into();
        assert!(!p.is_claude());
    }

    #[test]
    fn the_mac_is_read() {
        let r = read_mac();
        assert!(r.free_pct <= 100 && r.swap_free_mb < f64::MAX && r.disk_free_gb < f64::MAX);
        assert!(
            processes()
                .iter()
                .any(|p| p.pid == std::process::id() as i32)
        );
    }

    #[test]
    fn pause_and_resume_a_process_and_its_children() {
        let mut parent = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let pid = parent.id() as i32;
        let state = |p: i32| {
            let o = Command::new("ps")
                .args(["-o", "stat=", "-p", &p.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        let procs = processes();
        let kids: Vec<i32> = procs
            .iter()
            .filter(|p| p.ppid == pid)
            .map(|p| p.pid)
            .collect();
        assert_eq!(kids.len(), 1);
        signal_tree(pid, libc::SIGSTOP, &procs);
        assert!(
            state(pid).starts_with('T') && state(kids[0]).starts_with('T'),
            "the worker is paused too"
        );
        assert!(
            processes().iter().any(|p| p.pid == kids[0] && p.stopped),
            "the reading sees it stopped"
        );
        signal_tree(pid, libc::SIGCONT, &processes());
        assert!(!state(kids[0]).starts_with('T'));
        unsafe { libc::kill(kids[0], libc::SIGTERM) };
        let _ = parent.kill();
        let _ = parent.wait();
    }
}
