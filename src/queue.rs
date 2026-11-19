//! The build queue: one heavy Gradle build at a time on this Mac, in priority order.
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
//! Memory gate: the next build takes a free slot only while the Mac has room (30 % memory free,
//! 0.7 GB swap room, 20 GB disk free), so it does not start into a Mac that is about to hang. A
//! build that waited 20 minutes starts anyway, so nobody waits forever. A running build is never
//! paused or stopped; light builds never join the queue at all.
//!
//! Stalled holder: a build gives the slot back when its connection closes, but a build that hangs
//! (a test that never ends, a build whose client was stopped while its daemon still runs it) keeps
//! it open for hours (18 Nov: 3 h; 19 Nov: 9 h). It moves to the stalled list, and the next build
//! takes the slot, when the `gradlew` client that started it has ended (the daemon may live on with
//! the connection open), or when it is 3 times over its estimate and at least 80 % of its CPU
//! readings in the last 15 minutes were under 10 % (a shared daemon has short spikes). It is never
//! stopped; when it ends at last, its connection closes as usual.
//!
//! One daemon runs one build at a time: a JOIN from the holder's own pid is the same build (a
//! second copy of the init script's class, 19 Nov) or the daemon's next build, so it shares the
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
pub const GATE_MAX_MS: u64 = 20 * 60 * 1000;
/// The key `mac-guard clean` joins with (clean.rs).
pub const CLEAN_KEY: &str = "mac-guard-clean";
/// A holder this many times over its estimate, idle for STALL_IDLE_MS, gives the slot on.
pub const STALL_OVER: u64 = 3;
pub const STALL_IDLE_PCT: f64 = 10.0;
pub const STALL_IDLE_MS: u64 = 15 * 60 * 1000;
/// Share of the readings in STALL_IDLE_MS that must be idle.
pub const STALL_IDLE_SHARE: f64 = 0.8;
/// A holder whose `gradlew` client has been gone this long gives the slot on (its connection
/// usually closes first, as the build ends).
pub const CLIENT_GONE_MS: u64 = 10 * 1000;

#[derive(Debug)]
pub struct Entry {
    pub id: u64,
    pub pid: i32,
    pub cls: u64,
    pub key: String,
    pub build: String,
    /// Estimated seconds in the slot.
    pub est: u64,
    /// When it joined, or took the slot (ms since 1970).
    pub since: u64,
    /// While it holds the slot: its CPU readings (when, idle), the last STALL_IDLE_MS of them.
    samples: std::collections::VecDeque<(u64, bool)>,
    /// When it took the slot's first reading.
    sampled_from: Option<u64>,
    /// The `gradlew` client that started it (None for an IDE build or when not found).
    pub client: Option<i32>,
    /// Since when that client has been gone.
    client_gone: Option<u64>,
    /// Where `GO` goes; None in tests.
    stream: Option<UnixStream>,
}

#[derive(Default)]
pub struct Queue {
    pub holder: Option<Entry>,
    pub waiting: Vec<Entry>,
    /// Holders that hung and gave the slot on; still running, never stopped.
    pub stalled: Vec<Entry>,
    /// Joins from the holder's own pid (the same daemon): they run at once, in the holder's slot.
    pub sharers: Vec<Entry>,
    next_id: u64,
    /// key -> seconds it held the slot, oldest first
    pub history: HashMap<String, Vec<u64>>,
    history_file: Option<PathBuf>,
    /// Why the free slot is not handed on (the memory gate), for the plan.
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

/// The gate on this Mac. MAC_GUARD_ROOM_FILE (tests) replaces the reading with a file's text:
/// empty or `ok` means room, anything else is the reason to wait.
pub fn room() -> Result<(), String> {
    match std::env::var_os("MAC_GUARD_ROOM_FILE") {
        Some(f) => match std::fs::read_to_string(f).unwrap_or_default().trim() {
            "" | "ok" => Ok(()),
            why => Err(why.to_string()),
        },
        None => room_in(&crate::guard::read_mac()),
    }
}

fn default_est(cls: u64) -> u64 {
    match cls {
        0..=2 => 600,
        3 => 240,
        _ => 300,
    }
}

/// Sort key of a waiting build at `now`.
fn rank(e: &Entry, now: u64) -> (u64, u64, u64, u64) {
    let aged = e
        .cls
        .saturating_sub(now.saturating_sub(e.since) / AGE_STEP_MS);
    (aged, e.est, e.since, e.id)
}

impl Queue {
    pub fn with_history(file: PathBuf) -> Queue {
        let mut q = Queue::default();
        if let Ok(text) = std::fs::read_to_string(&file) {
            for l in text.lines() {
                let mut f = l.split('\t');
                if let (Some(k), Some(s)) = (f.next(), f.next().and_then(|s| s.parse().ok())) {
                    q.history.entry(k.to_string()).or_default().push(s);
                }
            }
        }
        q.history_file = Some(file);
        q
    }

