//! Auto clean on low disk (owner 2026-11-15): when the disk has under 20 GB free, at most once in
//! 6 hours, delete a fixed list of rebuildable things through the safe clean path
//! (`clean::run`: the build queue at high priority, at most 10 minutes, then no busy Gradle
//! daemon).
//!
//! The list, nothing else: the Gradle build cache, old top-level transform caches, caches of
//! Gradle versions no repo's wrapper uses (and no running Gradle uses), `build/` folders of the
//! ForgeByte game repos, and ci-local temp copies. Never `~/.gradle` itself, `modules-2` (jars a
//! running build reads) or a worktree: worktrees are only listed (clean, idle 7+ days) for the
//! owner to delete by hand. Low memory never triggers it: deleting files frees no memory.
//! A build/ folder or ci copy changed in the last 2 hours is skipped (an APK may be about to be
//! installed); caches are written by every build, so for them the quiet-daemon wait is the guard.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

pub const DISK_GB: f64 = 20.0;
pub const EVERY_S: u64 = 6 * 3600;
/// Under this much free disk the 6-hour wait is skipped (owner 2026-11-16): swap and builds need room
/// now. A run still waits URGENT_GAP_S after the last one, so a disk with nothing left to clean is not
/// cleaned again and again.
pub const URGENT_GB: f64 = 8.0;
pub const URGENT_GAP_S: u64 = 30 * 60;
const RECENT: Duration = Duration::from_secs(2 * 3600);
const IDLE_DAYS: u64 = 7;

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

fn find(args: &[&str]) -> Vec<PathBuf> {
    Command::new("find")
        .args(args)
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

fn recent(p: &Path, now: SystemTime) -> bool {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .is_ok_and(|t| now.duration_since(t).unwrap_or_default() < RECENT)
}

/// The Gradle versions in use: every repo's wrapper under `roots`, and every running Gradle.
fn versions_in_use(roots: &[PathBuf]) -> Vec<String> {
    let mut args: Vec<&str> = roots.iter().filter_map(|r| r.to_str()).collect();
    args.extend([
        "-maxdepth",
        "9",
        "(",
        "-name",
        "node_modules",
        "-o",
        "-name",
        "build",
        "-o",
        "-name",
        ".git",
        ")",
        "-prune",
        "-o",
        "-path",
        "*/gradle/wrapper/gradle-wrapper.properties",
        "-print",
    ]);
    let mut v: Vec<String> = find(&args)
        .iter()
        .filter_map(|f| std::fs::read_to_string(f).ok())
        .filter_map(|t| wrapper_version(&t))
        .collect();
    for p in crate::guard::processes() {
        if let Some(i) = p.command.find("gradle-") {
            let rest = &p.command[i + 7..];
            let ver: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            v.push(ver.trim_end_matches('.').to_string());
        }
    }
    v.sort();
    v.dedup();
    v
}

/// `distributionUrl=.../gradle-8.12.1-bin.zip` -> `8.12.1`
fn wrapper_version(text: &str) -> Option<String> {
    let url = text.lines().find(|l| l.starts_with("distributionUrl"))?;
    let rest = &url[url.find("gradle-")? + 7..];
    Some(rest.split('-').next()?.to_string())
}

fn is_version(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_digit() || c == '.') && name.contains('.')
}

