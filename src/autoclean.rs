//! Auto clean: when the disk has under 30 GB free (swap grows on this disk; at most once in 6
//! hours, every 30 minutes under 20 GiB), and once a week anyway, it deletes rebuildable things
//! through the safe clean path (`clean::run`: the build queue at high priority, at most 10
//! minutes, then no busy Gradle daemon).
//!
//! The list, nothing else: the Gradle build cache (`caches/build-cache-1`, at most once in 6 hours, never beside a
//! working Gradle daemon), old top-level
//! transform caches, wrapper dists of Gradle versions no wrapper on disk and no running Gradle
//! uses and unused 14+ days, browser disk caches (only while that browser is closed), Xcode DerivedData (not while Xcode runs), `build/` folders of the
//! ForgeByte game repos (not changed in 2 h), ci-local temp copies, and (see `diskcare`) tool
//! caches, `build/` and `.gradle/` of projects untouched 7+ days, and idle worktrees that pass
//! every check. Never `~/.gradle` itself, `modules-2` (jars a running build reads) or a
//! version's own `caches/<version>`. Low memory
//! never triggers it: deleting files frees no memory.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

pub const DISK_GB: f64 = 30.0;
pub const EVERY_S: u64 = 6 * 3600;
/// Once a week even with room: old caches and idle projects add up.
pub const WEEK_S: u64 = 7 * 86400;
const CACHE_ENTRY_DAYS: u64 = 7;
const VERSION_IDLE_DAYS: u64 = 14;
/// Under this much free disk the 6-hour wait is skipped: swap and builds need room
/// now. A run still waits URGENT_GAP_S after the last one, so a disk with nothing left to clean is not
/// cleaned again and again.
pub const URGENT_GB: f64 = 21.47; // 20 GiB: swap grows on this disk, so clean every 30 min below it
pub const URGENT_GAP_S: u64 = 30 * 60;
/// (the browser's main binary, its disk cache under the home folder).
const BROWSER_CACHES: &[(&str, &str)] = &[
    (
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Library/Caches/Google/Chrome",
    ),
    (
        "Dia.app/Contents/MacOS/Dia",
        "Library/Caches/company.thebrowser.dia",
    ),
    (
        "Firefox.app/Contents/MacOS/firefox",
        "Library/Caches/Firefox",
    ),
    (
        "Safari.app/Contents/MacOS/Safari",
        "Library/Caches/com.apple.Safari",
    ),
];
/// A browser's disk cache, only while that browser is closed (never its profile).
fn browser_caches(home: &Path, runs: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    BROWSER_CACHES
        .iter()
        .filter(|(app, _)| !runs(app))
        .map(|(_, cache)| home.join(cache))
        .filter(|d| d.is_dir())
        .collect()
}

const RECENT: Duration = Duration::from_secs(2 * 3600);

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
    let mut out = Vec::new();
    let used = versions_in_use(&[
        home.join("Documents/code"),
        home.join("Documents/ForgeByte"),
    ]);
    let unused = |n: &str, dir: &Path| {
        version_may_go(n, &used, || {
            crate::diskcare::touched_within(dir, VERSION_IDLE_DAYS)
        })
    };
    if let Ok(rd) = std::fs::read_dir(&caches) {
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        // never a version's own cache (`caches/<version>`): builds of that version read it
        for n in names {
            if n.starts_with("transforms-") {
                out.push(caches.join(n));
            }
        }
    }
    // wrapper dists: gradle-<version>-bin|all
    let dists = home.join(".gradle/wrapper/dists");
    for d in sorted_dirs(&dists) {
        let n = d
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(v) = n.strip_prefix("gradle-").and_then(|r| r.split('-').next())
            && unused(v, &d)
        {
            out.push(d);
        }
    }
    let procs = crate::guard::processes();
    let runs = |app: &str| procs.iter().any(|p| p.command.contains(app));
    out.extend(browser_caches(home, &runs));
    // Xcode rebuilds DerivedData (not while it runs)
    if !runs("Xcode.app/Contents/MacOS/Xcode") {
        out.extend(sorted_dirs(
            &home.join("Library/Developer/Xcode/DerivedData"),
        ));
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
    // build/ and .gradle/ of any project untouched for 7+ days with no build in it
    let used = crate::diskcare::InUse::now();
    for p in crate::diskcare::projects(&crate::diskcare::roots(home)) {
        if crate::diskcare::project_kept(&p, &used).is_none() {
            out.extend(crate::diskcare::outputs(&p));
        }
    }
    out.sort();
    out.dedup();
    out.into_iter()
        .filter(|p| p.exists() && safe(p, home).is_ok())
        // a cache is written by every build (the queue and quiet-daemon wait protect it); a build/
        // folder or ci copy changed in the last 2 h may still hold an APK about to be installed
        .filter(|p| p.starts_with(&caches) || !recent(p, now))
        .collect()
}

