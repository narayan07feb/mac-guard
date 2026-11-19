//! mac-guard: a menu bar gauge that shows whether the Mac has room, with memory and swap free
//! and the builds waiting in the queue next to it; a guard thread that wakes frozen apps and
//! warns when memory or disk runs low; and the Gradle build queue. `mac-guard status` prints
//! the same in a terminal.

mod autoclean;
mod clean;
mod diskcare;
mod guard;
mod memlog;
mod net;
mod queue;

use guard::{Level, Reading, State};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::WindowId;

const TICK: Duration = Duration::from_secs(3);

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// What the menu shows, made by the guard thread.
#[derive(Clone, Debug, PartialEq)]
struct Snapshot {
    level: Level,
    /// Memory in use, in steps of 5 %, so the gauge is redrawn only when it moves.
    used: u8,
    paused: usize,
    /// The text next to the gauge, e.g. `27% · 0.9G · 2 waiting`.
    title: String,
    lines: Vec<String>,
}

/// Memory free, swap free and, when there are any, the builds waiting in the queue and the
/// builds paused from the menu: the reason for the gauge's colour at a glance.
fn title(r: &Reading, plan: &[String], paused: usize) -> String {
    let mut t = format!("{}% · {:.1}G", r.free_pct, r.swap_free_mb / 1024.0);
    let waiting = plan.iter().filter(|l| l.starts_with("Next ")).count();
    if waiting > 0 {
        t += &format!(" · {waiting} waiting");
    }
    if paused > 0 {
        t += &format!(" · ⏸{paused}");
    }
    t
}

fn snapshot(r: Reading, procs: &[guard::Proc], s: &State) -> Snapshot {
    let mut lines = vec![format!(
        "Memory {}% free · swap room {:.1} GB · disk {:.0} GB free",
        r.free_pct,
        r.swap_free_mb / 1024.0,
        r.disk_free_gb
    )];
    let mut builds: Vec<&guard::Proc> = procs.iter().filter(|p| p.is_build()).collect();
    builds.sort_by(|a, b| b.rss_mb.total_cmp(&a.rss_mb));
    if builds.is_empty() {
        lines.push("No builds".into());
    }
    for p in builds.iter().take(6) {
        let kind = if p.is_daemon() {
            "Gradle"
        } else if p.command.contains("Kotlin") {
            "Kotlin"
        } else {
            "worker"
        };
        let mark = if s.paused.contains_key(&p.pid) {
            "  ⏸ paused"
        } else {
            ""
        };
        lines.push(format!(
            "{kind} {} · {:.1} GB · CPU {:.0}%{mark}",
            p.pid,
            p.rss_mb / 1024.0,
            p.cpu
        ));
    }
    let plan: Vec<String> = queue::ask_plan(&guard::slot_dir())
        .filter(|p| !p.starts_with("Build queue: empty"))
        .map(|p| p.lines().map(String::from).collect())
        .unwrap_or_default();
    lines.extend(plan.iter().cloned());
    lines.extend(autoclean::idle_lines());
    let claude: Vec<&guard::Proc> = procs.iter().filter(|p| p.is_claude()).collect();
    lines.push(format!(
        "Claude: {} sessions · {:.1} GB",
        claude.len(),
        claude.iter().map(|p| p.rss_mb).sum::<f64>() / 1024.0
    ));
    Snapshot {
        level: r.level(),
        used: (100u32.saturating_sub(r.free_pct) / 5 * 5) as u8,
        paused: s.paused.len(),
        title: title(&r, &plan, s.paused.len()),
        lines,
    }
}

/// What wakes the menu: a new snapshot from the guard, or a click.
enum Ev {
    Snap(Snapshot),
    Click(MenuEvent),
}

enum Cmd {
    WakeApps,
    PauseBuilds(u64),
    ResumeAll,
    Quit,
}

