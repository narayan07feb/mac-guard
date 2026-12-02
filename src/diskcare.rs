//! Disk care on its own:
//! what auto clean adds to its fixed list, with no human list.
//!
//! - Tool caches: `uv cache prune`, `brew cleanup`, `npm cache verify`,
//!   `xcrun simctl delete unavailable` (each tool rebuilds what it needs).
//! - `build/` and `.gradle/` of any Gradle project or worktree whose files were not touched for 7+
//!   days and that no Gradle daemon or queued build works in (they rebuild).
//! - Git worktrees (folders under ~/Documents/code whose name starts with a prefix listed in
//!   ~/.mac-guard/worktree-prefixes, ForgeByte game worktrees; never a main tree or a game
//!   session folder), removed with `git worktree remove` (never rm -rf; the branch stays) only when
//!   every check passes: no changes or untracked files, the branch is on origin with nothing
//!   unpushed (or merged), no stash for it, untouched 14+ days, no build and no process in it.
//!   Anything else stays, with its reason ("kept: <why>").
//!
//! Every action is logged with the space it freed; the day's total is in `freed.tsv`.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const PROJECT_IDLE_DAYS: u64 = 7;
pub const WORKTREE_IDLE_DAYS: u64 = 14;

/// Folders that hold projects and worktrees (one level down).
pub fn roots(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join("Documents/code"),
        home.join("Documents/ForgeByte/games"),
    ]
}

/// What runs or waits now: folder names of Gradle daemons and queued builds, and every
/// process's working folder.
pub struct InUse {
    pub names: Vec<String>,
    pub cwds: Vec<PathBuf>,
}

impl InUse {
    pub fn now() -> InUse {
        let mut names: Vec<String> = crate::guard::processes()
            .iter()
            .filter(|p| p.is_daemon())
            .map(|p| crate::guard::folder(p.pid))
            .collect();
        // the queue's builds are named "<folder>: <tasks>"
        if let Some(plan) = crate::queue::ask_plan(&crate::guard::slot_dir()) {
            for l in plan.lines() {
                if let Some((_, rest)) = l.split_once(": ")
                    && let Some((name, _)) = rest.split_once(':')
                {
                    names.push(name.trim().to_string());
                }
            }
        }
        let cwds = Command::new("lsof")
            .args(["-a", "-d", "cwd", "-Fn"])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.strip_prefix('n'))
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        InUse { names, cwds }
    }

    fn busy(&self, dir: &Path) -> Option<String> {
        let name = dir.file_name()?.to_string_lossy().to_string();
        if self.names.contains(&name) {
            return Some("a Gradle build works or waits in it".into());
        }
        self.cwds
            .iter()
            .find(|c| c.starts_with(dir))
            .map(|c| format!("a process works in it ({})", c.display()))
    }
}

/// Whether anything under `dir` changed in the last `days` days.
pub fn touched_within(dir: &Path, days: u64) -> bool {
    Command::new("find")
        .arg(dir)
        .args(["-mtime", &format!("-{days}"), "-print", "-quit"])
        .output()
        .is_ok_and(|o| !o.stdout.is_empty())
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The projects under `roots`: folders with a settings or build script.
pub fn projects(roots: &[PathBuf]) -> Vec<PathBuf> {
    let script = |d: &Path| {
        [
            "settings.gradle",
            "settings.gradle.kts",
            "build.gradle",
            "build.gradle.kts",
        ]
        .iter()
        .any(|f| d.join(f).exists())
    };
    let mut out: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::read_dir(r).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path()))
        .filter(|p| p.is_dir() && script(p))
        .collect();
    out.sort();
    out
}

