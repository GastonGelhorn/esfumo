"""Benchmark isolated macOS projects. External measurements use preconfigured local URLs."""
import argparse
import concurrent.futures
import ctypes
import http.client
import json
import sys
import math
import os
import platform
import statistics
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import urllib.request
from urllib.parse import urlparse

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--compare", help="Compare prepared local stacks using a JSON workload")
parser.add_argument("--binary", default="target/release/esfumo")
parser.add_argument("--project", help="Prepared fixture project without secrets, copied with APFS")
parser.add_argument("--database", help="Closed fixture SQLite database")
parser.add_argument("--path", default="/")
parser.add_argument("--health", action="store_true", help="Require a real HTTP health check during up")
parser.add_argument("--file-opcache", action="store_true", help="Run the PHP fixture using disposable file-only OPcache")
parser.add_argument("--mariadb", action="store_true", help="Exercise shared MariaDB in the built-in PHP fixture")
parser.add_argument("--external", help="JSON file containing name, urls and pids for a running baseline")
parser.add_argument("--test", nargs="+", help="Optional test command run in the first fixture")
args = parser.parse_args()
if args.file_opcache and (args.external or args.compare):
    parser.error("--file-opcache requires the built-in benchmark")
binary = str(Path(args.binary).resolve())
external = json.loads(Path(args.external).read_text()) if args.external else None
if platform.machine() != "arm64":
    parser.error("Use native arm64 Python, e.g. /usr/bin/python3 on Apple Silicon")
libproc = ctypes.CDLL("/usr/lib/libproc.dylib")
timebase = (ctypes.c_uint32 * 2)()
ctypes.CDLL(None).mach_timebase_info(timebase)
ns_per_tick = timebase[0] / timebase[1]


def tree(roots):
    rows = subprocess.check_output(["ps", "-axo", "pid=,ppid="], text=True)
    links = [tuple(map(int, row.split())) for row in rows.splitlines()]
    pids = set(roots)
    while True:
        new = {pid for pid, parent in links if parent in pids}
        if new <= pids:
            return pids
        pids.update(new)


def process_sample(roots):
    result = {}
    for pid in tree(roots):
        data = (ctypes.c_uint64 * 32)()
        if libproc.proc_pid_rusage(pid, 2, data) == 0 and data[9] > 0:
            result[pid] = (data[9], (data[2] + data[3]) * ns_per_tick)
    return result


def usage(roots):
    sample = process_sample(roots() if callable(roots) else roots)
    return sum(v[0] for v in sample.values()), sum(v[1] for v in sample.values())


def compare(config):
    """Alternate running stacks with identical traffic and no followed redirects."""
    sites, stacks = config["sites"], config["stacks"]
    names = list(stacks)
    rounds, requests = config.get("rounds", 8), config.get("requests", 10)
    if not sites or len(names) < 2 or min(rounds, requests) < 1:
        raise ValueError("Supply sites, at least two stacks and positive sample sizes")
    if len(set(s["name"] for s in sites)) != len(sites):
        raise ValueError("Each site needs a distinct name")
    for stack in stacks.values():
        if len(stack["ports"]) != len(sites) or not stack["pids"]:
            raise ValueError("Supply a loopback port per site and process roots for every stack")

    def client(item):
        site, port = item
        timings = []
        for _ in range(requests):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=48)
            try:
                begin = time.perf_counter()
                conn.request("GET", site.get("path", "/"), headers={
                    "Host": site["host"], "X-Forwarded-Port": "80",
                    "Connection": "close", "User-Agent": "efbench"})
                response = conn.getresponse()
                body = response.read()
                ms = (time.perf_counter() - begin) * 1000
                if (response.status != 200 or b"Fatal error" in body
                        or len(body) < site.get("min_bytes", 1)):
                    raise RuntimeError(f"Bad response for {site['name']} ({response.status})")
                timings.append([round(ms, 5), len(body)])
            finally:
                conn.close()
        return site["name"], timings

    result = {name: [] for name in names}
    with concurrent.futures.ThreadPoolExecutor(len(sites)) as pool:
        for i in range(rounds):
            order = names[i % len(names):] + names[:i % len(names)]
            if i // len(names) % 2:
                order.reverse()
            for position, name in enumerate(order):
                stack = stacks[name]
                before = process_sample(stack["pids"])
                start = time.perf_counter()
                traffic = dict(pool.map(client, zip(sites, stack["ports"])))
                wall = time.perf_counter() - start
                after = process_sample(stack["pids"])
                if not after or not before:
                    raise RuntimeError(f"Missing process tree for {name}")
                cpu = sum(ns - before.get(pid, (0, 0))[1] for pid, (_, ns) in after.items())
                mib = sum(row[0] for row in after.values()) / 1024**2
                result[name].append(dict(position=position, requests=traffic, wall=wall, mib=mib,
                                         procs=len(after), cpu_ms=cpu / 1e6,
                                         retired=len(before.keys() - after.keys())))
                print(f"{i+1} {name} {wall:.3f}s {mib:.1f} MiB {len(after)} processes",
                      file=sys.stderr, flush=True)
    return result



def timed(fn, *params):
    start = time.perf_counter()
    result = fn(*params)
    return (time.perf_counter() - start) * 1000, result


def percentile(values):
    return round(sorted(values)[math.ceil(len(values) * 0.95) - 1], 2)


def request(url):
    if urlparse(url).hostname not in ("localhost", "127.0.0.1") and not urlparse(url).hostname.endswith(".test"):
        raise ValueError("Expected a local URL")
    with urllib.request.urlopen(url.rstrip("/") + args.path, timeout=10) as response:
        response.read()
        return response.status


