# mac-guard

A menu bar gauge that shows whether the Mac has room, and a guard that keeps it responsive while
several Gradle builds and Claude sessions run. One Rust app, about 15 MB of memory.

**The gauge:** a ring that fills with memory use. Green = fine, amber = getting low, red =
critical. Pause bars in the middle (and `⏸1`) mean the guard holds a build. Click it for memory,
swap, disk, the builds, the build slot and the Claude sessions.

**What it does on its own (every 3 s):**
- Memory critical (12% free or less, or under 700 MB swap left) and two or more Gradle builds
  working: it pauses the youngest (SIGSTOP) so the oldest finishes first, and resumes it (SIGCONT)
  once memory stays OK for 15 s, or after 5 minutes at most. One build alone is never paused:
  that frees nothing. You get a notification instead.
- A Mac app stopped for 20 s (it looks "not responding"): it sends it the continue signal.
- Disk under 8 GB free: a notification.

It never kills a process. Never touched: UI-test, log_watch, adb, system processes.

**The build slot** (`gradle/mac-guard-slot.init.gradle`, installed into `~/.gradle/init.d`): R8,
`minify…` and `lintVital…` tasks are the memory peaks of an Android build. When memory is tight
(under 35% free or 2 GB swap), a second build waits before its R8 until the first build ends, at
most 5 minutes. With room to spare nothing waits. Any error lets the build run; a crashed build
frees the slot. Off switch: `touch ~/.mac-guard/slot-off`.

**Menu:** Wake frozen apps now · Pause busy builds for 45 s · Resume everything paused ·
Open log · Quit (resumes builds first).

    ./install.sh            build, install to ~/Applications, start at every login, add the slot
    ./install.sh --remove   stop it and remove the slot (resumes anything it paused)
    mac-guard status        the same numbers in a terminal

Log: `~/Library/Logs/mac-guard.log`. Tests: `cargo test`.