/// The guard loop: reads the Mac every few seconds, acts, and sends the snapshot to the menu.
fn guard_thread(
    proxy: EventLoopProxy<Ev>,
    cmds: Receiver<Cmd>,
    q: std::sync::Arc<std::sync::Mutex<queue::Queue>>,
    stopped: queue::Stopped,
) {
    guard::resume_saved();
    guard::log("started");
    let mut s = State {
        disk_warned: guard::load_disk_warned(),
        ..State::default()
    };
    let mut held_until: Option<(f64, Vec<i32>)> = None;
    let mut mem_logged: Option<(f64, Level)> = None;
    loop {
        let t = now();
        let procs = guard::processes();
        let r = guard::read_mac();
        if memlog::due(r.level(), mem_logged, t) {
            memlog::write(&r, &procs);
            mem_logged = Some((t, r.level()));
        }
        if autoclean::due(r.disk_free_gb, t as u64, autoclean::last_run()) {
            autoclean::start();
        }
        guard::lower_builds(&procs, &mut s);
        let warned = s.disk_warned;
        let queued: Vec<i32> = q
            .lock()
            .map(|q| q.running.iter().chain(&q.waiting).map(|e| e.pid).collect())
            .unwrap_or_default();
        let acts = guard::decide(r, &procs, &queued, &guard::folder, &mut s, t);
        if s.disk_warned != warned {
            guard::save_disk_warned(s.disk_warned);
        }
        guard::apply(&acts, &procs, &mut s, t);
        match cmds.recv_timeout(TICK) {
            Ok(Cmd::PauseBuilds(secs)) => {
                let busy: Vec<i32> = procs
                    .iter()
                    .filter(|p| p.is_daemon() && p.cpu >= guard::BUSY_CPU)
                    .map(|p| p.pid)
                    .collect();
                for pid in &busy {
                    guard::signal_tree(*pid, libc::SIGSTOP, &procs);
                    s.paused.insert(*pid, t);
                }
                guard::save_paused(&s);
                guard::log(&format!("paused {busy:?} by hand for {secs} s"));
                held_until = Some((t + secs as f64, busy));
            }
            Ok(Cmd::WakeApps) => {
                let n = guard::wake_apps(&s);
                guard::notify(&format!("Sent wake to every app ({n} were stopped)"));
            }
            Ok(Cmd::ResumeAll) => {
                guard::resume_all(&mut s, "resumed by hand");
                held_until = None;
            }
            Ok(Cmd::Quit) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                guard::resume_all(&mut s, "guard quit");
                // and what the queue paused for memory (it stops nothing more from now)
                queue::QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut st = stopped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                queue::resume_everything(&mut st, "guard quit");
                queue::resume_left(&guard::slot_dir());
                guard::log("stopped");
                std::process::exit(0);
            }
            Err(_) => {}
        }
        if let Some((until, pids)) = &held_until
            && now() >= *until
        {
            let procs = guard::processes();
            for pid in pids {
                guard::signal_tree(*pid, libc::SIGCONT, &procs);
                s.paused.remove(pid);
            }
            guard::save_paused(&s);
            guard::log(&format!("resumed {pids:?}: hand pause over"));
            held_until = None;
        }
        let _ = proxy.send_event(Ev::Snap(snapshot(
            guard::read_mac(),
            &guard::processes(),
            &s,
        )));
    }
}

/// The menu bar gauge: a ring that fills clockwise with memory use (`used`, 0 to 100), coloured
/// by level, over a faint track; a dot in the middle, or pause bars while a build is held.
fn gauge(level: Level, used: u8, paused: bool) -> Icon {
    const N: u32 = 44; // 22 pt menu bar at 2x
    let (r, g, b) = match level {
        Level::Ok => (0x30, 0xD1, 0x58),
        Level::Warn => (0xFF, 0x9F, 0x0A),
        Level::Critical => (0xFF, 0x45, 0x3A),
    };
    let c = N as f32 / 2.0;
    let fill = used.min(100) as f32 / 100.0 * std::f32::consts::TAU;
    // what covers a point: (colour, alpha); later layers win
    let at = |x: f32, y: f32| -> Option<([u8; 3], f32)> {
        let (dx, dy) = (x - c, y - c);
        let d = (dx * dx + dy * dy).sqrt();
        if (13.5..=19.5).contains(&d) {
            let angle = dx.atan2(-dy).rem_euclid(std::f32::consts::TAU); // 0 at the top, clockwise
            return Some(if angle <= fill {
                ([r, g, b], 1.0)
            } else {
                ([0x8E, 0x8E, 0x93], 0.45)
            });
        }
        let inside = if paused {
            // two bars
            (dy.abs() <= 6.5) && ((-5.5..=-1.5).contains(&dx) || (1.5..=5.5).contains(&dx))
        } else {
            d <= 5.0
        };
        inside.then_some(([r, g, b], 1.0))
    };
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            // 4x4 samples per pixel for smooth edges
            let (mut sum, mut col) = (0.0, [0.0f32; 3]);
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = (
                        x as f32 + (sx as f32 + 0.5) / 4.0,
                        y as f32 + (sy as f32 + 0.5) / 4.0,
                    );
                    if let Some((rgb, a)) = at(p.0, p.1) {
                        sum += a;
                        for i in 0..3 {
                            col[i] += rgb[i] as f32 * a;
                        }
                    }
                }
            }
            let a = sum / 16.0;
            let px = |i: usize| if sum > 0.0 { (col[i] / sum) as u8 } else { 0 };
            rgba.extend([px(0), px(1), px(2), (a * 255.0).round() as u8]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("icon size")
}