/// A Gradle version's cache or wrapper dist may go: no wrapper on disk and no running Gradle
/// uses it, and it was not used for 14+ days.
fn version_may_go(n: &str, used: &[String], recently_used: impl Fn() -> bool) -> bool {
    is_version(n) && !used.iter().any(|u| u == n) && !recently_used()
}

fn sorted_dirs(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Gradle build-cache entries older than 7 days (deleted one by one after the quiet wait).
pub fn old_cache_entries(home: &Path) -> Vec<PathBuf> {
    find(&[
        &home.join(".gradle/caches/build-cache-1").to_string_lossy(),
        "-type",
        "f",
        "-mtime",
        &format!("+{CACHE_ENTRY_DAYS}"),
    ])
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
    let in_roots = crate::diskcare::roots(home)
        .iter()
        .any(|r| p.starts_with(r) && p.components().count() > r.components().count() + 1);
    let ok = (p.parent() == Some(&caches)
        && (name == "build-cache-1" || name.starts_with("transforms-") || is_version(&name)))
        || (p.parent() == Some(&home.join(".gradle/wrapper/dists")) && name.starts_with("gradle-"))
        || p.parent() == Some(&home.join("Library/Developer/Xcode/DerivedData"))
        || (in_roots && (name == "build" || name == ".gradle"))
        || (p.starts_with(&tmp) && name.starts_with("ci-") && p.is_dir());
    if ok {
        Ok(())
    } else {
        Err(format!("{} is not on the auto clean list", p.display()))
    }
}

/// Worktrees that pass every check (to remove) and the kept ones with their reason.
pub fn worktree_plan(home: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let used = crate::diskcare::InUse::now();
    let mut go = Vec::new();
    let mut kept = Vec::new();
    for w in crate::diskcare::worktrees(home) {
        match crate::diskcare::worktree_kept(&w, &used) {
            None => go.push(w),
            Some(why) => kept.push(format!(
                "kept: {} ({why})",
                w.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            )),
        }
    }
    (go, kept)
}

static IDLE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The menu's disk lines ("Disk: freed X today", "kept: <why>"), from the last look.
pub fn idle_lines() -> Vec<String> {
    IDLE.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Looks at the worktrees now and every 30 minutes (it runs git in each, so not every tick).
pub fn list_idle_worktrees() {
    loop {
        let mut found = vec![format!(
            "Disk: freed {:.1} GB today",
            crate::diskcare::freed_today() as f64 / 1024.0
        )];
        found.extend(worktree_plan(&home()).1);
        if let Ok(mut v) = IDLE.lock() {
            *v = found;
        }
        std::thread::sleep(Duration::from_secs(30 * 60));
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
    // clean halfway (seen once: the restart ended it before it deleted anything)
    use std::os::unix::process::CommandExt;
    match std::env::current_exe()
        .map(|exe| Command::new(exe).arg("autoclean").process_group(0).spawn())
    {
        Ok(Ok(mut child)) => {
            crate::guard::log(&format!(
                "auto clean started (disk under {DISK_GB} GB free, or the weekly run)"
            ));
            std::thread::spawn(move || child.wait()); // reap it when it ends
        }
        _ => crate::guard::log("auto clean could not start"),
    }
}

fn stamp() -> PathBuf {
    crate::guard::slot_dir().join("autoclean.last")
}

fn cache_stamp() -> PathBuf {
    crate::guard::slot_dir().join("build-cache.last")
}

/// The whole Gradle build cache goes at most once in 6 hours, and only with no Gradle daemon
/// working, so builds are not left uncached by every 30-minute run.
pub fn build_cache_due(now_s: u64, last_s: Option<u64>, gradle_busy: bool) -> bool {
    !gradle_busy && last_s.is_none_or(|l| now_s.saturating_sub(l) >= EVERY_S)
}

/// Whether the guard should start an auto clean now.
pub fn due(disk_free_gb: f64, now_s: u64, last_s: Option<u64>) -> bool {
    let since = last_s.map(|l| now_s.saturating_sub(l));
    let gap = if disk_free_gb < URGENT_GB {
        URGENT_GAP_S
    } else {
        EVERY_S
    };
    since.is_none_or(|s| s >= WEEK_S) || (disk_free_gb < DISK_GB && since.is_none_or(|s| s >= gap))
}

pub fn last_run() -> Option<u64> {
    std::fs::read_to_string(stamp()).ok()?.trim().parse().ok()
}

/// `mac-guard autoclean [--dry-run]`
pub fn run(args: &[String]) -> i32 {
    let home = home();
    let mut list = targets(&home, SystemTime::now());
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let cache = home.join(".gradle/caches/build-cache-1");
    let busy = crate::guard::processes()
        .iter()
        .any(|p| p.is_daemon() && p.cpu >= crate::guard::BUSY_CPU);
    let last = std::fs::read_to_string(cache_stamp())
        .ok()
        .and_then(|t| t.trim().parse().ok());
    let with_cache = cache.is_dir() && build_cache_due(now, last, busy);
    if with_cache {
        list.push(cache);
    }
    let entries = old_cache_entries(&home);
    let (worktrees, kept) = worktree_plan(&home);
    if args.iter().any(|a| a == "--dry-run") {
        let mut total = 0;
        for c in crate::diskcare::tool_cleans(&home) {
            println!("   ? MB  {}", c.name);
        }
        let entry_mb: u64 = entries
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len() / 1_048_576)
            .sum();
        total += entry_mb;
        println!(
            "{entry_mb:>6} MB  {} Gradle build-cache entries older than {CACHE_ENTRY_DAYS} days",
            entries.len()
        );
        for p in list.iter().chain(&worktrees) {
            let mb = crate::clean::size_mb(p);
            total += mb;
            let what = if worktrees.contains(p) {
                "  (worktree: git worktree remove, branch kept)"
            } else {
                ""
            };
            println!("{mb:>6} MB  {}{what}", p.display());
        }
        println!("{total:>6} MB  in all (dry run: nothing deleted)");
        for k in kept {
            println!("{k}");
        }
        return 0;
    }
    let _ = std::fs::write(stamp(), now.to_string());
    if with_cache {
        let _ = std::fs::write(cache_stamp(), now.to_string());
    }
    crate::diskcare::run_tool_cleans(&home);
    let mut code = 0;
    if !list.is_empty() {
        crate::guard::log(&format!("auto clean: deleting {} paths", list.len()));
        let paths: Vec<String> = list.iter().map(|p| p.display().to_string()).collect();
        // a hung build may hold the queue for hours: wait for a turn only so long
        code = crate::clean::run_waiting(&paths, Some(crate::clean::AUTO_QUEUE_WAIT));
    } else {
        crate::clean::wait_quiet();
    }
    // build-cache entries older than a week: no build has used them since
    let mut freed = 0;
    for p in &entries {
        let len = std::fs::metadata(p).map_or(0, |m| m.len());
        if std::fs::remove_file(p).is_ok() {
            freed += len;
        }
    }
    let mb = freed / 1_048_576;
    crate::diskcare::record_freed(mb, "Gradle build-cache entries");
    crate::guard::log(&format!(
        "auto clean: {} build-cache entries older than {CACHE_ENTRY_DAYS} days · freed {mb} MB",
        entries.len()
    ));
    // worktrees: every check again right before, then git worktree remove (branch kept)
    let used = crate::diskcare::InUse::now();
    for w in worktrees {
        if let Some(why) = crate::diskcare::worktree_kept(&w, &used) {
            crate::guard::log(&format!("auto clean: kept {} ({why})", w.display()));
            continue;
        }
        let mb = crate::clean::size_mb(&w);
        match crate::diskcare::remove_worktree(&w) {
            Ok(()) => {
                crate::diskcare::record_freed(mb, &w.display().to_string());
                crate::guard::log(&format!(
                    "auto clean: removed worktree {} (branch kept) · freed {mb} MB",
                    w.display()
                ));
            }
            Err(e) => crate::guard::log(&format!("auto clean: kept {} (git: {e})", w.display())),
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_go_but_never_a_version_cache_a_tool_cache_or_an_open_browser_s() {
        let home = std::env::temp_dir().join(format!("mg-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for d in [
            ".gradle/caches/9.5.1",
            ".gradle/caches/modules-2",
            ".gradle/caches/build-cache-1",
            ".gradle/caches/transforms-4",
            ".cache/some-tool",
            "Library/Caches/Google/Chrome",
            "Library/Caches/Firefox",
        ] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        let got = targets(&home, SystemTime::now());
        let has = |d: &str| got.contains(&home.join(d));
        assert!(has(".gradle/caches/transforms-4"));
        assert!(
            !has(".gradle/caches/build-cache-1"),
            "it has its own 6 h gap"
        );
        assert!(!has(".gradle/caches/9.5.1") && !has(".gradle/caches/modules-2"));
        assert!(
            !got.iter().any(|p| p.starts_with(home.join(".cache"))),
            "nothing under ~/.cache: {got:?}"
        );
        let open = |app: &str| app.contains("Google Chrome");
        assert_eq!(
            browser_caches(&home, &open),
            [home.join("Library/Caches/Firefox")],
            "Chrome runs: its cache stays"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_build_cache_goes_once_in_6_hours_and_never_beside_a_working_gradle() {
        assert!(build_cache_due(100_000, None, false));
        assert!(!build_cache_due(100_000, None, true), "Gradle works");
        assert!(!build_cache_due(
            100_000,
            Some(100_000 - EVERY_S + 1),
            false
        ));
        assert!(build_cache_due(100_000, Some(100_000 - EVERY_S), false));
    }

    #[test]
    fn it_runs_on_low_disk_every_6_hours_or_every_30_minutes_under_20_gib() {
        assert!(due(29.0, 100_000, None), "under 30 GB: clean");
        assert!(
            !due(30.0, 100_000, Some(100_000 - 3600)),
            "30 GB free: not low"
        );
        assert!(
            due(80.0, WEEK_S + 1, Some(1)),
            "a week since the last run: it runs anyway"
        );
        assert!(!due(80.0, WEEK_S, Some(1)));
        assert!(
            !due(25.0, 100_000, Some(100_000 - EVERY_S + 1)),
            "ran under 6 h ago"
        );
        assert!(due(25.0, 100_000, Some(100_000 - EVERY_S)));
        assert!(
            !due(21.5, 100_000, Some(100_000 - 3600)),
            "just above 20 GiB: still the 6-hour wait"
        );
        assert!(
            due(21.4, 100_000, Some(100_000 - URGENT_GAP_S)),
            "under 20 GiB: 30 minutes after the last run is enough"
        );
        assert!(
            !due(10.0, 100_000, Some(100_000 - URGENT_GAP_S + 1)),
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
            "/Users/n/Documents/code/work-app-wt-1/app/build",
            "/Users/n/Documents/code/work-app-wt-1/.gradle",
            "/Users/n/.gradle/wrapper/dists/gradle-8.9-bin",
            "/Users/n/Library/Developer/Xcode/DerivedData/App-abc",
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
            "/Users/n/Documents/code/build",
            "/Users/n/Documents/code/work-app-wt-1",
            "/Users/n/Documents/code/work-app-wt-1/app/src",
            "/Users/n/.gradle/wrapper/dists",
            "/Users/n/Library/Developer/Xcode",
            "/Users/n/Documents/Proj/build",
        ] {
            assert!(safe(Path::new(no), h).is_err(), "{no}");
        }
        // a ci copy must be a folder that exists under TMPDIR (logs stay)
        assert!(safe(&tmp.join("tmp.X/ci-game1-1234567.log"), h).is_err());
    }

    #[test]
    fn a_gradle_cache_in_use_or_used_lately_is_kept() {
        let used = vec!["8.12.1".to_string()];
        assert!(
            !version_may_go("8.12.1", &used, || false),
            "a wrapper or running Gradle uses it"
        );
        assert!(
            !version_may_go("8.9", &used, || true),
            "used in the last 14 days"
        );
        assert!(version_may_go("8.9", &used, || false));
        assert!(
            !version_may_go("modules-2", &used, || false),
            "not a version folder"
        );
    }

    #[test]
    fn wrapper_versions_are_read() {
        let t = "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.12.1-bin.zip\n";
        assert_eq!(wrapper_version(t).as_deref(), Some("8.12.1"));
        assert!(is_version("9.5.1") && !is_version("modules-2") && !is_version("journal-1"));
    }
}
