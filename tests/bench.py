#!/usr/bin/env python3
"""Sizing benchmark (SPEC section 10): N workers spread 1000 blocks apart on real terrain.

    tests/bench.py [1 5 10 15]

Runs the release binary against a separate "bench" world on the test server
(normal terrain, view distance 10, mobs on) and puts server.properties back after.
"""
import os, re, shutil, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RUN, SRV, TESTS = f"{ROOT}/tests/bench-run", f"{ROOT}/testserver", f"{ROOT}/tests"
BIN = os.environ.get("TAZZY_BIN", f"{ROOT}/daemon/target/release/tazzyronth")
PROBE = f"{ROOT}/daemon/target/debug/probe"
sys.path.insert(0, TESTS)
import e2e

SETTLE, SAMPLE = 30, 60
TICKS = os.sysconf("SC_CLK_TCK")


def ov(*args):
    return subprocess.run([BIN, *args], cwd=RUN, capture_output=True, text=True).stdout


def cpu_ticks(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(") ", 1)[1].split()
    return int(f[11]) + int(f[12])


def config(n):
    workers = "".join(f'\n[[worker]]\nid = "w{i:02}"\naccount = "offline:bw{i:02}"\nroute = "host"\n' for i in range(n))
    open(f"{RUN}/config.toml", "w").write(f'server = "127.0.0.1:25599"\nunique_egress = false\n\n[[route]]\nid = "host"\n{workers}')
    os.chmod(f"{RUN}/config.toml", 0o600)


def measure(n):
    for f in os.listdir(RUN):
        os.remove(f"{RUN}/{f}")
    config(n)
    log = open(f"{RUN}/daemon.log", "wb")
    d = subprocess.Popen([BIN, "run"], cwd=RUN, stdout=log, stderr=log)
    try:
        e2e.wait(lambda: len(re.findall(r"connected \d", ov("status"))) == n, 60, f"{n} workers online")
        time.sleep(SETTLE)
        t0, c0 = time.time(), cpu_ticks(d.pid)
        time.sleep(SAMPLE)
        cpu = (cpu_ticks(d.pid) - c0) / TICKS / (time.time() - t0) * 100
        head = ov("status").splitlines()[0]
        rss = float(re.search(r"(\d+) MB", head).group(1))
        pps = float(re.search(r"(\d+) packets/s", head).group(1))
        lag = re.search(r"loop lag ([\d.]+) ms avg, (\d+) ms max", head).groups()
        threads = len(os.listdir(f"/proc/{d.pid}/task"))
        drops = subprocess.run(["sqlite3", f"{RUN}/tazzyronth.db", "select count(*) from audit_events where type='ConnectionChanged' and body like '%false%'"], capture_output=True, text=True).stdout.strip()
        took = re.search(r"\(([\d.]+) s\)", ov("takeover", "w00"))
        return {"n": n, "rss": rss, "cpu": cpu, "pps": pps, "lag_avg": lag[0], "lag_max": lag[1], "threads": threads, "drops": drops, "takeover": took.group(1) if took else "?"}
    finally:
        d.terminate()
        d.wait(10)


if __name__ == "__main__":
    counts = [int(a) for a in sys.argv[1:]] or [1, 5, 10, 15]
    os.makedirs(RUN, exist_ok=True)
    props = f"{SRV}/server.properties"
    saved = open(props).read()
    e2e.server("stop")
    try:
        text = saved
        for key, value in {"level-name": "bench", "level-type": "minecraft\\:normal", "view-distance": "10", "simulation-distance": "6", "difficulty": "easy", "generate-structures": "true"}.items():
            text = re.sub(rf"(?m)^{key}=.*$", f"{key}={value}", text) if re.search(rf"(?m)^{key}=", text) else text + f"{key}={value}\n"
        open(props, "w").write(text)
        e2e.server("start")
        for i in range(max(counts)):
            e2e.rc(f"op bw{i:02}")
            # drop each bot onto the terrain at its own spot; it logs out there
            e2e.actor(f"bw{i:02}", f"/tp @s {i * 1000}.5 200 0.5\nsleep 7")
        rows = [measure(n) for n in counts]
        print(f"\n{'workers':>7} {'RSS MB':>7} {'MB/worker':>9} {'CPU %':>6} {'pkt/s':>6} {'lag avg ms':>10} {'lag max ms':>10} {'threads':>7} {'drops':>5} {'takeover s':>10}")
        base = rows[0]["rss"] if rows[0]["n"] == 1 else None
        for r in rows:
            per = f"{(r['rss'] - base) / (r['n'] - 1):.1f}" if base is not None and r["n"] > 1 else "-"
            print(f"{r['n']:>7} {r['rss']:>7.0f} {per:>9} {r['cpu']:>6.1f} {r['pps']:>6.0f} {r['lag_avg']:>10} {r['lag_max']:>10} {r['threads']:>7} {r['drops']:>5} {r['takeover']:>10}")
    finally:
        e2e.server("stop")
        open(props, "w").write(saved)
