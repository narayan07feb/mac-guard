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
//! it open for hours (18 Nov: 3 h). When the holder is 3 times over its estimate and has used under
//! 10 % CPU for 15 minutes, it moves to the stalled list and the next build takes the slot. It is
//! never stopped; when it ends at last, its connection closes as usual.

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
    /// While it holds the slot: since when its CPU has stayed under STALL_IDLE_PCT.
    idle_since: Option<u64>,
    /// Where `GO` goes; None in tests.
    stream: Option<UnixStream>,
}

#[derive(Default)]
pub struct Queue {
    pub holder: Option<Entry>,
    pub waiting: Vec<Entry>,
    /// Holders that hung and gave the slot on; still running, never stopped.
    pub stalled: Vec<Entry>,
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
        self.waiting.push(Entry {
            id: self.next_id,
            pid,
            cls,
            key: key.to_string(),
            build: build.to_string(),
            est: known.unwrap_or(default_est(cls)),
            since: now,
            idle_since: None,
            stream,
        });
        self.next_id
    }

    /// Called every few seconds with the holder's CPU (None when it cannot be read). A holder
    /// STALL_OVER times over its estimate that stayed idle for STALL_IDLE_MS moves to `stalled`, so
    /// the next build can start. Returns the log line when that happens.
    pub fn check_stall(&mut self, now: u64, cpu: Option<f64>) -> Option<String> {
        let h = self.holder.as_mut()?;
        match cpu {
            Some(c) if c < STALL_IDLE_PCT => {
                h.idle_since.get_or_insert(now);
            }
            _ => h.idle_since = None,
        }
        let over = now.saturating_sub(h.since) > STALL_OVER * h.est * 1000;
        let idle = h.idle_since.is_some_and(|s| now.saturating_sub(s) >= STALL_IDLE_MS);
        if !(over && idle) {
            return None;
        }
        let h = self.holder.take().unwrap();
        let msg = format!(
            "stalled build gave the slot on (not stopped): {} · pid {} · {} min in the slot, estimate {} min, idle {} min",
            h.build,
            h.pid,
            now.saturating_sub(h.since) / 60_000,
            h.est.div_ceil(60),
            now.saturating_sub(h.idle_since.unwrap_or(now)) / 60_000
        );
        self.stalled.push(h);
        Some(msg)
    }

    /// A connection closed: a waiting build left, or the holder ended (its time is recorded).
    pub fn leave(&mut self, id: u64, now: u64) {
        self.waiting.retain(|e| e.id != id);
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
            e.idle_since = None;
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
            lines.push(if end > now {
                format!(
                    "Building: {} · pid {} · ends ~{}",
                    h.build,
                    h.pid,
                    clock(end)
                )
            } else {
                format!("Building: {} · pid {} · over its estimate", h.build, h.pid)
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
            let pid = tick.lock().unwrap().holder.as_ref().map(|h| h.pid);
            let cpu = pid.and_then(cpu_pct); // ps runs outside the lock
            let mut q = tick.lock().unwrap();
            if q.holder.as_ref().map(|h| h.pid) == pid
                && let Some(msg) = q.check_stall(now, cpu)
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
        if pos > 0 {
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
    fn a_hung_holder_gives_the_slot_on_only_when_far_over_and_idle() {
        let mut q = Queue::default();
        q.join(4, 7, "app|testDebugUnitTest", "app: testDebugUnitTest", 0, None); // est 300 s
        q.dispatch(0, Ok(()));
        let next = q.join(4, 8, "app|assembleDebug", "app: assembleDebug", 1, None);
        let min = 60_000;
        // idle from the start, but not yet 3 times over its estimate (15 min)
        assert_eq!(q.check_stall(0, Some(1.0)), None);
        assert_eq!(q.check_stall(14 * min, Some(1.0)), None, "idle 14 min, 14 min held: not over");
        // busy again: the idle clock starts over
        assert_eq!(q.check_stall(16 * min, Some(80.0)), None, "busy: never stalled");
        assert_eq!(q.check_stall(17 * min, Some(2.0)), None);
        assert_eq!(q.check_stall(31 * min, Some(2.0)), None, "idle 14 min only");
        assert_eq!(q.check_stall(31 * min, None), None, "unreadable CPU counts as busy");
        assert_eq!(q.check_stall(32 * min, Some(2.0)), None, "the idle clock restarted at 32");
        let msg = q.check_stall(47 * min, Some(2.0)).expect("over and idle 15 min: stalled");
        assert!(msg.contains("app: testDebugUnitTest · pid 7") && msg.contains("not stopped"), "{msg}");
        assert!(q.holder.is_none() && q.stalled.len() == 1);
        assert_eq!(q.dispatch(47 * min, Ok(())), Some(next), "the next build takes the slot");
        assert!(q.plan(47 * min).iter().any(|l| l.starts_with("Stalled: app: testDebugUnitTest · pid 7")));
        // the hung build ends at last: it leaves the stalled list, no history, the new holder stays
        q.leave(1, 60 * min);
        assert!(q.stalled.is_empty() && q.history.is_empty());
        assert_eq!(q.holder.as_ref().map(|h| h.id), Some(next));
    }

    #[test]
    fn an_idle_holder_within_three_estimates_keeps_the_slot() {
        let mut q = Queue::default();
        q.history.insert("app|bundleRelease".into(), vec![1200]); // usually 20 min
        q.join(2, 7, "app|bundleRelease", "app: bundleRelease", 0, None);
        q.dispatch(0, Ok(()));
        let min = 60_000;
        assert_eq!(q.check_stall(0, Some(0.0)), None);
        assert_eq!(q.check_stall(59 * min, Some(0.0)), None, "idle 59 min but under 3 estimates");
        assert!(q.check_stall(61 * min, Some(0.0)).is_some(), "over 3 estimates and idle");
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
            writeln!(s, "JOIN cls=2 pid=1 key={name} build={name}").unwrap();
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
