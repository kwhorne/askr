#!/usr/bin/env bash
# Run a real Laravel schedule under Askr's scheduler and check when its tasks ran.
#
#   scripts/scheduler-smoke.sh --binary target/debug/askr
#
# Takes four to five minutes, because a minute is what is being tested. It covers what the
# e2e tests cannot with their stand-in for Laravel's kernel:
#
#   - a sub-minute task repeats in every minute, not only in the process's first. Laravel
#     reads the clock when the command object is made, and the scheduler's process keeps it.
#   - when the process is recycled (every three runs here, 60 by default), no minute is
#     skipped and none is run twice.
#
# Exits 0 when both hold, 1 when one does not, 2 when it could not run at all.

set -uo pipefail

TARGET=""
while [ $# -gt 0 ]; do
  case "$1" in
    --binary) TARGET=$2; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
[ -x "$TARGET" ] || { echo "--binary PATH, an askr executable" >&2; exit 2; }

REPO=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d "${TMPDIR:-/tmp}/askr-scheduler.XXXXXX")
PID=""
cleanup() {
  [ -n "$PID" ] && kill "$PID" 2>/dev/null && wait "$PID" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "creating a fresh Laravel app"
composer create-project laravel/laravel "$WORK/app" --no-interaction --prefer-dist --quiet \
  || { echo "composer create-project failed" >&2; exit 2; }

# Each task writes its name, the time and the process it ran in.
cat >> "$WORK/app/routes/console.php" <<'PHP'

$log = fn (string $task) => fn () => file_put_contents(
    storage_path('runs.log'), $task.' '.time().' '.getmypid()."\n", FILE_APPEND);
\Illuminate\Support\Facades\Schedule::call($log('repeating'))->everyFifteenSeconds()->name('repeating');
\Illuminate\Support\Facades\Schedule::call($log('minutely'))->everyMinute()->name('minutely');
PHP

RUNS="$WORK/app/storage/runs.log"
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
ASKR_APP_BASE="$WORK/app" SESSION_DRIVER=array CACHE_STORE=file ASKR_SCHEDULER_TICKS=3 \
  "$TARGET" serve --root "$WORK/app/public" --listen "127.0.0.1:$PORT" --workers 1 \
  --scheduler-script "$REPO/examples/askr-scheduler.php" > "$WORK/askr.log" 2>&1 &
PID=$!

# The fourth minute is the first of the second process.
deadline=$((SECONDS + 330))
while [ "$(grep -c '^minutely' "$RUNS" 2>/dev/null)" != 4 ]; do
  if ! kill -0 "$PID" 2>/dev/null || [ "$SECONDS" -ge "$deadline" ]; then
    echo "the scheduler did not get through four minutes" >&2
    cat "$RUNS" 2>/dev/null; tail -40 "$WORK/askr.log" >&2; exit 2
  fi
  sleep 1
done

python3 -I - "$RUNS" <<'PY'
import collections, sys, time
tasks, processes = collections.defaultdict(list), []
for line in open(sys.argv[1]):
    task, at, pid = line.split()
    tasks[task].append(int(at))
    if pid not in processes: processes.append(pid)
minutes = [at // 60 for at in tasks['minutely']]
repeats = collections.Counter(at // 60 for at in tasks['repeating'])
for m in minutes:
    seconds = [at % 60 for at in tasks['repeating'] if at // 60 == m]
    print(f"      {time.strftime('%H:%M', time.localtime(m * 60))}  repeating at seconds {seconds}")
failed = 0
def check(label, ok):
    global failed; failed += not ok; print(('ok    ' if ok else 'FAIL  ') + label)
check('every minute ran, once, across the recycle', minutes == list(range(minutes[0], minutes[0] + 4)))
check('the process was recycled', len(processes) == 2)
# Three, not four: a loaded machine may start the last repeat after the minute is over.
check("a sub-minute task repeats in the process's first minute", repeats[minutes[0]] >= 3)
check('and in its second', repeats[minutes[1]] >= 3)
sys.exit(1 if failed else 0)
PY
status=$?
[ "$status" = 0 ] || tail -40 "$WORK/askr.log"
exit "$status"
