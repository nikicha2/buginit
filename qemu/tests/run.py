#!/usr/bin/env python3
"""Boot Buginit in QEMU once per supervision scenario and check its console log.

Usage: run.py [SCENARIO...]    (a scenario name or a prefix of it, e.g. "05")

Every scenario gets its own virtual machine. It uses the kernel and root
filesystem of `make run`, with /etc/buginit replaced by the unit files in
scenarios/<name>/. Other files there are installed in /bin, Rust programs after
compiling them, and a file called init replaces /init. Run it through
`make test-qemu`, which builds Buginit first.

A file NAME@COUNT.service in a scenario is not a Buginit feature. This script turns
it into the services NAME-1 to NAME-COUNT and replaces %i with their number.
"""

import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TESTS = Path(__file__).resolve().parent
QEMU = TESTS.parent
ROOTFS = QEMU / "rootfs"
KERNEL = QEMU / "vmlinuz"
LOGS = QEMU.parent / "target" / "qemu-tests"

# "tcg" is software emulation. It also works without KVM, but is several times slower.
ACCEL = os.environ.get("QEMU_ACCEL", "kvm")
if ACCEL == "tcg":
    # With one thread per virtual CPU, the kernel occasionally hangs while it boots.
    # See also https://gitlab.com/qemu-project/qemu/-/issues/4669.
    ACCEL = "tcg,thread=single"
# Longest wait for a scenario's last expected event.
TIMEOUT = 30 if ACCEL == "kvm" else 120
# How long to keep watching afterwards for things that must not happen. Without
# RestartSec, an unwanted restart would follow within milliseconds.
SETTLE = 2

RUN = r"TEST uptime=([\d.]+) service=(\S+) run=(\d+) outcome=(\w+)"


class Log:
    """The console output of one boot."""

    def __init__(self, text):
        self.text = text

    def positions(self, pattern):
        return [match.start() for match in re.finditer(pattern, self.text)]

    def count(self, pattern):
        return len(self.positions(pattern))

    def runs(self, service):
        """(guest uptime, outcome) of each time the service's process ran."""
        return [
            (float(uptime), outcome)
            for uptime, name, _, outcome in re.findall(RUN, self.text)
            if name == service
        ]

    def outcomes(self, service):
        return [outcome for _, outcome in self.runs(service)]

    def exits(self, service):
        return self.count(rf"Service {service} \(PID \d+\) exited")


# Messages printed by Buginit.
def started(service):
    return rf"Starting {service} with PID \d+"


def restarted(service):
    return rf"Restarting {service} with PID \d+"


def limit_exhausted(service):
    return rf"restart limit exhausted for service '{service}'"


def spawn_failed(service):
    return rf"failed to spawn service '{service}'"


def respawn_failed(service):
    return rf"failed to restart service '{service}'"


def start_limit_reached(service):
    return respawn_failed(service) + " .*: start limit reached"


def on_failure_started(target, source):
    return rf"OnFailure target '{target}' started as a consequence of '{source}'"


def in_order(log, first, second):
    """Both patterns occur, and `second` never occurs before `first`."""
    firsts, seconds = log.positions(first), log.positions(second)
    return bool(firsts and seconds) and firsts[0] < seconds[0]


# Each check function yields (expectation, passed, what was observed).


def outcomes_are(log, service, expected):
    actual = log.outcomes(service)
    return (
        f"{service} runs {len(expected)} time(s) with outcomes {' '.join(expected)}",
        actual == expected,
        f"outcomes: {' '.join(actual) or 'none'}",
    )


def restarts_are(log, service, expected):
    actual = log.count(restarted(service))
    return (
        f"Buginit restarts {service} {expected} time(s)",
        actual == expected and log.count(started(service)) == 1,
        f"{log.count(started(service))} start(s), {actual} restart(s)",
    )


def limit_reached_after(log, service, exits, limit=limit_exhausted):
    positions = log.positions(limit(service))
    before = Log(log.text[: positions[0]]).exits(service) if positions else 0
    return (
        f"{service} becomes Failed at its limit, after exit {exits}",
        len(positions) == 1 and before == exits,
        f"limit reported {len(positions)} time(s), after exit {before}",
    )


def starts_only_after(log, target, failure, description):
    return (
        f"{target} starts only after {description}",
        in_order(log, failure, started(target)),
        f"{target} was started before that, or one of the two never happened",
    )


