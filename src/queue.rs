//! The build queue: Gradle builds on this Mac in priority order, as many at once as fit in its
//! memory (on the 24 GB Mac one 7 GB unit-test run still runs alone).
//!
//! The Gradle init script (gradle/mac-guard-slot.init.gradle) connects to `<slot dir>/q.sock`,
//! sends `JOIN cls=… pid=… key=… build=…` and blocks until it reads `GO`. It holds the slot while
//! the connection stays open, so a build that ends or crashes frees it by closing it. A socket and
//! not files: Gradle counts every file its build logic reads while configuring as an input of the
//! configuration cache, and queue files change after every build. `PLAN` answers the plan lines.
//!
//! Order: class (0 quick, 1 high, 2 release/bundle, 3 install/device tests, 4 other, 5 low; every
//! 15 minutes of waiting moves a build up one), then the shorter estimate, then arrival. The
//! estimate is the median time the same build held the slot in its last five runs (history.tsv),
//! else 10 / 4 / 5 minutes by class; an estimate of 2 minutes or less makes a build quick.
//!
//! Memory: each build's peak memory (its daemon, workers and test JVMs) is measured and kept in
//! history.tsv beside its time; its estimate is the median of the last five, else 7 GB for unit
//! tests, 5 GB for assemble and bundle, 2 GB for lint, 4 GB for the rest. With nothing running,
//! the next build always starts at once (unless a release build runs): the disk and memory gates and the memory hold only keep the 2nd and later
//! builds waiting. Beside running builds, one more starts only when the memory
//! free for builds, less what the running ones may still grow to their estimate, holds its estimate
//! and a 4 GB margin, and the disk has 20 GB free (the 30 % gate gives way to the budget then). A later build that fits may pass the first one only when it does not push
//! the first one's predicted start back (backfill). The plan predicts each start: "starts ~HH:MM
//! (after X ends, frees ~N GB)".
//!
//! Pausing (only when the Mac could hang): when memory is critical
//! and not getting better (two readings), the running build of the lowest class, newest first (a
//! build outside the queue or a hung one counts as low), is paused: SIGSTOP to its process tree,
//! and to the Kotlin daemon when it is the only build (an IDE sharing it waits too). One every 30 s
//! while the risk lasts; once memory is normal, the oldest paused (paused at least 30 s) is resumed
//! first, one every 30 s. Unless a release build runs, the last running build is never paused, and
//! when all are paused one is resumed at once: at least one build always runs. No new build starts while one is paused (in the queue or outside it). A build paused 20
//! minutes is resumed anyway and new builds wait for room instead. Builds are never killed; a
//! guard that stopped resumes what it left paused (`queue-paused`).
//!
//! Builds outside the queue: a busy Gradle daemon the queue does not know (an IDE sync, a build started before the
//! init script) joins the queue as a running build "<folder> (outside the queue)": it counts in
//! the memory budget, so queued builds wait for it. It is never stopped for being outside (
//! a stopped daemon held the shared ~/.gradle locks and every other build waited 13
//! minutes). It ends when its daemon has been idle 1 minute.
//!
//! Lock wait: when a build is paused for memory and a running build uses no CPU for 1 minute, the
//! paused one may hold a lock it needs: every paused build is resumed at once and not paused again. A daemon busy within 1 minute of its queued build's end is that build
//! finishing, not a new one.
//!
//! Stalled holder: a build gives the slot back when its connection closes, but a build that hangs
//! (a test that never ends, a build whose client was stopped while its daemon still runs it) keeps
//! it open for hours (3 to 9 h). It moves to the stalled list, and the next build
//! takes the slot, when the `gradlew` client that started it has ended (the daemon may live on with
//! the connection open), or when it is 3 times over its estimate and at least 80 % of its CPU
//! readings in the last 15 minutes were under 10 % (a shared daemon has short spikes). It is never
//! stopped; when it ends at last, its connection closes as usual.
//!
//! One daemon runs one build at a time: a JOIN from the holder's own pid is the same build (a
//! second copy of the init script's class) or the daemon's next build, so it shares the
//! slot at once instead of waiting behind itself.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const QUICK_S: u64 = 120;
pub const AGE_STEP_MS: u64 = 15 * 60 * 1000;
pub const GATE_FREE_PCT: u32 = 30;
/// The guard's "critical" swap line, on swap room (swap-file free plus disk above the reserve).
pub const GATE_SWAP_MB: f64 = crate::guard::CRITICAL_SWAP_MB;
pub const GATE_DISK_GB: f64 = 20.0;
/// The key `mac-guard clean` joins with (clean.rs).
pub const CLEAN_KEY: &str = "mac-guard-clean";
/// Keys of heavy non-Gradle jobs (`mac-guard run`, e.g. a video render) start with this. A render
/// runs alone (one heavy job at a time), waits behind every Gradle build, is never paused and
/// never counted as stalled (its wrapper is idle while its child works).
pub const RENDER_PREFIX: &str = "render|";

pub fn is_render(key: &str) -> bool {
    key.starts_with(RENDER_PREFIX)
}
/// A holder this many times over its estimate, idle for STALL_IDLE_MS, gives the slot on.
pub const STALL_OVER: u64 = 3;
pub const STALL_IDLE_PCT: f64 = 10.0;
pub const STALL_IDLE_MS: u64 = 15 * 60 * 1000;
/// Share of the readings in STALL_IDLE_MS that must be idle.
pub const STALL_IDLE_SHARE: f64 = 0.8;
/// A holder whose `gradlew` client has been gone this long gives the slot on (its connection
/// usually closes first, as the build ends).
pub const CLIENT_GONE_MS: u64 = 10 * 1000;

/// Memory kept free beside the running builds' expected memory when one more starts.
pub const MARGIN_MB: f64 = 4096.0;
/// A build paused for memory is resumed after this long anyway (new builds wait instead).
/// A daemon seen busy this soon after its queued build ended is that build finishing.
const LEFT_GRACE_MS: u64 = 60_000;
/// An outside build whose daemon has been idle this long has ended.
const OUTSIDE_IDLE_MS: u64 = 60_000;
/// A running build with no CPU this long while another is paused waits on its lock.
const LOCK_WAIT_MS: u64 = 60_000;
pub const PAUSE_MAX_MS: u64 = 20 * 60 * 1000;
/// One pause (or resume) at a time: the next one waits this long, so the last one can act.
pub const PAUSE_GAP_MS: u64 = 30 * 1000;
/// After builds were paused, new builds start again once memory has been normal this long.
pub const HOLD_CLEAR_MS: u64 = 2 * 60 * 1000;

#[derive(Debug)]
pub struct Entry {
    pub id: u64,
    pub pid: i32,
    pub cls: u64,
    /// A release or bundle build (class 2 when it joined): only it may make others wait with
    /// nothing else running, and keep the memory pause from leaving none running.
    pub release: bool,
    pub key: String,
    pub build: String,
    /// Estimated seconds in the slot.
    pub est: u64,
    /// Estimated peak memory (MB): its daemon and workers.
    pub mem: f64,
    /// When it joined, or started (ms since 1970).
    pub since: u64,
    /// While it runs: its memory now and its peak (MB), from the process tree.
    pub rss: f64,
    pub peak: f64,
    /// While it runs: its CPU readings (when, idle), the last STALL_IDLE_MS of them.
    samples: std::collections::VecDeque<(u64, bool)>,
    /// When it took its first reading.
    sampled_from: Option<u64>,
    /// The `gradlew` client that started it (None for an IDE build or when not found).
    pub client: Option<i32>,
    /// Since when that client has been gone.
    client_gone: Option<u64>,
    /// Paused for memory (SIGSTOP), and when.
    pub paused_at: Option<u64>,
    /// Time it spent paused (not counted in its run time).
    paused_ms: u64,
    /// Resumed after PAUSE_MAX_MS: not paused again.
    capped: bool,
    /// Where `GO` goes; None in tests.
    stream: Option<UnixStream>,
    /// A Gradle build that ran outside the queue: queued by the guard, stopped (SIGSTOP) while it
    /// waits its turn (`frozen`), resumed when it starts; it ends once its daemon is idle.
    pub outside: bool,
    pub frozen: bool,
    idle_since: Option<u64>,
    /// Since when it has used no CPU (for [`Queue::lock_wait`]).
    lock_idle: Option<u64>,
}

/// A Gradle build running outside the queue (an IDE sync): paused for memory like the others.
#[derive(Debug, Clone)]
pub struct Outside {
    pub pid: i32,
    pub name: String,
    pub seen: u64,
    pub paused_at: Option<u64>,
    /// Resumed after PAUSE_MAX_MS: not paused again.
    capped: bool,
}

/// What the Mac has for builds now.
#[derive(Debug, Clone)]
pub struct Budget {
    /// Memory free for builds (MB): free plus what macOS can reclaim.
    pub avail_mb: f64,
    /// The coarse gate (memory %, swap, disk): Err says what is short.
    pub room: Result<(), String>,
    /// Disk has 20 GB free and swap room 0.7 GB (beside running builds only memory and these
    /// count).
    pub space_ok: bool,
}

impl Budget {
    pub fn plenty() -> Budget {
        Budget {
            avail_mb: f64::MAX,
            room: Ok(()),
            space_ok: true,
        }
    }
}

/// A pause or resume to send (SIGSTOP / SIGCONT to the build's process tree; never a kill).
#[derive(Debug, PartialEq)]
pub enum PauseAct {
    Pause(i32, String),
    Resume(i32, String),
    /// Its turn: it goes on.
    Turn(i32, String),
}

#[derive(Default)]
pub struct Queue {
    /// Builds that run now (one, or several that fit in memory together).
    pub running: Vec<Entry>,
    pub waiting: Vec<Entry>,
    /// Builds that hung and gave their place on; still running, never stopped.
    pub stalled: Vec<Entry>,
    /// Joins from a running build's own pid (the same daemon): they run at once, in its place.
    pub sharers: Vec<Entry>,
    /// Builds outside the queue seen running (for pausing).
    pub outside: Vec<Outside>,
    /// Daemons whose queued build just ended (pid, when): not taken for outside builds yet.
    left: Vec<(i32, u64)>,
    /// Paused builds waited PAUSE_MAX_MS and were resumed: no new build starts until there is room.
    pub hold: bool,
    last_pause: Option<u64>,
    /// Since when memory has been normal.
    room_since: Option<u64>,
    last_resume: Option<u64>,
    next_id: u64,
    /// key -> seconds it held the slot, oldest first
    pub history: HashMap<String, Vec<u64>>,
    /// key -> its peak memory (MB), oldest first
    pub mem_history: HashMap<String, Vec<u64>>,
    history_file: Option<PathBuf>,
    /// Why the next build does not start (the memory gate), for the plan.
    pub held_for: Option<String>,
}

/// Ok when the Mac has room for a heavy build, else what is short.
pub fn room_in(r: &crate::guard::Reading) -> Result<(), String> {
    let mut short = Vec::new();
    if r.free_pct < GATE_FREE_PCT {
        short.push(format!(
            "memory {}% free (needs {GATE_FREE_PCT}%)",
            r.free_pct
        ));
    }
    if r.swap_free_mb < GATE_SWAP_MB {
        short.push(format!(
            "swap {:.1} GB free (needs 0.7 GB)",
            r.swap_free_mb / 1024.0
        ));
    }
    if r.disk_free_gb < GATE_DISK_GB {
        short.push(format!("disk {:.0} GB free (needs 20 GB)", r.disk_free_gb));
    }
    if short.is_empty() {
        Ok(())
    } else {
        Err(short.join(", "))
    }
}

/// The Mac's memory (MB), read once.
fn total_mb() -> f64 {
    static TOTAL: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *TOTAL.get_or_init(|| {
        std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<f64>()
                    .ok()
            })
            .map_or(24.0 * 1024.0, |b| b / 1024.0 / 1024.0)
    })
}

/// What a reading leaves for builds.
pub fn budget_of(r: &crate::guard::Reading) -> Budget {
    Budget {
        avail_mb: f64::from(r.free_pct) / 100.0 * total_mb(),
        room: room_in(r),
        space_ok: r.disk_free_gb >= GATE_DISK_GB && r.swap_free_mb >= GATE_SWAP_MB,
    }
}

/// The budget on this Mac. MAC_GUARD_ROOM_FILE (tests) replaces the reading with a file's text:
/// empty or `ok` means plenty, `mem <MB>` means room with that much memory for builds, anything
/// else is the reason to wait.
pub fn room() -> Budget {
    match std::env::var_os("MAC_GUARD_ROOM_FILE") {
        Some(f) => {
            let text = std::fs::read_to_string(f).unwrap_or_default();
            match text.trim() {
                "" | "ok" => Budget::plenty(),
                t => match t.strip_prefix("mem ").and_then(|m| m.trim().parse().ok()) {
                    Some(mb) => Budget {
                        avail_mb: mb,
                        room: Ok(()),
                        space_ok: true,
                    },
                    None => Budget {
                        avail_mb: 0.0,
                        room: Err(t.to_string()),
                        space_ok: true,
                    },
                },
            }
        }
        None => budget_of(&crate::guard::read_mac()),
    }
}

fn default_est(cls: u64) -> u64 {
    match cls {
        0..=2 => 600,
        3 => 240,
        _ => 300,
    }
}

/// Memory (MB) a build of `key` takes before it was measured: unit tests 7 GB, assemble and
/// bundle 5 GB, lint 2 GB, else 4 GB (the Gradle daemon, its workers and test JVMs).
pub fn default_mem(key: &str) -> f64 {
    // the tasks only (`project|tasks`): a project named "attestation" is no test
    let k = key.rsplit('|').next().unwrap_or(key).to_lowercase();
    if key == CLEAN_KEY {
        0.0
    } else if is_render(key) {
        3072.0
    } else if k
        .split(['_', ' ', ':'])
        .any(|w| w.starts_with("test") || w.ends_with("tests") || w.contains("unittest"))
    {
        7168.0
    } else if k.contains("assemble") || k.contains("bundle") {
        5120.0
    } else if k.contains("lint") {
        2048.0
    } else {
        4096.0
    }
}

/// Sort key of a waiting build at `now`.
fn rank(e: &Entry, now: u64) -> (bool, u64, u64, u64, u64) {
    let aged = e
        .cls
        .saturating_sub(now.saturating_sub(e.since) / AGE_STEP_MS);
    // renders go after every Gradle build, however long they waited
    (is_render(&e.key), aged, e.est, e.since, e.id)
}

fn median(runs: &[u64]) -> Option<u64> {
    let mut last: Vec<u64> = runs.iter().rev().take(5).copied().collect();
    last.sort();
    last.get(last.len() / 2).copied()
}

