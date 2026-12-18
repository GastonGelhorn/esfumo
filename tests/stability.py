"""Short local regression run. Uses a disposable store and the actual CLI."""
import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def wait_until(check, description):
    for _ in range(120):
        if check():
            return
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for {description}")


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def exercise(args, base):
    # Compile jobs and installers can replace the source. Keep every client
    # and its supervisor on a single, private executable throughout the run.
    source = Path(args.binary).resolve(strict=True)
    binary = base / "esfumo"
    shutil.copy2(source, binary)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    require(digest == hashlib.sha256(source.read_bytes()).hexdigest(), "Binary changed during copy")
    home = base / "store"
    env = dict(os.environ, ESFUMO_HOME=str(home), ESFUMO_AGENT="stability")
    projects = [base / f"project-{n}" for n in range(args.parallel)]
    anchor = base / "supervisor"
    for folder in [*projects, anchor]:
        folder.mkdir()
    recipe = {"services": {"db": {"type": "sqlite"}}}
    for path in projects:
        (path / "local.json").write_text(json.dumps(recipe))
    version = subprocess.check_output([binary, "--version"], text=True).strip()

    def call(path, *cmd):
        p = subprocess.run([binary, *cmd], cwd=path, env=env, capture_output=True,
                           timeout=25, text=True)
        require(p.returncode == 0, f"{cmd} exited {p.returncode} in {path.name}: {p.stderr[:500]}")
        result = json.loads(p.stdout)
        require(result.get("ok"), f"Unexpected response for {cmd}")
        return result

    def cycle(number):
        path = projects[number % args.parallel]
        session = call(path, "up", "--spec", "local.json", "--idle-timeout", "60")
        sid = session["id"]
        try:
            require((home / "sessions" / sid / "db.sqlite").is_file(), "Missing SQLite database")
            if number % 10 == 0:
                result = call(path, "run", "--heavy", "--json", "--", "/bin/sh", "-c",
                              'printf "%s %s" "$ESFUMO_SESSION" "$$"')
                tag, pid = result["stdout"].split()
                require(tag == sid and not alive(int(pid)), "Task leak or session mix-up")
        finally:
            result = call(path, "down")
            require(result.get("removed") and result["id"] == sid, "Wrong session closed")
        require(not (home / "sessions" / sid).exists(), "Session data leaked")
        return sid

    def sample():
        value = call(anchor, "metrics")
        require([s["id"] for s in value["sessions"]] == [keep], "Unexpected active session")
        require(value["total"]["processes"] == 1, "Extra supervised process")
        require(watcher() == pid and alive(pid), "Supervisor restarted")
        files = subprocess.check_output(["/usr/sbin/lsof", "-nP", "-a", "-p", str(pid),
                                         "-Ff"], text=True, timeout=10)
        return dict(memory_bytes=value["total"]["memory_bytes"],
                    descriptors=sum(line[1:].isdigit() for line in files.splitlines()
                                    if line.startswith("f")))

    def watcher():
        return json.loads((home / "watcher.pid").read_text())["pid"]

    keep = call(anchor, "up", "--idle-timeout", "1800")["id"]
    seen = set()
    samples = []
    start = time.monotonic()
    try:
        wait_until(lambda: (home / "watcher.pid").is_file(), "supervisor")
        pid = watcher()
        with concurrent.futures.ThreadPoolExecutor(args.parallel) as pool:
            for offset in range(0, args.cycles, args.parallel):
                end = min(offset + args.parallel, args.cycles)
                seen.update(pool.map(cycle, range(offset, end)))
                require(len(seen) == end, "Duplicate session ID")
                if end == args.cycles or end // 100 > offset // 100:
                    samples.append(dict(cycles=end, **sample()))
        recovery = call(anchor, "doctor")["recovery"]
        require(not any(recovery.values()), f"Pending cleanup: {recovery}")
        require(not list((home / "queue").glob("*.ticket")), "Queue leak")
    finally:
        for path in [*projects, anchor]:
            call(path, "down")
        call(anchor, "gc")
    wait_until(lambda: not alive(pid), "supervisor exit")
    require(not any((home / "sessions").iterdir()), "Session directories remain")
    remaining = call(anchor, "capacity")
    require(not any(remaining[k] for k in ("running", "waiting", "sessions"))
            and remaining["total"]["processes"] == 0, "Store not idle")
    window = max(1, len(samples) // 4)

    def growth(key):
        values = [s[key] for s in samples]
        return statistics.median(values[-window:]) - statistics.median(values[:window])

    memory = growth("memory_bytes")
    descriptors = growth("descriptors")
    report = dict(version=version, sha256=digest, cycles=len(seen), concurrent=args.parallel,
                  tasks=(len(seen) + 9) // 10, seconds=round(time.monotonic() - start, 3),
                  supervisor_restarts=0, remaining_processes=0, recovery=recovery,
                  memory_growth_bytes=memory, descriptor_growth=descriptors, samples=samples)
    print(json.dumps(report), flush=True)
    require(memory <= 1024 * 1024, "Supervisor footprint grew by more than 1 MiB")
    require(descriptors <= 3, "Supervisor accumulated file descriptors")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/esfumo")
    parser.add_argument("--cycles", type=int, default=2000)
    parser.add_argument("--parallel", type=int, default=8, choices=range(1, 21))
    args = parser.parse_args()
    if args.cycles < 1:
        parser.error("--cycles must be positive")
    with tempfile.TemporaryDirectory(prefix="ef-", dir="/tmp") as tmp:
        exercise(args, Path(tmp))
