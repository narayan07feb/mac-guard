//! `mac-guard clean <paths>`: deletes build output and caches without breaking a running build.
//!
//! It takes the Gradle build slot (the same OS lock as gradle/mac-guard-slot.init.gradle, so heavy
//! builds wait while it cleans and it waits while one runs), then waits until no Gradle daemon is
//! busy, then deletes. A build that reads a cache file while it is deleted fails (seen with
//! a-library-jvm during a release build), so nothing is deleted under a working build.

use crate::guard;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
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

/// The slot lock, held while it lives. `fcntl` record locks are what Java's FileLock uses on
/// macOS, so Gradle builds and this command see each other.
pub struct Slot {
    _file: std::fs::File,
}

impl Slot {
    pub fn try_take(lock: &Path) -> std::io::Result<Option<Slot>> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock)?;
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK;
        fl.l_whence = libc::SEEK_SET as libc::c_short;
        let rc = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLK, &fl) };
        Ok((rc == 0).then_some(Slot { _file: f }))
    }
}

fn size_mb(p: &Path) -> u64 {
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
    let dir = home.join(".mac-guard");
    let _ = std::fs::create_dir_all(&dir);
    let mut told = false;
    let slot = loop {
        match Slot::try_take(&dir.join("slot.lock")) {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if !told {
                    let holder =
                        std::fs::read_to_string(dir.join("slot.holder")).unwrap_or_default();
                    println!("waiting for the build slot (held by {})", holder.trim());
                    told = true;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => {
                eprintln!("cannot open the build slot: {e}");
                return 1;
            }
        }
    };
    let what = format!("pid {} mac-guard clean", std::process::id());
    let _ = std::fs::write(dir.join("slot.holder"), &what);
    // light builds do not use the slot: wait until no Gradle daemon works (two quiet checks)
    let mut quiet = 0;
    told = false;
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
    let _ = std::fs::remove_file(dir.join("slot.holder"));
    drop(slot);
    code
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_slot_is_shared_with_other_processes() {
        let dir = std::env::temp_dir().join(format!("mg-clean-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock = dir.join("slot.lock");
        // another process holds it the way Java's FileLock does (fcntl)
        let mut holder = std::process::Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time;f=open(sys.argv[1],'a');fcntl.lockf(f,fcntl.LOCK_EX);print('held',flush=True);time.sleep(30)",
                &lock.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(holder.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "held");
        assert!(
            Slot::try_take(&lock).unwrap().is_none(),
            "held elsewhere: wait"
        );
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(Slot::try_take(&lock).unwrap().is_some(), "free again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