/// When a running build should end: its start, its pauses and its estimate; one over its estimate
/// ends soon, not now.
fn end_of(e: &Entry, now: u64) -> u64 {
    raw_end(e, now).max(now + 60_000)
}

/// Its start, its pauses (also the one now) and its estimate.
fn raw_end(e: &Entry, now: u64) -> u64 {
    let pause_now = e.paused_at.map_or(0, |t| now.saturating_sub(t));
    e.since + e.paused_ms + pause_now + e.est * 1000
}

/// A paused build goes on: its pause does not count as run time, and its stall readings start
/// over (it was idle on purpose).
fn resume_entry(e: &mut Entry, now: u64) {
    if let Some(t) = e.paused_at.take() {
        e.paused_ms += now.saturating_sub(t);
    }
    // watched afresh for STALL_IDLE_MS (older readings fall out of the window meanwhile)
    e.sampled_from = None;
}

/// The builds the executor stopped (`stopped`: root pid -> every pid it stopped) that the queue no
/// longer counts as paused: a build that left, ended, or moved from outside the queue into it.
/// They must be resumed whatever the reason.
pub fn left_paused(paused: &[i32], stopped: &HashMap<i32, Vec<i32>>) -> Vec<i32> {
    let mut out: Vec<i32> = stopped
        .keys()
        .filter(|p| !paused.contains(p))
        .copied()
        .collect();
    out.sort();
    out
}

/// One waiting build's predicted start: when, and the running build whose end makes room.
#[derive(Debug, Clone, PartialEq)]
pub struct Start {
    pub at: u64,
    pub after: Option<(String, f64)>,
}

impl Queue {
    pub fn with_history(file: PathBuf) -> Queue {
        let mut q = Queue::default();
        if let Ok(text) = std::fs::read_to_string(&file) {
            for l in text.lines() {
                // key, seconds, time, and peak MB
                let f: Vec<&str> = l.split('\t').collect();
                if let (Some(k), Some(s)) = (f.first(), f.get(1).and_then(|s| s.parse().ok())) {
                    q.history.entry(k.to_string()).or_default().push(s);
                    // no peak (an empty column, or 0 from early runs) says nothing
                    if let Some(m) = f
                        .get(3)
                        .and_then(|m| m.parse().ok())
                        .filter(|m: &u64| *m > 0)
                    {
                        q.mem_history.entry(k.to_string()).or_default().push(m);
                    }
                }
            }
        }
        q.history_file = Some(file);
        q
    }

    /// Median of the last five runs of this build, if any.
    fn known(&self, key: &str) -> Option<u64> {
        median(self.history.get(key)?)
    }

    /// Its memory: the median peak of its last five runs, else the default for its tasks.
    pub fn mem_of(&self, key: &str) -> f64 {
        self.mem_history
            .get(key)
            .and_then(|m| median(m))
            .map_or_else(|| default_mem(key), |m| m as f64)
    }

    /// A build joins. Returns its id.
    pub fn join(
        &mut self,
        cls: u64,
        pid: i32,
        key: &str,
        build: &str,
        now: u64,
        stream: Option<UnixStream>,
    ) -> u64 {
        let known = self.known(key);
        let release = cls == 2;
        let cls = if known.is_some_and(|s| s <= QUICK_S) {
            0
        } else {
            cls
        };
        self.next_id += 1;
        let mut e = Entry {
            id: self.next_id,
            pid,
            cls,
            release,
            key: key.to_string(),
            build: build.to_string(),
            est: known.unwrap_or(default_est(cls)),
            mem: self.mem_of(key),
            since: now,
            rss: 0.0,
            peak: 0.0,
            samples: Default::default(),
            sampled_from: None,
            client: None,
            client_gone: None,
            paused_at: None,
            paused_ms: 0,
            capped: false,
            stream,
            outside: false,
            frozen: false,
            idle_since: None,
            lock_idle: None,
        };
        // the guard may have seen this daemon first, busy starting up, and taken it for a build
        // outside the queue: this JOIN is that build, so it queues like any other (once such
        // JOINs shared the outside entry and every build of one project skipped the queue)
        if pid > 0
            && let Some(i) = self.running.iter().position(|h| h.pid == pid && h.outside)
        {
            self.running.remove(i);
        }
        // a running build's own daemon: the same build, or its next one; never behind itself
        if pid > 0 && self.running.iter().any(|h| h.pid == pid) {
            if let Some(s) = &mut e.stream {
                let _ = writeln!(s, "GO est={}", e.est);
            }
            self.sharers.push(e);
            return self.next_id;
        }
        self.waiting.push(e);
        self.next_id
    }

    /// Gradle builds running outside the queue: each joins the queue by its class as `<folder> (outside the
    /// queue)`. [`Queue::outside_acts`] then stops it while it waits and resumes it on its turn;
    /// with nothing else running it starts at once (the at-least-one rule). `seen`: busy daemons
    /// not in the queue (pid, folder).
    pub fn take_outside(&mut self, now: u64, seen: &[(i32, String)]) {
        for (pid, name) in seen {
            let known = self
                .running
                .iter()
                .chain(&self.waiting)
                .chain(&self.stalled)
                .chain(&self.sharers)
                .any(|e| e.pid == *pid);
            // a daemon that just ended a queued build may still be busy for a moment
            let just_left = self
                .left
                .iter()
                .any(|(p, t)| p == pid && now.saturating_sub(*t) < LEFT_GRACE_MS);
            // a new daemon sits in ~/.gradle/daemon/<version> until its first build: it is starting,
            // and its folder is no build's name (such as '9.8.1')
            let starting = !name.is_empty() && name.chars().all(|c| c.is_ascii_digit() || c == '.');
            if known || just_left || starting || *pid <= 1 {
                continue;
            }
            let id = self.join(
                4,
                *pid,
                &format!("{name}|outside"),
                &format!("{name} (outside the queue)"),
                now,
                None,
            );
            // never stopped for being outside (a stopped daemon held ~/.gradle
            // locks and every build waited 13 min): it runs, and counts in the memory budget
            if let Some(i) = self.waiting.iter().position(|e| e.id == id) {
                let mut e = self.waiting.remove(i);
                e.outside = true;
                self.running.push(e);
            }
        }
    }

    /// After [`Queue::dispatch`]: resume any outside build still marked stopped (none are stopped
    /// for being outside any more; this only lets go of one an older guard stopped).
    pub fn outside_acts(&mut self) -> Vec<PauseAct> {
        let mut acts = Vec::new();
        for e in self.running.iter_mut().filter(|e| e.outside && e.frozen) {
            e.frozen = false;
            acts.push(PauseAct::Turn(e.pid, e.build.clone()));
        }
        acts
    }

    /// A paused build may hold a lock the running ones need (a stopped daemon held
    /// the shared ~/.gradle locks and every build waited 13 min). When something is paused and a
    /// running build has used no CPU for LOCK_WAIT_MS since then, every paused build is resumed at
    /// once, and no running build is paused again (capped) until memory has been normal for a
    /// while; new builds wait for room (hold).
    pub fn lock_wait(&mut self, now: u64, cpu: &dyn Fn(i32) -> Option<f64>) -> Vec<PauseAct> {
        let first_pause = self
            .running
            .iter()
            .chain(&self.stalled)
            .filter_map(|e| e.paused_at)
            .chain(self.outside.iter().filter_map(|o| o.paused_at))
            .min();
        let mut stuck = false;
        for e in self
            .running
            .iter_mut()
            .filter(|e| e.paused_at.is_none() && e.key != CLEAN_KEY && !is_render(&e.key))
        {
            if cpu(e.pid).is_some_and(|c| c >= crate::guard::BUSY_CPU) {
                e.lock_idle = None;
            } else {
                let t = *e.lock_idle.get_or_insert(now);
                stuck |= first_pause.is_some_and(|p| now.saturating_sub(t.max(p)) >= LOCK_WAIT_MS);
            }
        }
        let mut acts = Vec::new();
        if !stuck {
            return acts;
        }
        // none is paused again until memory has been normal for a while: the builds share locks
        for e in self.running.iter_mut().chain(self.stalled.iter_mut()) {
            e.capped = true;
            if e.paused_at.is_some() {
                resume_entry(e, now);
                acts.push(PauseAct::Resume(e.pid, e.build.clone()));
            }
        }
        for o in self.outside.iter_mut().filter(|o| o.paused_at.is_some()) {
            o.paused_at = None;
            o.capped = true;
            acts.push(PauseAct::Resume(o.pid, o.name.clone()));
        }
        self.hold = true;
        self.last_resume = Some(now);
        acts
    }

