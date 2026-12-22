"""Runs one command and measures it, on macOS and Linux.

macOS: `/usr/bin/time -l` gives CPU time, retired instructions, and peak
memory. Linux: instructions come from `perf stat` when the system lets this
user count them, CPU time from the kernel, and peak memory from polling
`/proc`, so it can miss memory taken in a program's last few milliseconds.
What cannot be measured is `None`.
"""
import functools, os, re, subprocess, sys, tempfile, threading, time

POLL_S = 0.002


def run(cmd, cwd=None):
    """`out`, `err`, `code`, `wall` (s), `cpu` (s), `instructions`, `rss` (bytes)."""
    return (_macos if sys.platform == "darwin" else _linux)([str(c) for c in cmd], cwd)


def _macos(cmd, cwd):
    t = time.perf_counter()
    p = subprocess.run(["/usr/bin/time", "-l"] + cmd, cwd=cwd, capture_output=True, text=True)
    wall = time.perf_counter() - t

    def num(pat):
        m = re.search(pat, p.stderr)
        return int(m.group(1)) if m else None

    times = re.search(r"([\d.]+) real\s+([\d.]+) user\s+([\d.]+) sys", p.stderr)
    return {
        "out": p.stdout,
        "err": p.stderr,
        "code": p.returncode,
        "wall": wall,
        "cpu": float(times.group(2)) + float(times.group(3)) if times else None,
        "instructions": num(r"(\d+)\s+instructions retired"),
        "rss": num(r"(\d+)\s+maximum resident set size"),
    }


@functools.cache
def _perf_works():
    try:
        p = subprocess.run(["perf", "stat", "-x,", "-e", "instructions:u", "true"],
                           capture_output=True, text=True)
    except FileNotFoundError:
        return False
    return p.returncode == 0 and re.search(r"^\d+,", p.stderr, re.M) is not None


def _peak(pid):
    """Peak memory of `pid`'s current program, in bytes (0 once it is gone)."""
    try:
        with open(f"/proc/{pid}/status") as f:
            return next((int(l.split()[1]) * 1024 for l in f if l.startswith("VmHWM")), 0)
    except OSError:
        return 0


def _child(pid):
    try:
        with open(f"/proc/{pid}/task/{pid}/children") as f:
            return next(iter(f.read().split()), None)
    except OSError:
        return None


def _linux(cmd, cwd):
    perf = _perf_works()
    with tempfile.NamedTemporaryFile("r", prefix="flux-perf-") as counts:
        if perf:
            cmd = ["perf", "stat", "-x,", "-e", "instructions:u", "-o", counts.name, "--"] + cmd
        before = os.times()
        t = time.perf_counter()
        p = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        peak, done = 0, threading.Event()

        def watch():
            nonlocal peak
            target = None if perf else p.pid
            while not done.is_set():
                target = target or _child(p.pid)
                if target:
                    # The last reading, not the highest: the kernel keeps the
                    # peak itself, and a reading taken before the child has
                    # started its program would be its parent's.
                    peak = _peak(target) or peak
                done.wait(POLL_S)

        watcher = threading.Thread(target=watch)
        watcher.start()
        out, err = p.communicate()
        wall = time.perf_counter() - t
        done.set()
        watcher.join()
        after = os.times()
        m = re.search(r"^(\d+),", counts.read(), re.M) if perf else None
    return {
        "out": out,
        "err": err,
        "code": p.returncode,
        "wall": wall,
        "cpu": (after.children_user + after.children_system)
        - (before.children_user + before.children_system),
        "instructions": int(m.group(1)) if m else None,
        "rss": peak or None,
    }


if __name__ == "__main__":
    # python3 comparison/measure.py CMD…: one line of figures, for a quick look.
    r = run(sys.argv[1:])
    sys.stdout.write(r["out"])
    sys.stderr.write(r["err"] if r["code"] else "")
    print({k: r[k] for k in ("code", "wall", "cpu", "instructions", "rss")}, file=sys.stderr)