/// One change to the menu's status rows.
#[derive(Debug, PartialEq)]
enum RowOp {
    Set(usize, String),
    Insert(usize, String),
    Remove(usize),
}

/// The changes that turn the status rows `old` into `new`: rows whose text changed get the new
/// text; only a change in the number of rows adds or removes rows (at the end).
fn row_ops(old: &[String], new: &[String]) -> Vec<RowOp> {
    let mut ops: Vec<RowOp> = old
        .iter()
        .zip(new)
        .enumerate()
        .filter(|(_, (o, n))| o != n)
        .map(|(i, (_, n))| RowOp::Set(i, n.clone()))
        .collect();
    ops.extend((old.len()..new.len()).map(|i| RowOp::Insert(i, new[i].clone())));
    ops.extend((new.len()..old.len()).rev().map(RowOp::Remove));
    ops
}

struct App {
    tray: Option<TrayIcon>,
    shown: Option<Snapshot>,
    /// The menu, made once: macOS closes an open menu when it is replaced (19 Nov: it hid after
    /// a second), so its status rows change in place.
    menu: Option<Menu>,
    rows: Vec<MenuItem>,
    cmds: Sender<Cmd>,
    wake: MenuItem,
    /// Starts the next waiting build now, whatever the gates say.
    run_next: MenuItem,
    /// Shows what auto clean would remove now (a dry run, opened in TextEdit).
    dry_run: MenuItem,
    net: MenuItem,
    pause: MenuItem,
    resume: MenuItem,
    log: MenuItem,
    quit: MenuItem,
}

impl App {
    fn show(&mut self, snap: Snapshot) {
        if self.shown.as_ref() == Some(&snap) {
            return;
        }
        let old_lines = self
            .shown
            .as_ref()
            .map(|s| s.lines.clone())
            .unwrap_or_default();
        self.update_rows(&old_lines, &snap.lines);
        if let Some(t) = &self.tray {
            let old = self.shown.as_ref();
            if old.is_none_or(|s| {
                s.level != snap.level || s.used != snap.used || s.paused != snap.paused
            }) {
                let _ = t.set_icon(Some(gauge(snap.level, snap.used, snap.paused > 0)));
            }
            if old.is_none_or(|s| s.title != snap.title) {
                t.set_title(Some(&snap.title));
            }
            let _ = t.set_tooltip(Some(snap.lines[0].clone()));
        }
        self.shown = Some(snap);
    }