    /// Median of the last five runs of this build, if any.
    fn known(&self, key: &str) -> Option<u64> {
        let runs = self.history.get(key)?;
        let mut last: Vec<u64> = runs.iter().rev().take(5).copied().collect();
        last.sort();
        last.get(last.len() / 2).copied()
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
            key: key.to_string(),
            build: build.to_string(),
            est: known.unwrap_or(default_est(cls)),
            since: now,
            samples: Default::default(),
            sampled_from: None,
            client: None,
            client_gone: None,
            stream,
        };
        // the holder's own daemon: the same build, or its next one; never behind itself
        if pid > 0 && self.holder.as_ref().is_some_and(|h| h.pid == pid) {
            if let Some(s) = &mut e.stream {
                let _ = writeln!(s, "GO est={}", e.est);
            }
            self.sharers.push(e);
            return self.next_id;
        }
        self.waiting.push(e);
        self.next_id
    }

    /// Whether build `id` shares the holder's slot (it got `GO` at once).
    pub fn shares(&self, id: u64) -> bool {
        self.sharers.iter().any(|e| e.id == id)
    }

    /// Called every few seconds with the holder's CPU (None when it cannot be read). A holder
    /// STALL_OVER times over its estimate that stayed idle for STALL_IDLE_MS moves to `stalled`, so
    /// the next build can start. Returns the log line when that happens.
    pub fn check_stall(
        &mut self,
        now: u64,
        cpu: Option<f64>,
        client_alive: Option<bool>,
    ) -> Option<String> {
        let h = self.holder.as_mut()?;
        // its gradlew client ended, and the connection stayed open: nothing waits for this build
        match client_alive {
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
            .push_back((now, cpu.is_some_and(|c| c < STALL_IDLE_PCT)));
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
        let over = now.saturating_sub(h.since) > STALL_OVER * h.est * 1000;
        let idle = watched && idle_share >= STALL_IDLE_SHARE;
        if !(client_gone || over && idle) {
            return None;
        }
        let h = self.holder.take().unwrap();
        let why = if client_gone {
            "its gradlew client ended".to_string()
        } else {
            format!(
                "estimate {} min, idle {:.0} % of the last 15 min",
                h.est.div_ceil(60),
                idle_share * 100.0
            )
        };
        let msg = format!(
            "stalled build gave the slot on (not stopped): {} · pid {} · {} min in the slot, {why}",
            h.build,
            h.pid,
            now.saturating_sub(h.since) / 60_000,
        );
        self.stalled.push(h);
        // a build of the same daemon running in its slot takes it over
        if let Some(i) = self
            .sharers
            .iter()
            .position(|e| e.pid == self.stalled.last().unwrap().pid)
        {
            let mut e = self.sharers.remove(i);
            e.since = now;
            self.holder = Some(e);
        }
        Some(msg)
    }

    /// A connection closed: a waiting build left, or the holder ended (its time is recorded).
    pub fn leave(&mut self, id: u64, now: u64) {
        self.waiting.retain(|e| e.id != id);
        self.sharers.retain(|e| e.id != id);
        self.stalled.retain(|e| e.id != id); // a hung build ended at last: no history, its time says nothing
        if self.holder.as_ref().is_some_and(|h| h.id == id) {
            let h = self.holder.take().unwrap();
            let held = now.saturating_sub(h.since) / 1000;
            self.history.entry(h.key.clone()).or_default().push(held);
            if let Some(f) = &self.history_file
                && let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(f)
            {
                let _ = writeln!(file, "{}\t{held}\t{}", h.key, now / 1000);
            }
            // a build of the same daemon still running in its slot keeps the slot
            if let Some(i) = self.sharers.iter().position(|e| e.pid == h.pid) {
                let mut e = self.sharers.remove(i);
                e.since = now;
                self.holder = Some(e);
            }
        }
    }

    /// When the slot is free and the Mac has room (`room`), or a build waited GATE_MAX_MS, the
    /// head of the queue takes it. Returns the id that got `GO`.
    pub fn dispatch(&mut self, now: u64, room: Result<(), String>) -> Option<u64> {
        loop {
            if self.holder.is_some() || self.waiting.is_empty() {
                self.held_for = None;
                return None;
            }
            let gated = room.is_err()
                && self
                    .waiting
                    .iter()
                    .all(|e| now.saturating_sub(e.since) < GATE_MAX_MS);
            // `mac-guard clean` frees disk and builds nothing: low room must never hold it
            let clean = self.waiting.iter().any(|e| e.key == CLEAN_KEY);
            if gated && !clean {
                self.held_for = room.as_ref().err().cloned();
                return None;
            }
            self.held_for = None;
            self.waiting.sort_by_key(|e| rank(e, now));
            let at = if gated {
                self.waiting
                    .iter()
                    .position(|e| e.key == CLEAN_KEY)
                    .unwrap_or(0)
            } else {
                0
            };
            let mut e = self.waiting.remove(at);
            e.since = now;
            e.samples.clear();
            e.sampled_from = None;
            e.client_gone = None;
            let sent = match &mut e.stream {
                Some(s) => writeln!(s, "GO est={}", e.est).is_ok(),
                None => true,
            };
            if sent {
                let id = e.id;
                self.holder = Some(e);
                return Some(id);
            } // a build that left without us noticing yet: try the next one
        }
    }

    /// The plan as lines: who builds now and until when, then each waiting build with its start.
    pub fn plan(&self, now: u64) -> Vec<String> {
        let mut at = now;
        let mut lines = Vec::new();
        if let Some(h) = &self.holder {
            let end = h.since + h.est * 1000;
            at = end.max(now);
            // its gradlew client, when known: the slot is freed when that ends
            let client = h.client.map_or(String::new(), |c| format!(" · client {c}"));
            lines.push(if end > now {
                format!(
                    "Building: {} · pid {}{client} · ends ~{}",
                    h.build,
                    h.pid,
                    clock(end)
                )
            } else {
                format!(
                    "Building: {} · pid {}{client} · over its estimate",
                    h.build, h.pid
                )
            });
        }
        for s in &self.stalled {
            lines.push(format!(
                "Stalled: {} · pid {} · since {}, gave the slot on (not stopped)",
                s.build,
                s.pid,
                clock(s.since)
            ));
        }
        if let (Some(why), Some(oldest)) =
            (&self.held_for, self.waiting.iter().map(|e| e.since).min())
        {
            at = at.max(oldest + GATE_MAX_MS);
            lines.push(format!(
                "Waiting for room: {why} · starts anyway by ~{}",
                clock(oldest + GATE_MAX_MS)
            ));
        }
        let mut waiting: Vec<&Entry> = self.waiting.iter().collect();
        waiting.sort_by_key(|e| rank(e, now));
        for (i, e) in waiting.iter().enumerate() {
            lines.push(format!(
                "Next {}: {} · starts ~{} · ~{} min",
                i + 1,
                e.build,
                clock(at),
                e.est.div_ceil(60)
            ));
            at += e.est * 1000;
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
fn cpu_pct(pid: i32) -> Option<f64> {
    if pid <= 0 {
        return None;
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "%cpu=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// The process is still there.
fn alive(pid: i32) -> bool {
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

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

/// Serves the queue on `<dir>/q.sock` until the process ends.
/// `room` is the memory gate: [`room`] on this Mac, a fake in tests.
pub fn serve(
    dir: &Path,
    q: Arc<Mutex<Queue>>,
    room: fn() -> Result<(), String>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = socket_path(dir);
    let _ = std::fs::remove_file(&path); // left by an earlier run
    let listener = UnixListener::bind(&path)?;
    // the gate opens without a join or a leave, and a holder can hang: look again every few seconds
    let tick = q.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let r = room();
            let now = crate::guard::now_ms();
            let (pid, client) = tick
                .lock()
                .unwrap()
                .holder
                .as_ref()
                .map_or((None, None), |h| (Some(h.pid), h.client));
            // ps runs outside the lock
            let cpu = pid.and_then(cpu_pct);
            let client_alive = client.map(alive);
            let mut q = tick.lock().unwrap();
            if q.holder.as_ref().map(|h| h.pid) == pid
                && let Some(msg) = q.check_stall(now, cpu, client_alive)
            {
                crate::guard::log(&msg);
            }
            q.dispatch(now, r);
        }
    });
    for conn in listener.incoming().flatten() {
        let q = q.clone();
        std::thread::spawn(move || handle(conn, q, room));
    }
    Ok(())
}

fn handle(conn: UnixStream, q: Arc<Mutex<Queue>>, room: fn() -> Result<(), String>) {
    let Ok(mut out) = conn.try_clone() else {
        return;
    };
    let mut lines = BufReader::new(conn).lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    let now = crate::guard::now_ms();
    if first.trim() == "PLAN" {
        let plan = q.lock().unwrap().plan(now);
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
    if !first.starts_with("JOIN ") {
        return;
    }
    let f = fields(first.trim_end());
    let r = room();
    // its gradlew client, found before the lock (ps and lsof are slow)
    let client = f.get("dir").and_then(|d| client_in(&d.replace("%20", " ")));
    let id = {
        let mut q = q.lock().unwrap();
        let pos = q.waiting.len() + usize::from(q.holder.is_some());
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
        if q.shares(id) {
            // runs at once in its daemon's slot
        } else if pos > 0 {
            let ahead = q.holder.as_ref().map_or(String::new(), |h| h.build.clone());
            let _ = writeln!(out, "WAIT ahead={pos} holder={ahead}");
        } else if let Err(why) = &r {
            let _ = writeln!(out, "WAIT ahead=0 holder=low room ({why})");
        }
        q.dispatch(now, r);
        id
    };
    // the build keeps the connection open while it waits and while it holds the slot
    for l in lines {
        if l.is_err() {
            break;
        }
    }
    let r = room();
    let mut q = q.lock().unwrap();
    let now = crate::guard::now_ms();
    q.leave(id, now);
    q.dispatch(now, r);
}

/// Asks a running mac-guard for the plan.
pub fn ask_plan(dir: &Path) -> Option<String> {
    let mut s = UnixStream::connect(socket_path(dir)).ok()?;
    writeln!(s, "PLAN").ok()?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut s, &mut text).ok()?;
    Some(text.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_is_quick_then_class_then_estimate_then_arrival_and_nobody_waits_forever() {
        let mut q = Queue::default();
        q.history
            .insert("app|installDebug".into(), vec![80, 90, 100]);
        let now = 10_000_000;
        q.join(2, 1, "app|assembleRelease", "first", now, None);
        assert_eq!(
            q.dispatch(now, Ok(())),
            Some(1),
            "free slot: the first build goes at once"
        );
        q.join(4, 2, "lib|publish", "publish", now + 1, None);
        q.join(2, 3, "app|bundleRelease", "bundle", now + 2, None);
        q.join(3, 4, "app|installDebug", "install (90 s)", now + 3, None);
        assert_eq!(q.dispatch(now + 4, Ok(())), None, "the slot is held");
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
            q.dispatch(now + 60_000, Ok(()))
                .map(|_| q.holder.as_ref().unwrap().build.clone())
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
        q.dispatch(0, Ok(()));
        let b = q.join(2, 2, "b", "b: bundleRelease", 1, None);
        q.join(3, 3, "c", "c: installDebug", 2, None);
        q.leave(b, 3);
        let plan = q.plan(3);
        assert_eq!(plan.len(), 2);
        assert!(
            plan[0].starts_with("Building: a: assembleRelease · pid 1 · ends ~"),
            "{}",
            plan[0]
        );
        assert!(
            plan[1].starts_with("Next 1: c: installDebug · starts ~")
                && plan[1].ends_with("~4 min"),
            "{}",
            plan[1]
        );
    }

    #[test]
    fn the_gate_holds_a_free_slot_while_the_mac_is_short_and_gives_up_after_20_minutes() {
        let low = || Err::<(), _>("memory 25% free (needs 30%)".to_string());
        let mut q = Queue::default();
        q.join(2, 1, "app|assembleRelease", "release", 0, None);
        assert_eq!(
            q.dispatch(1_000, low()),
            None,
            "no room: the free slot is not handed on"
        );
        assert!(
            q.plan(1_000)[0]
                .starts_with("Waiting for room: memory 25% free (needs 30%) · starts anyway by ~")
        );
        assert_eq!(q.dispatch(2_000, Ok(())), Some(1), "room again: it starts");
        assert!(q.held_for.is_none() && !q.plan(2_000)[0].starts_with("Waiting"));
        // a running build is never touched by the gate: the next one only waits
        q.join(2, 2, "app|bundleRelease", "bundle", 3_000, None);
        q.leave(1, 4_000);
        assert_eq!(q.dispatch(4_000, low()), None);
        assert_eq!(
            q.dispatch(3_000 + GATE_MAX_MS - 1, low()),
            None,
            "19:59 waited: still held"
        );
        assert_eq!(
            q.dispatch(3_000 + GATE_MAX_MS, low()),
            Some(2),
            "20 min waited: starts anyway"
        );
    }

    #[test]
    fn a_clean_passes_the_gate_but_a_build_beside_it_still_waits() {
        let low = || Err::<(), _>("disk 4 GB free (needs 20 GB)".to_string());
        let mut q = Queue::default();
        q.join(2, 1, "app|assembleRelease", "release", 0, None);
        q.join(1, 2, CLEAN_KEY, "mac-guard clean", 1, None);
        assert_eq!(
            q.dispatch(2, low()),
            Some(2),
            "the clean goes: it frees the disk"
        );
        q.leave(2, 3);
        assert_eq!(q.dispatch(3, low()), None, "the build still waits for room");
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
        // 19 Nov: a Gradle daemon hung 9 h at 1-5 % CPU with a short spike every few minutes; one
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
        q.dispatch(0, Ok(()));
        let next = q.join(4, 8, "app|assembleDebug", "app: assembleDebug", 1, None);
        let min = 60_000;
        let spiky = |m: u64| if m % 6 == 5 { Some(25.0) } else { Some(2.0) }; // 1 in 6 busy
        let mut stalled = None;
        for m in 0..60 {
            if let Some(msg) = q.check_stall(m * min, spiky(m), None) {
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
            q.dispatch(m * min, Ok(())),
            Some(next),
            "the next build takes the slot"
        );
        assert!(
            q.plan(m * min)
                .iter()
                .any(|l| l.starts_with("Stalled: app: testDebugUnitTest · pid 7"))
        );
        // the hung build ends at last: it leaves the stalled list, no history, the new holder stays
        q.leave(1, 70 * min);
        assert!(q.stalled.is_empty() && q.history.is_empty());
        assert_eq!(q.holder.as_ref().map(|h| h.id), Some(next));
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
        q.dispatch(0, Ok(()));
        let min = 60_000;
        // busy one reading in three (a third over 10 %): never 80 % idle
        for m in 0..120 {
            let cpu = if m % 3 == 0 { Some(60.0) } else { Some(2.0) };
            assert_eq!(q.check_stall(m * min, cpu, Some(true)), None, "minute {m}");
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
        q.dispatch(0, Ok(()));
        for m in 0..60 {
            assert_eq!(q.check_stall(m * min, None, None), None);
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
        q.dispatch(0, Ok(()));
        q.holder.as_mut().unwrap().client = Some(2333);
        let next = q.join(4, 8, "app|assembleDebug", "app: assembleDebug", 1, None);
        let s = 1000;
        assert_eq!(
            q.check_stall(60 * s, Some(50.0), Some(true)),
            None,
            "client there"
        );
        assert_eq!(
            q.check_stall(63 * s, Some(50.0), Some(false)),
            None,
            "gone for a moment"
        );
        assert_eq!(
            q.check_stall(66 * s, Some(50.0), Some(true)),
            None,
            "back: the clock restarts"
        );
        assert_eq!(q.check_stall(69 * s, Some(50.0), Some(false)), None);
        let msg = q
            .check_stall(79 * s, Some(50.0), Some(false))
            .expect("client gone 10 s: the slot goes on, busy or not");
        assert!(msg.contains("gradlew client ended"), "{msg}");
        assert_eq!(q.dispatch(79 * s, Ok(())), Some(next));
    }

    #[test]
    fn a_join_from_the_holder_s_own_daemon_shares_its_slot_at_once() {
        // 19 Nov: a second copy of the init script's class in the same daemon joined again and
        // waited behind its own build, holding a lock its build needed: a deadlock for 9 h
        let mut q = Queue::default();
        let first = q.join(
            4,
            81584,
            "app|testDebugUnitTest",
            "app: testDebugUnitTest",
            0,
            None,
        );
        q.dispatch(0, Ok(()));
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
            !q.plan(2).iter().any(|l| l.contains("Next 2")),
            "{:?}",
            q.plan(2)
        );
        // the first connection closes (or leaked and the slot moved on): the sharer keeps the slot
        q.leave(first, 10_000);
        assert_eq!(q.holder.as_ref().map(|h| h.id), Some(again));
        assert_eq!(
            q.dispatch(10_000, Ok(())),
            None,
            "the other build still waits"
        );
        q.leave(again, 20_000);
        assert_eq!(q.dispatch(20_000, Ok(())), Some(other));
    }

    #[test]
    fn an_idle_holder_within_three_estimates_keeps_the_slot() {
        let mut q = Queue::default();
        q.history.insert("app|bundleRelease".into(), vec![1200]); // usually 20 min
        q.join(2, 7, "app|bundleRelease", "app: bundleRelease", 0, None);
        q.dispatch(0, Ok(()));
        let min = 60_000;
        for m in 0..60 {
            assert_eq!(
                q.check_stall(m * min, Some(0.0), None),
                None,
                "under 3 estimates: {m}"
            );
        }
        assert!(
            q.check_stall(61 * min, Some(0.0), None).is_some(),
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
        std::thread::spawn(move || serve(&d, q2, || Ok(())));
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