/// What auto clean deletes now, in the fixed list's order.
pub fn targets(home: &Path, now: SystemTime) -> Vec<PathBuf> {
    let caches = home.join(".gradle/caches");
    let mut out = vec![caches.join("build-cache-1")];
    let used = versions_in_use(&[
        home.join("Documents/code"),
        home.join("Documents/ForgeByte"),
    ]);
    if let Ok(rd) = std::fs::read_dir(&caches) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            if n.starts_with("transforms-") || (is_version(&n) && !used.contains(&n)) {
                out.push(caches.join(n));
            }
        }
    }
    // build/ next to a build.gradle(.kts), in each game repo (a folder with .git)
    let games = home.join("Documents/ForgeByte/games");
    if let Ok(rd) = std::fs::read_dir(&games) {
        let mut repos: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".git").exists())
            .collect();
        repos.sort();
        for r in repos {
            let mut builds: Vec<PathBuf> = find(&[
                &r.to_string_lossy(),
                "(",
                "-name",
                "node_modules",
                "-o",
                "-name",
                ".git",
                "-o",
                "-name",
                "dist",
                ")",
                "-prune",
                "-o",
                "-type",
                "d",
                "-name",
                "build",
                "-print",
                "-prune",
            ])
            .into_iter()
            .filter(|b| b.file_name().is_some_and(|n| n == "build"))
            .filter(|b| {
                let d = b.parent().unwrap_or(b);
                d.join("build.gradle").exists() || d.join("build.gradle.kts").exists()
            })
            .collect();
            builds.sort();
            out.extend(builds);
        }
    }
    // ci-local.sh copies: $TMPDIR/tmp.XXXX/ci-<game>-<sha> folders (its logs stay)
    let tmp = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
    let mut ci: Vec<PathBuf> = find(&[
        &tmp,
        "-mindepth",
        "2",
        "-maxdepth",
        "2",
        "-type",
        "d",
        "-path",
        "*/tmp.*/ci-*",
    ]);
    ci.sort();
    out.extend(ci);
    out.into_iter()
        .filter(|p| p.exists() && safe(p, home).is_ok())
        // a cache is written by every build (the queue and quiet-daemon wait protect it); a build/
        // folder or ci copy changed in the last 2 h may still hold an APK about to be installed
        .filter(|p| p.starts_with(&caches) || !recent(p, now))
        .collect()
}

/// The fixed allowlist, checked again on every path: never `~/.gradle`, `modules-2` or a repo.
pub fn safe(p: &Path, home: &Path) -> Result<(), String> {
    crate::clean::allowed(p, home)?;
    let caches = home.join(".gradle/caches");
    let tmp = PathBuf::from(std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()));
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ok = (p.parent() == Some(&caches)
        && (name == "build-cache-1" || name.starts_with("transforms-") || is_version(&name)))
        || (p.starts_with(home.join("Documents/ForgeByte/games")) && name == "build")
        || (p.starts_with(&tmp) && name.starts_with("ci-") && p.is_dir());
    if ok {
        Ok(())
    } else {
        Err(format!("{} is not on the auto clean list", p.display()))
    }
}

/// Clean worktrees not used for 7+ days, for the menu (the owner deletes them by hand).
pub fn idle_worktrees(home: &Path) -> Vec<String> {
    let roots = [
        home.join("Documents/code"),
        home.join("Documents/code/work-sdk"),
        home.join("Documents/ForgeByte"),
        home.join("Documents/ForgeByte/games"),
        home.join(".cache/myapp-release"),
    ];
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut out = Vec::new();
    for r in roots {
        let Ok(rd) = std::fs::read_dir(&r) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(".git").is_file())
            .collect();
        dirs.sort();
        for d in dirs {
            let git = |a: &[&str]| {
                Command::new("git")
                    .arg("--no-optional-locks")
                    .arg("-C")
                    .arg(&d)
                    .args(a)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            };
            let Some(st) = git(&["status", "--porcelain"]) else {
                continue;
            };
            let last: u64 = git(&["log", "-g", "-1", "--format=%ct"])
                .and_then(|s| s.parse().ok())
                .unwrap_or(now);
            let days = now.saturating_sub(last) / 86400;
            if st.is_empty() && days >= IDLE_DAYS {
                let shown = d
                    .strip_prefix(home)
                    .map_or(d.display().to_string(), |r| format!("~/{}", r.display()));
                out.push(format!("Idle worktree ({days} d, clean): {shown}"));
            }
        }
    }
    out
}