    /// Outside builds that ended: the daemon is gone, or (running) idle for OUTSIDE_IDLE_MS.
    pub fn outside_done(&mut self, now: u64, cpu: &dyn Fn(i32) -> Option<f64>) -> Vec<String> {
        self.waiting.retain(|e| !e.outside || cpu(e.pid).is_some());
        let mut ended = Vec::new();
        for e in self
            .running
            .iter_mut()
            .filter(|e| e.outside && e.paused_at.is_none())
        {
            match cpu(e.pid) {
                Some(c) if c >= crate::guard::BUSY_CPU => e.idle_since = None,
                Some(_) => {
                    e.idle_since.get_or_insert(now);
                }
                None => e.idle_since = Some(0),
            }
            if e.idle_since
                .is_some_and(|t| now.saturating_sub(t) >= OUTSIDE_IDLE_MS)
            {
                ended.push(e.id);
            }
        }
        ended
            .into_iter()
            .map(|id| {
                let name = self
                    .running
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.build.clone())
                    .unwrap_or_default();
                self.leave(id, now);
                format!("ended: {name}")
            })
            .collect()
    }

    /// Starts the first waiting build now, whatever the gates say (the user asked for it: menu,
    /// or `mac-guard queue run`). Returns its name; None when nothing waits.
    pub fn start_next(&mut self, now: u64) -> Option<String> {
        loop {
            self.waiting.sort_by_key(|e| rank(e, now));
            if self.waiting.is_empty() {
                return None;
            }
            let mut e = self.waiting.remove(0);
            e.since = now;
            e.sampled_from = None;
            e.client_gone = None;
            let sent = match &mut e.stream {
                Some(s) => writeln!(s, "GO est={}", e.est).is_ok(),
                None => true,
            };
            if sent {
                let name = e.build.clone();
                self.running.push(e);
                return Some(name);
            } // it left without us noticing yet: the next one
        }
    }

    /// Whether build `id` shares a running build's place (it got `GO` at once).
    pub fn shares(&self, id: u64) -> bool {
        self.sharers.iter().any(|e| e.id == id)
    }

    /// Memory and CPU now, from the process tree of each running build (`rss`: MB by pid).
    pub fn observe(&mut self, rss: &dyn Fn(i32) -> f64) {
        for e in &mut self.running {
            e.rss = rss(e.pid);
            e.peak = e.peak.max(e.rss);
        }
    }

    /// Memory the running builds may still take: their estimate above what they use now.
    fn growth(&self) -> f64 {
        self.running.iter().map(|e| (e.mem - e.rss).max(0.0)).sum()
    }

    fn real_running(&self) -> bool {
        self.running.iter().any(|e| e.key != CLEAN_KEY)
    }

    /// Whether `w` may start now.
    /// A build is paused for memory: running, hung or outside the queue.
    fn any_paused(&self) -> bool {
        self.running
            .iter()
            .chain(&self.stalled)
            .any(|e| e.paused_at.is_some())
            || self.outside.iter().any(|o| o.paused_at.is_some())
    }

    fn fits(&self, w: &Entry, b: &Budget, now: u64) -> bool {
        if w.key == CLEAN_KEY {
            return true; // frees disk and builds nothing
        }
        // one heavy job at a time: a render starts alone, nothing starts beside a render
        if is_render(&w.key) {
            // also not beside a hung build or a Gradle build outside the queue (an IDE)
            return !self.real_running()
                && self.stalled.is_empty()
                && self.outside.is_empty()
                && !self.any_paused();
        }
        if self.running.iter().any(|e| is_render(&e.key)) {
            return false;
        }
        // with no release build running, at least one build is allowed: with
        // nothing running, one build always starts, whatever the disk or memory gate says (the
        // gates and the memory hold only keep the 2nd and later ones waiting)
        let _ = now;
        if !self.real_running() {
            return true;
        }
        if self.any_paused() {
            return false; // memory ran out: nothing new while a build is paused
        }
        if self.hold {
            return false; // builds were paused for memory: one at a time until there is room
        }
        // beside running builds: their memory and the disk (not the coarse 30 % memory gate)
        b.space_ok && b.avail_mb - self.growth() >= w.mem + MARGIN_MB
    }

    /// The predicted starts of the waiting builds, in the order they go: each waits until the
    /// running builds that end first leave it room (`b`), one after the other.
    pub fn starts(&self, now: u64, b: &Budget) -> Vec<(u64, Start)> {
        // (end, memory it frees, name)
        let mut ends: Vec<(u64, f64, String)> = self
            .running
            .iter()
            .map(|e| (end_of(e, now), e.mem.max(e.peak), e.build.clone()))
            .collect();
        let mut avail = if b.avail_mb.is_finite() && b.avail_mb < f64::MAX {
            b.avail_mb - self.growth()
        } else {
            f64::MAX / 4.0
        };
        let mut waiting: Vec<&Entry> = self.waiting.iter().collect();
        waiting.sort_by_key(|e| rank(e, now));
        let mut at = now;
        let mut out = Vec::new();
        for w in waiting {
            ends.sort_by_key(|(t, _, _)| *t);
            let need = if w.key == CLEAN_KEY {
                0.0
            } else {
                w.mem + MARGIN_MB
            };
            let mut after = None;
            let mut freed = 0.0;
            let mut start = at;
            let alone = |ends: &[(u64, f64, String)], t: u64| ends.iter().all(|(e, _, _)| *e <= t);
            if !(avail >= need || alone(&ends, start)) {
                for (end, mem, name) in &ends {
                    if *end <= start {
                        continue;
                    }
                    freed += mem;
                    start = *end;
                    after = Some((name.clone(), freed));
                    if avail + freed >= need || alone(&ends, start) {
                        break;
                    }
                }
            }
            // what ended before it starts gave its memory back
            let back: f64 = ends
                .iter()
                .filter(|(e, _, _)| *e <= start)
                .map(|(_, m, _)| m)
                .sum();
            ends.retain(|(e, _, _)| *e > start);
            avail += back - w.mem;
            ends.push((start + w.est * 1000, w.mem, w.build.clone()));
            at = start;
            out.push((w.id, Start { at: start, after }));
        }
        out
    }

    /// Whether starting `c` now would push back the first waiting build `head`'s predicted start:
    /// when `c` still runs then and the memory left would not hold both.
    fn delays(&self, c: &Entry, head: &Entry, now: u64, b: &Budget) -> bool {
        let Some((_, s)) = self
            .starts(now, b)
            .into_iter()
            .find(|(id, _)| *id == head.id)
        else {
            return true;
        };
        if now + c.est * 1000 <= s.at {
            return false; // ends before the big one would start
        }
        let freed: f64 = self
            .running
            .iter()
            .filter(|e| end_of(e, now) <= s.at)
            .map(|e| e.mem.max(e.peak))
            .sum();
        b.avail_mb - self.growth() + freed - c.mem < head.mem + MARGIN_MB
    }

    /// Starts the waiting builds that may start: in order while they fit; then a later one that
    /// fits now and does not push back the first (backfill). Returns the ids that got `GO`.
    pub fn dispatch(&mut self, now: u64, b: &Budget) -> Vec<u64> {
        let mut started = Vec::new();
        loop {
            self.waiting.sort_by_key(|e| rank(e, now));
            // `mac-guard clean` frees disk: low room never holds it, it goes first
            if let Some(i) = self.waiting.iter().position(|e| e.key == CLEAN_KEY) {
                let e = self.waiting.remove(i);
                self.waiting.insert(0, e);
            }
            let Some(head) = self.waiting.first() else {
                self.held_for = None;
                return started;
            };
            let pick = if self.fits(head, b, now) {
                Some(0)
            } else {
                (1..self.waiting.len()).find(|&i| {
                    let c = &self.waiting[i];
                    self.real_running() && self.fits(c, b, now) && !self.delays(c, head, now, b)
                })
            };
            let Some(i) = pick else {
                self.held_for = if self.hold {
                    Some("builds were paused for memory; waiting for room".into())
                } else if self.any_paused() {
                    Some("a build is paused for memory".into())
                } else {
                    match &b.room {
                        Err(why) => Some(why.clone()),
                        Ok(()) if self.real_running() => Some(format!(
                            "memory: {:.1} GB left for builds",
                            (b.avail_mb - self.growth()).max(0.0) / 1024.0
                        )),
                        Ok(()) => None,
                    }
                };
                return started;
            };
            let mut e = self.waiting.remove(i);
            e.since = now;
            e.samples.clear();
            e.sampled_from = None;
            e.client_gone = None;
            let sent = match &mut e.stream {
                Some(s) => writeln!(s, "GO est={}", e.est).is_ok(),
                None => true,
            };
            if sent {
                started.push(e.id);
                self.running.push(e);
            } // a build that left without us noticing yet: try the next one
        }
    }

    /// Called every few seconds with each running build's CPU and whether its client lives. A
    /// running build whose client ended, or that is STALL_OVER times over its estimate and idle
    /// in at least STALL_IDLE_SHARE of its readings, moves to `stalled` (a paused one never).
    /// Returns the log lines.
    pub fn check_stall(
        &mut self,
        now: u64,
        cpu: &dyn Fn(i32) -> Option<f64>,
        client_alive: &dyn Fn(i32) -> Option<bool>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.running.len() {
            let h = &mut self.running[i];
            if h.paused_at.is_some() || h.key == CLEAN_KEY || is_render(&h.key) {
                i += 1;
                continue;
            }
            match h.client.and_then(client_alive) {
                Some(false) => {
                    h.client_gone.get_or_insert(now);
                }
                _ => h.client_gone = None,
            }
            let client_gone = h
                .client_gone
                .is_some_and(|g| now.saturating_sub(g) >= CLIENT_GONE_MS);
            // unreadable CPU counts as busy
            h.samples
                .push_back((now, cpu(h.pid).is_some_and(|c| c < STALL_IDLE_PCT)));
            h.sampled_from.get_or_insert(now);
            while h
                .samples
                .front()
                .is_some_and(|(t, _)| now.saturating_sub(*t) > STALL_IDLE_MS)
            {
                h.samples.pop_front();
            }
            let watched = h
                .sampled_from
                .is_some_and(|f| now.saturating_sub(f) >= STALL_IDLE_MS);
            let idle_share =
                h.samples.iter().filter(|(_, i)| *i).count() as f64 / h.samples.len().max(1) as f64;
            // its run time without its pauses
            let ran = now.saturating_sub(h.since).saturating_sub(h.paused_ms);
            let over = ran > STALL_OVER * h.est * 1000;
            let idle = watched && idle_share >= STALL_IDLE_SHARE;
            if !(client_gone || over && idle) {
                i += 1;
                continue;
            }
            let h = self.running.remove(i);
            let why = if client_gone {
                "its gradlew client ended".to_string()
            } else {
                format!(
                    "estimate {} min, idle {:.0} % of the last 15 min",
                    h.est.div_ceil(60),
                    idle_share * 100.0
                )
            };
            out.push(format!(
                "stalled build gave the slot on (not stopped): {} · pid {} · {} min in the slot, {why}",
                h.build,
                h.pid,
                now.saturating_sub(h.since) / 60_000,
            ));
            let pid = h.pid;
            self.stalled.push(h);
            // a build of the same daemon running in its place takes it over
            if let Some(j) = self.sharers.iter().position(|e| e.pid == pid) {
                let mut e = self.sharers.remove(j);
                e.since = now;
                self.running.insert(i, e);
                i += 1;
            }
        }
        out
    }

    /// Memory pressure: one step of pausing and resuming. `hang_risk`: memory critical and not
    /// getting better; `room`: memory back to normal. `outside`: Gradle daemons outside the
    /// queue (pid, name, busy). Pauses the lowest-priority, newest running build, one at a time;
    /// resumes the oldest paused first; a build paused PAUSE_MAX_MS is resumed anyway and then
    /// no new build starts until there is room. Builds are only paused and resumed, never stopped
    /// for good.
    #[cfg(test)]
    pub fn pressure(
        &mut self,
        now: u64,
        hang_risk: bool,
        room: bool,
        outside: &[(i32, String, bool)],
    ) -> Vec<PauseAct> {
        self.pressure_with(now, hang_risk, room, outside, &|_| true)
    }

    /// [`Queue::pressure`], pausing only builds `can_pause` says can be stopped now (a live Gradle
    /// daemon): a build whose pause would stop nothing is never marked paused.
    pub fn pressure_with(
        &mut self,
        now: u64,
        hang_risk: bool,
        room: bool,
        outside: &[(i32, String, bool)],
        can_pause: &dyn Fn(i32) -> bool,
    ) -> Vec<PauseAct> {
        let mut acts = Vec::new();
        // since when memory has been normal (the hold ends only after a while of it)
        if room && !hang_risk {
            self.room_since.get_or_insert(now);
        } else {
            self.room_since = None;
        }
        // outside builds: keep the paused ones while they live, add new busy ones
        self.outside
            .retain(|o| outside.iter().any(|(p, _, _)| *p == o.pid));
        for (pid, name, busy) in outside {
            if *busy && !self.outside.iter().any(|o| o.pid == *pid) {
                self.outside.push(Outside {
                    pid: *pid,
                    name: name.clone(),
                    seen: now,
                    paused_at: None,
                    capped: false,
                });
            }
        }
        // never paused longer than PAUSE_MAX_MS: resume it, hold new builds instead
        for e in self.running.iter_mut().chain(self.stalled.iter_mut()) {
            if e.paused_at
                .is_some_and(|t| now.saturating_sub(t) >= PAUSE_MAX_MS)
            {
                resume_entry(e, now);
                e.capped = true;
                self.hold = true;
                acts.push(PauseAct::Resume(e.pid, e.build.clone()));
            }
        }
        for o in &mut self.outside {
            if o.paused_at
                .is_some_and(|t| now.saturating_sub(t) >= PAUSE_MAX_MS)
            {
                o.paused_at = None;
                o.capped = true;
                self.hold = true;
                acts.push(PauseAct::Resume(o.pid, o.name.clone()));
            }
        }
        let gap = |t: Option<u64>| t.is_none_or(|t| now.saturating_sub(t) >= PAUSE_GAP_MS);
        // unless a release build runs, at least one build keeps running: the last
        // one is never paused, and when all are paused one is resumed at once
        let release = self.running.iter().chain(&self.stalled).any(|e| e.release);
        let unpaused = self
            .running
            .iter()
            .chain(&self.stalled)
            .filter(|e| e.key != CLEAN_KEY && e.paused_at.is_none())
            .count()
            + self
                .outside
                .iter()
                .filter(|o| o.paused_at.is_none())
                .count();
        let any_paused = self.any_paused();
        let keep_one = !release && unpaused == 0 && any_paused;
        if hang_risk && gap(self.last_pause) && (release || unpaused > 1) {
            // lowest priority (highest class), newest first; an outside build counts as low (5).
            // A build resumed after PAUSE_MAX_MS is not paused again (the others still are).
            // Never a pid of 0 or 1 (a signal there reaches a whole group, or launchd).
            // a hung (stalled) build still holds its memory: it counts as low too
            let ok = |e: &Entry| {
                e.paused_at.is_none()
                    && e.key != CLEAN_KEY
                    && !is_render(&e.key)
                    && !e.capped
                    && e.pid > 1
                    && can_pause(e.pid)
            };
            // a stalled build whose daemon a running build shares (its next build) is paused as
            // that running build, not twice
            let running_pids: Vec<i32> = self.running.iter().map(|e| e.pid).collect();
            let inside = self
                .running
                .iter()
                .enumerate()
                .filter(|(_, e)| ok(e))
                .map(|(i, e)| ((e.cls, e.since), 0u8, i))
                .chain(
                    self.stalled
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| ok(e) && !running_pids.contains(&e.pid))
                        .map(|(i, e)| ((5, e.since), 1u8, i)),
                );
            let out = self
                .outside
                .iter()
                .enumerate()
                .filter(|(_, o)| {
                    o.paused_at.is_none() && !o.capped && o.pid > 1 && can_pause(o.pid)
                })
                .map(|(i, o)| ((5, o.seen), 2u8, i));
            let pick = inside
                .chain(out)
                .max_by_key(|(k, _, _)| *k)
                .map(|(_, a, i)| (a, i));
            if let Some((which, i)) = pick {
                if which < 2 {
                    let e = if which == 0 {
                        &mut self.running[i]
                    } else {
                        &mut self.stalled[i]
                    };
                    e.paused_at = Some(now);
                    acts.push(PauseAct::Pause(e.pid, e.build.clone()));
                } else {
                    let o = &mut self.outside[i];
                    o.paused_at = Some(now);
                    acts.push(PauseAct::Pause(o.pid, o.name.clone()));
                }
                self.last_pause = Some(now);
            }
        } else if keep_one || room && !hang_risk && gap(self.last_resume) {
            // the oldest paused first, once it has been paused PAUSE_GAP_MS (one good reading
            // right after a pause is no room yet)
            let held = |t: u64| keep_one || now.saturating_sub(t) >= PAUSE_GAP_MS;
            let inside =
                self.running
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| e.paused_at.filter(|t| held(*t)).map(|t| (t, 0u8, i)))
                    .chain(self.stalled.iter().enumerate().filter_map(|(i, e)| {
                        e.paused_at.filter(|t| held(*t)).map(|t| (t, 1u8, i))
                    }));
            let out = self
                .outside
                .iter()
                .enumerate()
                .filter_map(|(i, o)| o.paused_at.filter(|t| held(*t)).map(|t| (t, 2u8, i)));
            let pick = inside
                .chain(out)
                .min_by_key(|(t, _, _)| *t)
                .map(|(_, a, i)| (a, i));
            if let Some((which, i)) = pick {
                if which < 2 {
                    let e = if which == 0 {
                        &mut self.running[i]
                    } else {
                        &mut self.stalled[i]
                    };
                    resume_entry(e, now);
                    acts.push(PauseAct::Resume(e.pid, e.build.clone()));
                } else {
                    let o = &mut self.outside[i];
                    o.paused_at = None;
                    acts.push(PauseAct::Resume(o.pid, o.name.clone()));
                }
                self.last_resume = Some(now);
            }
        }
        let paused = self
            .running
            .iter()
            .chain(&self.stalled)
            .any(|e| e.paused_at.is_some())
            || self.outside.iter().any(|o| o.paused_at.is_some());
        // the hold ends once nothing is paused and memory has been normal for HOLD_CLEAR_MS (a
        // single better reading is no room: the cap would mean nothing)
        let settled = self
            .room_since
            .is_some_and(|t| now.saturating_sub(t) >= HOLD_CLEAR_MS);
        if settled && !paused {
            self.hold = false;
            for e in self.running.iter_mut().chain(self.stalled.iter_mut()) {
                e.capped = false;
            }
            for o in &mut self.outside {
                o.capped = false;
            }
        }
        acts
    }

    /// The pids the queue counts as paused now (the executor resumes any other it stopped).
    pub fn paused_pids(&self) -> Vec<i32> {
        self.running
            .iter()
            .chain(&self.stalled)
            .filter(|e| e.paused_at.is_some())
            .chain(self.waiting.iter().filter(|e| e.frozen))
            .map(|e| e.pid)
            .chain(
                self.outside
                    .iter()
                    .filter(|o| o.paused_at.is_some())
                    .map(|o| o.pid),
            )
            .collect()
    }

    /// A connection closed: a waiting build left, or a running one ended (its time and peak
    /// memory are recorded).
    pub fn leave(&mut self, id: u64, now: u64) {
        if let Some(e) = self.running.iter().find(|e| e.id == id) {
            self.left
                .retain(|(_, t)| now.saturating_sub(*t) < LEFT_GRACE_MS);
            self.left.push((e.pid, now));
        }
        self.waiting.retain(|e| e.id != id);
        self.sharers.retain(|e| e.id != id);
        self.stalled.retain(|e| e.id != id); // a hung build ended at last: no history, its time says nothing
        if let Some(i) = self.running.iter().position(|h| h.id == id) {
            let h = self.running.remove(i);
            // its run time without the time it spent paused
            let pause_now = h.paused_at.map_or(0, |t| now.saturating_sub(t));
            let held = now
                .saturating_sub(h.since)
                .saturating_sub(h.paused_ms + pause_now)
                / 1000;
            self.history.entry(h.key.clone()).or_default().push(held);
            let peak = h.peak.round() as u64;
            if peak > 0 {
                self.mem_history
                    .entry(h.key.clone())
                    .or_default()
                    .push(peak);
            }
            // no reading: an empty column, never a 0 that would read back as no memory
            let peak = if peak > 0 {
                peak.to_string()
            } else {
                String::new()
            };
            if let Some(f) = &self.history_file
                && let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(f)
            {
                let _ = writeln!(file, "{}\t{held}\t{}\t{peak}", h.key, now / 1000);
            }
            // a build of the same daemon still running in its place keeps it
            if let Some(j) = self.sharers.iter().position(|e| e.pid == h.pid) {
                let mut e = self.sharers.remove(j);
                e.since = now;
                self.running.push(e);
            }
        }
    }

    /// The plan as lines: what runs now and until when, what is paused, then each waiting build
    /// with its predicted start and why.
    pub fn plan(&self, now: u64, b: &Budget) -> Vec<String> {
        let gb = |mb: f64| mb / 1024.0;
        let mut lines = Vec::new();
        for h in &self.running {
            if let Some(t) = h.paused_at {
                lines.push(format!(
                    "Paused: {} (memory) · pid {} · since {}",
                    h.build,
                    h.pid,
                    clock(t)
                ));
                continue;
            }
            let end = raw_end(h, now);
            // its gradlew client, when known: the slot is freed when that ends
            let client = h.client.map_or(String::new(), |c| format!(" · client {c}"));
            let when = if end > now {
                format!("ends ~{}", clock(end))
            } else {
                "over its estimate".to_string()
            };
            lines.push(format!(
                "Building: {} · pid {}{client} · {when} · ~{:.1} GB",
                h.build,
                h.pid,
                gb(h.mem.max(h.peak))
            ));
        }
        for e in self.waiting.iter().filter(|e| e.frozen) {
            lines.push(format!(
                "Paused: {} · pid {} · waits its turn in the queue",
                e.build, e.pid
            ));
        }
        for o in self.outside.iter().filter(|o| o.paused_at.is_some()) {
            lines.push(format!(
                "Paused: {} (memory, outside the queue) · pid {} · since {}",
                o.name,
                o.pid,
                clock(o.paused_at.unwrap_or(now))
            ));
        }
        for s in &self.stalled {
            if let Some(t) = s.paused_at {
                lines.push(format!(
                    "Paused: {} (memory, hung) · pid {} · since {}",
                    s.build,
                    s.pid,
                    clock(t)
                ));
                continue;
            }
            lines.push(format!(
                "Stalled: {} · pid {} · since {}, gave the slot on (not stopped)",
                s.build,
                s.pid,
                clock(s.since)
            ));
        }
        // only beside a running build (with nothing running, one always starts)
        if let Some(why) = self.held_for.as_ref().filter(|_| !self.waiting.is_empty()) {
            lines.push(format!("Waiting for room: {why}"));
        }
        let starts = self.starts(now, b);
        for (i, (id, s)) in starts.iter().enumerate() {
            let Some(e) = self.waiting.iter().find(|e| e.id == *id) else {
                continue;
            };
            let why = match &s.after {
                _ if self.any_paused() || self.hold => " (after the memory pause)".to_string(),
                Some((name, freed)) => format!(" (after {name} ends, frees ~{:.1} GB)", gb(*freed)),
                None => String::new(),
            };
            lines.push(format!(
                "Next {}: {} · starts ~{}{why} · ~{} min · ~{:.1} GB",
                i + 1,
                e.build,
                clock(s.at),
                e.est.div_ceil(60),
                gb(e.mem)
            ));
        }
        lines
    }
}