def triggered_once(log, target, source):
    actual = log.count(on_failure_started(target, source))
    return (
        f"OnFailure of {source} starts {target} exactly once",
        actual == 1 and log.count(started(target)) == 1,
        f"{actual} start(s) by OnFailure, {log.count(started(target))} in total",
    )


def check_restart_always(log):
    for service, code in (("exits-successfully", "0"), ("exits-unsuccessfully", "1")):
        yield outcomes_are(log, service, [code, code, "hold"])
        yield restarts_are(log, service, 2)


def check_restart_on_failure(log):
    yield outcomes_are(log, "exits-successfully", ["0"])
    yield restarts_are(log, "exits-successfully", 0)
    yield outcomes_are(log, "exits-unsuccessfully", ["1", "1", "hold"])
    yield restarts_are(log, "exits-unsuccessfully", 2)


def check_restart_no(log):
    yield outcomes_are(log, "exits-unsuccessfully", ["1"])
    yield restarts_are(log, "exits-unsuccessfully", 0)


def check_restart_delay(log):
    yield outcomes_are(log, "delayed", ["1", "hold"])
    times = [uptime for uptime, _ in log.runs("delayed")]
    if len(times) < 2:
        return
    first, second = times[:2]
    delay = second - first
    # /proc/uptime has a resolution of 10 ms. The upper bound leaves room for a
    # busy host.
    yield (
        "delayed is restarted no earlier than RestartSec=2s",
        delay >= 1.99,
        f"restarted after {delay:.2f}s",
    )
    yield (
        "delayed is restarted within 1s of the delay expiring",
        delay <= 3,
        f"restarted after {delay:.2f}s",
    )
    ticks = [uptime for uptime, _ in log.runs("ticker") if first < uptime < second]
    yield (
        "ticker (RestartSec=300ms) is restarted repeatedly during the delay",
        len(ticks) >= 3,
        f"{len(ticks)} run(s) during the delay",
    )
    yield (
        "follower (After=delayed) starts during the delay",
        in_order(log, started("follower"), restarted("delayed")),
        "follower did not start before delayed was restarted",
    )


def check_restart_limit(log):
    yield outcomes_are(log, "always-failing", ["1"] * 4)
    yield restarts_are(log, "always-failing", 3)
    yield limit_reached_after(log, "always-failing", 4)


def check_counter_reset(log):
    yield outcomes_are(log, "recovers-once", ["1", "1", "1", "0", "1", "1", "1", "1"])
    yield restarts_are(log, "recovers-once", 7)
    yield limit_reached_after(log, "recovers-once", 8)


def check_on_failure_spawn_error(log):
    failure = spawn_failed("primary")
    yield starts_only_after(log, "recovery", failure, "primary failed to spawn")
    yield triggered_once(log, "recovery", "primary")
    yield outcomes_are(log, "recovery", ["0"])


def check_on_failure_after_exit(log):
    yield limit_reached_after(log, "primary", 2)
    failure = limit_exhausted("primary")
    yield starts_only_after(log, "recovery", failure, "primary became Failed")
    yield triggered_once(log, "recovery", "primary")
    yield outcomes_are(log, "recovery", ["0"])


def check_on_failure_multiple(log):
    failure = spawn_failed("primary")
    yield (
        "recovery-broken is attempted after primary failed, and fails to spawn",
        in_order(log, failure, spawn_failed("recovery-broken"))
        and log.count(spawn_failed("recovery-broken")) == 1,
        f"{log.count(spawn_failed('recovery-broken'))} failed attempt(s)",
    )
    yield (
        "recovery-broken is not reported as started",
        not log.count(on_failure_started("recovery-broken", "primary")),
        "Buginit reported it as started",
    )
    for target in ("recovery-one", "recovery-two"):
        yield starts_only_after(log, target, failure, "primary failed to spawn")
        yield triggered_once(log, target, "primary")
        yield outcomes_are(log, target, ["0"])


def check_limit_and_on_failure(log):
    yield outcomes_are(log, "primary", ["1"] * 3)
    yield restarts_are(log, "primary", 2)
    yield limit_reached_after(log, "primary", 3)
    failure = limit_exhausted("primary")
    yield starts_only_after(log, "recovery", failure, "the restart limit is exhausted")
    yield triggered_once(log, "recovery", "primary")
    yield outcomes_are(log, "recovery", ["0"])


