#!/bin/sh
# Builds mac-guard.app, puts it in ~/Applications and starts it at every login (launchd agent,
# restarted if it ever stops), and adds the Gradle build slot to ~/.gradle/init.d. Undo: ./install.sh --remove (it resumes anything it paused first).
set -e
LABEL=local.mac-guard
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
APP="$HOME/Applications/mac-guard.app"
cd "$(dirname "$0")"

stop() {
  launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
  while launchctl print "gui/$(id -u)/$LABEL" >/dev/null 2>&1; do sleep 0.5; done
  # never leave a build paused: resume what the guard held
  if [ -f "$HOME/.mac-guard/paused" ]; then
    while read -r pid; do kill -CONT "$pid" 2>/dev/null || true; done < "$HOME/.mac-guard/paused"
    rm -f "$HOME/.mac-guard/paused"
  fi
}

if [ "$1" = "--remove" ]; then
  stop
  rm -f "$PLIST" "$HOME/.gradle/init.d/mac-guard-slot.init.gradle"
  echo "removed $LABEL and the Gradle build slot (the app stays in $APP)"
  exit 0
fi

cargo build --release
# restarting mac-guard restarts the build queue: never while a Gradle build runs. A build's CPU
# can dip for a moment (GC, disk), so it takes three quiet checks in a row, and an empty queue.
busy() {
  ps -axo %cpu=,command= | awk '/GradleDaemon/ && $1 > 30 { b = 1 } END { exit !b }' ||
    "$HOME/.local/bin/mac-guard" queue 2>/dev/null | grep -q "^Building:" ||
    [ -f "$HOME/.mac-guard/slot.holder" ]
}
quiet=0
while [ "$quiet" -lt 3 ]; do
  if busy; then
    quiet=0
    echo "waiting for running Gradle builds before restarting mac-guard..."
  else
    quiet=$((quiet + 1))
  fi
  sleep 10
done
stop
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$HOME/Library/LaunchAgents"
cp target/release/mac-guard "$APP/Contents/MacOS/mac-guard"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>mac-guard</string>
  <key>CFBundleIdentifier</key><string>$LABEL</string>
  <key>CFBundleExecutable</key><string>mac-guard</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
</dict>
</plist>
PLIST
codesign --force --sign - "$APP"
cat > "$PLIST" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>$APP/Contents/MacOS/mac-guard</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/mac-guard.err</string>
</dict>
</plist>
PLIST
launchctl bootstrap "gui/$(id -u)" "$PLIST"
# `mac-guard status` and `mac-guard clean <paths>` from any terminal or session
mkdir -p "$HOME/.local/bin"
ln -sf "$APP/Contents/MacOS/mac-guard" "$HOME/.local/bin/mac-guard"
# one heavy Gradle build at a time on this Mac. Replaced only when it changed and no Gradle build
# runs: a build that starts while Gradle compiles a new init script can fail once.
SLOT="$HOME/.gradle/init.d/mac-guard-slot.init.gradle"
mkdir -p "$HOME/.gradle/init.d"
if ! cmp -s gradle/mac-guard-slot.init.gradle "$SLOT"; then
  cp gradle/mac-guard-slot.init.gradle "$SLOT.new" && mv -f "$SLOT.new" "$SLOT"
  echo "build slot updated"
fi
echo "installed: $APP, starts at login; log ~/Library/Logs/mac-guard.log"
