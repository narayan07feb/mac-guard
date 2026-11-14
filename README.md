# mac-guard

A menu bar gauge that shows whether the Mac has room, a build slot that runs one heavy Gradle
build at a time, and a guard that wakes frozen apps. One Rust app, about 15 MB of memory.

**The gauge:** a ring that fills with memory use. Green = fine, amber = getting low, red =
critical. Click it for memory, swap, disk, the builds, the build slot and the Claude sessions.

**The build slot** (`gradle/mac-guard-slot.init.gradle`, installed into `~/.gradle/init.d`):
a build asked to release, bundle, install, minify or publish waits before its first task until
the previous one has ended. Light builds (compile, unit tests, lint, debug assemble) never wait.
The menu shows who holds the slot and how many wait. A failed or crashed build frees the slot;
any error lets the build run without it. Off switch: `touch ~/.mac-guard/slot-off`.
Change the slot script only when no Gradle build runs: builds that start while Gradle compiles
the new script into its shared cache can fail once (seen in testing).

Builds are never paused halfway: a paused Gradle build holds locks the running one needs
(seen live with three release builds), so waiting before the start is the only safe queue.

**What the guard does on its own (every 3 s):**
- A Mac app stopped for 20 s (it looks "not responding"): it sends it the continue signal.
- Memory critical while builds run, or disk under 8 GB free: a notification.

It never kills a process. Never touched: system processes (WindowServer, launchd, loginwindow).

**Menu:** Wake frozen apps now · Pause busy builds for 45 s · Resume everything paused ·
Open log · Quit (resumes builds first).

    ./install.sh            build, install to ~/Applications, start at every login, add the slot
    ./install.sh --remove   stop it and remove the slot (resumes anything it paused)
    mac-guard status        the same numbers in a terminal
    mac-guard clean <path>  delete build output or caches safely: waits for the build slot and
                            until no Gradle daemon works, then deletes; refuses paths outside
                            the home folder or less than two folders deep (~, ~/.gradle)

Log: `~/Library/Logs/mac-guard.log`. Tests: `cargo test`.
