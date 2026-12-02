#!/bin/sh
# Checks the Gradle build slot (gradle/mac-guard-slot.init.gradle) with real Gradle builds of tiny
# projects, in a throwaway Gradle home and slot folder, so it never touches real builds or caches.
#   1. two heavy builds: the second waits before its settings until the first has ended
#   2. every build queues (a compile too); only IDE sync and admin tasks run at once
#   3. configuration-cache hit: the second waits before its first task
#   4. a heavy build that fails frees the slot
#   5. priority: a release build that joins the queue later still goes before a publish build
#   6. two builds that both store a configuration cache entry do not take turns (Gradle swaps the
#      configuration phase's services for new ones before the tasks: the slot must survive that)
#   7. only a task's own name counts; compile, bench and unit-test builds queue too
#   8. memory gate: a queued build waits for room before it starts, an IDE sync never waits
#      (MAC_GUARD_ROOM_FILE stands in for this Mac's memory, so real memory never blocks the test)
#   9. one daemon, an included build and the configuration cache: each build ends, the slot is free
#  10. memory budget: two small builds run at once when they fit (MAC_GUARD_ROOM_FILE: `mem <MB>`)
#  11. SIGTERM to the queue server resumes what it paused (a stand-in Gradle daemon)
# Usage: tests/slot-test.sh   (GRADLE=/path/to/bin/gradle to pick a Gradle; default: newest wrapper)
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
INIT="$ROOT/gradle/mac-guard-slot.init.gradle"
G=${GRADLE:-$(ls -d "$HOME"/.gradle/wrapper/dists/gradle-*-bin/*/gradle-*/bin/gradle 2>/dev/null | sort -V | tail -1)}
[ -x "$G" ] || { echo "no Gradle found; set GRADLE"; exit 2; }
T=$(mktemp -d "${TMPDIR:-/tmp}/mac-guard-slot-test.XXXXXX")
export GRADLE_USER_HOME="$T/gradle-home" MAC_GUARD_DIR="$T/slot" MAC_GUARD_ROOM_FILE="$T/room"
echo "mem 1000" > "$T/room"   # room, and memory for one build at a time (cases 1-8)
# the queue: a headless mac-guard on this test's own socket
(cd "$ROOT" && cargo build -q) || exit 2
"$ROOT/target/debug/mac-guard" serve & SERVER=$!
trap 'kill $SERVER 2>/dev/null' EXIT
while [ ! -S "$MAC_GUARD_DIR/q.sock" ]; do sleep 0.2; done
now() { python3 -c 'import time; print(int(time.time() * 1000))'; }
fails=0
check() { if [ "$1" = ok ]; then echo "  ok   $2"; else echo "  FAIL $2"; fails=$((fails + 1)); fi; }

project() { # name, task: a settings script that takes 3 s and one task that takes 4 s
  mkdir -p "$T/$1"
  cat > "$T/$1/settings.gradle" <<EOF
rootProject.name = "$1"
println "SETTINGS \${System.currentTimeMillis()}"
Thread.sleep(3000)
EOF
  cat > "$T/$1/build.gradle" <<EOF
def fail = providers.gradleProperty("fail").isPresent()
// newer Gradle (9.8) has its own prepareKotlinBuildScriptModel: add to it, do not register again
(tasks.names.contains("$2") ? tasks.named("$2") : tasks.register("$2")).configure {
    doLast {
        println "START \${System.currentTimeMillis()}"
        Thread.sleep(4000)
        if (fail) throw new GradleException("failed on purpose")
        println "END \${System.currentTimeMillis()}"
    }
}
EOF
}
run() { # project, log, extra args...
  p=$1; log=$2; shift 2
  "$G" -p "$T/$p" --no-daemon -I "$INIT" -Dorg.gradle.jvmargs=-Xmx256m "$@" > "$T/$log" 2>&1
  echo "EXIT $? $(now)" >> "$T/$log"
}
at() { grep -m1 "^$2 " "$T/$1" | awk '{print $2}'; }   # log, marker -> ms
code() { grep "^EXIT" "$T/$1" | awk '{print $2}'; }
first() { s=$(at "$1" SETTINGS); [ -n "$s" ] && echo "$s" || at "$1" START; }
last() { e=$(at "$1" END); [ -n "$e" ] && echo "$e" || at "$1" START; }  # a failed build has no END
apart() { # two builds' work never overlaps, whichever went first
  [ "$(first "$2")" -gt "$(last "$1")" ] || [ "$(first "$1")" -gt "$(last "$2")" ]
}

project heavy1 assembleRelease
project heavy2 bundleRelease
project light compileDebugKotlin
project lib publishLib
project app bundleRelease
project store1 assembleRelease
project store2 bundleRelease
project androidtest compileDebugAndroidTestKotlin
project bench bundleBench
project unitrel testReleaseUnitTest
project pathrel bundleRelease
project sync prepareKotlinBuildScriptModel
echo "Gradle: $G"

