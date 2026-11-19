//! `mac-guard clean <paths>`: deletes build output and caches without breaking a running build.
//!
//! It joins the build queue at high priority (so heavy builds wait while it cleans and it waits
//! while one runs), then waits until no Gradle daemon is busy, then deletes. A build that reads a cache file while it is deleted fails (seen with
//! a-library-jvm during a release build), so nothing is deleted under a working build.

use crate::guard;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Paths it may delete: inside the home folder and at least two folders down
/// (`~/.gradle/caches/modules-2`, `~/code/app/build`), never `~`, `~/.gradle` or `~/Documents`.
pub fn allowed(path: &Path, home: &Path) -> Result<(), String> {
    let rel = path
        .strip_prefix(home)
        .map_err(|_| format!("{} is outside the home folder", path.display()))?;
    if rel.components().count() < 2 || rel.components().any(|c| c.as_os_str() == "..") {
        return Err(format!("{} is too wide to delete", path.display()));
    }
    Ok(())
}

pub fn size_mb(p: &Path) -> u64 {
    std::process::Command::new("du")
        .args(["-sk", &p.to_string_lossy()])
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .map_or(0, |k: u64| k / 1024)
}

pub fn run(args: &[String]) -> i32 {
    run_waiting(args, None)
}

/// Auto clean waits for its turn in the build queue at most this long: a holder that hangs for
/// hours (19 Nov: 9 h) must not keep a low disk from being cleaned. The quiet-daemon wait after it
/// still keeps a working build's caches safe.
pub const AUTO_QUEUE_WAIT: Duration = Duration::from_secs(10 * 60);

/// Reads the queue's answers until `GO` (true), or until `max_wait` passes or the queue goes away
/// (false).
fn wait_turn(s: &UnixStream, max_wait: Option<Duration>) -> bool {
    let _ = s.set_read_timeout(max_wait);
    for l in BufReader::new(s).lines() {
        let Ok(l) = l else { return false }; // timed out, or mac-guard went away
        if l.starts_with("WAIT") {
            println!(
                "waiting for the build queue ({})",
                l.trim_start_matches("WAIT ")
            );
        }
        if l.starts_with("GO") {
            let _ = s.set_read_timeout(None);
            return true;
        }
    }
    false
}

/// [`run`], waiting for the build queue at most `max_wait` (None: until its turn).
pub fn run_waiting(args: &[String], max_wait: Option<Duration>) -> i32 {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let mut paths = Vec::new();
    for a in args {
        let p = std::fs::canonicalize(a).unwrap_or_else(|_| PathBuf::from(a));
        if !p.exists() {
            println!("skip {}: not there", p.display());
            continue;
        }
        if let Err(e) = allowed(&p, &home) {
            eprintln!("refused: {e}");
            return 2;
        }
        paths.push(p);
    }
    if paths.is_empty() {
        eprintln!("usage: mac-guard clean <path>...  (nothing to delete)");
        return 2;
    }
    // our turn in the build queue, held until this command ends (if mac-guard runs)
    let mut slot = UnixStream::connect(crate::queue::socket_path(&guard::slot_dir())).ok();
    match &slot {
        Some(s) => {
            let mut w = s;
            let _ = writeln!(
                w,
                "JOIN cls=1 pid={} key={} build=mac-guard clean",
                std::process::id(),
                crate::queue::CLEAN_KEY
            );
            if !wait_turn(s, max_wait) {
                // no turn in time (a hung holder): leave the queue, still wait for quiet daemons
                guard::log(
                    "clean: no turn in the build queue in time, going on after quiet daemons",
                );
                println!("no turn in the build queue in time: going on once no build works");
                slot = None;
            }
        }
        None => println!("mac-guard is not running: waiting only for running builds"),
    }
    wait_quiet();
    let mut freed = 0;
    let mut code = 0;
    for p in &paths {
        let mb = size_mb(p);
        let r = if p.is_dir() {
            std::fs::remove_dir_all(p)
        } else {
            std::fs::remove_file(p)
        };
        match r {
            Ok(()) => {
                freed += mb;
                crate::diskcare::record_freed(mb, &p.display().to_string());
                println!("deleted {} ({mb} MB)", p.display());
            }
            Err(e) => {
                eprintln!("could not delete {}: {e}", p.display());
                code = 1;
            }
        }
    }
    guard::log(&format!("clean freed {freed} MB: {paths:?}"));
    println!("freed {freed} MB");
    drop(slot);
    code
}

/// Light builds do not use the queue: waits until no Gradle daemon works (two quiet checks).
pub fn wait_quiet() {
    let mut told = false;
    let mut quiet = 0;
    while quiet < 2 {
        let busy = guard::processes()
            .iter()
            .filter(|p| p.is_daemon() && p.cpu >= guard::BUSY_CPU)
            .count();
        if busy == 0 {
            quiet += 1;
        } else {
            quiet = 0;
            if !told {
                println!("waiting for {busy} running Gradle build(s) to finish");
                told = true;
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_comes_with_go_and_a_wait_ends_when_its_time_is_up() {
        let (ours, mut queue) = UnixStream::pair().unwrap();
        writeln!(queue, "WAIT ahead=1 holder=app: test").unwrap();
        writeln!(queue, "GO").unwrap();
        assert!(wait_turn(&ours, Some(Duration::from_secs(5))));
        let (ours, mut queue) = UnixStream::pair().unwrap();
        writeln!(queue, "WAIT ahead=1 holder=app: test").unwrap(); // and never GO
        let t = std::time::Instant::now();
        assert!(!wait_turn(&ours, Some(Duration::from_millis(300))));
        assert!(t.elapsed() < Duration::from_secs(3), "gave up in time");
        drop(queue);
    }

    #[test]
    fn only_paths_deep_inside_home_are_allowed() {
        let home = Path::new("/Users/n");
        assert!(allowed(Path::new("/Users/n/.gradle/caches"), home).is_ok());
        assert!(allowed(Path::new("/Users/n/code/app/build"), home).is_ok());
        for wide in [
            "/Users/n",
            "/Users/n/.gradle",
            "/Users/n/Documents",
            "/tmp/x/y",
            "/Users/n/a/../..",
        ] {
            assert!(allowed(Path::new(wide), home).is_err(), "{wide}");
        }
    }
}