def check_failed_exec(log):
    # Rust waits for the child itself if exec fails, so Buginit must not reap it.
    for name, failed in (("missing", spawn_failed), ("moved", respawn_failed)):
        reports = [log.count(failed(f"{name}-{i}")) for i in range(1, 41)]
        yield (
            f"the failed exec of every {name} service is reported once",
            reports == [1] * 40,
            f"reports per service: {reports}",
        )
    for i in range(1, 4):
        yield restarts_are(log, f"busy-{i}", 300)


def check_exits_while_blocked(log):
    pids = dict(re.findall(r"Starting (\S+) with PID (\d+)", log.text))
    exits = re.findall(r"Service (exiting-\d+) \(PID (\d+)\) exited \D*(\d+)", log.text)
    expected = [(f"exiting-{i}", pids.get(f"exiting-{i}"), str(i)) for i in range(1, 41)]
    yield (
        "the exits of all 40 services are reported once, with their own exit code",
        sorted(exits) == sorted(expected),
        f"{len(exits)} exits, missing or wrong: {sorted(set(expected) - set(exits))}",
    )
    yield (
        "the exit of an orphan is handled as well",
        log.count(r"Orphaned processes reaped: 1\n") == 1,
        "Buginit did not report it",
    )
    yield (
        "the PID of exiting-1 is requested for successor before the exit is handled",
        log.count(rf"TEST next PID: {pids.get('exiting-1')}\n") == 1,
        "block-buginit could not set the next PID",
    )
    yield (
        "successor gets a PID of its own",
        list(pids.values()).count(pids.get("successor")) == 1,
        f"successor has PID {pids.get('successor')}",
    )
    yield (
        "successor is not affected by the exits",
        "successor" in pids and not log.exits("successor"),
        "successor was never started, or its exit was reported",
    )


def check_many_exits(log):
    yield restarts_are(log, "crowd", 1)
    found = re.findall(r"TEST the second run finds (\d+) processes", log.text)
    yield (
        "all 300 processes of the first run are reaped before the restart",
        found == ["0"],
        f"the second run still finds {' '.join(found)}",
    )
    reported = re.findall(r"Orphaned processes reaped: (\d+)", log.text)
    yield (
        "they are reported in one message, and later orphans do not get one each",
        reported == ["300"],
        f"{len(reported)} messages: {' '.join(reported)}",
    )


def check_process_cleanup(log):
    for service, outcomes in (("succeeding", "0 0 hold"), ("failing", "1 1 1")):
        yield outcomes_are(log, service, outcomes.split())
        found = re.findall(rf"TEST {service} finds (\d+) workers", log.text)
        yield (
            f"no run of {service} finds workers of an earlier one",
            found == ["0"] * 3,
            f"workers found by each run: {' '.join(found)}",
        )
    yield triggered_once(log, "recovery", "failing")
    left = re.findall(r"TEST workers left: (.*)", log.text)
    yield (
        "in the end, only the running service has workers",
        left == ["failing 0, once 0, succeeding 3"],
        " ".join(left) or "nothing reported",
    )
    yield outcomes_are(log, "escaping", ["1", "hold"])


def check_kill_own_group(log):
    exits = re.findall(r"Service signaling \(PID \d+\) (.*)", log.text)
    yield (
        "kill 0 ends the service itself, both with SIGTERM and with SIGKILL",
        exits == ["terminated by signal 15", "terminated by signal 9"],
        f"exits: {', '.join(exits) or 'none'}",
    )
    yield restarts_are(log, "signaling", 2)
    ended = re.findall(r"Service (bystander-\d) \(PID", log.text)
    yield (
        "the other services and their workers keep running",
        not ended,
        f"ended: {' '.join(ended)}",
    )


def check_slow_cleanup(log):
    yield outcomes_are(log, "slow", ["1", "hold"])
    times = [uptime for uptime, _ in log.runs("slow")]
    end = re.search(r"TEST uptime=([\d.]+) the cleanup can finish", log.text)
    if len(times) < 2 or not end:
        return
    first, second = times[:2]
    finished = float(end[1])
    yield (
        "slow is restarted only after its last process has ended",
        second >= finished,
        f"restarted {finished - second:.2f}s before that",
    )
    yield (
        "slow is restarted within 1s of that",
        second <= finished + 1,
        f"restarted {second - finished:.2f}s after that",
    )
    ticks = [uptime for uptime, _ in log.runs("ticker") if first < uptime < finished]
    yield (
        "ticker (RestartSec=300ms) is restarted repeatedly during the cleanup",
        len(ticks) >= 3,
        f"{len(ticks)} run(s) during the cleanup",
    )


