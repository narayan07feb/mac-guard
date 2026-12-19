//! Memory log: who uses the memory, so a hang can be traced afterwards.
//!
//! One line per write in `~/.mac-guard/mem.tsv`: time, memory free %, swap used, disk free, wired
//! memory (GPU models such as Ollama sit here), then the top users grouped by app. Written every
//! minute while the gauge is amber or red, every 10 minutes when green, and at once when the
//! level gets worse. Kept under 2 MB (the older half moves to `mem.tsv.1`).

use crate::guard::{self, Level, Proc, Reading};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

const EVERY_OK_S: f64 = 600.0;
const EVERY_LOW_S: f64 = 60.0;
const MAX_BYTES: u64 = 2_000_000;
const TOP: usize = 10;

pub fn path() -> PathBuf {
    guard::home().join(".mac-guard/mem.tsv")
}

/// Whether to write now, given the last write (time, level).
pub fn due(level: Level, last: Option<(f64, Level)>, now: f64) -> bool {
    let Some((at, was)) = last else { return true };
    let every = if level == Level::Ok {
        EVERY_OK_S
    } else {
        EVERY_LOW_S
    };
    level > was || now - at >= every
}

/// The app a process belongs to: "Cursor" for its helpers, "claude" for every session.
pub fn group(p: &Proc) -> String {
    if p.is_claude() {
        return "claude".into();
    }
    if p.command.contains("GradleDaemon") || p.command.contains("GradleWorkerMain") {
        return "Gradle".into();
    }
    if p.command.contains("KotlinCompileDaemon") {
        return "Kotlin".into();
    }
    let c = &p.command;
    if let Some(i) = c.find(".app/") {
        return c[..i].rsplit('/').next().unwrap_or("app").to_string();
    }
    let first = c.split(' ').next().unwrap_or("");
    first.rsplit('/').next().unwrap_or(first).to_string()
}

/// Memory as Activity Monitor counts it (footprint, with compressed pages); RSS when the
/// process belongs to another user.
pub(crate) fn footprint_mb(p: &Proc) -> f64 {
    let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            p.pid,
            libc::RUSAGE_INFO_V4,
            (&mut ri as *mut libc::rusage_info_v4).cast(),
        )
    };
    if rc == 0 {
        ri.ri_phys_footprint as f64 / 1_048_576.0
    } else {
        p.rss_mb
    }
}

/// The top users by app, biggest first: (name, GB, process count).
pub fn top(procs: &[Proc], mb: impl Fn(&Proc) -> f64) -> Vec<(String, f64, usize)> {
    let mut by: HashMap<String, (f64, usize)> = HashMap::new();
    for p in procs {
        let e = by.entry(group(p)).or_default();
        e.0 += mb(p) / 1024.0;
        e.1 += 1;
    }
    let mut v: Vec<_> = by.into_iter().map(|(k, (gb, n))| (k, gb, n)).collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))); // ties by name: a fixed order
    v.truncate(TOP);
    v
}

fn wired_gb() -> f64 {
    let Ok(out) = Command::new("vm_stat").output() else {
        return 0.0;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let page: f64 = text
        .split("page size of ")
        .nth(1)
        .and_then(|s| s.split(' ').next()?.parse().ok())
        .unwrap_or(16384.0);
    text.lines()
        .find(|l| l.starts_with("Pages wired down"))
        .and_then(|l| {
            l.split(':')
                .nth(1)?
                .trim()
                .trim_end_matches('.')
                .parse::<f64>()
                .ok()
        })
        .map_or(0.0, |n| n * page / 1e9)
}

pub fn line(r: &Reading, procs: &[Proc], stamp: &str) -> String {
    let swap_used = guard::swap_files_mb().map_or(0.0, |(_, used)| used / 1024.0);
    let users: Vec<String> = top(procs, footprint_mb)
        .iter()
        .map(|(k, gb, n)| format!("{k}:{gb:.1}G/{n}"))
        .collect();
    format!(
        "{stamp}\t{:?}\tfree {}%\tswap used {swap_used:.1}G\tdisk {:.0}G\twired {:.1}G\t{}",
        r.level(),
        r.free_pct,
        r.disk_free_gb,
        wired_gb(),
        users.join(" ")
    )
}

/// An action the guard took for memory, as its own line (`<time>\tnote\t<text>`).
pub fn note(text: &str) {
    append(&format!("{}\tnote\t{text}", stamp()));
}

fn stamp() -> String {
    Command::new("date")
        .arg("+%F %T")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub fn write(r: &Reading, procs: &[Proc]) {
    append(&line(r, procs, &stamp()));
}

fn append(text: &str) {
    let p = path();
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(&p, p.with_extension("tsv.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        let _ = writeln!(f, "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: i32, rss_mb: f64, command: &str) -> Proc {
        Proc {
            pid,
            ppid: 1,
            cpu: 0.0,
            rss_mb,
            stopped: false,
            command: command.into(),
        }
    }

    #[test]
    fn groups_apps_sessions_and_builds() {
        let procs = [
            proc(1, 100.0, "/Applications/Cursor.app/Contents/MacOS/Cursor"),
            proc(
                2,
                300.0,
                "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper",
            ),
            proc(
                3,
                1024.0,
                "/x/java -cp gradle.jar org.gradle.launcher.daemon.bootstrap.GradleDaemon 8.14",
            ),
            proc(4, 512.0, "claude --resume"),
            proc(5, 512.0, "/Users/me/.local/bin/claude"),
            proc(6, 3072.0, "/opt/homebrew/llama-server --model m"),
        ];
        let t = top(&procs, |p| p.rss_mb);
        assert_eq!(t[0], ("llama-server".into(), 3.0, 1));
        assert_eq!(t[1].0, "Gradle");
        assert_eq!(t[2], ("claude".into(), 1.0, 2));
        assert_eq!(t[3], ("Cursor".into(), 400.0 / 1024.0, 2));
    }

    #[test]
    fn writes_more_often_when_low_and_at_once_when_worse() {
        assert!(due(Level::Ok, None, 0.0));
        assert!(!due(Level::Ok, Some((0.0, Level::Ok)), 599.0));
        assert!(due(Level::Ok, Some((0.0, Level::Ok)), 600.0));
        assert!(!due(Level::Warn, Some((0.0, Level::Warn)), 59.0));
        assert!(due(Level::Warn, Some((0.0, Level::Warn)), 60.0));
        assert!(due(Level::Critical, Some((0.0, Level::Warn)), 1.0));
    }

    #[test]
    fn swap_room_counts_free_disk_above_the_reserve() {
        assert_eq!(guard::swap_room_mb(0.0, 61.0), 51.0 * 1024.0);
        assert_eq!(guard::swap_room_mb(531.0, 2.6), 531.0);
    }
}