static IDLE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The menu's idle worktree lines, from the last look.
pub fn idle_lines() -> Vec<String> {
    IDLE.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Looks for idle worktrees now and every 6 hours (it runs git in each, so not every tick).
pub fn list_idle_worktrees() {
    loop {
        let found = idle_worktrees(&home());
        if let Ok(mut v) = IDLE.lock() {
            *v = found;
        }
        std::thread::sleep(Duration::from_secs(EVERY_S));
    }
}

/// Starts `mac-guard autoclean` on its own: it waits for the build queue and quiet daemons, and
/// the guard must keep running meanwhile.
pub fn start() {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = std::fs::write(stamp(), now.to_string()); // once per 6 h, even if it fails to start
    // its own process group: a mac-guard restart (launchd stops the job's group) must not kill a
    // clean halfway (seen 17:44: the restart ended it before it deleted anything)
    use std::os::unix::process::CommandExt;
    match std::env::current_exe()
        .map(|exe| Command::new(exe).arg("autoclean").process_group(0).spawn())
    {
        Ok(Ok(mut child)) => {
            crate::guard::log("auto clean started: disk under 20 GB free");
            std::thread::spawn(move || child.wait()); // reap it when it ends
        }
        _ => crate::guard::log("auto clean could not start"),
    }
}

fn stamp() -> PathBuf {
    crate::guard::slot_dir().join("autoclean.last")
}

/// Whether the guard should start an auto clean now.
pub fn due(disk_free_gb: f64, now_s: u64, last_s: Option<u64>) -> bool {
    let since = last_s.map(|l| now_s.saturating_sub(l));
    let gap = if disk_free_gb < URGENT_GB {
        URGENT_GAP_S
    } else {
        EVERY_S
    };
    disk_free_gb < DISK_GB && since.is_none_or(|s| s >= gap)
}

pub fn last_run() -> Option<u64> {
    std::fs::read_to_string(stamp()).ok()?.trim().parse().ok()
}

/// `mac-guard autoclean [--dry-run]`
pub fn run(args: &[String]) -> i32 {
    let home = home();
    let list = targets(&home, SystemTime::now());
    if args.iter().any(|a| a == "--dry-run") {
        let mut total = 0;
        for p in &list {
            let mb = crate::clean::size_mb(p);
            total += mb;
            println!("{mb:>6} MB  {}", p.display());
        }
        println!("{total:>6} MB  in all (dry run: nothing deleted)");
        for w in idle_worktrees(&home) {
            println!("{w}  (listed only, never deleted)");
        }
        return 0;
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = std::fs::write(stamp(), now.to_string());
    if list.is_empty() {
        crate::guard::log("auto clean: nothing on the list to delete");
        return 0;
    }
    crate::guard::log(&format!(
        "auto clean: disk low, deleting {} paths",
        list.len()
    ));
    let paths: Vec<String> = list.iter().map(|p| p.display().to_string()).collect();
    // a hung build may hold the queue for hours: wait for a turn only so long
    crate::clean::run_waiting(&paths, Some(crate::clean::AUTO_QUEUE_WAIT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_runs_on_low_disk_every_6_hours_or_every_30_minutes_under_8_gb() {
        assert!(due(19.0, 100_000, None));
        assert!(!due(20.0, 100_000, None), "20 GB free: not low");
        assert!(
            !due(12.0, 100_000, Some(100_000 - EVERY_S + 1)),
            "ran under 6 h ago"
        );
        assert!(due(10.0, 100_000, Some(100_000 - EVERY_S)));
        assert!(
            !due(10.0, 100_000, Some(100_000 - 3600)),
            "10 GB: still the 6-hour wait"
        );
        assert!(
            due(7.9, 100_000, Some(100_000 - URGENT_GAP_S)),
            "under 8 GB: 30 minutes after the last run is enough"
        );
        assert!(
            !due(7.9, 100_000, Some(100_000 - URGENT_GAP_S + 1)),
            "but not sooner"
        );
    }

    #[test]
    fn only_the_fixed_list_is_safe() {
        let h = Path::new("/Users/n");
        let tmp = PathBuf::from(std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()));
        for ok in [
            "/Users/n/.gradle/caches/build-cache-1",
            "/Users/n/.gradle/caches/transforms-3",
            "/Users/n/.gradle/caches/8.10",
            "/Users/n/Documents/ForgeByte/games/game1/androidApp/build",
        ] {
            assert!(safe(Path::new(ok), h).is_ok(), "{ok}");
        }
        for no in [
            "/Users/n/.gradle",
            "/Users/n/.gradle/caches",
            "/Users/n/.gradle/caches/modules-2",
            "/Users/n/.gradle/caches/jars-9",
            "/Users/n/.gradle/caches/8.10/x",
            "/Users/n/Documents/ForgeByte/games/game1",
            "/Users/n/Documents/ForgeByte/games/game1/src",
            "/Users/n/Documents/code/work-app/app/build",
            "/Users/n/Documents/Proj/build",
        ] {
            assert!(safe(Path::new(no), h).is_err(), "{no}");
        }
        // a ci copy must be a folder that exists under TMPDIR (logs stay)
        assert!(safe(&tmp.join("tmp.X/ci-game1-1234567.log"), h).is_err());
    }

    #[test]
    fn wrapper_versions_are_read() {
        let t = "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.12.1-bin.zip\n";
        assert_eq!(wrapper_version(t).as_deref(), Some("8.12.1"));
        assert!(is_version("9.5.1") && !is_version("modules-2") && !is_version("journal-1"));
    }
}