def check_stopped_console(log):
    # The service states, the start of flood, its 2501 exits and 2500 restarts, its
    # restart limit, and the start of continue-console, the reason for it and its exit.
    expected = 1 + 1 + 2501 + 2500 + 1 + 3
    printed = log.count(
        r"Service states: |Starting \S+ with PID|Service \S+ \(PID|Restarting \S+ with PID"
        r"|restart limit exhausted|OnFailure target"
    )
    lost = sum(map(int, re.findall(r"messages lost: (\d+)", log.text)))
    yield (
        "every message is either printed or counted as lost",
        lost > 0 and printed + lost == expected,
        f"{printed} printed and {lost} counted as lost, but {expected} expected",
    )
    pids = [int(pid) for pid in re.findall(r"Restarting flood with PID (\d+)", log.text)]
    yield (
        "the printed messages are in their original order",
        pids == sorted(pids),
        "the PIDs of the restarts do not always increase",
    )
    yield (
        "the newest messages are not lost, so flood is reported as Failed",
        log.count(limit_exhausted("flood")) == 1,
        "the exhausted restart limit is not reported",
    )
    yield triggered_once(log, "continue-console", "flood")
    flags = re.findall(r"TEST /dev/console flags:\s+(\d+)", log.text)
    yield (
        "flood has made the inherited descriptors non-blocking, but not Buginit's own one",
        [bool(int(octal, 8) & os.O_NONBLOCK) for octal in flags] == [True] * 3 + [False],
        f"flags: {' '.join(flags) or 'none'}",
    )


def check_no_console(log):
    yield (
        "ticker is restarted although there is no console",
        log.count("TEST the tenth run has made the console available") == 1,
        "its tenth run did not happen",
    )
    # This includes the restarts before that.
    yield restarts_are(log, "ticker", 20)
    yield limit_reached_after(log, "ticker", 21)


def check_no_threads(log):
    yield (
        "Buginit reports that it cannot start the logging thread",
        log.count("failed to start the logging thread") == 1,
        "there is no such message",
    )


def check_start_limit(log):
    for service, code, runs in (("succeeding", "0", 5), ("failing", "1", 3)):
        yield outcomes_are(log, service, [code] * runs)
        yield restarts_are(log, service, runs - 1)
        yield limit_reached_after(log, service, runs, start_limit_reached)
    failure = start_limit_reached("succeeding")
    yield starts_only_after(log, "recovery", failure, "the start limit is reached")
    yield triggered_once(log, "recovery", "succeeding")
    yield outcomes_are(log, "recovery", ["0"])


def check_start_limit_interval(log):
    yield outcomes_are(log, "paced", ["0", "0", "0", "hold"])
    yield restarts_are(log, "paced", 3)
    # The log ends later than the interval of rapid, so it would show another start.
    yield outcomes_are(log, "rapid", ["1", "1"])
    yield limit_reached_after(log, "rapid", 2, start_limit_reached)


