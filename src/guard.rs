//! The rules: read the Mac, decide what to do, do it. No UI here.
//!
//! Builds wait before they start in the build queue (gradle/mac-guard-slot.init.gradle), since a
//! paused Gradle build holds locks the others need. Only when the Mac is about to hang does the
//! queue pause a running build for a while (queue.rs, "Pausing"); this guard never does on its own.
//! The guard wakes Mac apps left stopped, warns when memory or disk run low, and pauses builds
//! only when asked from the menu. Nothing is ever killed; protected processes are never touched.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

pub const CRITICAL_FREE: u32 = 12;
pub const WARN_FREE: u32 = 20;
pub const CRITICAL_SWAP_MB: f64 = 700.0;
pub const WARN_SWAP_MB: f64 = 1500.0;
pub const DISK_LOW_GB: f64 = 20.0; // macOS grows swap on this disk: warn while it still can
/// A build using less CPU than this is idle.
pub const BUSY_CPU: f64 = 30.0;
pub const NOTIFY_EVERY_S: f64 = 300.0;
/// Low disk stays low for hours: warn again only after an hour, or when 1 GB more is gone.
pub const DISK_WARN_EVERY_S: f64 = 3600.0;
pub const DISK_WARN_DROP_GB: f64 = 1.0;
/// Last resort before a freeze: under this much swap room the queue pauses builds
/// even before memory reads critical (queue::hang_risk), after the Ollama model is unloaded.
pub const LAST_RESORT_SWAP_MB: f64 = 1024.0;
/// Ollama's model runner: unloaded (`ollama stop`, never a signal) at Warn; the next call reloads it.
pub const MODEL_RUNNER: &str = "llama-server";
/// Unload the model at most this often: another tool may load it again meanwhile.
pub const UNLOAD_EVERY_S: f64 = 300.0;
/// A Mac app stopped this long (not by the guard) is woken: apps should never stay stopped.
pub const WAKE_AFTER_S: f64 = 20.0;