    fn click(&mut self, e: MenuEvent) {
        let cmd = if e.id == *self.wake.id() {
            Cmd::WakeApps
        } else if e.id == *self.net.id() {
            // seconds to a minute of waiting: keep it off the menu and guard threads
            std::thread::spawn(net::fix);
            return;
        } else if e.id == *self.dry_run.id() {
            std::thread::spawn(|| {
                let out = guard::slot_dir().join("autoclean-dry-run.txt");
                let ok = std::env::current_exe().is_ok_and(|exe| {
                    std::fs::File::create(&out).is_ok_and(|f| {
                        std::process::Command::new(exe)
                            .args(["autoclean", "--dry-run"])
                            .stdout(f)
                            .status()
                            .is_ok_and(|s| s.success())
                    })
                });
                if ok {
                    let _ = std::process::Command::new("open")
                        .arg("-e")
                        .arg(&out)
                        .status();
                } else {
                    guard::notify("auto clean dry run failed");
                }
            });
            return;
        } else if e.id == *self.run_next.id() {
            // the queue answers on its socket: off the menu thread
            std::thread::spawn(|| {
                let said = queue::ask_run(&guard::slot_dir());
                guard::notify(&said.unwrap_or_else(|| "no build queue".into()));
            });
            return;
        } else if e.id == *self.pause.id() {
            Cmd::PauseBuilds(45)
        } else if e.id == *self.resume.id() {
            Cmd::ResumeAll
        } else if e.id == *self.quit.id() {
            Cmd::Quit
        } else {
            if e.id == *self.log.id() {
                let _ = std::process::Command::new("open")
                    .args(["-a", "Console", &guard::log_path().to_string_lossy()])
                    .spawn();
            }
            return;
        };
        let _ = self.cmds.send(cmd);
    }

    /// Changes the status rows in place (never a new menu).
    fn update_rows(&mut self, old: &[String], new: &[String]) {
        let Some(menu) = &self.menu else { return };
        for op in row_ops(old, new) {
            match op {
                RowOp::Set(i, text) => self.rows[i].set_text(text),
                RowOp::Insert(i, text) => {
                    let item = MenuItem::new(text, false, None);
                    let _ = menu.insert(&item, i);
                    self.rows.insert(i, item);
                }
                RowOp::Remove(i) => {
                    let _ = menu.remove(&self.rows[i]);
                    self.rows.remove(i);
                }
            }
        }
    }

    /// The menu with `lines` as its status rows, made once when the tray starts.
    fn menu(&mut self, lines: &[String]) -> Menu {
        let menu = Menu::new();
        self.rows = lines
            .iter()
            .map(|l| MenuItem::new(l, false, None))
            .collect();
        for r in &self.rows {
            let _ = menu.append(r);
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        for i in [
            &self.run_next,
            &self.dry_run,
            &self.wake,
            &self.net,
            &self.pause,
            &self.resume,
            &self.log,
        ] {
            let _ = menu.append(i);
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&self.quit);
        menu
    }
}

impl ApplicationHandler<Ev> for App {
    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        // on macOS the tray must be made once the event loop runs
        if cause == StartCause::Init {
            let snap = Snapshot {
                level: Level::Ok,
                used: 0,
                paused: 0,
                title: String::new(),
                lines: vec!["Reading the Mac…".into()],
            };
            let menu = self.menu(&snap.lines);
            self.tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu.clone()))
                .with_icon(gauge(Level::Ok, 0, false))
                .with_tooltip("mac-guard")
                .build()
                .ok();
            self.menu = Some(menu);
            self.shown = Some(snap);
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, ev: Ev) {
        match ev {
            Ev::Snap(snap) => self.show(snap),
            Ev::Click(e) => self.click(e),
        }
    }

    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