pub fn clock(ms: u64) -> String {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// A process's CPU use in percent (ps), None when it is gone or cannot be read.
/// The newest `gradlew` (or `gradle`) client whose working folder is `dir`: the one that started
/// the build that joins now. None for an IDE build (no client) or when it cannot be read.
fn client_in(dir: &str) -> Option<i32> {
    if dir.is_empty() {
        return None;
    }
    let out = std::process::Command::new("pgrep")
        .args(["-f", "gradle-wrapper.jar|org.gradle.launcher.GradleMain"])
        .output()
        .ok()?;
    let pids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(String::from)
        .collect();
    if pids.is_empty() {
        return None;
    }
    // lsof -Fpn: `p<pid>` then `n<cwd>` for each
    let out = std::process::Command::new("lsof")
        .args(["-a", "-d", "cwd", "-Fpn", "-p", &pids.join(",")])
        .output()
        .ok()?;
    let mut found = Vec::new();
    let mut pid = None;
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(p) = l.strip_prefix('p') {
            pid = p.parse::<i32>().ok();
        } else if let Some(n) = l.strip_prefix('n')
            && n == dir
            && let Some(p) = pid
        {
            found.push(p);
        }
    }
    found.into_iter().max() // pids grow: the newest client
}

pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("q.sock")
}

/// `JOIN cls=2 pid=1 key=a|b build=a: b` -> fields.
fn fields(line: &str) -> HashMap<&str, &str> {
    let mut out = HashMap::new();
    let mut rest = line;
    // build= is last and may hold spaces
    if let Some(i) = rest.find(" build=") {
        out.insert("build", &rest[i + 7..]);
        rest = &rest[..i];
    }
    for part in rest.split(' ').skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            out.insert(k, v);
        }
    }
    out
}

/// What a pause stops: the build's process tree (its daemon, workers and test JVMs), and the
/// Kotlin daemon when this is the only Gradle build (it then serves only this one; an IDE that
/// shares it waits too). None when `pid` is no live Gradle daemon now (it ended, or the pid is
/// someone else's): nothing is stopped then. Never a protected process, pid 0 or 1.
pub fn pause_pids(pid: i32, procs: &[crate::guard::Proc]) -> Option<Vec<i32>> {
    if pid <= 1 || !procs.iter().any(|p| p.pid == pid && p.is_daemon()) {
        return None;
    }
    let daemons = procs.iter().filter(|p| p.is_daemon()).count();
    let kotlin = procs
        .iter()
        .filter(|p| daemons == 1 && p.command.contains("KotlinCompileDaemon"))
        .map(|p| p.pid);
    let ok = |p: &i32| *p > 1 && procs.iter().any(|x| x.pid == *p && !x.protected());
    Some(
        crate::guard::tree(pid, procs)
            .into_iter()
            .chain(kotlin)
            .filter(ok)
            .collect(),
    )
}

/// Sends one pause or resume: SIGSTOP to what [`pause_pids`] names, or SIGCONT to what was
/// stopped with the build. Only these two signals: a build is never killed. `stopped` keeps every
/// pid stopped with a build. Returns the log line.
pub fn send_pause(
    act: &PauseAct,
    procs: &[crate::guard::Proc],
    stopped: &mut HashMap<i32, Vec<i32>>,
    signal: &mut dyn FnMut(i32, i32),
) -> String {
    match act {
        PauseAct::Turn(pid, build) => {
            resume_pids(*pid, procs, stopped, signal);
            format!("resumed, its turn in the queue: {build} · pid {pid}")
        }
        PauseAct::Pause(pid, build) => match pause_pids(*pid, procs) {
            Some(pids) => {
                stopped.insert(*pid, pids.clone());
                for p in pids {
                    signal(p, libc::SIGSTOP);
                }
                format!("paused for memory (SIGSTOP, never killed): {build} · pid {pid}")
            }
            None => format!("not paused: {build} (pid {pid}) is no running Gradle build now"),
        },
        PauseAct::Resume(pid, build) => {
            resume_pids(*pid, procs, stopped, signal);
            format!("resumed after a memory pause: {build} · pid {pid}")
        }
    }
}

/// SIGCONT to everything stopped with `pid` that still exists, and to its tree now.
fn resume_pids(
    pid: i32,
    procs: &[crate::guard::Proc],
    stopped: &mut HashMap<i32, Vec<i32>>,
    signal: &mut dyn FnMut(i32, i32),
) {
    let mut pids = stopped.remove(&pid).unwrap_or_default();
    pids.extend(crate::guard::tree(pid, procs));
    pids.sort();
    pids.dedup();
    // a pid that is gone may be someone else's by now; protected processes were never stopped
    for p in pids
        .into_iter()
        .filter(|p| *p > 1 && procs.iter().any(|x| x.pid == *p && !x.protected()))
    {
        signal(p, libc::SIGCONT);
    }
}

/// Resumes everything the queue stopped (the guard quits, or its loop failed).
pub fn resume_everything(stopped: &mut HashMap<i32, Vec<i32>>, why: &str) {
    let procs = crate::guard::processes();
    let roots: Vec<i32> = stopped.keys().copied().collect();
    for r in roots {
        resume_pids(r, &procs, stopped, &mut |p, s| unsafe {
            libc::kill(p, s);
        });
        crate::guard::log(&format!("resumed {r}: {why}"));
    }
}

/// The builds paused for memory, on disk: a guard that stopped resumes them when it starts.
fn paused_file(dir: &Path) -> PathBuf {
    dir.join("queue-paused")
}

fn save_paused(dir: &Path, stopped: &HashMap<i32, Vec<i32>>) {
    let text: String = stopped
        .values()
        .flatten()
        .map(|p| format!("{p}\n"))
        .collect();
    let _ = std::fs::write(paused_file(dir), text);
}

/// Resumes what an earlier run left paused (also when the guard quits).
pub fn resume_left(dir: &Path) {
    let Ok(text) = std::fs::read_to_string(paused_file(dir)) else {
        return;
    };
    let procs = crate::guard::processes();
    // only a Gradle or Kotlin process (a pid reused since is someone else's)
    let builds = text
        .lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .filter(|p| *p > 1 && procs.iter().any(|x| x.pid == *p && x.is_build()));
    for pid in builds {
        crate::guard::signal_tree(pid, libc::SIGCONT, &procs);
        crate::guard::log(&format!(
            "resumed {pid}: left paused for memory by an earlier run"
        ));
    }
    let _ = std::fs::remove_file(paused_file(dir));
}

/// Memory is near the hang line and not getting better: memory critical (or swap room under
/// LAST_RESORT_SWAP_MB), and free memory and swap room no higher than half a minute ago.
pub fn hang_risk(now: &crate::guard::Reading, before: Option<&crate::guard::Reading>) -> bool {
    use crate::guard::Level;
    (now.level() == Level::Critical || now.swap_free_mb < crate::guard::LAST_RESORT_SWAP_MB)
        // a single reading is no trend (at start, or after a gap): wait for the next one
        && before.is_some_and(|b| {
            now.free_pct <= b.free_pct && now.swap_free_mb <= b.swap_free_mb + 100.0
        })
}

/// Memory is back to normal: no warning.
pub fn room_again(r: &crate::guard::Reading) -> bool {
    r.level() == crate::guard::Level::Ok
}

/// The queue's lock, also after a thread panicked holding it (the queue data stays usable).
fn lock(q: &Mutex<Queue>) -> std::sync::MutexGuard<'_, Queue> {
    q.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What was stopped for memory, shared with the guard so it can resume it when it quits.
pub type Stopped = Arc<Mutex<HashMap<i32, Vec<i32>>>>;

/// Set when the guard quits: the queue stops nothing more (it resumes everything then).
pub static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One tick: readings, stalls, memory pauses, then the next builds. `stopped`: what the queue
/// SIGSTOPped (root pid -> pids). `readings`: the last 30 s of memory readings. The queue's lock
/// is held only to decide: `ps`, lsof, files and signals happen outside it.
fn tick(
    q: &Mutex<Queue>,
    room: fn() -> Budget,
    real: bool,
    dir: &Path,
    stopped: &Mutex<HashMap<i32, Vec<i32>>>,
    readings: &mut std::collections::VecDeque<(u64, crate::guard::Reading)>,
) {
    let b = room();
    let now = crate::guard::now_ms();
    let queued: Vec<i32> = {
        let q = lock(q);
        q.running
            .iter()
            .chain(&q.waiting)
            .chain(&q.stalled)
            .chain(&q.sharers)
            .map(|e| e.pid)
            .collect()
    };
    let reading = real.then(crate::guard::read_mac);
    // Gradle builds outside the queue (an IDE sync): busy ones get their folder (lsof) once
    let early = crate::guard::processes();
    let outside: Vec<(i32, String, bool)> = early
        .iter()
        .filter(|p| p.is_daemon() && !queued.contains(&p.pid))
        .map(|p| {
            let busy = p.cpu >= crate::guard::BUSY_CPU;
            let name = if busy {
                crate::guard::folder(p.pid)
            } else {
                String::new()
            };
            (p.pid, name, busy)
        })
        .collect();
    // the processes as they are now, right before deciding and signalling
    let procs = crate::guard::processes();
    let rss = |pid: i32| -> f64 {
        crate::guard::tree(pid, &procs)
            .iter()
            .filter_map(|p| procs.iter().find(|x| x.pid == *p))
            .map(|p| p.rss_mb)
            .sum()
    };
    let cpu = |pid: i32| procs.iter().find(|p| p.pid == pid).map(|p| p.cpu);
    let alive = |pid: i32| Some(procs.iter().any(|p| p.pid == pid));
    let can_pause = |pid: i32| pause_pids(pid, &procs).is_some();
    let (stalls, acts, paused) = {
        let mut q = lock(q);
        q.observe(&rss);
        let mut stalls = q.check_stall(now, &cpu, &alive);
        stalls.extend(q.outside_done(now, &cpu));
        // busy daemons outside the queue join it (stopped until their turn)
        let busy: Vec<(i32, String)> = outside
            .iter()
            .filter(|(_, n, b)| *b && !n.is_empty())
            .map(|(p, n, _)| (*p, n.clone()))
            .collect();
        q.take_outside(now, &busy);
        let acts = match reading {
            Some(r) => {
                while readings
                    .front()
                    .is_some_and(|(t, _)| now.saturating_sub(*t) > 30_000)
                {
                    readings.pop_front();
                }
                let risk = hang_risk(&r, readings.front().map(|(_, r)| r));
                readings.push_back((now, r));
                q.pressure_with(now, risk, room_again(&r), &[], &can_pause)
            }
            None => Vec::new(),
        };
        let mut acts = acts;
        let freed = q.lock_wait(now, &cpu);
        if !freed.is_empty() {
            stalls.push("a running build made no progress while another was paused (a lock): resumed every paused build".into());
        }
        acts.extend(freed);
        q.dispatch(now, &b);
        acts.extend(q.outside_acts());
        (stalls, acts, q.paused_pids())
    };
    for msg in stalls {
        crate::guard::log(&msg);
    }
    if !real {
        return; // tests: memory pauses only on this Mac's real memory
    }
    let mut stopped = stopped
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
        return; // the guard quits and resumes everything: stop nothing more
    }
    let mut kill = |pid: i32, sig: i32| unsafe {
        libc::kill(pid, sig);
    };
    for a in &acts {
        if let PauseAct::Pause(pid, _) = a
            && let Some(pids) = pause_pids(*pid, &procs)
        {
            // on disk before the signal: a guard that dies now still resumes it
            stopped.insert(*pid, pids);
            save_paused(dir, &stopped);
        }
        crate::guard::log(&send_pause(a, &procs, &mut stopped, &mut kill));
    }
    // anything stopped that the queue no longer counts as paused (it left, ended, or moved into
    // the queue from outside) goes on: nothing stays stopped by mistake
    let left = left_paused(&paused, &stopped);
    for pid in &left {
        resume_pids(*pid, &procs, &mut stopped, &mut kill);
        crate::guard::log(&format!("resumed {pid}: no longer paused by the queue"));
    }
    if !acts.is_empty() || !left.is_empty() {
        save_paused(dir, &stopped);
    }
}

