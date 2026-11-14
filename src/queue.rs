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

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const QUICK_S: u64 = 120;
pub const AGE_STEP_MS: u64 = 15 * 60 * 1000;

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
    /// Where `GO` goes; None in tests.
    stream: Option<UnixStream>,
}

#[derive(Default)]
pub struct Queue {
    pub holder: Option<Entry>,
    pub waiting: Vec<Entry>,
    next_id: u64,
    /// key -> seconds it held the slot, oldest first
    pub history: HashMap<String, Vec<u64>>,
    history_file: Option<PathBuf>,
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
            stream,
        });
        self.next_id
    }

    /// A connection closed: a waiting build left, or the holder ended (its time is recorded).
    pub fn leave(&mut self, id: u64, now: u64) {
        self.waiting.retain(|e| e.id != id);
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

    /// When the slot is free, the head of the queue takes it. Returns the id that got `GO`.
    pub fn dispatch(&mut self, now: u64) -> Option<u64> {
        loop {
            if self.holder.is_some() || self.waiting.is_empty() {
                return None;
            }
            self.waiting.sort_by_key(|e| rank(e, now));
            let mut e = self.waiting.remove(0);
            e.since = now;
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
pub fn serve(dir: &Path, q: Arc<Mutex<Queue>>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = socket_path(dir);
    let _ = std::fs::remove_file(&path); // left by an earlier run
    let listener = UnixListener::bind(&path)?;
    for conn in listener.incoming().flatten() {
        let q = q.clone();
        std::thread::spawn(move || handle(conn, q));
    }
    Ok(())
}

fn handle(conn: UnixStream, q: Arc<Mutex<Queue>>) {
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
        }
        q.dispatch(now);
        id
    };
    // the build keeps the connection open while it waits and while it holds the slot
    for l in lines {
        if l.is_err() {
            break;
        }
    }
    let mut q = q.lock().unwrap();
    let now = crate::guard::now_ms();
    q.leave(id, now);
    q.dispatch(now);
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
            q.dispatch(now),
            Some(1),
            "free slot: the first build goes at once"
        );
        q.join(4, 2, "lib|publish", "publish", now + 1, None);
        q.join(2, 3, "app|bundleRelease", "bundle", now + 2, None);
        q.join(3, 4, "app|installDebug", "install (90 s)", now + 3, None);
        assert_eq!(q.dispatch(now + 4), None, "the slot is held");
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
            q.dispatch(now + 60_000)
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
        q.dispatch(0);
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
        std::thread::spawn(move || serve(&d, q2));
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
