# mac-guard

A menu bar gauge that shows whether the Mac has room, a build queue that runs Gradle builds as
memory allows (pausing one only when the Mac is about to hang), and a guard that wakes frozen apps. One Rust app, about 15 MB of memory.

**The gauge:** a ring that fills with memory use. Green = fine, amber = getting low, red =
critical. Click it for memory, swap, disk, the builds, the build slot and the Claude sessions.

**The build queue** (`gradle/mac-guard-slot.init.gradle` in `~/.gradle/init.d`, served by the app
on `~/.mac-guard/q.sock`): a build that asks for a release task (assemble/bundle/package/minify
...Release, or plain assemble/bundle/build), an install, device tests (connected...) or a
publish joins the queue (only the task's own name counts, so `:app:compileDebugAndroidTestKotlin`
or a unit test stays light) and waits for its turn, before reading its settings (so
configuration is queued too) or, on a configuration-cache hit, before its first task. It holds
the slot while its connection is open, so a build that ends, fails or crashes frees it. Order:
quick builds (2 minutes or less), then `MAC_GUARD_PRIORITY=high`, release/bundle,
install/device tests, others, low; then the shorter estimate, then arrival; every 15 minutes of
waiting moves a build up one class. A device test or other build (not low) learned to take 10 minutes
or less goes before a waiting release/bundle build, until that one has waited 15 minutes. Estimates are the median of the last five runs
(`~/.mac-guard/history.tsv`). `mac-guard queue` and the menu show the plan with start and end
times. Only an IDE sync (no tasks) and small admin tasks (help, tasks, clean) skip the queue. Memory gate: the
next build takes a free slot only while the Mac has 30% memory, 0.7 GB swap room and 20 GB disk free
(the plan shows "Waiting for room: ..."); after 20 minutes of waiting it starts anyway. One heavy
build at a time: while a build runs (queued, a render, or a busy Gradle daemon outside the queue),
the next one waits, however much memory is free; `mac-guard clean` runs at any time. Each build's
peak memory is learned (history.tsv, as footprint like mem.tsv; RSS reads low when pages are
compressed or swapped) and shown in the plan. The plan predicts each start ("starts ~HH:MM (after X ends, frees ~N GB)").
When memory is critical or 15% free, and not getting better (two readings), the queue pauses the lowest-priority,
newest build, a hung one included (SIGSTOP to its tree; the Kotlin daemon too when it is the only
Gradle build, so an IDE sharing that daemon waits as well), one every 30 s, and resumes the oldest
paused first once memory is normal and it has been paused at least 30 s; "Paused: <build> (memory)" in the plan, each pause
and resume in the log. A build is never paused more than 20 minutes (then it resumes and new
builds wait until memory has been normal for 2 minutes) and never killed. Quitting mac-guard, or
stopping it with a signal (launchctl, logout), resumes what it paused; after a crash its next start
does. A hung build (its gradlew client ended, or 3 times over its
estimate and idle in 80% of 15 minutes of readings) gives its place on; it is not stopped, the log
names it and the plan lists it as "Stalled: ...". If
mac-guard is not running, builds run without the queue. Off switch: `touch ~/.mac-guard/slot-off`.

A socket and not files: Gradle counts every file its build logic reads while configuring (even
through a raw FileChannel or on another thread) as an input of the configuration cache, so queue
files would throw that cache away after every build. `install.sh` restarts mac-guard and updates
the script only when no Gradle build runs.

Test: `tests/slot-test.sh` runs real Gradle builds of tiny projects against a headless queue
(`mac-guard serve`) in a throwaway Gradle home: queued configuration, a light build that does
not wait, a configuration-cache hit, a failed build freeing the slot, priority order, task names, the
memory gate (with a stand-in reading in `MAC_GUARD_ROOM_FILE`), one daemon with an
included build and the configuration cache, and two small builds one after the other.

Waiting before the start is the normal queue: a paused Gradle build holds locks the others need
(seen with three release builds), so the queue pauses one only to keep the Mac from hanging.