# name: (behavior under test, last expected event, checks)
SCENARIOS = {
    "01-restart-always": (
        "Restart=always restarts after successful and unsuccessful exits",
        lambda log: all(
            "hold" in log.outcomes(service)
            for service in ("exits-successfully", "exits-unsuccessfully")
        ),
        check_restart_always,
    ),
    "02-restart-on-failure": (
        "Restart=on-failure restarts only after unsuccessful exits",
        lambda log: log.exits("exits-successfully")
        and "hold" in log.outcomes("exits-unsuccessfully"),
        check_restart_on_failure,
    ),
    "03-restart-no": (
        "Restart=no does not restart a failed service",
        lambda log: log.exits("exits-unsuccessfully"),
        check_restart_no,
    ),
    "04-restart-delay": (
        "RestartSec delays the restart without blocking other services",
        lambda log: "hold" in log.outcomes("delayed"),
        check_restart_delay,
    ),
    "05-restart-limit": (
        "RestartLimit=3 allows three restarts, then the service is Failed",
        lambda log: log.count(limit_exhausted("always-failing")),
        check_restart_limit,
    ),
    "06-restart-counter-reset": (
        "A successful exit restores the full RestartLimit allowance",
        lambda log: log.count(limit_exhausted("recovers-once")),
        check_counter_reset,
    ),
    "07a-on-failure-spawn-error": (
        "OnFailure starts the recovery service when the service cannot be spawned",
        lambda log: log.exits("recovery"),
        check_on_failure_spawn_error,
    ),
    "07b-on-failure-after-exit": (
        "OnFailure starts the recovery service when a running service finally fails",
        lambda log: log.count(limit_exhausted("primary")) and log.exits("recovery"),
        check_on_failure_after_exit,
    ),
    "08-on-failure-multiple": (
        "All OnFailure targets are attempted, even if one cannot be spawned",
        lambda log: log.exits("recovery-one") and log.exits("recovery-two"),
        check_on_failure_multiple,
    ),
    "09-restart-limit-on-failure": (
        "OnFailure waits until RestartLimit=2 is exhausted, then runs once",
        lambda log: log.count(limit_exhausted("primary")) and log.exits("recovery"),
        check_limit_and_on_failure,
    ),
    "10-failed-exec": (
        "A failed exec does not interfere with the reaping of other processes",
        lambda log: all(log.count(respawn_failed(f"moved-{i}")) for i in range(1, 41))
        and all(log.count(limit_exhausted(f"busy-{i}")) for i in range(1, 4)),
        check_failed_exec,
    ),
    "11-exits-while-blocked": (
        "Simultaneous exits are all handled before their PIDs are reused",
        lambda log: all(log.exits(f"exiting-{i}") for i in range(1, 41)),
        check_exits_while_blocked,
    ),
    "12-many-exits": (
        "A service is not restarted while any exited process is left",
        lambda log: log.count("TEST the second run finds"),
        check_many_exits,
    ),
    "13-process-cleanup": (
        "Processes that a service leaves behind are gone before anything follows",
        lambda log: log.count("TEST workers left")
        and "hold" in log.outcomes("escaping"),
        check_process_cleanup,
    ),
    "14-kill-own-group": (
        "A service that signals its process group does not reach other services",
        lambda log: log.count("TEST the last run has started"),
        check_kill_own_group,
    ),
    "15-slow-cleanup": (
        "A cleanup that takes time delays the restart, but no other service",
        lambda log: len(log.runs("slow")) > 1 and log.count("the cleanup can finish"),
        check_slow_cleanup,
    ),
    "16-stopped-console": (
        "A stopped and non-blocking console holds up neither restarts nor OnFailure",
        lambda log: log.exits("continue-console"),
        check_stopped_console,
    ),
    "17-no-console": (
        "Without a console and /dev/null, services run, and the messages appear later",
        lambda log: log.count(limit_exhausted("ticker")),
        check_no_console,
    ),
    "18-no-threads": (
        "PID 1 stays alive even if it cannot start any thread",
        lambda log: log.count("failed to start"),
        check_no_threads,
    ),
    "19-start-limit": (
        "The start limit ends restart loops, successful or not, and OnFailure follows",
        lambda log: log.count(start_limit_reached("failing")) and log.exits("recovery"),
        check_start_limit,
    ),
    "20-start-limit-interval": (
        "Starts no longer count after StartLimitInterval, but Failed is final",
        lambda log: "hold" in log.outcomes("paced"),
        check_start_limit_interval,
    ),
}


def pack(directory, paths):
    """Pack paths of a directory as an initramfs archive owned by root."""
    return subprocess.run(
        ["cpio", "--null", "--create", "--format=newc", "--owner=0:0", "--quiet"],
        cwd=directory,
        input=b"".join(str(path).encode() + b"\0" for path in paths),
        stdout=subprocess.PIPE,
        check=True,
    ).stdout


def pack_rootfs():
    """The root filesystem of `make run`, without its unit files."""
    units = ROOTFS / "etc" / "buginit"
    paths = [path for path in sorted(ROOTFS.rglob("*")) if units not in path.parents]
    return pack(ROOTFS, [path.relative_to(ROOTFS) for path in paths])


def compile_program(source, program):
    """Compile a Rust program for the same target as Buginit."""
    subprocess.run(
        ["rustc", "--edition=2024", "--target=x86_64-unknown-linux-musl"]
        + ["-Cstrip=symbols", "-o", program, source],
        check=True,
    )