/// Set by SIGTERM, SIGINT or SIGHUP (launchctl stop, a logout, Ctrl-C).
static SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_quit_signal(_: libc::c_int) {
    // only an atomic store here: the watcher thread does the rest
    SIGNALLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// On SIGTERM, SIGINT or SIGHUP: resume everything the queue (and the guard) paused, then exit.
/// A build is never left stopped because mac-guard was stopped. (SIGKILL cannot be caught: the
/// next start resumes what `queue-paused` lists; launchd restarts mac-guard.)
/// `guard`: the menu-bar app also resumes what its guard paused (`~/.mac-guard/paused`); the
/// headless server (tests) never touches that file.
pub fn resume_on_quit_signals(stopped: Stopped, dir: PathBuf, guard: bool) {
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(s, on_quit_signal as *const () as libc::sighandler_t);
        }
    }
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if SIGNALLED.load(std::sync::atomic::Ordering::SeqCst) {
                QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut s = stopped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                resume_everything(&mut s, "mac-guard was stopped");
                resume_left(&dir);
                if guard {
                    crate::guard::resume_saved();
                }
                crate::guard::log("stopped by a signal: resumed what was paused");
                std::process::exit(0);
            }
        }
    });
}

/// Serves the queue on `<dir>/q.sock` until the process ends. `stopped` is shared with the guard,
/// which resumes it when it quits.
pub fn serve(
    dir: &Path,
    q: Arc<Mutex<Queue>>,
    room: fn() -> Budget,
    stopped: Stopped,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = socket_path(dir);
    let _ = std::fs::remove_file(&path); // left by an earlier run
    let listener = UnixListener::bind(&path)?;
    // pauses for memory only on this Mac's real memory, never in tests
    let real = std::env::var_os("MAC_GUARD_ROOM_FILE").is_none();
    if real {
        resume_left(dir);
    }
    // the gate opens without a join or a leave, builds hang, memory runs out: look every few
    // seconds
    let tick_q = q.clone();
    let tick_dir = dir.to_path_buf();
    std::thread::spawn(move || {
        let mut readings = std::collections::VecDeque::new();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tick(&tick_q, room, real, &tick_dir, &stopped, &mut readings)
            }));
            if ok.is_err() {
                // never leave a build stopped because this loop failed
                let mut s = stopped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                resume_everything(&mut s, "the queue's loop failed");
                save_paused(&tick_dir, &s);
                let mut q = lock(&tick_q);
                let q = &mut *q;
                let now = crate::guard::now_ms();
                for e in q.running.iter_mut().chain(q.stalled.iter_mut()) {
                    resume_entry(e, now);
                }
                for o in &mut q.outside {
                    o.paused_at = None;
                }
            }
        }
    });
    for conn in listener.incoming().flatten() {
        let q = q.clone();
        std::thread::spawn(move || handle(conn, q, room));
    }
    Ok(())
}

fn handle(conn: UnixStream, q: Arc<Mutex<Queue>>, room: fn() -> Budget) {
    let Ok(mut out) = conn.try_clone() else {
        return;
    };
    let mut lines = BufReader::new(conn).lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    let now = crate::guard::now_ms();
    if first.trim() == "PLAN" {
        let b = room();
        let plan = lock(&q).plan(now, &b);
        let _ = writeln!(
            out,
            "{}",
            if plan.is_empty() {
                "Build queue: empty".into()
            } else {
                plan.join("\n")
            }
        );
        return;
    }
    if first.trim() == "RUN" {
        let started = lock(&q).start_next(now);
        let msg = match started {
            Some(b) => format!("started now: {b}"),
            None => "no build waits".to_string(),
        };
        crate::guard::log(&format!("asked to start the next build: {msg}"));
        let _ = writeln!(out, "{msg}");
        return;
    }
    if !first.starts_with("JOIN ") {
        return;
    }
    let f = fields(first.trim_end());
    let b = room();
    // its gradlew client, found before the lock (ps and lsof are slow)
    let client = f.get("dir").and_then(|d| client_in(&d.replace("%20", " ")));
    let id = {
        let mut q = lock(&q);
        let id = q.join(
            f.get("cls").and_then(|c| c.parse().ok()).unwrap_or(4),
            f.get("pid").and_then(|p| p.parse().ok()).unwrap_or(0),
            f.get("key").copied().unwrap_or(""),
            f.get("build").copied().unwrap_or("a build"),
            now,
            out.try_clone().ok(),
        );
        if let Some(e) = q.waiting.iter_mut().find(|e| e.id == id) {
            e.client = client;
        }
        if !q.shares(id) && !q.dispatch(now, &b).contains(&id) {
            // it waits: say behind whom
            let ahead = q.running.len() + q.waiting.iter().filter(|e| e.id != id).count();
            match (&b.room, q.running.first()) {
                (Err(why), None) => {
                    let _ = writeln!(out, "WAIT ahead=0 holder=low room ({why})");
                }
                (_, Some(h)) => {
                    let _ = writeln!(out, "WAIT ahead={ahead} holder={}", h.build);
                }
                (Ok(()), None) => {
                    let why = q.held_for.clone().unwrap_or_else(|| "the queue".into());
                    let _ = writeln!(out, "WAIT ahead={ahead} holder={why}");
                }
            }
        }
        id
    };
    // the build keeps the connection open while it waits and while it holds the slot
    for l in lines {
        if l.is_err() {
            break;
        }
    }
    let b = room();
    let mut q = lock(&q);
    let now = crate::guard::now_ms();
    q.leave(id, now);
    q.dispatch(now, &b);
}

/// Asks a running mac-guard for the plan.
pub fn ask_plan(dir: &Path) -> Option<String> {
    ask(dir, "PLAN")
}

/// Asks a running mac-guard to start the next waiting build now.
pub fn ask_run(dir: &Path) -> Option<String> {
    ask(dir, "RUN")
}