/// A project's `build/` folders (next to a build script) and its `.gradle/`.
pub fn outputs(project: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Command::new("find")
        .arg(project)
        .args([
            "(",
            "-name",
            "node_modules",
            "-o",
            "-name",
            ".git",
            "-o",
            "-name",
            "src",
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
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    out.retain(|b| {
        let d = b.parent().unwrap_or(b);
        b.file_name().is_some_and(|n| n == "build")
            && (d.join("build.gradle").exists() || d.join("build.gradle.kts").exists())
    });
    let dot = project.join(".gradle");
    if dot.is_dir() {
        out.push(dot);
    }
    out.sort();
    out
}

/// Why a project's outputs stay now (None: they may go).
pub fn project_kept(project: &Path, used: &InUse) -> Option<String> {
    if let Some(why) = used.busy(project) {
        return Some(why);
    }
    touched_within(project, PROJECT_IDLE_DAYS)
        .then(|| format!("changed in the last {PROJECT_IDLE_DAYS} days"))
}

/// Worktree name prefixes under ~/Documents/code that auto clean may look at: one per line in
/// `~/.mac-guard/worktree-prefixes` (kept outside the repo; no file = none).
pub fn worktree_prefixes(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join(".mac-guard/worktree-prefixes"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Linked worktrees auto clean may look at: folders under ~/Documents/code named with a
/// [`worktree_prefixes`] prefix, and ForgeByte game worktrees
/// (`<game>-wt-*`); never a main tree (its `.git` is a folder) or a session folder.
pub fn worktrees(home: &Path) -> Vec<PathBuf> {
    let prefixes = worktree_prefixes(home);
    let mut out: Vec<PathBuf> = roots(home)
        .iter()
        .filter_map(|r| std::fs::read_dir(r).ok())
        .flat_map(|rd| rd.flatten().map(|e| e.path()))
        .filter(|p| p.join(".git").is_file())
        .filter(|p| {
            let n = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            prefixes.iter().any(|x| n.starts_with(x.as_str()))
                || (p.starts_with(home.join("Documents/ForgeByte/games")) && n.contains("-wt-"))
        })
        .collect();
    out.sort();
    out
}

/// Why worktree `wt` stays (None: every check passed and it may be removed).
pub fn worktree_kept(wt: &Path, used: &InUse) -> Option<String> {
    if !wt.join(".git").is_file() {
        return Some("not a linked worktree".into());
    }
    if let Some(why) = used.busy(wt) {
        return Some(why);
    }
    let Some(st) = git(wt, &["status", "--porcelain", "--untracked-files=all"]) else {
        return Some("git status failed".into());
    };
    if !st.is_empty() {
        return Some("has changes or untracked files".into());
    }
    let Some(branch) = git(wt, &["symbolic-ref", "--short", "-q", "HEAD"]) else {
        return Some("detached HEAD (no branch)".into());
    };
    let merged = git(wt, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .is_some_and(|main| git(wt, &["merge-base", "--is-ancestor", "HEAD", &main]).is_some());
    if !merged {
        let remote = format!("refs/remotes/origin/{branch}");
        if git(wt, &["rev-parse", "--verify", "-q", &remote]).is_none() {
            return Some(format!("branch {branch} is not on origin"));
        }
        let ahead = git(wt, &["rev-list", "--count", &format!("{remote}..HEAD")]);
        if ahead.as_deref() != Some("0") {
            return Some(format!("branch {branch} has unpushed commits"));
        }
    }
    let stashes = git(wt, &["stash", "list", "--format=%gs"]).unwrap_or_default();
    if stashes
        .lines()
        .any(|s| s.contains(&format!("on {branch}:")) || s.contains(&format!("On {branch}:")))
    {
        return Some(format!("a stash for {branch}"));
    }
    let gitdir = git(wt, &["rev-parse", "--absolute-git-dir"]).map(PathBuf::from);
    if touched_within(wt, WORKTREE_IDLE_DAYS)
        || gitdir.is_some_and(|g| touched_within(&g, WORKTREE_IDLE_DAYS))
    {
        return Some(format!("used in the last {WORKTREE_IDLE_DAYS} days"));
    }
    None
}

/// `git worktree remove` from its main tree (never --force: git refuses a dirty one too). The
/// branch stays.
pub fn remove_worktree(wt: &Path) -> Result<(), String> {
    let common = git(
        wt,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok_or("no git dir")?;
    let main = Path::new(&common)
        .parent()
        .ok_or("no main tree")?
        .to_path_buf();
    let out = Command::new("git")
        .arg("-C")
        .arg(&main)
        .args(["worktree", "remove"])
        .arg(wt)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// A tool cache clean: its name, program, arguments, and the cache folder it shrinks (its size
/// before and after is what it freed: free disk moves with swap and builds too).
pub struct ToolClean {
    pub name: &'static str,
    prog: PathBuf,
    args: Vec<&'static str>,
    cache: PathBuf,
}

/// The tool cache commands that exist on this Mac.
pub fn tool_cleans(home: &Path) -> Vec<ToolClean> {
    let first = |c: &[PathBuf]| c.iter().find(|p| p.exists()).cloned();
    let brew = PathBuf::from("/opt/homebrew/bin");
    let mut out = Vec::new();
    let mut add = |name, prog: Option<PathBuf>, args: Vec<&'static str>, cache: PathBuf| {
        if let Some(prog) = prog {
            out.push(ToolClean {
                name,
                prog,
                args,
                cache,
            });
        }
    };
    let uv = [
        home.join(".local/bin/uv"),
        brew.join("uv"),
        home.join(".cargo/bin/uv"),
    ];
    add(
        "uv cache prune",
        first(&uv),
        vec!["cache", "prune"],
        home.join(".cache/uv"),
    );
    add(
        "brew cleanup",
        first(&[brew.join("brew")]),
        vec!["cleanup"],
        home.join("Library/Caches/Homebrew"),
    );
    let npm = [brew.join("npm"), PathBuf::from("/usr/local/bin/npm")];
    add(
        "npm cache verify",
        first(&npm),
        vec!["cache", "verify"],
        home.join(".npm/_cacache"),
    );
    add(
        "xcrun simctl delete unavailable",
        first(&[PathBuf::from("/usr/bin/xcrun")]),
        vec!["simctl", "delete", "unavailable"],
        home.join("Library/Developer/CoreSimulator/Devices"),
    );
    out
}

/// Whether a tool clean must wait: `uv cache prune` needs the cache to itself, and a running uv
/// (another tool) holds it (19 Nov: it waited 3 minutes, then failed).
fn in_use(t: &ToolClean) -> bool {
    t.name.starts_with("uv ")
        && crate::guard::processes().iter().any(|p| {
            p.command
                .split_whitespace()
                .next()
                .is_some_and(|c| c.ends_with("/uv"))
        })
}

/// Runs each tool clean and logs it with the space it freed (its cache folder before and after).
pub fn run_tool_cleans(home: &Path) {
    for t in tool_cleans(home) {
        if in_use(&t) {
            crate::guard::log(&format!("auto clean: {}: kept (the tool runs now)", t.name));
            continue;
        }
        let before = crate::clean::size_mb(&t.cache);
        let ok = Command::new(&t.prog)
            .args(&t.args)
            .env("PATH", "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let freed = before.saturating_sub(crate::clean::size_mb(&t.cache));
        record_freed(freed, t.name);
        crate::guard::log(&format!(
            "auto clean: {}: {} · freed {freed} MB",
            t.name,
            if ok { "done" } else { "failed" }
        ));
    }
}

fn freed_file() -> PathBuf {
    crate::guard::slot_dir().join("freed.tsv")
}

fn today() -> String {
    Command::new("date")
        .arg("+%F")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Adds `mb` freed by `what` to today's total.
pub fn record_freed(mb: u64, what: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(freed_file())
    {
        let _ = writeln!(f, "{}\t{mb}\t{what}", today());
    }
}

/// MB freed today.
pub fn freed_today() -> u64 {
    let day = today();
    std::fs::read_to_string(freed_file())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut c = l.split('\t');
            (c.next()? == day).then(|| c.next()?.parse::<u64>().ok())?
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, cmd: &str) {
        let ok = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap()
            .success();
        assert!(ok, "{cmd}");
    }

    /// An origin, a main clone and a worktree on branch `b` pushed to origin; all files old.
    fn repo(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("mg-diskcare-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        sh(
            &base,
            "git init -q --bare -b main origin.git && git clone -q origin.git main 2>/dev/null",
        );
        let main = base.join("main");
        sh(
            &main,
            "echo a > a && git add a && git commit -qm a && git push -q origin main && git remote set-head origin main",
        );
        sh(
            &main,
            "git worktree add -q -b b ../wt && cd ../wt && echo b > b && git add b && git commit -qm b && git push -q -u origin b",
        );
        (base.join("wt"), base)
    }

    #[test]
    fn worktrees_under_code_need_a_listed_prefix() {
        let home = std::env::temp_dir().join(format!("mg-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let code = home.join("Documents/code");
        for (dir, linked) in [
            ("work-wt-1", true),
            ("other-wt-2", true),
            ("work-wt-main", false),
        ] {
            std::fs::create_dir_all(code.join(dir)).unwrap();
            if linked {
                std::fs::write(code.join(dir).join(".git"), "gitdir: x").unwrap();
            } else {
                std::fs::create_dir_all(code.join(dir).join(".git")).unwrap();
            }
        }
        assert!(worktrees(&home).is_empty(), "no prefix file: none");
        std::fs::create_dir_all(home.join(".mac-guard")).unwrap();
        std::fs::write(
            home.join(".mac-guard/worktree-prefixes"),
            "# local only\n\nwork-wt-\n",
        )
        .unwrap();
        assert_eq!(worktree_prefixes(&home), ["work-wt-"]);
        assert_eq!(
            worktrees(&home),
            [code.join("work-wt-1")],
            "listed prefix, linked worktree only (never a main tree)"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    fn age(base: &Path) {
        sh(base, "find . -exec touch -h -t 202001010000 {} +");
    }

    fn idle() -> InUse {
        InUse {
            names: vec![],
            cwds: vec![],
        }
    }

    #[test]
    fn a_clean_pushed_untouched_worktree_may_go_and_is_removed_with_its_branch_kept() {
        let (wt, base) = repo("ok");
        assert_eq!(
            worktree_kept(&wt, &idle()),
            Some("used in the last 14 days".into())
        );
        age(&base);
        assert_eq!(worktree_kept(&wt, &idle()), None);
        remove_worktree(&wt).unwrap();
        assert!(!wt.exists());
        assert!(
            git(
                &base.join("main"),
                &["rev-parse", "--verify", "-q", "refs/heads/b"]
            )
            .is_some(),
            "branch kept"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_dirty_unpushed_stashed_or_busy_worktree_is_kept() {
        let (wt, base) = repo("kept");
        // untracked file
        sh(&wt, "echo x > new");
        age(&base);
        assert_eq!(
            worktree_kept(&wt, &idle()),
            Some("has changes or untracked files".into())
        );
        sh(&wt, "rm new");
        // unpushed commit
        sh(&wt, "echo c > c && git add c && git commit -qm c");
        age(&base);
        assert_eq!(
            worktree_kept(&wt, &idle()),
            Some("branch b has unpushed commits".into())
        );
        sh(&wt, "git push -q");
        // a stash for its branch
        sh(&wt, "echo d >> b && git stash -q");
        age(&base);
        assert_eq!(worktree_kept(&wt, &idle()), Some("a stash for b".into()));
        sh(&wt, "git stash drop -q");
        age(&base);
        // a build or a process in it
        let busy = InUse {
            names: vec!["wt".into()],
            cwds: vec![],
        };
        assert_eq!(
            worktree_kept(&wt, &busy),
            Some("a Gradle build works or waits in it".into())
        );
        let cwd = InUse {
            names: vec![],
            cwds: vec![wt.join("app")],
        };
        assert!(
            worktree_kept(&wt, &cwd)
                .unwrap()
                .starts_with("a process works in it")
        );
        // a branch not on origin
        sh(&wt, "git switch -q -c local origin/main");
        age(&base);
        assert_eq!(
            worktree_kept(&wt, &idle()),
            None,
            "local is merged into origin/main"
        );
        sh(&wt, "echo e > e && git add e && git commit -qm e");
        age(&base);
        assert_eq!(
            worktree_kept(&wt, &idle()),
            Some("branch local is not on origin".into())
        );
        // a main tree is never a candidate
        assert_eq!(
            worktree_kept(&base.join("main"), &idle()),
            Some("not a linked worktree".into())
        );
        assert!(remove_worktree(&base.join("none")).is_err());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn project_outputs_go_only_when_untouched_and_no_build_works_there() {
        let base = std::env::temp_dir().join(format!("mg-diskcare-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let p = base.join("app1");
        std::fs::create_dir_all(p.join("mod/build/x")).unwrap();
        std::fs::create_dir_all(p.join("mod/src/build")).unwrap(); // a source folder named build
        std::fs::create_dir_all(p.join(".gradle")).unwrap();
        std::fs::create_dir_all(p.join("notes/build")).unwrap(); // no build script next to it
        for f in ["settings.gradle.kts", "mod/build.gradle.kts"] {
            std::fs::write(p.join(f), "").unwrap();
        }
        assert_eq!(
            projects(std::slice::from_ref(&base)),
            std::slice::from_ref(&p)
        );
        assert_eq!(outputs(&p), [p.join(".gradle"), p.join("mod/build")]);
        assert_eq!(
            project_kept(&p, &idle()),
            Some("changed in the last 7 days".into())
        );
        age(&base);
        assert_eq!(project_kept(&p, &idle()), None);
        let busy = InUse {
            names: vec!["app1".into()],
            cwds: vec![],
        };
        assert_eq!(
            project_kept(&p, &busy),
            Some("a Gradle build works or waits in it".into())
        );
        let _ = std::fs::remove_dir_all(base);
    }
}