def pack_scenario(name):
    """The files that a scenario adds to the root filesystem."""
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        # Git does not track the empty mount points.
        for directory in ("bin", "dev", "proc", "sys", "etc/buginit", "run/test-service"):
            (root / directory).mkdir(parents=True)
        shutil.copy(TESTS / "test-service", root / "bin")
        for file in (TESTS / "scenarios" / name).iterdir():
            if file.name == "init":
                shutil.copy(file, root)
            elif file.suffix == ".rs":
                compile_program(file, root / "bin" / file.stem)
            elif file.suffix != ".service":
                shutil.copy(file, root / "bin")
            elif "@" not in file.stem:
                shutil.copy(file, root / "etc" / "buginit")
            else:
                service, count = file.stem.split("@")
                for i in range(1, int(count) + 1):
                    unit = root / "etc" / "buginit" / f"{service}-{i}.service"
                    unit.write_text(file.read_text().replace("%i", str(i)))
        return pack(root, [path.relative_to(root) for path in sorted(root.rglob("*"))])


def boot(rootfs, name, finished):
    """Boot a scenario. Returns its log and why it ended early, if it did."""
    log_path = LOGS / f"{name}.log"
    log_path.write_bytes(b"")

    def read_log():
        return Log(log_path.read_text(errors="replace").replace("\r", ""))

    with tempfile.NamedTemporaryFile() as initramfs:
        # The kernel unpacks concatenated archives one after the other.
        initramfs.write(rootfs + pack_scenario(name))
        initramfs.flush()
        qemu = subprocess.Popen(
            ["qemu-system-x86_64", "-accel", ACCEL, "-m", "1024", "-smp", "2"]
            + ["-kernel", KERNEL, "-initrd", initramfs.name]
            # Keep kernel messages out of the log, except for a panic, which
            # then ends QEMU because of -no-reboot.
            + ["-append", "console=ttyS0 rdinit=/init quiet loglevel=1 panic=-1"]
            + ["-no-reboot", "-display", "none", "-monitor", "none"]
            + ["-serial", f"file:{log_path}"],
            stdin=subprocess.DEVNULL,
        )
        try:
            problem = None
            deadline = time.monotonic() + TIMEOUT
            while not finished(read_log()):
                if qemu.poll() is not None:
                    break
                if time.monotonic() > deadline:
                    problem = f"no last expected event within {TIMEOUT}s"
                    break
                time.sleep(0.05)
            else:
                time.sleep(SETTLE)
            if qemu.poll() is not None:
                problem = "QEMU exited: it failed to start, or PID 1 died"
        finally:
            qemu.kill()
            qemu.wait()
    return read_log(), problem


def run_scenario(rootfs, name):
    behavior, finished, check = SCENARIOS[name]
    print(f"\n=== {name}: {behavior}", flush=True)
    log, problem = boot(rootfs, name, finished)

    results = [
        ("the scenario runs to its end and PID 1 stays alive", not problem, problem),
        (
            "all unit files are accepted",
            not log.count("Buginit configuration error"),
            "Buginit reported a configuration error",
        ),
        *check(log),
    ]
    for expectation, passed, observed in results:
        print(f"  {'ok  ' if passed else 'FAIL'}  {expectation}")
        if not passed:
            print(f"          observed: {observed}")

    passed = all(result[1] for result in results)
    if not passed:
        print(f"  console log: {LOGS / name}.log")
    return passed


def main():
    prefixes = tuple(sys.argv[1:])
    names = [name for name in SCENARIOS if not prefixes or name.startswith(prefixes)]
    if not names:
        sys.exit(f"No such scenario. Available: {', '.join(SCENARIOS)}")
    for tool in ("cpio", "qemu-system-x86_64", "rustc"):
        if not shutil.which(tool):
            sys.exit(f"Error: {tool} is not installed")
    for path in (KERNEL, ROOTFS / "bin" / "buginit"):
        if not path.exists():
            sys.exit(f"Error: {path} not found, see README.md")

    # Without this, SIGTERM would end only this script and leave QEMU running.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("Terminated"))

    LOGS.mkdir(parents=True, exist_ok=True)
    rootfs = pack_rootfs()
    results = {name: run_scenario(rootfs, name) for name in names}

    print("\n=== Summary")
    for name, passed in results.items():
        print(f"  {'PASS' if passed else 'FAIL'}  {name}")
    sys.exit(0 if all(results.values()) else 1)


if __name__ == "__main__":
    main()