fn ask(dir: &Path, what: &str) -> Option<String> {
    let mut s = UnixStream::connect(socket_path(dir)).ok()?;
    writeln!(s, "{what}").ok()?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut s, &mut text).ok()?;
    Some(text.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One build at a time (no memory beside the first), room otherwise.
    fn tight() -> Budget {
        Budget {
            avail_mb: 0.0,
            room: Ok(()),
            space_ok: true,
        }
    }

    fn first(v: Vec<u64>) -> Option<u64> {
        v.first().copied()
    }

    #[test]
    fn a_render_runs_alone_after_every_gradle_build_and_is_never_stalled_or_paused() {
        let min = 60_000;
        let mut q = Queue::default();
        let app = q.join(4, 7, "app|assembleDebug", "app: assembleDebug", 0, None);
        assert_eq!(first(q.dispatch(0, &Budget::plenty())), Some(app));
        let render = q.join(5, 9, "render|reel", "render: reel", 1, None);
        assert!(
            q.dispatch(2, &Budget::plenty()).is_empty(),
            "plenty of memory, still not beside a Gradle build"
        );
        // waited an hour (aged to class 1); a release build that joins later still goes first
        let rel = q.join(
            2,
            8,
            "app|bundleRelease",
            "app: bundleRelease",
            60 * min,
            None,
        );
        q.running.clear();
        assert_eq!(
            first(q.dispatch(60 * min + 1, &Budget::plenty())),
            Some(rel)
        );
        q.running.clear();
        assert_eq!(
            first(q.dispatch(60 * min + 2, &Budget::plenty())),
            Some(render)
        );
        // nothing starts beside the render, however much room
        let next = q.join(4, 10, "app|lint", "app: lint", 60 * min + 3, None);
        assert!(q.dispatch(60 * min + 4, &Budget::plenty()).is_empty());
        assert_eq!(q.waiting[0].id, next);
        // its wrapper is idle and has no gradlew client: never stalled, never paused
        assert_eq!(stall(&mut q, 200 * min, Some(0.0), Some(false)), None);
        assert!(q.pressure(200 * min, true, false, &[]).is_empty());
        assert!(q.running[0].paused_at.is_none());
        assert!(default_mem("render|reel") > 0.0);
    }

    #[test]
    fn a_render_waits_for_a_gradle_build_outside_the_queue() {
        let mut q = Queue::default();
        let render = q.join(5, 9, "render|reel", "render: reel", 0, None);
        q.outside.push(Outside {
            pid: 42,
            name: "IDE build".into(),
            seen: 0,
            paused_at: None,
            capped: false,
        });
        assert!(q.dispatch(1, &Budget::plenty()).is_empty());
        q.outside.clear();
        assert_eq!(first(q.dispatch(2, &Budget::plenty())), Some(render));
    }

    fn mem(avail_mb: f64) -> Budget {
        Budget {
            avail_mb,
            room: Ok(()),
            space_ok: true,
        }
    }

    #[test]
    fn memory_is_learned_from_the_last_peaks_else_a_default_by_task() {
        let dir = std::env::temp_dir().join(format!("mgmem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("history.tsv");
        // old lines have no peak; new ones do
        std::fs::write(
            &file,
            "app|testDebugUnitTest\t60\t1\napp|testDebugUnitTest\t60\t2\t3000\napp|testDebugUnitTest\t60\t3\t5000\napp|testDebugUnitTest\t60\t4\t4000\n",
        )
        .unwrap();
        let mut q = Queue::with_history(file.clone());
        assert_eq!(
            q.mem_of("app|testDebugUnitTest"),
            4000.0,
            "median of the peaks"
        );
        assert_eq!(
            q.mem_of("x|testReleaseUnitTest"),
            7168.0,
            "unit tests: 7 GB"
        );
        assert_eq!(q.mem_of("x|assembleDebug"), 5120.0, "assemble: 5 GB");
        assert_eq!(q.mem_of("x|bundleRelease"), 5120.0);
        assert_eq!(q.mem_of("x|ktlintCheck"), 2048.0, "lint: 2 GB");
        assert_eq!(q.mem_of("x|compileDebugKotlin"), 4096.0, "else 4 GB");
        assert_eq!(q.mem_of(CLEAN_KEY), 0.0);
        // a build's peak is measured while it runs and written when it ends
        let id = q.join(4, 7, "app|lintDebug", "app: lintDebug", 0, None);
        q.dispatch(0, &mem(0.0));
        q.observe(&|_| 900.0);
        q.observe(&|_| 1500.0);
        q.observe(&|_| 1200.0);
        q.leave(id, 30_000);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with("app|lintDebug\t30\t30\t1500\n"), "{text}");
        assert_eq!(q.mem_of("app|lintDebug"), 1500.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_small_builds_run_together_while_a_big_one_waits_for_memory() {
        let mut q = Queue::default();
        let a = q.join(4, 1, "a|ktlintCheck", "a: ktlintCheck", 0, None); // 2 GB
        let b = q.join(4, 2, "b|ktlintCheck", "b: ktlintCheck", 1, None); // 2 GB
        let big = q.join(4, 3, "c|testDebugUnitTest", "c: testDebugUnitTest", 2, None); // 7 GB
        // 14 GB for builds: 2 + 4 margin fits beside the first; 7 + 4 does not beside both
        let started = q.dispatch(3, &mem(14_000.0));
        assert_eq!(started, [a, b], "the two small ones run at once");
        assert_eq!(q.waiting.iter().map(|e| e.id).collect::<Vec<_>>(), [big]);
        assert!(
            q.held_for
                .as_deref()
                .is_some_and(|w| w.starts_with("memory:"))
        );
        // one small one ends: its memory is back, the big one starts beside the other
        q.leave(a, 60_000);
        assert_eq!(q.dispatch(60_000, &mem(14_000.0)), [big]);
        // what a running build already uses counts: one at 1.5 GB of its 2 GB grows 0.5 GB more
        let mut q = Queue::default();
        q.join(4, 1, "a|ktlintCheck", "a: ktlintCheck", 0, None);
        q.dispatch(0, &mem(0.0));
        q.observe(&|_| 1536.0);
        q.join(4, 2, "c|testDebugUnitTest", "c: testDebugUnitTest", 1, None);
        assert!(
            q.dispatch(1, &mem(7168.0 + 4096.0 + 511.0)).is_empty(),
            "0.5 GB growth: no room"
        );
        assert_eq!(q.dispatch(2, &mem(7168.0 + 4096.0 + 513.0)).len(), 1);
    }

    #[test]
    fn a_small_build_passes_a_big_one_only_when_it_does_not_delay_it() {
        let s = 1000;
        // running: a (7 GB, ends at 300 s); waiting: a big build of 9 GB, which needs a's memory
        // (6 GB free + 7 GB at 300 s = 13 GB >= 9 + 4); and a small one of 1.8 GB
        let setup = |small_secs: u64| {
            let mut q = Queue::default();
            q.join(4, 1, "a|testDebugUnitTest", "a: testDebugUnitTest", 0, None);
            q.dispatch(0, &mem(0.0));
            q.observe(&|_| 7168.0);
            q.mem_history
                .insert("b|testDebugUnitTest".into(), vec![9000]);
            q.mem_history.insert("c|lintDebug".into(), vec![1800]);
            q.history.insert("c|lintDebug".into(), vec![small_secs]);
            let big = q.join(4, 2, "b|testDebugUnitTest", "b: testDebugUnitTest", s, None);
            let small = q.join(4, 3, "c|lintDebug", "c: lintDebug", 2 * s, None);
            (q, big, small)
        };
        let b = mem(6000.0);
        // a quick one ends before the big one would start: it goes now
        let (mut q, big, small) = setup(100);
        assert_eq!(q.dispatch(4 * s, &b), [small]);
        let plan = q.plan(4 * s, &b);
        let line = plan
            .iter()
            .find(|l| l.contains("b: testDebugUnitTest"))
            .unwrap();
        assert!(
            line.contains(&format!("starts ~{}", clock(300 * s))),
            "{line}"
        );
        // everything freed by then: the quick one (1.8 GB) and a (7 GB)
        assert!(
            line.contains("(after a: testDebugUnitTest ends, frees ~8.8 GB)"),
            "{line}"
        );
        assert!(line.ends_with("~8.8 GB"), "{line}");
        assert!(q.waiting.iter().any(|e| e.id == big));
        // a long one would still run then, with memory the big one needs: it waits
        let (mut q, _, small) = setup(1200);
        assert!(
            q.dispatch(4 * s, &b).is_empty(),
            "it would push the big one back"
        );
        assert!(q.waiting.iter().any(|e| e.id == small));
    }

    fn running(q: &mut Queue, cls: u64, pid: i32, at: u64) -> u64 {
        let id = q.join(
            cls,
            pid,
            &format!("p{pid}|assembleDebug"),
            &format!("p{pid}"),
            at,
            None,
        );
        let e = q.waiting.iter().position(|e| e.id == id).unwrap();
        let mut e = q.waiting.remove(e);
        e.since = at;
        q.running.push(e);
        id
    }

    #[test]
    fn memory_pauses_the_lowest_priority_newest_build_first_one_at_a_time_and_resumes_oldest_first()
    {
        let mut q = Queue::default();
        running(&mut q, 2, 10, 0); // release, oldest
        running(&mut q, 4, 12, 2_000); // other, newest (listed before the older one on purpose)
        running(&mut q, 4, 11, 1_000); // other, older
        let outside = [(20, "ide-sync".to_string(), true)]; // an IDE sync: low (5), seen now
        let s = 1000;
        // the outside build is the lowest priority
        assert_eq!(
            q.pressure(10 * s, true, false, &outside),
            [PauseAct::Pause(20, "ide-sync".into())]
        );
        assert!(
            q.pressure(20 * s, true, false, &outside).is_empty(),
            "one at a time: 30 s apart"
        );
        assert_eq!(
            q.pressure(40 * s, true, false, &outside),
            [PauseAct::Pause(12, "p12".into())],
            "then the newest of class 4"
        );
        assert_eq!(
            q.pressure(70 * s, true, false, &outside),
            [PauseAct::Pause(11, "p11".into())]
        );
        assert_eq!(
            q.pressure(100 * s, true, false, &outside),
            [PauseAct::Pause(10, "p10".into())],
            "the release build last"
        );
        assert!(
            q.pressure(130 * s, true, false, &outside).is_empty(),
            "nothing left to pause"
        );
        // memory warning (not room yet): nothing moves
        assert!(q.pressure(160 * s, false, false, &outside).is_empty());
        // room again: the oldest paused first, one at a time
        assert_eq!(
            q.pressure(200 * s, false, true, &outside),
            [PauseAct::Resume(20, "ide-sync".into())]
        );
        assert!(q.pressure(210 * s, false, true, &outside).is_empty());
        assert_eq!(
            q.pressure(230 * s, false, true, &outside),
            [PauseAct::Resume(12, "p12".into())]
        );
        let plan = q.plan(230 * s, &tight());
        assert!(
            plan.iter()
                .any(|l| l.starts_with("Paused: p11 (memory) · pid 11")),
            "{plan:?}"
        );
        // no new build starts while one is paused
        q.join(4, 30, "n|lintDebug", "n", 231 * s, None);
        assert!(q.dispatch(232 * s, &Budget::plenty()).is_empty());
        assert_eq!(
            q.pressure(260 * s, false, true, &outside),
            [PauseAct::Resume(11, "p11".into())]
        );
        assert_eq!(
            q.pressure(290 * s, false, true, &outside),
            [PauseAct::Resume(10, "p10".into())]
        );
        assert_eq!(
            q.dispatch(291 * s, &Budget::plenty()).len(),
            1,
            "all resumed: new builds start"
        );
    }

    #[test]
    fn a_build_is_never_paused_more_than_20_minutes_then_new_builds_wait_instead() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0);
        let min = 60_000;
        assert_eq!(
            q.pressure(min, true, false, &[]),
            [PauseAct::Pause(11, "p11".into())]
        );
        assert!(
            q.pressure(min + PAUSE_MAX_MS - 1, true, false, &[])
                .is_empty(),
            "19:59: still paused"
        );
        assert_eq!(
            q.pressure(min + PAUSE_MAX_MS, true, false, &[]),
            [PauseAct::Resume(11, "p11".into())],
            "20 min: resumed anyway, though memory is still short"
        );
        assert!(q.hold);
        assert!(
            q.pressure(30 * min, true, false, &[]).is_empty(),
            "not paused again while new builds wait"
        );
        q.join(4, 30, "n|lintDebug", "n", 30 * min, None);
        assert!(
            q.dispatch(30 * min, &Budget::plenty()).is_empty(),
            "no new build while held"
        );
        assert!(
            q.plan(30 * min, &tight())
                .iter()
                .any(|l| l.contains("paused for memory; waiting for room"))
        );
        // a paused build is idle on purpose: never taken for a hung one
        let mut p = Queue::default();
        running(&mut p, 2, 12, 0);
        p.pressure(0, true, false, &[]);
        for m in 0..120 {
            assert_eq!(stall(&mut p, m * min, Some(0.0), Some(false)), None);
        }
        // room again for 2 minutes: the hold ends and new builds start
        assert!(q.pressure(31 * min, false, true, &[]).is_empty());
        assert!(q.hold, "a moment of room is not enough");
        q.pressure(33 * min, false, true, &[]);
        assert!(!q.hold);
        assert_eq!(q.dispatch(33 * min, &Budget::plenty()).len(), 1);
    }

    #[test]
    fn a_pause_sends_only_sigstop_and_sigcont_to_the_build_s_tree() {
        let p = |pid: i32, ppid: i32, command: &str| crate::guard::Proc {
            pid,
            ppid,
            cpu: 50.0,
            rss_mb: 1000.0,
            stopped: false,
            command: command.into(),
        };
        let procs = [
            p(
                100,
                1,
                "java ... org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.10",
            ),
            p(101, 100, "java ... GradleWorkerMain"),
            p(102, 101, "java ... Gradle Test Executor 1"),
            p(200, 1, "java ... KotlinCompileDaemon"),
            p(300, 1, "/Applications/Other.app/Contents/MacOS/Other"),
        ];
        let mut sent: Vec<(i32, i32)> = Vec::new();
        let mut kotlin = HashMap::new();
        let msg = send_pause(
            &PauseAct::Pause(100, "app: test".into()),
            &procs,
            &mut kotlin,
            &mut |pid, sig| sent.push((pid, sig)),
        );
        assert!(msg.contains("never killed"), "{msg}");
        let mut stopped: Vec<i32> = sent.iter().map(|(p, _)| *p).collect();
        stopped.sort();
        assert_eq!(
            stopped,
            [100, 101, 102, 200],
            "its tree, and the Kotlin daemon (one build)"
        );
        send_pause(
            &PauseAct::Resume(100, "app: test".into()),
            &procs,
            &mut kotlin,
            &mut |pid, sig| sent.push((pid, sig)),
        );
        assert!(
            sent.iter()
                .all(|(_, s)| *s == libc::SIGSTOP || *s == libc::SIGCONT),
            "{sent:?}"
        );
        let conts: Vec<i32> = sent
            .iter()
            .filter(|(_, s)| *s == libc::SIGCONT)
            .map(|(p, _)| *p)
            .collect();
        assert_eq!(conts.len(), 4, "everything stopped is resumed");
        // two Gradle builds: the shared Kotlin daemon is never paused
        let mut two = procs.to_vec();
        two.push(p(
            400,
            1,
            "java ... org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.10",
        ));
        let mut sent2: Vec<(i32, i32)> = Vec::new();
        let mut rec2 = |pid: i32, sig: i32| sent2.push((pid, sig));
        send_pause(
            &PauseAct::Pause(100, "app".into()),
            &two,
            &mut HashMap::new(),
            &mut rec2,
        );
        assert!(!sent2.iter().any(|(p, _)| *p == 200));
    }

    #[test]
    fn whatever_the_queue_no_longer_counts_as_paused_is_resumed() {
        let s = 1000;
        let stopped_with = |pids: &[i32]| -> HashMap<i32, Vec<i32>> {
            pids.iter().map(|p| (*p, vec![*p, p + 1])).collect()
        };
        // a build paused outside the queue joins it (its daemon is queued now): resumed
        let mut q = Queue::default();
        running(&mut q, 2, 10, 0); // a release build runs, so the outside one may be paused
        let outside = [(20, "ide".to_string(), true)];
        assert_eq!(
            q.pressure(10 * s, true, false, &outside),
            [PauseAct::Pause(20, "ide".into())]
        );
        assert_eq!(
            left_paused(&q.paused_pids(), &stopped_with(&[20])),
            Vec::<i32>::new()
        );
        q.pressure(11 * s, true, false, &[]); // no longer outside
        assert_eq!(left_paused(&q.paused_pids(), &stopped_with(&[20])), [20]);
        // a paused build that leaves (its connection closed, or it was killed): resumed
        let mut q = Queue::default();
        let id = running(&mut q, 2, 11, 0);
        q.pressure(10 * s, true, false, &[]);
        assert_eq!(
            left_paused(&q.paused_pids(), &stopped_with(&[11])),
            Vec::<i32>::new()
        );
        q.leave(id, 20 * s);
        assert_eq!(left_paused(&q.paused_pids(), &stopped_with(&[11])), [11]);
    }

    #[test]
    fn a_pid_of_0_or_1_is_never_paused() {
        let mut q = Queue::default();
        running(&mut q, 2, 0, 0);
        running(&mut q, 2, 1, 1);
        assert!(
            q.pressure(
                10_000,
                true,
                false,
                &[(0, "x".into(), true), (1, "y".into(), true)]
            )
            .is_empty()
        );
        let mut sent = Vec::new();
        let msg = send_pause(
            &PauseAct::Pause(0, "x".into()),
            &[],
            &mut HashMap::new(),
            &mut |p, s| sent.push((p, s)),
        );
        assert!(sent.is_empty() && msg.starts_with("not paused"), "{msg}");
    }

    #[test]
    fn a_build_resumed_at_the_cap_is_not_paused_again_but_another_can_be() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0);
        let min = 60_000;
        q.pressure(min, true, false, &[]);
        q.pressure(min + PAUSE_MAX_MS, true, false, &[]); // capped: resumed, held
        running(&mut q, 2, 12, 2 * min); // started before the pause, swelling now
        assert_eq!(
            q.pressure(min + PAUSE_MAX_MS + PAUSE_GAP_MS, true, false, &[]),
            [PauseAct::Pause(12, "p12".into())],
            "the hang risk still pauses another build"
        );
    }

    #[test]
    fn a_hold_never_stops_the_queue_for_good() {
        let min = 60_000;
        // held, a build running: the next waits; it ends: the next starts at once
        let mut q = Queue {
            hold: true,
            ..Default::default()
        };
        let a = q.join(4, 30, "a|lintDebug", "a", 0, None);
        q.dispatch(0, &Budget::plenty());
        q.join(4, 31, "b|lintDebug", "b", 1, None);
        assert!(
            q.dispatch(min, &Budget::plenty()).is_empty(),
            "held: the 2nd waits"
        );
        q.leave(a, 2 * min);
        assert_eq!(
            q.dispatch(2 * min, &Budget::plenty()).len(),
            1,
            "nothing runs: it starts"
        );
        // the hold ends only after memory has been normal for a while (one better reading is no
        // room: the 20-minute cap would mean nothing)
        let mut q = Queue {
            hold: true,
            ..Default::default()
        };
        q.pressure(min, false, true, &[]);
        assert!(q.hold, "normal for a moment");
        q.pressure(min + 60_000, true, false, &[]);
        q.pressure(2 * min, false, true, &[]);
        q.pressure(2 * min + HOLD_CLEAR_MS - 1, false, true, &[]);
        assert!(
            q.hold,
            "the risk came back in between: the clock started over"
        );
        q.pressure(2 * min + HOLD_CLEAR_MS, false, true, &[]);
        assert!(!q.hold, "normal for 2 minutes");
    }

    #[test]
    fn a_build_with_no_memory_reading_writes_no_peak() {
        let dir = std::env::temp_dir().join(format!("mgzero-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("history.tsv");
        std::fs::write(
            &file,
            "k|lintDebug\t5\t1\t0\nk|lintDebug\t5\t2\t0\nk|lintDebug\t5\t3\t\nk|lintDebug\t5\t4\t1800\n",
        )
        .unwrap();
        let mut q = Queue::with_history(file.clone());
        assert_eq!(
            q.mem_of("k|lintDebug"),
            1800.0,
            "0 and empty peaks are no readings"
        );
        let id = q.join(4, 7, "q|lintDebug", "q", 0, None);
        q.dispatch(0, &mem(0.0));
        q.leave(id, 2_000); // too quick to be read
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with("q|lintDebug\t2\t2\t\n"), "{text}");
        assert_eq!(q.mem_of("q|lintDebug"), 2048.0, "still the default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resumed_build_is_not_taken_for_a_hung_one_and_its_pause_is_not_run_time() {
        let mut q = Queue::default();
        let id = running(&mut q, 2, 11, 0); // estimate 5 min
        let min = 60_000;
        assert_eq!(
            stall(&mut q, 0, Some(80.0), None),
            None,
            "read before the pause"
        );
        q.pressure(min, true, false, &[]);
        q.pressure(min + PAUSE_MAX_MS, true, false, &[]); // resumed at 21 min, idle at first
        for m in 21..30 {
            assert_eq!(
                stall(&mut q, m * min, Some(1.0), None),
                None,
                "minute {m}: just resumed"
            );
        }
        q.leave(id, 25 * min);
        assert_eq!(
            q.history["p11|assembleDebug"],
            [5 * 60],
            "25 min less the 20 min pause"
        );
    }

    #[test]
    fn the_default_memory_looks_at_the_tasks_not_the_project_name() {
        assert_eq!(default_mem("attestation|assembleDebug"), 5120.0);
        assert_eq!(default_mem("contest-app|lintDebug"), 2048.0);
        assert_eq!(
            default_mem("app|assembleDebugAndroidTest"),
            5120.0,
            "an assemble, not a unit test"
        );
        assert_eq!(default_mem("app|latestRelease"), 4096.0);
        assert_eq!(default_mem("app|allTests_test"), 7168.0);
        assert_eq!(default_mem("app|:feature:x:testDebugUnitTest"), 7168.0);
    }

    #[test]
    fn a_hung_build_still_holding_memory_can_be_paused_too() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0);
        let min = 60_000;
        // it hangs: its client ended, it moves to the stalled list, its memory stays
        q.running[0].client = Some(99);
        stall(&mut q, min, Some(1.0), Some(false));
        stall(&mut q, min + CLIENT_GONE_MS, Some(1.0), Some(false));
        assert!(q.running.is_empty() && q.stalled.len() == 1);
        assert_eq!(
            q.pressure(2 * min, true, false, &[]),
            [PauseAct::Pause(11, "p11".into())]
        );
        assert_eq!(q.paused_pids(), [11]);
        assert_eq!(
            q.pressure(3 * min, false, true, &[]),
            [PauseAct::Resume(11, "p11".into())]
        );
    }

    #[test]
    fn a_pause_stops_only_a_live_gradle_daemon_and_resumes_only_live_pids() {
        let p = |pid: i32, ppid: i32, command: &str| crate::guard::Proc {
            pid,
            ppid,
            cpu: 50.0,
            rss_mb: 1000.0,
            stopped: false,
            command: command.into(),
        };
        let procs = [
            p(
                100,
                1,
                "java ... org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.10",
            ),
            p(101, 100, "java ... GradleWorkerMain"),
            p(102, 100, "/usr/libexec/WindowServer"), // protected, never stopped
            p(300, 1, "vim notes.txt"),               // a reused pid: not Gradle
        ];
        assert_eq!(pause_pids(100, &procs), Some(vec![100, 101]));
        assert_eq!(pause_pids(300, &procs), None, "not a Gradle daemon");
        assert_eq!(pause_pids(555, &procs), None, "gone");
        let mut sent = Vec::new();
        let msg = send_pause(
            &PauseAct::Pause(300, "x".into()),
            &procs,
            &mut HashMap::new(),
            &mut |p, s| sent.push((p, s)),
        );
        assert!(sent.is_empty() && msg.starts_with("not paused"), "{msg}");
        // resume: a stopped pid that is gone since is not signalled (it may be someone else's)
        let mut stopped: HashMap<i32, Vec<i32>> = [(100, vec![100, 101, 777])].into();
        send_pause(
            &PauseAct::Resume(100, "app".into()),
            &procs,
            &mut stopped,
            &mut |p, s| sent.push((p, s)),
        );
        let mut conts: Vec<i32> = sent.iter().map(|(p, _)| *p).collect();
        conts.sort();
        assert_eq!(conts, [100, 101], "not 777 (gone), not 102 (protected)");
    }

    #[test]
    fn a_pause_lasts_at_least_half_a_minute() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0);
        let s = 1000;
        q.pressure(10 * s, true, false, &[]);
        assert!(
            q.pressure(13 * s, false, true, &[]).is_empty(),
            "one good reading 3 s later"
        );
        assert_eq!(
            q.pressure(40 * s, false, true, &[]),
            [PauseAct::Resume(11, "p11".into())]
        );
    }

    #[test]
    fn a_build_that_ends_while_paused_records_its_run_time_only() {
        let mut q = Queue::default();
        let id = running(&mut q, 2, 11, 0);
        let min = 60_000;
        q.pressure(4 * min, true, false, &[]);
        q.leave(id, 14 * min); // killed while paused, 10 min into its pause
        assert_eq!(q.history["p11|assembleDebug"], [4 * 60]);
    }

    #[test]
    fn beside_running_builds_only_memory_and_disk_count() {
        // the coarse gate says memory 25 % free, but the budget holds the next build
        let low_pct = Budget {
            avail_mb: 20_000.0,
            room: Err("memory 25% free (needs 30%)".into()),
            space_ok: true,
        };
        let mut q = Queue::default();
        running(&mut q, 4, 1, 0);
        q.join(4, 2, "b|lintDebug", "b", 1, None);
        assert_eq!(q.dispatch(2, &low_pct).len(), 1, "fits in memory: starts");
        let mut q = Queue::default();
        running(&mut q, 4, 1, 0);
        q.join(4, 2, "b|lintDebug", "b", 1, None);
        let no_disk = Budget {
            space_ok: false,
            ..low_pct
        };
        assert!(
            q.dispatch(2, &no_disk).is_empty(),
            "under 20 GB of disk: waits"
        );
    }

    #[test]
    fn a_build_whose_pause_would_stop_nothing_is_never_marked_paused() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0); // its daemon just ended, or a --no-daemon client
        running(&mut q, 2, 12, 1);
        let acts = q.pressure_with(10_000, true, false, &[], &|pid| pid == 12);
        assert_eq!(
            acts,
            [PauseAct::Pause(12, "p12".into())],
            "the next one that can be paused"
        );
        assert!(
            q.running
                .iter()
                .find(|e| e.pid == 11)
                .unwrap()
                .paused_at
                .is_none()
        );
    }

    #[test]
    fn a_hung_build_and_its_daemon_s_next_build_are_paused_once_and_shown() {
        let mut q = Queue::default();
        let s = 1000;
        running(&mut q, 2, 11, 0);
        // it hangs; the same daemon's next build joins and takes its place
        let e = q.running.remove(0);
        q.stalled.push(e);
        running(&mut q, 2, 11, 5 * s);
        assert_eq!(
            q.pressure(10 * s, true, false, &[]),
            [PauseAct::Pause(11, "p11".into())]
        );
        assert!(
            q.pressure(40 * s, true, false, &[]).is_empty(),
            "one daemon: one pause"
        );
        // a paused hung build is shown as paused, and the plan says the next ones wait for it
        let mut p = Queue::default();
        running(&mut p, 2, 21, 0);
        let e = p.running.remove(0);
        p.stalled.push(e);
        p.pressure(10 * s, true, false, &[]);
        p.join(4, 30, "n|lintDebug", "n", 11 * s, None);
        assert_eq!(
            p.dispatch(12 * s, &Budget::plenty()).len(),
            1,
            "a paused hung build is not running: one build runs (the one-build rule)"
        );
        let plan = p.plan(12 * s, &tight());
        assert!(
            plan.iter()
                .any(|l| l.starts_with("Paused: p21 (memory, hung)")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_running_build_s_end_moves_back_by_its_pause() {
        let mut q = Queue::default();
        running(&mut q, 2, 11, 0); // a release build: estimate 10 min
        let min = 60_000;
        q.pressure(min, true, false, &[]);
        let e = &q.running[0];
        assert_eq!(end_of(e, min), 10 * min, "paused 0 s so far: its estimate");
        assert_eq!(
            end_of(e, 4 * min),
            13 * min,
            "paused 3 min: ends 3 min later"
        );
    }

    #[test]
    fn an_outside_build_s_pause_holds_new_builds_and_the_plan_says_why() {
        let mut q = Queue::default();
        running(&mut q, 2, 10, 0); // a release build runs: an outside one may be paused
        q.pressure(10_000, true, false, &[(20, "ide".into(), true)]);
        q.join(4, 30, "n|lintDebug", "n", 11_000, None);
        assert!(q.dispatch(12_000, &Budget::plenty()).is_empty());
        assert_eq!(q.held_for.as_deref(), Some("a build is paused for memory"));
        let plan = q.plan(12_000, &tight());
        assert!(
            plan.iter().any(|l| l.contains("(after the memory pause)")),
            "{plan:?}"
        );
        // a paused, then resumed build's line counts its pause
        let mut p = Queue::default();
        running(&mut p, 2, 11, 0); // 10 min (release)
        p.pressure(60_000, true, false, &[]);
        p.pressure(60_000 + 4 * 60_000, false, true, &[]); // resumed after 4 min
        let line = &p.plan(6 * 60_000, &tight())[0];
        assert!(
            line.contains(&format!("ends ~{}", clock(14 * 60_000))),
            "{line}"
        );
    }

    #[test]
    fn a_build_outside_the_queue_runs_counts_in_the_budget_and_is_never_stopped_for_it() {
        // a daemon stopped for being outside held the ~/.gradle locks: deadlock
        let min = 60_000;
        let mut q = Queue::default();
        let a = running(&mut q, 2, 10, 0);
        q.take_outside(min, &[(50, "ide".into())]);
        q.take_outside(min, &[(50, "ide".into())]); // seen again: still one
        assert_eq!(q.running.len(), 2, "it runs beside the others");
        assert!(q.running[1].outside && q.running[1].build == "ide (outside the queue)");
        assert!(
            q.outside_acts().is_empty(),
            "never stopped for being outside"
        );
        assert!(q.paused_pids().is_empty());
        // it counts in the budget: a queued build waits for room beside it
        q.leave(a, 2 * min);
        q.join(4, 60, "b|testDebugUnitTest", "b", 2 * min, None);
        assert!(
            q.dispatch(2 * min, &tight()).is_empty(),
            "the outside build holds the memory"
        );
        // it ends once its daemon has been idle for a minute; then the queued one starts
        let idle = |_: i32| Some(0.0);
        assert!(q.outside_done(3 * min, &idle).is_empty(), "idle a moment");
        assert_eq!(
            q.outside_done(4 * min, &idle),
            ["ended: ide (outside the queue)"]
        );
        assert_eq!(q.dispatch(4 * min, &tight()).len(), 1);
        // the daemon that just ended a queued build is not taken for an outside build
        q.take_outside(4 * min + 1, &[(50, "ide".into())]);
        assert_eq!(q.running.len(), 1, "pid 50 left the queue a moment ago");
        q.take_outside(4 * min + LEFT_GRACE_MS, &[(50, "ide".into())]);
        assert_eq!(q.running.len(), 2, "busy again later: a new outside build");
    }

    #[test]
    fn a_daemon_taken_for_an_outside_build_queues_when_its_join_comes() {
        let mut q = Queue::default();
        running(&mut q, 4, 10, 0);
        q.take_outside(1_000, &[(50, "wt".into())]); // busy starting up, before its JOIN
        assert_eq!(q.running.len(), 2);
        q.join(
            4,
            50,
            "wt|testDebugUnitTest",
            "wt: testDebugUnitTest",
            2_000,
            None,
        );
        assert!(
            q.sharers.is_empty(),
            "not let through as part of the outside entry"
        );
        assert_eq!(q.running.len(), 1, "the outside entry is gone");
        assert_eq!(q.waiting.len(), 1, "it waits its turn like any build");
        // a daemon still in its version folder is starting up: not an outside build
        q.take_outside(3_000, &[(60, "9.8.1".into())]);
        assert!(q.running.iter().all(|e| e.pid != 60));
    }

    #[test]
    fn a_paused_build_that_holds_a_lock_is_resumed_once_a_running_one_makes_no_progress() {
        let s = 1000;
        let mut q = Queue::default();
        running(&mut q, 4, 11, 0);
        running(&mut q, 4, 12, s);
        assert_eq!(
            q.pressure(10 * s, true, false, &[]),
            [PauseAct::Pause(12, "p12".into())]
        );
        // p11 idle before the pause does not count; busy resets it
        let cpu11 = |c: f64| move |p: i32| Some(if p == 11 { c } else { 0.0 });
        assert!(q.lock_wait(5 * s, &cpu11(0.0)).is_empty());
        assert!(
            q.lock_wait(60 * s, &cpu11(0.0)).is_empty(),
            "59 s since the pause"
        );
        assert!(
            q.lock_wait(65 * s, &cpu11(200.0)).is_empty(),
            "it works: no lock"
        );
        assert!(q.lock_wait(70 * s, &cpu11(0.0)).is_empty());
        assert!(q.lock_wait(129 * s, &cpu11(0.0)).is_empty());
        assert_eq!(
            q.lock_wait(130 * s, &cpu11(0.0)),
            [PauseAct::Resume(12, "p12".into())],
            "no progress for 60 s while p12 is paused: p12 holds its lock"
        );
        assert!(q.hold, "new builds wait for room");
        assert!(
            q.pressure(200 * s, true, false, &[]).is_empty(),
            "no build is paused again until memory is normal (they share locks)"
        );
        // nothing paused: an idle build is no lock wait
        let mut r = Queue::default();
        running(&mut r, 4, 11, 0);
        assert!(r.lock_wait(500 * s, &cpu11(0.0)).is_empty());
    }

    #[test]
    fn asked_to_run_the_next_build_starts_at_once_whatever_the_gates() {
        let mut q = Queue::default();
        q.join(2, 1, "app|assembleRelease", "release", 0, None);
        q.dispatch(0, &tight());
        q.join(4, 2, "b|lintDebug", "lint", 1_000, None);
        q.join(4, 3, "c|testDebugUnitTest", "test", 2_000, None);
        assert!(
            q.dispatch(3_000, &tight()).is_empty(),
            "beside the release build: waits"
        );
        assert_eq!(
            q.start_next(4_000).as_deref(),
            Some("lint"),
            "asked: the first in line goes"
        );
        assert_eq!(q.running.len(), 2);
        assert_eq!(q.start_next(5_000).as_deref(), Some("test"));
        assert_eq!(q.start_next(6_000), None, "nothing waits");
    }

    #[test]
    fn unless_a_release_build_runs_the_last_running_build_is_never_paused() {
        let s = 1000;
        // (c) two builds, no release: one is paused, the last one keeps running
        let mut q = Queue::default();
        running(&mut q, 4, 11, 0);
        running(&mut q, 4, 12, s);
        assert_eq!(
            q.pressure(10 * s, true, false, &[]),
            [PauseAct::Pause(12, "p12".into())]
        );
        assert!(
            q.pressure(40 * s, true, false, &[]).is_empty(),
            "p11 is the last: it runs"
        );
        // all paused (it left the queue's count some other way): one is resumed at once
        q.running[0].paused_at = Some(41 * s);
        assert_eq!(
            q.pressure(42 * s, true, false, &[]),
            [PauseAct::Resume(12, "p12".into())],
            "the oldest paused, at once, even at the hang line"
        );
        // a release build running: everything may be paused near a hang
        let mut r = Queue::default();
        running(&mut r, 2, 21, 0);
        assert_eq!(
            r.pressure(10 * s, true, false, &[]),
            [PauseAct::Pause(21, "p21".into())]
        );
    }

    #[test]
    fn the_hang_risk_is_critical_memory_that_is_not_getting_better() {
        let r = |free_pct, swap_free_mb| crate::guard::Reading {
            free_pct,
            swap_free_mb,
            disk_free_gb: 50.0,
        };
        assert!(
            !hang_risk(&r(10, 5000.0), None),
            "one reading is no trend: wait for the next"
        );
        assert!(
            hang_risk(&r(10, 5000.0), Some(&r(10, 5000.0))),
            "critical and not better"
        );
        assert!(hang_risk(&r(10, 5000.0), Some(&r(11, 5000.0))), "falling");
        assert!(
            !hang_risk(&r(11, 5000.0), Some(&r(10, 5000.0))),
            "rising again: wait"
        );
        assert!(
            !hang_risk(&r(30, 5000.0), Some(&r(30, 5000.0))),
            "not critical"
        );
        assert!(
            hang_risk(&r(30, 600.0), Some(&r(30, 650.0))),
            "swap room under 700 MB, falling"
        );
        assert!(
            hang_risk(&r(30, 1000.0), Some(&r(30, 1050.0))),
            "last resort: swap room under 1 GB, falling, though memory is not critical"
        );
        assert!(
            !hang_risk(&r(30, 1024.0), Some(&r(30, 1024.0))),
            "1 GB room: not yet"
        );
        assert!(
            !hang_risk(&r(30, 1000.0), None),
            "one reading under 1 GB is no trend"
        );
        assert!(room_again(&r(40, 5000.0)) && !room_again(&r(15, 5000.0)));
    }

    /// The first stall line of one check (`cpu` and `client` for every build).
    fn stall(q: &mut Queue, now: u64, cpu: Option<f64>, client: Option<bool>) -> Option<String> {
        q.check_stall(now, &move |_| cpu, &move |_| client)
            .into_iter()
            .next()
    }

    #[test]
    fn order_is_quick_then_class_then_estimate_then_arrival_and_nobody_waits_forever() {
        let mut q = Queue::default();
        q.history
            .insert("app|installDebug".into(), vec![80, 90, 100]);
        let now = 10_000_000;
        q.join(2, 1, "app|assembleRelease", "first", now, None);
        assert_eq!(
            first(q.dispatch(now, &tight())),
            Some(1),
            "free slot: the first build goes at once"
        );
        q.join(4, 2, "lib|publish", "publish", now + 1, None);
        q.join(2, 3, "app|bundleRelease", "bundle", now + 2, None);
        q.join(3, 4, "app|installDebug", "install (90 s)", now + 3, None);
        assert_eq!(
            first(q.dispatch(now + 4, &tight())),
            None,
            "the slot is held"
        );
        let order: Vec<&str> = {
            let mut w: Vec<&Entry> = q.waiting.iter().collect();
            w.sort_by_key(|e| rank(e, now + 4));
            w.iter().map(|e| e.build.as_str()).collect()
        };
        assert_eq!(order, ["install (90 s)", "bundle", "publish"]);
        q.leave(1, now + 60_000);
        assert_eq!(
            q.history["app|assembleRelease"],
            [60],
            "the held time is recorded"
        );
        assert_eq!(
            first(q.dispatch(now + 60_000, &tight()))
                .map(|_| q.running.first().unwrap().build.clone())
                .as_deref(),
            Some("install (90 s)")
        );
        // after 30 minutes the publish build goes before a release build that arrives now
        let later = now + 2 * AGE_STEP_MS + 1_000;
        q.join(2, 5, "new|assembleRelease", "new release", later, None);
        let mut w: Vec<&Entry> = q.waiting.iter().collect();
        w.sort_by_key(|e| rank(e, later));
        let names: Vec<&str> = w.iter().map(|e| e.build.as_str()).collect();
        assert_eq!(names, ["bundle", "publish", "new release"]);
    }

    #[test]
    fn a_waiting_build_that_leaves_is_dropped_and_the_plan_lists_the_rest() {
        let mut q = Queue::default();
        q.join(2, 1, "a", "a: assembleRelease", 0, None);
        q.dispatch(0, &tight());
        let b = q.join(2, 2, "b", "b: bundleRelease", 1, None);
        q.join(3, 3, "c", "c: installDebug", 2, None);
        q.leave(b, 3);
        let plan = q.plan(3, &tight());
        assert_eq!(plan.len(), 2);
        assert!(
            plan[0].starts_with("Building: a: assembleRelease · pid 1 · ends ~"),
            "{}",
            plan[0]
        );
        assert!(
            plan[1].starts_with("Next 1: c: installDebug · starts ~") && plan[1].contains("~4 min"),
            "{}",
            plan[1]
        );
    }

    #[test]
    fn with_nothing_running_one_build_always_starts_beside_a_release_build_others_wait() {
        // at least one build is allowed when no release build runs
        let low = || Budget {
            avail_mb: 0.0,
            room: Err("disk 16 GB free (needs 20 GB)".to_string()),
            space_ok: false,
        };
        // (a) disk under 20 GB, nothing running, one waiting: it starts at once
        let mut q = Queue::default();
        q.join(4, 1, "app|testDebugUnitTest", "test", 0, None);
        assert_eq!(
            first(q.dispatch(1_000, &low())),
            Some(1),
            "nothing runs: it starts"
        );
        // also when held after a memory pause
        let mut q = Queue {
            hold: true,
            ..Default::default()
        };
        q.join(4, 1, "app|lintDebug", "lint", 0, None);
        assert_eq!(
            first(q.dispatch(1_000, &low())),
            Some(1),
            "held, but nothing runs"
        );
        // (b) a release build running and the disk low: the next one waits, and the plan says why
        let mut q = Queue::default();
        q.join(2, 1, "app|assembleRelease", "release", 0, None);
        q.dispatch(0, &low());
        q.join(4, 2, "app|lintDebug", "lint", 1_000, None);
        assert_eq!(
            first(q.dispatch(2_000, &low())),
            None,
            "beside it: waits for room"
        );
        assert!(
            q.plan(2_000, &low())
                .iter()
                .any(|l| l == "Waiting for room: disk 16 GB free (needs 20 GB)"),
            "{:?}",
            q.plan(2_000, &low())
        );
        // it ends: the next one starts at once, low disk or not
        q.leave(1, 60_000);
        assert_eq!(first(q.dispatch(60_000, &low())), Some(2));
    }

    #[test]
    fn a_clean_passes_the_gate_but_a_build_beside_it_still_waits() {
        let low = || Budget {
            avail_mb: 0.0,
            room: Err("disk 4 GB free (needs 20 GB)".to_string()),
            space_ok: true,
        };
        let mut q = Queue::default();
        q.join(2, 1, "app|assembleRelease", "release", 0, None);
        q.join(1, 2, CLEAN_KEY, "mac-guard clean", 1, None);
        assert_eq!(
            first(q.dispatch(2, &low())),
            Some(2),
            "the clean goes: it frees the disk"
        );
        q.leave(2, 3);
        assert_eq!(
            first(q.dispatch(3, &low())),
            None,
            "the build still waits for room"
        );
    }

    #[test]
    fn room_needs_memory_swap_and_disk() {
        let r = |free_pct, swap_free_mb, disk_free_gb| crate::guard::Reading {
            free_pct,
            swap_free_mb,
            disk_free_gb,
        };
        assert_eq!(room_in(&r(30, 700.0, 20.0)), Ok(()));
        assert_eq!(
            room_in(&r(29, 700.0, 20.0)),
            Err("memory 29% free (needs 30%)".into())
        );
        assert_eq!(
            room_in(&r(73, 600.0, 14.0)),
            Err("swap 0.6 GB free (needs 0.7 GB), disk 14 GB free (needs 20 GB)".into())
        );
    }

    #[test]
    fn a_long_lived_daemon_with_short_cpu_spikes_gives_the_slot_on() {
        // a Gradle daemon hung 9 h at 1-5 % CPU with a short spike every few minutes; one
        // reading over 10 % restarted the old idle clock, so it never gave the slot on
        let mut q = Queue::default();
        q.join(
            4,
            7,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        ); // est 300 s
        q.dispatch(0, &tight());
        let next = q.join(4, 8, "app|assembleDebug", "app: assembleDebug", 1, None);
        let min = 60_000;
        let spiky = |m: u64| if m % 6 == 5 { Some(25.0) } else { Some(2.0) }; // 1 in 6 busy
        let mut stalled = None;
        for m in 0..60 {
            if let Some(msg) = stall(&mut q, m * min, spiky(m), None) {
                stalled = Some((m, msg));
                break;
            }
        }
        let (m, msg) = stalled.expect("a spiky idle holder gives the slot on");
        assert!(
            (15..=16).contains(&m),
            "over 3 estimates (15 min) and watched 15 min: {m}"
        );
        assert!(
            msg.contains("app: testDebugUnitTest · pid 7") && msg.contains("not stopped"),
            "{msg}"
        );
        assert_eq!(
            first(q.dispatch(m * min, &tight())),
            Some(next),
            "the next build takes the slot"
        );
        assert!(
            q.plan(m * min, &tight())
                .iter()
                .any(|l| l.starts_with("Stalled: app: testDebugUnitTest · pid 7"))
        );
        // the hung build ends at last: it leaves the stalled list, no history, the new holder stays
        q.leave(1, 70 * min);
        assert!(q.stalled.is_empty() && q.history.is_empty());
        assert_eq!(q.running.first().map(|h| h.id), Some(next));
    }

    #[test]
    fn a_working_holder_keeps_the_slot_however_long() {
        let mut q = Queue::default();
        q.join(
            4,
            7,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        );
        q.dispatch(0, &tight());
        let min = 60_000;
        // busy one reading in three (a third over 10 %): never 80 % idle
        for m in 0..120 {
            let cpu = if m % 3 == 0 { Some(60.0) } else { Some(2.0) };
            assert_eq!(stall(&mut q, m * min, cpu, Some(true)), None, "minute {m}");
        }
        // unreadable CPU counts as busy
        let mut q = Queue::default();
        q.join(
            4,
            7,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        );
        q.dispatch(0, &tight());
        for m in 0..60 {
            assert_eq!(stall(&mut q, m * min, None, None), None);
        }
    }

    #[test]
    fn a_holder_whose_gradlew_client_ended_gives_the_slot_on_even_within_its_estimate() {
        let mut q = Queue::default();
        q.history.insert("app|testDebugUnitTest".into(), vec![3600]); // usually an hour
        q.join(
            4,
            7,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        );
        q.dispatch(0, &tight());
        q.running.first_mut().unwrap().client = Some(2333);
        let next = q.join(4, 8, "app|assembleDebug", "app: assembleDebug", 1, None);
        let s = 1000;
        assert_eq!(
            stall(&mut q, 60 * s, Some(50.0), Some(true)),
            None,
            "client there"
        );
        assert_eq!(
            stall(&mut q, 63 * s, Some(50.0), Some(false)),
            None,
            "gone for a moment"
        );
        assert_eq!(
            stall(&mut q, 66 * s, Some(50.0), Some(true)),
            None,
            "back: the clock restarts"
        );
        assert_eq!(stall(&mut q, 69 * s, Some(50.0), Some(false)), None);
        let msg = stall(&mut q, 79 * s, Some(50.0), Some(false))
            .expect("client gone 10 s: the slot goes on, busy or not");
        assert!(msg.contains("gradlew client ended"), "{msg}");
        assert_eq!(first(q.dispatch(79 * s, &tight())), Some(next));
    }

    #[test]
    fn a_join_from_the_holder_s_own_daemon_shares_its_slot_at_once() {
        // a second copy of the init script's class in the same daemon joined again and
        // waited behind its own build, holding a lock its build needed: a deadlock for 9 h
        let mut q = Queue::default();
        let held = q.join(
            4,
            81584,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        );
        q.dispatch(0, &tight());
        let other = q.join(4, 9, "lib|assembleDebug", "lib: assembleDebug", 1, None);
        let again = q.join(
            4,
            81584,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            2,
            None,
        );
        assert!(q.shares(again), "the same daemon: GO at once");
        assert_eq!(q.waiting.len(), 1, "only the other daemon's build waits");
        assert!(
            !q.plan(2, &tight()).iter().any(|l| l.contains("Next 2")),
            "{:?}",
            q.plan(2, &tight())
        );
        // the first connection closes (or leaked and the slot moved on): the sharer keeps the slot
        q.leave(held, 10_000);
        assert_eq!(q.running.first().map(|h| h.id), Some(again));
        assert_eq!(
            first(q.dispatch(10_000, &tight())),
            None,
            "the other build still waits"
        );
        q.leave(again, 20_000);
        assert_eq!(first(q.dispatch(20_000, &tight())), Some(other));
    }

    #[test]
    fn an_idle_holder_within_three_estimates_keeps_the_slot() {
        let mut q = Queue::default();
        q.history.insert("app|bundleRelease".into(), vec![1200]); // usually 20 min
        q.join(2, 7, "app|bundleRelease", "app: bundleRelease", 0, None);
        q.dispatch(0, &tight());
        let min = 60_000;
        for m in 0..60 {
            assert_eq!(
                stall(&mut q, m * min, Some(0.0), None),
                None,
                "under 3 estimates: {m}"
            );
        }
        assert!(
            stall(&mut q, 61 * min, Some(0.0), None).is_some(),
            "over 3 estimates and idle"
        );
    }

    #[test]
    fn join_lines_carry_the_folder_with_its_spaces_encoded() {
        let f = fields("JOIN cls=4 pid=7 key=a|t dir=/Users/n/My%20App build=a: t");
        assert_eq!(f["dir"].replace("%20", " "), "/Users/n/My App");
    }

    #[test]
    fn join_lines_are_read() {
        let f =
            fields("JOIN cls=2 pid=77 key=app|assembleRelease build=app: :app:assembleRelease -q");
        assert_eq!(f["cls"], "2");
        assert_eq!(f["pid"], "77");
        assert_eq!(f["key"], "app|assembleRelease");
        assert_eq!(f["build"], "app: :app:assembleRelease -q");
    }

    #[test]
    fn the_server_hands_the_slot_on_when_the_holder_disconnects() {
        let dir = std::env::temp_dir().join(format!("mgq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let q = Arc::new(Mutex::new(Queue::default()));
        let d = dir.clone();
        let q2 = q.clone();
        std::thread::spawn(move || serve(&d, q2, tight, Default::default()));
        let path = socket_path(&dir);
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let join = |name: &str| {
            let mut s = UnixStream::connect(&path).unwrap();
            // one daemon per build: a pid of its own (the same pid would share the slot)
            writeln!(
                s,
                "JOIN cls=2 pid={} key={name} build={name}",
                100 + name.len()
            )
            .unwrap();
            s
        };
        let read = |s: &UnixStream| {
            let mut line = String::new();
            BufReader::new(s.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            line
        };
        let first = join("first");
        assert!(read(&first).starts_with("GO"), "free: go at once");
        let second = join("second");
        assert!(read(&second).starts_with("WAIT ahead=1"));
        let plan = ask_plan(&dir).unwrap();
        assert!(
            plan.contains("Building: first") && plan.contains("Next 1: second"),
            "{plan}"
        );
        drop(first); // the first build ends
        assert!(read(&second).starts_with("GO"), "the slot passed on");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