echo "1+2. two heavy builds, a compile and an IDE sync"
run heavy1 h1.log assembleRelease & J1=$!; sleep 1
run heavy2 h2.log bundleRelease & J2=$!; sleep 1
run light l.log compileDebugKotlin & J3=$!; sleep 1
run sync y.log prepareKotlinBuildScriptModel
wait $J1 $J2 $J3
[ "$(code h1.log)$(code h2.log)$(code l.log)$(code y.log)" = 0000 ] && r=ok || r=no; check $r "all four succeed"
apart h1.log h2.log && r=ok || r=no
check $r "the second heavy build read its settings only after the first ended"
apart h1.log l.log && apart h2.log l.log && grep -q "mac-guard: queued behind" "$T/l.log" && r=ok || r=no
check $r "the compile build queued too and never overlapped a heavy build"
early=$(at h1.log END); [ "$(at h2.log END)" -lt "$early" ] && early=$(at h2.log END)
[ "$(at y.log SETTINGS)" -lt "$early" ] && r=ok || r=no
check $r "the IDE sync did not wait (it began while the first heavy build ran)"

echo "3. configuration-cache hit"
run heavy1 s1.log assembleRelease --configuration-cache   # store the cache entries
run heavy2 s2.log bundleRelease --configuration-cache
run heavy1 c1.log assembleRelease --configuration-cache & J1=$!; sleep 1
run heavy2 c2.log bundleRelease --configuration-cache
wait $J1
grep -q "Reusing configuration cache" "$T/c1.log" && grep -q "Reusing configuration cache" "$T/c2.log" &&
  ! grep -q "^SETTINGS" "$T/c1.log" "$T/c2.log" && r=ok || r=no
check $r "both reused their configuration cache (no settings read)"
apart c1.log c2.log && r=ok || r=no
check $r "the second started its task only after the first ended"

echo "4. a failed build frees the slot"
run heavy1 f1.log assembleRelease -Pfail & J1=$!; sleep 1
run heavy2 f2.log bundleRelease
wait $J1
[ "$(code f1.log)" != 0 ] && [ "$(code f2.log)" = 0 ] && r=ok || r=no; check $r "heavy1 failed, heavy2 succeeded"
apart f1.log f2.log && r=ok || r=no
check $r "the two did not overlap, failed or not"
[ "$("$ROOT/target/debug/mac-guard" queue)" = "Build queue: empty" ] && r=ok || r=no
check $r "nothing is left holding or waiting"

echo "5. priority order"
run heavy1 p1.log assembleRelease & J1=$!; sleep 2
run lib p2.log publishLib & J2=$!; sleep 2
run app p3.log bundleRelease
wait $J1 $J2
[ "$(code p1.log)$(code p2.log)$(code p3.log)" = 000 ] && r=ok || r=no; check $r "all three succeed"
grep -q "mac-guard: queued behind" "$T/p2.log" && grep -q "mac-guard: queued behind" "$T/p3.log" && r=ok || r=no
check $r "both later builds queued"
apart p1.log p3.log && apart p3.log p2.log && [ "$(first p3.log)" -lt "$(first p2.log)" ] && r=ok || r=no
check $r "the release build went before the publish build that queued first"
grep -q "^heavy1|assembleRelease	" "$MAC_GUARD_DIR/history.tsv" && r=ok || r=no
check $r "the time each build held the slot is recorded for estimates"

echo "6. storing the configuration cache"
run store1 s6a.log assembleRelease --configuration-cache & J1=$!; sleep 1
run store2 s6b.log bundleRelease --configuration-cache
wait $J1
grep -q "Configuration cache entry stored" "$T/s6a.log" && grep -q "Configuration cache entry stored" "$T/s6b.log" && r=ok || r=no
check $r "both stored a cache entry"
apart s6a.log s6b.log && r=ok || r=no
check $r "one ran from settings to its last task before the other began"

echo "7. only the task's own name counts"
run heavy1 k1.log assembleRelease & J1=$!; sleep 1
run pathrel k2.log :bundleRelease & J2=$!; sleep 1
run androidtest k3.log :compileDebugAndroidTestKotlin & J3=$!
run bench k4.log bundleBench & J4=$!
run unitrel k5.log testReleaseUnitTest
wait $J1 $J2 $J3 $J4
[ "$(code k1.log)$(code k2.log)$(code k3.log)$(code k4.log)$(code k5.log)" = 00000 ] && r=ok || r=no; check $r "the builds succeed"
apart k1.log k2.log && r=ok || r=no
check $r "a heavy task given with its path (:bundleRelease) still queued"
grep -q "mac-guard: queued behind" "$T/k3.log" && grep -q "mac-guard: queued behind" "$T/k4.log" \
  && grep -q "mac-guard: queued behind" "$T/k5.log" && r=ok || r=no
check $r "compileDebugAndroidTestKotlin, bundleBench and testReleaseUnitTest queued too"
r=ok; for a in k1 k2 k3 k4 k5; do for b in k1 k2 k3 k4 k5; do [ $a \< $b ] && { apart $a.log $b.log || r=no; }; done; done
check $r "none of the five overlapped"
grep -q "^pathrel|bundleRelease	" "$MAC_GUARD_DIR/history.tsv" && r=ok || r=no
check $r "the history key is the project and the task's own name"