/// System processes and the guard itself.
const PROTECTED: &[&str] = &[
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

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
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

/// What the guard paused (from the menu), and when; what it noticed.
#[derive(Default, Debug)]
pub struct State {
    pub paused: HashMap<i32, f64>,
    pub notified: HashMap<&'static str, f64>,
    /// Apps seen stopped, and since when.
    pub stopped_since: HashMap<i32, f64>,
    /// The last low-disk warning: when, and the GB free then.
    pub disk_warned: Option<(f64, f64)>,
    /// Build processes already set to BUILD_NICE.
    pub niced: std::collections::HashSet<i32>,
    /// Swap files over SWAP_ALERT_PCT used now; when the last swap alert went out.
    pub swap_over: bool,
    pub swap_alerted: Option<f64>,
}

/// Swap files used above this share: one alert file per crossing (at most one an hour), into the
/// folder named in `<slot dir>/alert-dir` (a local setting, outside the repo; no file = no alert).
pub const SWAP_ALERT_PCT: f64 = 80.0;
/// Back under this share, the next crossing alerts again.
pub const SWAP_CLEAR_PCT: f64 = 75.0;
pub const SWAP_ALERT_EVERY_S: f64 = 3600.0;

/// The swap alert state kept across restarts: `<last alert, epoch s> <over 0|1>`.
fn swap_state_file() -> PathBuf {
    slot_dir().join("swap-alert.state")
}

/// (last alert time, over) from the state file; (None, false) when there is none.
pub fn load_swap_state() -> (Option<f64>, bool) {
    parse_swap_state(&std::fs::read_to_string(swap_state_file()).unwrap_or_default())
}

fn parse_swap_state(text: &str) -> (Option<f64>, bool) {
    let (at, over) = text.trim_end().split_once(' ').unwrap_or_default();
    (at.parse().ok(), over == "1")
}

/// Whether to send a swap alert now: on the crossing over SWAP_ALERT_PCT, at most once an hour.
pub fn swap_alert_due(used_pct: f64, s: &mut State, now: f64) -> bool {
    if used_pct < SWAP_CLEAR_PCT {
        s.swap_over = false;
    }
    if used_pct <= SWAP_ALERT_PCT || s.swap_over {
        return false;
    }
    s.swap_over = true;
    let due = s.swap_alerted.is_none_or(|t| now - t >= SWAP_ALERT_EVERY_S);
    if due {
        s.swap_alerted = Some(now);
    }
    due
}

fn save_swap_state(s: &State) {
    let at = s.swap_alerted.map_or(String::new(), |t| format!("{t:.0}"));
    let _ = std::fs::write(
        swap_state_file(),
        format!("{at} {}\n", u8::from(s.swap_over)),
    );
}

/// Writes `text` as `<dir>/<name>.md`, never over an existing file (a second one in the same
/// minute gets `-2`, `-3` ...). Returns the path written.
pub fn write_alert(dir: &std::path::Path, name: &str, text: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    for n in 1..100 {
        let p = dir.join(if n == 1 {
            format!("{name}.md")
        } else {
            format!("{name}-{n}.md")
        });
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
        {
            Ok(mut f) => return f.write_all(text.as_bytes()).map(|_| p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many alerts this minute"))
}

/// The swap alert, when due and an alert folder is set: swap use, swap room and disk in the text.
pub fn swap_alert(r: &Reading, s: &mut State, now: f64) {
    let Some((free, used)) = swap_files_mb() else {
        return;
    };
    let pct = if free + used > 0.0 {
        used * 100.0 / (free + used)
    } else {
        0.0
    };
    let before = (s.swap_alerted, s.swap_over);
    let due = swap_alert_due(pct, s, now);
    if before != (s.swap_alerted, s.swap_over) {
        save_swap_state(s);
    }
    if !due {
        return;
    }
    let Ok(dir) = std::fs::read_to_string(slot_dir().join("alert-dir")) else {
        return;
    };
    let hhmm = Command::new("date")
        .arg("+%H%M")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let text = format!(
        "# mac-guard: swap {pct:.0} % used\n\nSwap files: {:.1} of {:.1} GB used. Swap room (files + disk above \
         {SWAP_DISK_RESERVE_GB} GB): {:.1} GB. Disk free: {:.1} GB. Memory free: {} %.\n",
        used / 1024.0,
        (free + used) / 1024.0,
        r.swap_free_mb / 1024.0,
        r.disk_free_gb,
        r.free_pct
    );
    match write_alert(
        std::path::Path::new(dir.trim()),
        &format!("{hhmm}-mac-guard-swap"),
        &text,
    ) {
        Ok(p) => log(&format!(
            "swap alert: {pct:.0} % used, wrote {}",
            p.display()
        )),
        Err(e) => log(&format!(
            "swap alert: {pct:.0} % used, could not write: {e}"
        )),
    }
}

#[derive(Debug, PartialEq)]
pub enum Act {
    Notify(&'static str, String),
    Wake(i32, String),
    /// Unload the Ollama model (frees ~4-5 GB, loses no work).
    Unload(String),
}

/// The actions for this moment. Forgets paused builds that ended. `queued` are the build
/// processes that hold or wait for the slot; `folder` names a build's project for the warning.
pub fn decide(
    r: Reading,
    procs: &[Proc],
    queued: &[i32],
    folder: &dyn Fn(i32) -> String,
    s: &mut State,
    now: f64,
) -> Vec<Act> {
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
    // builds are never paused: a paused build holds Gradle locks the others need (seen with
    // three release builds); the build slot makes them wait before they start instead
    let busy: Vec<&Proc> = procs
        .iter()
        .filter(|p| p.is_daemon() && p.cpu >= BUSY_CPU)
        .collect();
    if r.level() == Level::Critical && !busy.is_empty() {
        acts.push(Act::Notify(
            "critical",
            format!(
                "Memory critical: {}% free, swap {} MB left, {} builds running.",
                r.free_pct,
                r.swap_free_mb as u64,
                busy.len()
            ),
        ));
    }
    // a build that skipped the queue (an IDE sync: no tasks, so the init script lets it run)
    // while another build runs and memory runs low: nothing can stop it safely, so say where it
    // comes from
    if busy.len() >= 2 && r.level() >= Level::Warn {
        let outside: Vec<String> = busy
            .iter()
            .filter(|p| !queued.contains(&p.pid))
            .map(|p| format!("{} ({:.1} GB)", folder(p.pid), p.rss_mb / 1024.0))
            .collect();
        if !outside.is_empty() {
            acts.push(Act::Notify(
                "outside",
                format!(
                    "{} builds running; outside the queue: {}.",
                    busy.len(),
                    outside.join(", ")
                ),
            ));
        }
    }
    // a working Gradle build needs the model's memory: unload it then too, not only at Warn
    if (r.level() >= Level::Warn || !busy.is_empty())
        && procs.iter().any(|p| p.command.contains(MODEL_RUNNER))
    {
        acts.push(Act::Unload(format!(
            "memory {:?}: {}% free, swap room {} MB, {} Gradle builds working",
            r.level(),
            r.free_pct,
            r.swap_free_mb as u64,
            busy.len()
        )));
    }
    if r.swap_free_mb < LAST_RESORT_SWAP_MB {
        acts.push(Act::Notify(
            "swap",
            format!(
                "Swap almost full: {} MB room left. Unloading Ollama, pausing builds (never killed).",
                r.swap_free_mb as u64
            ),
        ));
    }
    let again = s.disk_warned.is_none_or(|(at, gb)| {
        now - at >= DISK_WARN_EVERY_S || gb - r.disk_free_gb >= DISK_WARN_DROP_GB
    });
    if r.disk_free_gb >= DISK_LOW_GB {
        s.disk_warned = None; // the disk recovered: the next low reading warns at once
    } else if again {
        s.disk_warned = Some((now, r.disk_free_gb));
        acts.push(Act::Notify(
            "disk",
            format!("Disk almost full: {:.1} GB free.", r.disk_free_gb),
        ));
    }
    acts
}

// ------------------------------------------------------------------ reading the Mac

/// The project folder of a build (its working directory's last part), else its pid.
pub fn folder(pid: i32) -> String {
    Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.strip_prefix('n').map(String::from))
        })
        .and_then(|d| d.rsplit('/').next().map(String::from))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| format!("pid {pid}"))
}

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

/// Disk macOS keeps for itself: swap can grow only into the free disk above this.
pub const SWAP_DISK_RESERVE_GB: f64 = 10.0;

/// Swap room: free space in the swap files plus the free disk above the reserve. macOS adds swap
/// files as needed, so the files alone read near 0 on a healthy Mac (0 right after a boot).
pub fn swap_room_mb(file_free_mb: f64, disk_free_gb: f64) -> f64 {
    file_free_mb + (disk_free_gb - SWAP_DISK_RESERVE_GB).max(0.0) * 1024.0
}

/// (free, used) MB in the swap files.
pub fn swap_files_mb() -> Option<(f64, f64)> {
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
    (rc == 0).then(|| {
        (
            v.xsu_avail as f64 / 1_048_576.0,
            v.xsu_used as f64 / 1_048_576.0,
        )
    })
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
    let disk = disk_free_gb();
    Reading {
        free_pct: sysctl_u32("kern.memorystatus_level").unwrap_or(100),
        swap_free_mb: swap_files_mb().map_or(f64::MAX, |(free, _)| swap_room_mb(free, disk)),
        disk_free_gb: disk,
    }
}

pub fn processes() -> Vec<Proc> {
    let Ok(out) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,%cpu=,rss=,stat=,command="])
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
            let stopped = it.next()?.starts_with('T');
            Some(Proc {
                pid,
                ppid,
                cpu,
                rss_mb: rss / 1024.0,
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

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

pub fn log_path() -> PathBuf {
    // a test's own folder (MAC_GUARD_DIR) keeps its log too: never the Mac's real log
    match std::env::var_os("MAC_GUARD_DIR") {
        Some(d) => PathBuf::from(d).join("mac-guard.log"),
        None => home().join("Library/Logs/mac-guard.log"),
    }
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
fn disk_warned_file() -> PathBuf {
    slot_dir().join("disk-warned")
}

/// The last low-disk warning (time and GB free), kept on disk so a restart does not warn again at once.
pub fn load_disk_warned() -> Option<(f64, f64)> {
    parse_disk_warned(&std::fs::read_to_string(disk_warned_file()).ok()?)
}

fn parse_disk_warned(text: &str) -> Option<(f64, f64)> {
    let (at, gb) = text.trim().split_once(' ')?;
    Some((at.parse().ok()?, gb.parse().ok()?))
}

pub fn save_disk_warned(w: Option<(f64, f64)>) {
    let _ = match w {
        Some((at, gb)) => std::fs::write(disk_warned_file(), format!("{at} {gb}")),
        None => std::fs::remove_file(disk_warned_file()),
    };
}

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

/// Gradle and Kotlin daemons and workers run at this lower priority, so hooks, editors and the UI win
/// the CPU while a build runs (a load of 30 timed out editor hooks). Never paused or killed.
pub const BUILD_NICE: i32 = 10;

/// The build processes not yet lowered; forgets the ones that ended.
pub fn to_lower(procs: &[Proc], s: &mut State) -> Vec<i32> {
    s.niced.retain(|pid| procs.iter().any(|p| p.pid == *pid));
    procs
        .iter()
        .filter(|p| p.is_build() && !s.niced.contains(&p.pid))
        .map(|p| p.pid)
        .collect()
}

/// Lowers each new build process to BUILD_NICE (only ever lower, never raise; only our own processes).
pub fn lower_builds(procs: &[Proc], s: &mut State) {
    for pid in to_lower(procs, s) {
        s.niced.insert(pid);
        let who = pid as libc::id_t;
        unsafe { *libc::__error() = 0 };
        let now = unsafe { libc::getpriority(libc::PRIO_PROCESS, who) };
        if unsafe { *libc::__error() } != 0 || now >= BUILD_NICE {
            continue;
        }
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, who, BUILD_NICE) } == 0 {
            log(&format!(
                "lowered build {pid} to nice {BUILD_NICE} (was {now})"
            ));
        }
    }
}

pub fn apply(acts: &[Act], procs: &[Proc], s: &mut State, now: f64) {
    for a in acts {
        match a {
            Act::Wake(pid, why) => {
                signal_tree(*pid, libc::SIGCONT, procs);
                log(&format!("woke {pid}: {why}"));
                notify(&format!("Woke a frozen app: {why}"));
            }
            Act::Unload(why) => {
                if now - s.notified.get("unload").copied().unwrap_or(f64::MIN) >= UNLOAD_EVERY_S {
                    s.notified.insert("unload", now);
                    unload_models(why);
                }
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

/// launchd gives the guard no Homebrew PATH: the absolute path first.
fn ollama() -> &'static str {
    ["/opt/homebrew/bin/ollama", "/usr/local/bin/ollama"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .unwrap_or("ollama")
}

/// The model names in `ollama ps` output (first column, after the header).
pub fn loaded_models(ps: &str) -> Vec<String> {
    ps.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next().map(String::from))
        .collect()
}

/// `ollama stop` for each loaded model; each one goes to the log and the memory log.
fn unload_models(why: &str) {
    let Ok(out) = Command::new(ollama()).arg("ps").output() else {
        return log("ollama ps failed: model not unloaded");
    };
    for m in loaded_models(&String::from_utf8_lossy(&out.stdout)) {
        let ok = Command::new(ollama())
            .args(["stop", &m])
            .status()
            .is_ok_and(|s| s.success());
        let text = format!(
            "{} Ollama model {m} ({why})",
            if ok { "unloaded" } else { "could not unload" }
        );
        log(&text);
        crate::memlog::note(&text);
    }
}

/// The build slot's folder, shared with the Gradle init script (`MAC_GUARD_DIR` overrides it).
pub fn slot_dir() -> PathBuf {
    std::env::var_os("MAC_GUARD_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".mac-guard"))
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Every process of every Mac app (main binary, bundle helpers, their children), stopped or
/// not, minus the builds the guard holds. A hung app is often not in state T (a hung terminal app
/// was S/U) and its helpers live outside Contents/MacOS: only CONT to the whole bundle woke it.
pub fn wake_targets(procs: &[Proc], paused: &HashMap<i32, f64>) -> Vec<i32> {
    let held: Vec<i32> = paused.keys().flat_map(|p| tree(*p, procs)).collect();
    let mut out: Vec<i32> = procs
        .iter()
        .filter(|p| p.command.contains(".app/Contents/") && !p.protected())
        .flat_map(|p| tree(p.pid, procs))
        .filter(|p| !held.contains(p))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Sends the continue signal to every app process (a running one ignores it). Builds the guard
/// holds stay paused. Returns how many were stopped.
pub fn wake_apps(s: &State) -> usize {
    let procs = processes();
    let pids = wake_targets(&procs, &s.paused);
    let stopped = procs
        .iter()
        .filter(|p| p.stopped && pids.contains(&p.pid))
        .count();
    for p in &pids {
        unsafe { libc::kill(*p, libc::SIGCONT) };
    }
    log(&format!(
        "woke all app processes by hand: {} sent, {stopped} were stopped",
        pids.len()
    ));
    stopped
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
        swap_free_mb: 4000.0, // critical by free memory; swap room under 1 GB adds its own notice
        disk_free_gb: 50.0,
    };
    const OK: Reading = Reading {
        free_pct: 45,
        swap_free_mb: 4000.0,
        disk_free_gb: 50.0,
    };

    fn daemon(pid: i32, cpu: f64) -> Proc {
        Proc {
            pid,
            ppid: 1,
            cpu,
            rss_mb: 4000.0,
            stopped: false,
            command: "java -cp gradle.jar org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.14"
                .into(),
        }
    }

    fn none(pid: i32) -> String {
        format!("pid {pid}")
    }

    fn kinds(acts: &[Act]) -> Vec<String> {
        acts.iter()
            .map(|a| match a {
                Act::Notify(t, _) => format!("notify {t}"),
                Act::Wake(p, _) => format!("wake {p}"),
                Act::Unload(_) => "unload".into(),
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
    fn builds_are_never_paused_only_reported() {
        let two = [daemon(10, 300.0), daemon(20, 300.0)];
        // both in the queue: only the memory warning
        let acts = decide(CRIT, &two, &[10, 20], &none, &mut State::default(), 1000.0);
        assert_eq!(kinds(&acts), ["notify critical"]);
        match &acts[0] {
            Act::Notify(_, text) => assert!(text.ends_with("2 builds running."), "{text}"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_busy_build_outside_the_queue_is_named_when_another_build_runs() {
        let mut ide = daemon(20, 300.0);
        ide.rss_mb = 2150.0;
        let folder = |pid: i32| {
            if pid == 20 {
                "work-app-wt-1234".to_string()
            } else {
                none(pid)
            }
        };
        let warn = Reading {
            free_pct: 18,
            swap_free_mb: 5000.0,
            disk_free_gb: 100.0,
        };
        let acts = decide(
            warn,
            &[daemon(10, 300.0), ide.clone()],
            &[10],
            &folder,
            &mut State::default(),
            1000.0,
        );
        assert_eq!(
            acts,
            [Act::Notify(
                "outside",
                "2 builds running; outside the queue: work-app-wt-1234 (2.1 GB).".into()
            )]
        );
        // not when memory is fine, nor alone, nor next to an idle build
        assert!(
            decide(
                OK,
                &[daemon(10, 300.0), ide.clone()],
                &[10],
                &folder,
                &mut State::default(),
                1000.0
            )
            .is_empty()
        );
        assert!(
            decide(
                warn,
                &[ide.clone()],
                &[],
                &folder,
                &mut State::default(),
                1000.0
            )
            .is_empty()
        );
        let idle = daemon(10, 1.0);
        assert!(
            decide(
                warn,
                &[idle, ide],
                &[],
                &folder,
                &mut State::default(),
                1000.0
            )
            .is_empty()
        );
    }

    #[test]
    fn idle_builds_and_protected_processes_are_not_counted() {
        let mut system = daemon(30, 400.0);
        system.command = "/usr/libexec/launchd GradleDaemon".into();
        let procs = [daemon(10, 300.0), daemon(20, 1.0), system];
        let acts = decide(CRIT, &procs, &[], &none, &mut State::default(), 1000.0);
        match &acts[..] {
            [Act::Notify("critical", text)] => {
                assert!(text.ends_with("1 builds running."), "{text}")
            }
            _ => panic!("{acts:?}"),
        }
        let idle = [daemon(10, 1.0)];
        assert!(
            decide(CRIT, &idle, &[], &none, &mut State::default(), 1000.0).is_empty(),
            "no build works"
        );
    }

    #[test]
    fn nothing_happens_when_memory_is_fine() {
        let procs = [daemon(10, 300.0), daemon(20, 300.0)];
        assert!(decide(OK, &procs, &[], &none, &mut State::default(), 1000.0).is_empty());
    }

    #[test]
    fn a_paused_build_that_ended_is_forgotten() {
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        decide(CRIT, &[daemon(10, 300.0)], &[], &none, &mut s, 1001.0);
        assert!(s.paused.is_empty());
    }

    #[test]
    fn low_disk_warns_once_an_hour_or_when_1_gb_more_is_gone() {
        let at = |gb| Reading {
            free_pct: 45,
            swap_free_mb: 4000.0,
            disk_free_gb: gb,
        };
        let mut s = State::default();
        let mut warns = |gb, t| kinds(&decide(at(gb), &[], &[], &none, &mut s, t)).len();
        assert_eq!(warns(14.0, 0.0), 1);
        assert_eq!(warns(13.9, 300.0), 0, "5 min later, 0.1 GB less: quiet");
        assert_eq!(warns(13.1, 600.0), 0, "0.9 GB less: quiet");
        assert_eq!(warns(13.0, 900.0), 1, "1 GB less: warn");
        assert_eq!(warns(13.0, 900.0 + 3599.0), 0);
        assert_eq!(warns(13.0, 900.0 + 3600.0), 1, "an hour later: warn");
        assert_eq!(warns(25.0, 5000.0), 0, "recovered");
        assert_eq!(
            warns(19.0, 5001.0),
            1,
            "low again after it recovered: warn at once"
        );
    }

    #[test]
    fn the_last_disk_warning_reads_back_as_written() {
        let w = (1794750000.5, 18.8);
        assert_eq!(parse_disk_warned(&format!("{} {}", w.0, w.1)), Some(w));
        assert_eq!(parse_disk_warned(""), None);
        assert_eq!(parse_disk_warned("garbage"), None);
    }

    #[test]
    fn each_build_process_is_lowered_once_and_ended_ones_are_forgotten() {
        let p = |pid, command: &str| Proc {
            pid,
            ppid: 1,
            cpu: 50.0,
            rss_mb: 500.0,
            stopped: false,
            command: command.into(),
        };
        let procs = vec![
            p(
                10,
                "java ... org.gradle.launcher.daemon.bootstrap.GradleDaemon 9.5.1",
            ),
            p(
                11,
                "java ... worker.org.gradle.process.internal.worker.GradleWorkerMain",
            ),
            p(
                12,
                "java ... org.jetbrains.kotlin.daemon.KotlinCompileDaemon",
            ),
            p(13, "/Applications/Chat.app/Contents/MacOS/Chat"),
            p(14, "/System/Library/CoreServices/WindowServer"),
        ];
        let mut s = State::default();
        assert_eq!(
            to_lower(&procs, &mut s),
            [10, 11, 12],
            "builds only, never apps"
        );
        s.niced.extend([10, 11, 12]);
        assert!(to_lower(&procs, &mut s).is_empty(), "once each");
        let later = vec![p(11, "GradleWorkerMain"), p(20, "GradleDaemon")];
        assert_eq!(to_lower(&later, &mut s), [20]);
        assert_eq!(s.niced, [11].into(), "ended processes are forgotten");
    }

    #[test]
    fn low_disk_is_reported() {
        let r = Reading {
            free_pct: 45,
            swap_free_mb: 4000.0,
            disk_free_gb: 15.0, // swap needs room to grow: warn well before the disk is full
        };
        assert_eq!(
            kinds(&decide(r, &[], &[], &none, &mut State::default(), 1000.0)),
            ["notify disk"]
        );
    }

    #[test]
    fn wake_by_hand_reaches_the_whole_bundle_but_not_a_held_build() {
        let p = |pid, ppid, cmd: &str| Proc {
            ppid,
            command: cmd.into(),
            ..daemon(pid, 0.0)
        };
        let procs = [
            p(10, 1, "/Applications/Term.app/Contents/MacOS/Term"), // hung, not stopped
            p(
                11,
                1,
                "/Applications/Term.app/Contents/Resources/bin/term-helper",
            ),
            p(12, 10, "-zsh"),
            p(13, 12, "claude"),
            p(
                20,
                1,
                "/Applications/Build.app/Contents/MacOS/java GradleDaemon",
            ),
            p(21, 20, "GradleWorkerMain"),
            p(30, 1, "/usr/bin/python3 tool.py"),
            p(
                40,
                1,
                "/System/Library/CoreServices/WindowServer.app/Contents/MacOS/WindowServer",
            ),
        ];
        let mut paused = HashMap::new();
        paused.insert(20, 0.0);
        assert_eq!(wake_targets(&procs, &paused), [10, 11, 12, 13]);
    }

    #[test]
    fn a_stopped_app_is_woken_after_a_while_but_not_a_paused_build() {
        let mut app = daemon(40, 0.0);
        app.command = "/Applications/Term.app/Contents/MacOS/Term".into();
        app.stopped = true;
        let mut tool = app.clone();
        tool.pid = 41;
        tool.command = "/usr/bin/python3 tool.py".into();
        let mut build = daemon(20, 0.0);
        build.stopped = true;
        build.command = "/Applications/Build.app/Contents/MacOS/java GradleDaemon".into();
        let mut s = State::default();
        s.paused.insert(20, 1000.0);
        let procs = [app, tool, build];
        // critical memory: the held build must stay paused
        assert!(
            decide(CRIT, &procs, &[], &none, &mut s, 1000.0).is_empty(),
            "just seen stopped"
        );
        let acts = decide(CRIT, &procs, &[], &none, &mut s, 1000.0 + WAKE_AFTER_S);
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
        decide(OK, std::slice::from_ref(&once), &[], &none, &mut s, 0.0);
        once.stopped = false;
        decide(OK, std::slice::from_ref(&once), &[], &none, &mut s, 5.0);
        once.stopped = true;
        assert!(
            decide(OK, &[once], &[], &none, &mut s, WAKE_AFTER_S).is_empty(),
            "stopped again just now"
        );
    }

    #[test]
    fn the_ollama_model_is_unloaded_from_warn_when_it_runs() {
        let mut runner = daemon(50, 0.0);
        runner.command =
            "/opt/homebrew/Cellar/ollama/0.33.3/libexec/lib/ollama/llama-server --model x".into();
        let at = |free_pct, swap_free_mb| Reading {
            free_pct,
            swap_free_mb,
            disk_free_gb: 50.0,
        };
        let run =
            |r, procs: &[Proc]| kinds(&decide(r, procs, &[], &none, &mut State::default(), 0.0));
        let one = std::slice::from_ref(&runner);
        assert_eq!(run(at(18, 9000.0), one), ["unload"], "warn by free memory");
        assert_eq!(run(at(40, 1200.0), one), ["unload"], "warn by swap room");
        assert_eq!(run(at(8, 9000.0), one), ["unload"], "critical");
        assert!(run(at(21, 9000.0), one).is_empty(), "ok: the model stays");
        let with_build = [runner.clone(), daemon(60, 90.0)];
        assert_eq!(
            run(at(60, 9000.0), &with_build),
            ["unload"],
            "a Gradle build works: unload, memory ok or not"
        );
        assert!(run(at(18, 9000.0), &[]).is_empty(), "no model loaded");
    }

    #[test]
    fn under_1_gb_swap_room_it_says_so_and_unloads_first() {
        let mut runner = daemon(50, 0.0);
        runner.command = "llama-server --model x".into();
        let r = |swap_free_mb| Reading {
            free_pct: 40,
            swap_free_mb,
            disk_free_gb: 50.0,
        };
        let acts = |mb| {
            kinds(&decide(
                r(mb),
                std::slice::from_ref(&runner),
                &[],
                &none,
                &mut State::default(),
                0.0,
            ))
        };
        assert_eq!(acts(1023.0), ["unload", "notify swap"]);
        assert_eq!(acts(1024.0), ["unload"], "1 GB room: warn only");
    }

    #[test]
    fn loaded_models_are_read_from_ollama_ps() {
        let ps = "NAME         ID              SIZE      PROCESSOR    CONTEXT    UNTIL\n\
                  gemma3:4b    a2af6cc3eb7f    3.6 GB    100% GPU     4096       9 minutes from now\n";
        assert_eq!(loaded_models(ps), ["gemma3:4b"]);
        assert!(loaded_models("NAME ID SIZE\n").is_empty());
        assert!(loaded_models("").is_empty());
    }

    #[test]
    fn a_swap_alert_goes_out_on_the_crossing_at_most_once_an_hour() {
        let mut s = State::default();
        assert!(!swap_alert_due(80.0, &mut s, 0.0), "80 % is not over");
        assert!(swap_alert_due(86.0, &mut s, 0.0), "crossing");
        assert!(
            !swap_alert_due(90.0, &mut s, 10.0),
            "still over: once per crossing"
        );
        assert!(
            !swap_alert_due(77.0, &mut s, 20.0),
            "under 80 but not back under 75"
        );
        assert!(
            !swap_alert_due(85.0, &mut s, 30.0),
            "never cleared: same crossing"
        );
        assert!(!swap_alert_due(70.0, &mut s, 40.0));
        assert!(
            !swap_alert_due(85.0, &mut s, 50.0),
            "new crossing within the hour: quiet"
        );
        assert!(!swap_alert_due(70.0, &mut s, 100.0));
        assert!(
            swap_alert_due(85.0, &mut s, 3600.0),
            "an hour after the last one"
        );
    }

    #[test]
    fn the_swap_state_file_is_read_back() {
        assert_eq!(
            parse_swap_state("1764756000 1\n"),
            (Some(1764756000.0), true)
        );
        assert_eq!(
            parse_swap_state("1764756000 0"),
            (Some(1764756000.0), false)
        );
        assert_eq!(parse_swap_state(" 0\n"), (None, false), "never alerted");
        assert_eq!(parse_swap_state(""), (None, false));
    }

    #[test]
    fn an_alert_never_overwrites_another() {
        let dir = std::env::temp_dir().join(format!("mg-alert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = write_alert(&dir, "1530-mac-guard-swap", "one").unwrap();
        let b = write_alert(&dir, "1530-mac-guard-swap", "two").unwrap();
        assert_eq!(a, dir.join("1530-mac-guard-swap.md"));
        assert_eq!(b, dir.join("1530-mac-guard-swap-2.md"));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_sessions_are_recognised() {
        let mut p = daemon(5, 0.0);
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