fn status() {
    let s = State::default();
    let snap = snapshot(guard::read_mac(), &guard::processes(), &s);
    println!("level {:?}", snap.level);
    for l in snap.lines {
        println!("{l}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // `mac-guard queue run`: start the next waiting build now
        Some("queue") if args.get(1).map(String::as_str) == Some("run") => {
            match queue::ask_run(&guard::slot_dir()) {
                Some(said) => println!("{said}"),
                None => println!("mac-guard is not running: no build queue"),
            }
            return;
        }
        Some("queue") => {
            match queue::ask_plan(&guard::slot_dir()) {
                Some(plan) => println!("{plan}"),
                None => println!("mac-guard is not running: no build queue"),
            }
            return;
        }
        Some("serve") => {
            // the queue alone, without the menu bar (tests)
            let dir = guard::slot_dir();
            let q = queue::Queue::with_history(dir.join("history.tsv"));
            // stopped by a signal: resume what it paused first
            let stopped: queue::Stopped = Default::default();
            queue::resume_on_quit_signals(stopped.clone(), dir.clone(), false);
            if let Err(e) = queue::serve(
                &dir,
                std::sync::Arc::new(std::sync::Mutex::new(q)),
                queue::room,
                stopped,
            ) {
                eprintln!("cannot serve the build queue: {e}");
                std::process::exit(1);
            }
            return;
        }
        _ => {}
    }
    if args.first().map(String::as_str) == Some("autoclean") {
        std::process::exit(autoclean::run(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("clean") {
        std::process::exit(clean::run(&args[1..]));
    }
    if std::env::args().nth(1).as_deref() == Some("status") {
        return status();
    }
    let mut builder = EventLoop::<Ev>::with_user_event();
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Accessory); // no Dock icon
    }
    let event_loop = builder.build().expect("event loop");
    let proxy = event_loop.create_proxy();
    // menu clicks wake the event loop, so they are handled at once
    let wake = proxy.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let _ = wake.send_event(Ev::Click(e));
    }));
    let dir = guard::slot_dir();
    // shared with the guard, which names builds that run outside it
    let q = std::sync::Arc::new(std::sync::Mutex::new(queue::Queue::with_history(
        dir.join("history.tsv"),
    )));
    let served = q.clone();
    // what the queue stopped for memory: the guard resumes it when it quits
    let stopped: queue::Stopped = Default::default();
    let guard_stopped = stopped.clone();
    // stopped by a signal (launchctl, logout): resume what it paused first
    queue::resume_on_quit_signals(stopped.clone(), dir.clone(), true);
    std::thread::spawn(move || {
        if let Err(e) = queue::serve(&dir, served, queue::room, stopped) {
            guard::log(&format!("build queue not served: {e}"));
        }
    });
    std::thread::spawn(autoclean::list_idle_worktrees);
    let (tx, rx) = channel();
    std::thread::spawn(move || guard_thread(proxy, rx, q, guard_stopped));
    let mut app = App {
        tray: None,
        shown: None,
        menu: None,
        rows: Vec::new(),
        cmds: tx,
        wake: MenuItem::new("Wake frozen apps now", true, None),
        net: MenuItem::new("Fix network (reconnect VPN)", true, None),
        pause: MenuItem::new("Pause busy builds for 45 s", true, None),
        run_next: MenuItem::new("Start the next waiting build now", true, None),
        dry_run: MenuItem::new("What will auto clean remove?", true, None),
        resume: MenuItem::new("Resume everything paused", true, None),
        log: MenuItem::new("Open log", true, None),
        quit: MenuItem::new("Quit mac-guard (resumes builds)", true, None),
    };
    let _ = event_loop.run_app(&mut app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_snapshot_changes_rows_in_place_and_adds_or_removes_only_the_extra_ones() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // same number of rows: only texts change (the menu is never replaced)
        assert_eq!(
            row_ops(
                &s(&["Memory 40%", "Gradle a 1 GB"]),
                &s(&["Memory 38%", "Gradle a 1 GB"])
            ),
            [RowOp::Set(0, "Memory 38%".into())]
        );
        assert!(row_ops(&s(&["a", "b"]), &s(&["a", "b"])).is_empty());
        // one row more: the changed text, then only the new row
        assert_eq!(
            row_ops(&s(&["a", "b"]), &s(&["a", "c", "d"])),
            [RowOp::Set(1, "c".into()), RowOp::Insert(2, "d".into())]
        );
        // two rows fewer: removed from the end, last first
        assert_eq!(
            row_ops(&s(&["a", "b", "c", "d"]), &s(&["a", "b"])),
            [RowOp::Remove(3), RowOp::Remove(2)]
        );
    }

    #[test]
    fn title_shows_memory_swap_and_waiting_builds() {
        let r = Reading {
            free_pct: 27,
            swap_free_mb: 921.6,
            disk_free_gb: 16.0,
        };
        assert_eq!(title(&r, &[], 0), "27% · 0.9G");
        let plan = [
            "Building: app: assembleRelease · pid 1 · ends ~17:10".to_string(),
            "Next 1: app: bundleRelease · starts ~17:10 · ~11 min".to_string(),
            "Next 2: app: installRelease · starts ~17:21 · ~4 min".to_string(),
        ];
        assert_eq!(title(&r, &plan, 0), "27% · 0.9G · 2 waiting");
        assert_eq!(title(&r, &plan[..1], 1), "27% · 0.9G · ⏸1");
    }
}
