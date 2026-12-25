<?php

/**
 * Askr scheduler sidecar — the built-in cron.
 *
 * Boots the app once and runs `schedule:run` every interval (default 60s), so
 * you don't need a `* * * * * php artisan schedule:run` crontab entry. Enable
 * with `askr serve --scheduler-script examples/askr-scheduler.php` (or the
 * `[scheduler]` section of askr.toml).
 *
 * The process exits after a while so the supervisor respawns a fresh one
 * (bounding any long-run state drift). Tunables via env:
 *   ASKR_SCHEDULER_INTERVAL   seconds between runs (default 60)
 *   ASKR_SCHEDULER_TICKS      runs before self-recycle (default 60)
 *
 * Sub-minute tasks (`everyThirtySeconds()` and the like) repeat within the minute, as under
 * cron. Two exceptions: with an interval under 60 they run once per interval, and in the
 * last run before a recycle they run once.
 */

use Illuminate\Console\Scheduling\Schedule;
use Illuminate\Console\Scheduling\ScheduleRunCommand;
use Illuminate\Support\Facades\Date;
use Symfony\Component\Console\Output\StreamOutput;

// No JIT in this process.
//
// With `opcache.jit=tracing`, PHP 8.5.12 corrupts return values here once `schedule:run` has
// become hot: a stray object comes back where a command returned nothing. While that lasts no
// scheduled task runs, and some minutes later the process crashes. A crash during a task
// leaves its `withoutOverlapping()` lock behind, so the task is skipped until the lock
// expires, a day by default. This is one process that sleeps nearly all the time, so it has
// nothing to gain from the JIT. Silenced because PHP warns when the JIT is already off.
@ini_set('opcache.jit', 'off');

// The embed SAPI has no CLI argv/$_SERVER; Symfony Console reads a few of these
// (e.g. DumpCompletionCommand uses $_SERVER['PHP_SELF']). Provide sane values.
$_SERVER['PHP_SELF'] = $_SERVER['SCRIPT_NAME'] = $_SERVER['SCRIPT_FILENAME'] = 'artisan';
$_SERVER['argv'] = $argv = ['artisan', 'schedule:run'];
$_SERVER['argc'] = $argc = count($argv);

$base = getenv('ASKR_APP_BASE') ?: dirname(__DIR__);

require $base . '/vendor/autoload.php';
$app = require $base . '/bootstrap/app.php';

/** @var \Illuminate\Contracts\Console\Kernel $kernel */
$kernel = $app->make(Illuminate\Contracts\Console\Kernel::class);
$kernel->bootstrap();

$output = new StreamOutput(fopen('php://stdout', 'w'));

// Not the STDERR constant: only PHP's CLI defines it, and this runs in the embed SAPI.
$stderr = fopen('php://stderr', 'w');

$interval = max(1, (int) (getenv('ASKR_SCHEDULER_INTERVAL') ?: 60));
$maxTicks = max(1, (int) (getenv('ASKR_SCHEDULER_TICKS') ?: 60));

// The interval served last, counted from the epoch. The one this process starts in counts
// as served, so a respawn in the middle of a minute does not run that minute twice.
$served = intdiv(time(), $interval);

for ($tick = 1; ; $tick++) {
    // Align to the interval boundary (like cron's minute boundary at 60s).
    //
    // Only while the current interval has been served. `schedule:run` stays until the
    // minute is over when the application has sub-minute tasks, so it returns just inside
    // the next one. Sleeping to the boundary after that would skip a whole minute, and a
    // daily task on that minute would not run that day.
    while (($now = intdiv(time(), $interval)) === $served) {
        sleep($interval - (time() % $interval));
    }

    // A run that took several intervals leaves some that nothing can serve afterwards. Said
    // out loud, because a task that was due in one of them did not run.
    if ($now - $served > 1) {
        fwrite($stderr, sprintf(
            "askr-scheduler: %d interval(s) of %ds passed without a run, before %s\n",
            $now - $served - 1,
            $interval,
            gmdate('Y-m-d H:i:s\Z', $now * $interval)
        ));
    }

    $served = $now;

    // An exception here has escaped `schedule:run` itself: a task that fails is caught and
    // reported by Laravel. Uncaught, it would end the process, and the supervisor's respawn
    // costs the minute that is running. So it is reported, and the next interval tried.
    try {
        // `schedule:run` repeats sub-minute tasks until the end of the minute its command
        // object was made in. Cron makes a new one every minute; Artisan here keeps the
        // first, so from the second run on that minute was over and nothing was repeated.
        $command = $app->make(ScheduleRunCommand::class);

        if (property_exists($command, 'startedAt')) {
            (function () {
                $this->startedAt = Date::now();
            })->call($command);
        }

        // Repeating keeps `schedule:run` until the next minute has begun. The last run must
        // end inside its own, or the next process counts that new minute as served and it is
        // skipped. With a shorter interval, every run must.
        if ($interval < 60 || $tick >= $maxTicks) {
            foreach ($app->make(Schedule::class)->events() as $event) {
                $event->repeatSeconds = null;
            }
        }

        $rc = $kernel->call('schedule:run', [], $output);

        // The declared return type makes a non-int impossible, unless PHP itself is at fault,
        // which it has been.
        if (! is_int($rc)) {
            fwrite($stderr, sprintf(
                "askr-scheduler: schedule:run returned %s, expected int%s\n",
                get_debug_type($rc),
                is_object($rc) ? ' (' . $rc::class . ')' : ''
            ));
        }
    } catch (\Throwable $e) {
        // It cannot be told from here which tasks ran, so the message does not claim to know.
        fwrite($stderr, sprintf(
            "askr-scheduler: %s escaped schedule:run at %s:%d — %s\n" .
            "askr-scheduler:   tasks due in this interval may not have run. Continuing.\n",
            $e::class,
            $e->getFile(),
            $e->getLine(),
            $e->getMessage()
        ));
    }

    // Recycle, but not with an interval waiting: the next process would count it as served.
    // Twice the ticks is the limit, for a schedule that is always late.
    $waiting = intdiv(time(), $interval) !== $served;

    if ($tick >= $maxTicks && (! $waiting || $tick >= 2 * $maxTicks)) {
        break;
    }
}

exit(0);