echo "8. memory gate"
echo "memory 10% free (test)" > "$T/room"
run heavy1 g1.log assembleRelease & J1=$!; sleep 6
run sync g2.log prepareKotlinBuildScriptModel
opened=$(now); echo "mem 1000" > "$T/room"
wait $J1
[ "$(code g1.log)$(code g2.log)" = 00 ] && r=ok || r=no; check $r "both succeed"
grep -q "mac-guard: queued behind low room (memory 10% free (test))" "$T/g1.log" && r=ok || r=no
check $r "the heavy build said it waits for room"
[ "$(at g1.log SETTINGS)" -gt "$opened" ] && r=ok || r=no
check $r "the heavy build read its settings only after the room came back"
[ "$(at g2.log SETTINGS)" -lt "$opened" ] && r=ok || r=no
check $r "the IDE sync did not wait for room"

echo "9. a long-lived daemon, an included build and the configuration cache (19 Nov: 9 h hang)"
# A larger project's shape: build-logic is an included build, the configuration cache is on, and one
# Gradle daemon runs build after build. Each build must end, and leave the slot free.
mkdir -p "$T/incl/build-logic"
cat > "$T/incl/build-logic/settings.gradle" <<'EOF'
rootProject.name = "build-logic"
EOF
cat > "$T/incl/build-logic/build.gradle" <<'EOF'
tasks.register("logic") { doLast { println "LOGIC" } }
EOF
cat > "$T/incl/settings.gradle" <<'EOF'
rootProject.name = "incl"
includeBuild("build-logic")
EOF
cat > "$T/incl/build.gradle" <<'EOF'
tasks.register("testDebugUnitTest") {
    dependsOn(gradle.includedBuild("build-logic").task(":logic"))
    doLast { println "START ${System.currentTimeMillis()}"; Thread.sleep(2000); println "END ${System.currentTimeMillis()}" }
}
EOF
drun() { # a build in a test daemon (its own Gradle home: never the Mac's daemons); ends itself 20 s idle
  log=$1; shift
  perl -e 'alarm 120; exec @ARGV' "$G" -p "$T/incl" --daemon -I "$INIT" -Dorg.gradle.jvmargs=-Xmx256m \
    -Dorg.gradle.daemon.idletimeout=20000 --configuration-cache testDebugUnitTest "$@" > "$T/$log" 2>&1
  echo "EXIT $? $(now)" >> "$T/$log"
}
drun d1.log
[ "$(code d1.log)" = 0 ] && r=ok || r=no; check $r "the first build (storing the cache) ends"
sleep 1
[ "$("$ROOT/target/debug/mac-guard" queue)" = "Build queue: empty" ] && r=ok || r=no
check $r "nothing holds the slot after it"
drun d2.log
[ "$(code d2.log)" = 0 ] && grep -q "Reusing configuration cache" "$T/d2.log" && r=ok || r=no
check $r "a second build in the same daemon (cache hit) ends"
sleep 1
[ "$("$ROOT/target/debug/mac-guard" queue)" = "Build queue: empty" ] && r=ok || r=no
check $r "nothing holds the slot after it either"

echo "10. memory for two: two small builds run at once"
project small1 lintDebug
project small2 lintDebug
echo "mem 30000" > "$T/room"   # 30 GB for builds: two lint runs (2 GB each, 4 GB margin) fit
run small1 m1.log lintDebug & J1=$!; sleep 1
run small2 m2.log lintDebug
wait $J1
[ "$(code m1.log)$(code m2.log)" = 00 ] && r=ok || r=no; check $r "both succeed"
apart m1.log m2.log && r=no || r=ok
check $r "they ran at the same time"
echo "mem 1000" > "$T/room"

echo "11. stopped by a signal: what it paused runs again"
# a stand-in Gradle daemon (its command says GradleDaemon), stopped as a memory pause would, and
# listed where a pause writes it; a second queue server on its own folder gets SIGTERM
D2="$T/slot11"; mkdir -p "$D2"
bash -c 'exec -a GradleDaemon sleep 120' & FAKE=$!
sleep 0.5; kill -STOP $FAKE
echo "$FAKE" > "$D2/queue-paused"
MAC_GUARD_DIR="$D2" "$ROOT/target/debug/mac-guard" serve & S2=$!
while [ ! -S "$D2/q.sock" ]; do sleep 0.2; done
kill -TERM $S2; sleep 2
state=$(ps -o stat= -p $FAKE | cut -c1)
[ "$state" != "T" ] && r=ok || r=no; check $r "the paused build runs again (state $state)"
grep -q "stopped by a signal" "$D2/mac-guard.log" && r=ok || r=no
check $r "it logged in its own folder (never the Mac's real log)"
ps -p $S2 > /dev/null && r=no || r=ok; check $r "the server ended"
kill $FAKE 2>/dev/null

if [ "$fails" = 0 ]; then echo "PASS"; else echo "FAIL ($fails), logs in $T"; exit 1; fi