**What the guard does on its own (every 3 s):**
- A Mac app stopped for 20 s (it looks "not responding"): it sends it the continue signal.
- Memory critical while builds run, or disk under 20 GB free (swap grows on it): a notification.
- Memory log: `~/.mac-guard/mem.tsv` lists the top memory users by app (footprint, as Activity
  Monitor counts it), wired memory (GPU models such as Ollama), swap used and disk free. Every
  minute while amber or red, every 10 minutes when green, at once when the level gets worse.
  Under 2 MB (older lines move to `mem.tsv.1`). Read it after a hang: `tail -20 ~/.mac-guard/mem.tsv`.
- Swap is read as swap room: free space in the swap files plus free disk above 10 GB. macOS adds
  swap files as needed, so the files alone read near 0 on a healthy Mac (0 right after a boot).

- Disk under 30 GB free (swap grows on this disk): auto clean (at most once in 6 hours; under 20 GiB, every 30 minutes at most), through the safe clean path.
  Only this list: `~/.gradle/caches/build-cache-1` (at most once in 6 hours, never while a Gradle
  daemon works), old `caches/transforms-*`, wrapper dists of Gradle versions no repo's wrapper and
  no running Gradle uses, disk caches of closed browsers, `build/` folders of the ForgeByte game
  repos and ci-local temp copies (a `build/` or copy changed in the last 2 hours is skipped).
  Never `~/.gradle`, `modules-2`, a version's `caches/<version>` or a worktree: clean worktrees idle 7+ days are only listed in
  the menu, to delete by hand. Each path and the MB freed go to the log.
  `mac-guard autoclean --dry-run` prints what it would delete.
  Worktrees under `~/Documents/code` are looked at only when their folder name starts with a
  prefix listed in `~/.mac-guard/worktree-prefixes` (one per line, `#` comments; no file = none).

- Gradle and Kotlin daemons and workers run at nice 10 (lower priority), so prompts, editors and the UI
  win the CPU while a build runs. Builds are never paused or killed for it.

- Memory amber or red while an Ollama model is loaded (`llama-server`, a local model):
  `ollama stop <model>` for each model `ollama ps` lists, at most once in 5 minutes. It frees 4-5 GB
  and loses no work: the next call loads it again (a call running at that moment may fail). Each
  unload goes to the log and to `mem.tsv` as a `note` line.
- Last resort, swap room under 1 GB: a notification, the Ollama model unloaded (above), and the
  queue's memory pause (two readings, 20 minutes at most) starts even when free memory is not yet critical.

It never kills a process. Never touched: system processes (WindowServer, launchd, loginwindow).

**Menu:** Wake frozen apps now (continue signal to every process of every app, hung or stopped) · Pause busy builds for 45 s · Resume everything paused ·
Open log · Quit (resumes builds first).

    ./install.sh            build, install to ~/Applications, start at every login, add the slot
    ./install.sh --remove   stop it and remove the slot (resumes anything it paused)
    mac-guard status        the same numbers in a terminal
    mac-guard queue         the build plan: who builds now, who is next, estimated times
    mac-guard clean <path>  delete build output or caches safely: waits for the build slot and
                            until no Gradle daemon works, then deletes; refuses paths outside
                            the home folder or less than two folders deep (~, ~/.gradle)

Log: `~/Library/Logs/mac-guard.log`. Tests: `cargo test`.

## Heavy jobs that are not Gradle

`mac-guard run <name> -- <command> [args...]` runs a heavy job (for example an ffmpeg video render) in its turn in the build queue: it waits behind every Gradle build, runs alone, and is never paused. Without a running mac-guard it runs at once.

## Swap alert

When the swap files go over 80 % used, mac-guard writes one alert file (swap, swap room, disk and memory) into the folder named in `~/.mac-guard/alert-dir`. One alert per crossing, at most one an hour (kept across restarts in `~/.mac-guard/swap-alert.state`); it alerts again after swap drops under 75 %. No file, no alert.

## License

MIT, see `LICENSE`.