def measure(n, sites, roots, home=None):
    with concurrent.futures.ThreadPoolExecutor(n) as pool:
        first = list(pool.map(lambda url: timed(request, url)[0], sites))
        warm = list(pool.map(lambda url: timed(request, url)[0], sites * 10))
    warm_mem, _ = usage(roots)
    disk_mib = None
    if home is not None and args.file_opcache:
        disk_mib = round(sum(p.stat().st_blocks * 512 for p in (home/"sessions").glob("*/opcache/**/*.bin")) / 1024**2, 2)
    time.sleep(16)
    start = time.monotonic_ns()
    _, cpu1 = usage(roots)
    time.sleep(2)
    mem, cpu2 = usage(roots)
    return dict(count=n, first_http_ms_p95=percentile(first), warm_http_ms_p95=percentile(warm),
                warm_mib=round(warm_mem / (1024**2), 1),
                file_opcache_mib=disk_mib, idle_mib=round(mem / (1024**2), 1),
                idle_cpu_percent=round(max(0, cpu2-cpu1)*100/(time.monotonic_ns()-start), 3))


def benchmark():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="ef-") as tmp:
        base = Path(tmp)
        home = base / "state"
        home.mkdir()
        original = Path(os.environ.get("ESFUMO_HOME", Path.home()/".esfumo"))
        if (original/"runtimes").exists():
            (home/"runtimes").symlink_to(original/"runtimes")
        env = dict(os.environ, ESFUMO_HOME=str(home))
        spec = {"web": {"health": args.path}} if args.health else {}
        if args.file_opcache:
            spec.setdefault("web", {})["opcache_file_only"] = True
        if args.mariadb:
            if args.database or args.project:
                raise ValueError("--mariadb uses the built-in PHP project")
            spec["services"]={"db":{"type":"mariadb"}}
        if args.database:
            (home/"templates").mkdir()
            shutil.copyfile(args.database, home/"templates"/"sample")
            spec["services"] = {"db": {"type": "sqlite", "template": "sample"}}
        recipe = base/"recipe.json"
        recipe.write_text(json.dumps(spec))

        def call(root, *command):
            out = subprocess.run([binary, "-C", str(root), *command], capture_output=True, env=env, text=True, timeout=300)
            if out.returncode:
                raise RuntimeError(out.stderr[-1000:])
            return json.loads(out.stdout)

        projects = []
        for i in range(10):
            p = base / str(i)
            if args.project:
                if (Path(args.project)/".env").exists():
                    raise ValueError("Use a fixture without .env")
                subprocess.run(["cp", "-cR", args.project, str(p)], check=True)
            else:
                p.mkdir()
                page = """<?php
$pdo = new PDO("mysql:host=127.0.0.1;port=".getenv("DB_PORT").";dbname=".getenv("DB_NAME"), getenv("DB_USER"), getenv("DB_PASSWORD"));
echo $pdo->query("SELECT 42")->fetchColumn();
""" if args.mariadb else "<?php echo 42;"
                (p/"index.php").write_text(page)
            projects.append(p)
        call(base, "doctor")
        try:
            for n in (1, 5, 10):
                selected = projects[:n]
                with concurrent.futures.ThreadPoolExecutor(n) as pool:
                    batch, sessions = timed(lambda: list(pool.map(lambda p: call(p, "up", "--spec", str(recipe)), selected)))
                watchers = [json.loads((home/"watcher.pid").read_text())["pid"]]
                def roots():
                    return watchers + [json.loads(p.read_text())["pid"]
                                       for folder in ("sessions", "pools", "gateway", "php-groups")
                                       for p in (home/folder).rglob("*.pid")
                                       if p.name in ("engine.pid", "gateway.pid", "php.pid")]
                manager = (ctypes.c_uint64 * 32)()
                if libproc.proc_pid_rusage(watchers[0], 2, manager) != 0:
                    raise RuntimeError("Missing supervisor")
                parked = call(base,"metrics")
                result = measure(n, [s["url"] for s in sessions], roots, home)
                context = [timed(call, selected[i % n], "context")[0] for i in range(30)]
                result.update(context_ms_median=round(statistics.median(context), 2), context_ms_p95=percentile(context))
                result.update(php_suspended_at_start=parked["php_suspended"],
                              batch_start_ms=round(batch,2), startup_ms_p95=percentile([s["startup_ms"] for s in sessions]),
                              manager_mib=round(manager[9]/1024**2,1))
                if args.test:
                    result["test_ms"]=round(timed(call,selected[0],"run","--json","--",*args.test)[0],2)
                remaining = roots()
                for command in (["metrics"],["status"],["inspect"],["run","--json","--","/usr/bin/true"]):
                    result[command[0]+"_ms_p95"]=percentile([timed(call,selected[0],*command)[0] for _ in range(30)])
                result["down_ms_p95"]=percentile([timed(call,p,"down")[0] for p in selected])
                call(base,"gc")
                assert not call(base,"status")["sessions"]
                time.sleep(1.2)
                result["remaining_processes"]=len({p for p in remaining if usage([p])[0]})
                print(json.dumps({"name":"esfumo",**result}),flush=True)
        finally:
            for s in call(base,"status")["sessions"]:
                call(base,"down","--session",s["id"])
            call(base,"gc")


if args.compare:
    print(json.dumps(compare(json.loads(Path(args.compare).read_text()))))
elif external:
    for count in (1,5,10):
        if len(external["urls"]) >= count:
            print(json.dumps({"name":external["name"],**measure(count,external["urls"][:count],external["pids"])}),flush=True)
else:
    benchmark()
