#!/usr/bin/env python3
"""Acceptance run for SPEC section 11 against the local Folia test server.

    tests/e2e.py            run everything
    tests/e2e.py route soak run the named scenarios only (setup always runs)

Needs `cargo build` first. Resets testserver/world. Makes no sound: the alarm
command is a stand-in that appends to tests/run/alarm.log.
"""
import json, os, re, shutil, signal, sqlite3, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
RUN, SRV, TESTS = f"{ROOT}/tests/run", f"{ROOT}/testserver", f"{ROOT}/tests"
BIN = os.environ.get("TAZZY_BIN", f"{ROOT}/daemon/target/debug/tazzyronth")
PROBE = f"{ROOT}/target/debug/probe"
sys.path.insert(0, TESTS)
import rcon

results, daemon, mock, socks = [], None, None, None
pack_hits = []


def listen_for_pack_downloads():
    """The address the test server tells clients to fetch its resource pack from. Nobody should."""
    import socket, threading
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 25594))
    srv.listen()

    def accept():
        while True:
            con, peer = srv.accept()
            pack_hits.append(peer)
            con.close()

    threading.Thread(target=accept, daemon=True).start()


def check(name, ok, detail=""):
    results.append((name, bool(ok)))
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"  [{detail}]" if detail and not ok else ""), flush=True)


def wait(pred, timeout, what):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(0.25)
    raise TimeoutError(f"timed out after {timeout}s waiting for {what}")


def rc(*cmds):
    return [re.sub("§.", "", r) for r in rcon.run(list(cmds))]


def ov(*args, ok=True):
    p = subprocess.run([BIN, *args], cwd=RUN, capture_output=True, text=True)
    if ok and p.returncode != 0:
        raise RuntimeError(f"tazzyronth {' '.join(args)}: {p.stdout}{p.stderr}")
    return p.stdout + p.stderr


def sql(q, *a):
    con = sqlite3.connect(f"file:{RUN}/tazzyronth.db?mode=ro", uri=True, timeout=5)
    try:
        return con.execute(q, a).fetchall()
    finally:
        con.close()


def poke(q, *a):
    con = sqlite3.connect(f"{RUN}/tazzyronth.db", timeout=5)
    con.execute(q, a)
    con.commit()
    con.close()


def hooks(repeats=False):
    """What the webhook received. A detection is posted several times ("· 2/3"); those
    later copies are left out unless asked for, so each alert counts once."""
    out = []
    if os.path.exists(f"{RUN}/hooks.log"):
        for line in open(f"{RUN}/hooks.log"):
            body = json.loads(line)
            e = body["embeds"][0]
            level, _, title = e["title"].partition(": ")
            copy = re.search(r" · (\d+)/(\d+)$", title)
            nth = int(copy.group(1)) if copy else 1
            if nth > 1 and not repeats:
                continue
            title = title[:copy.start()] if copy else title
            out.append({"level": level, "title": title, "nth": nth, "content": body.get("content", ""), "fields": {f["name"]: f["value"] for f in e["fields"]}})
    return out


def alarms():
    return len(open(f"{RUN}/alarm.log").readlines()) if os.path.exists(f"{RUN}/alarm.log") else 0


def server_log():
    return open(f"{SRV}/server.out", errors="replace").read()


def server_pid():
    for pid in subprocess.run(["pgrep", "-f", "folia-26.2-7.jar"], capture_output=True, text=True).stdout.split():
        try:
            if os.readlink(f"/proc/{pid}/cwd") == SRV:
                return int(pid)
        except OSError:
            pass
    return None


def server(action):
    if action == "stop":
        if server_pid():
            rc("stop")
            wait(lambda: not server_pid(), 30, "server exit")
    else:
        subprocess.run([f"{TESTS}/server.sh", "start"], check=True, capture_output=True)


def start_socks(*mode):
    global socks
    if socks and socks.poll() is None:
        socks.terminate()
        socks.wait(5)
    socks = subprocess.Popen([sys.executable, f"{TESTS}/socks5.py", "25596", f"{RUN}/socks.log", *mode])
    time.sleep(0.3)


def start_daemon(**env):
    global daemon
    log = open(f"{RUN}/daemon.log", "ab")
    daemon = subprocess.Popen([BIN, "run"], cwd=RUN, stdout=log, stderr=log, env={**os.environ, **env})
    wait(lambda: os.path.exists(f"{RUN}/tazzyronth.sock") or daemon.poll() is not None, 20, "daemon socket")
    time.sleep(0.5)


def stop_daemon():
    global daemon
    if daemon and daemon.poll() is None:
        daemon.send_signal(signal.SIGTERM)
        daemon.wait(10)
    daemon = None
    if os.path.exists(f"{RUN}/tazzyronth.sock"):
        os.remove(f"{RUN}/tazzyronth.sock")


def actor(name, script, block=True):
    """A second client under our control: one chat line or `sleep N` per script line."""
    p = subprocess.Popen([PROBE, "1"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, text=True, env={**os.environ, "ACTOR": "1", "NAME": name})
    p.stdin.write(script.strip() + "\n")
    p.stdin.close()
    if block:
        p.wait(120)
    return p


def at(d):
    """A spot d blocks east of alt-01, which stands at x=1.5."""
    return f"/tp @s {1.5 + d} -60 4.5"


def connected(worker):
    return re.search(rf"^{worker}\s+\S+\s+\S+\s+connected", ov("status"), re.M)


def balance():
    return float(re.search(r"balance: ([\d.,]+)", rc("bal ovr00")[0]).group(1).replace(",", ""))


def farm():
    state, due, last, retries, reason = sql("select state, next_due_at, last_confirmed_at, retries, reason from farms where id='zombies'")[0]
    return {"state": state, "due": due, "last": last, "retries": retries, "reason": reason}


def idle(ahead=0):
    """The farm is between runs, the next one at least `ahead` seconds away."""
    f = farm()
    return f["state"] == "WAITING" and f["due"] - time.time() * 1000 > ahead * 1000


def sold_since(before, gauge):
    """The balance grew by what the menu showed, plus at most what dropped in the second or two until the click."""
    gained = balance() - before
    return gauge <= gained <= gauge + 24, f"balance +{gained}, menu showed {gauge}"


def last_attempt():
    return sql("select coalesce(max(id), 0) from collection_attempts")[0][0]


def new_hooks(since, **want):
    return [h for h in hooks()[since:] if all(want[k] in h[k] for k in want)]


# ---------------------------------------------------------------- setup


def setup():
    global mock
    os.makedirs(RUN, exist_ok=True)
    for name in os.listdir(RUN):
        path = f"{RUN}/{name}"
        shutil.rmtree(path) if os.path.isdir(path) else os.remove(path)
    shutil.copy(f"{TESTS}/e2e.toml", f"{RUN}/config.toml")
    os.chmod(f"{RUN}/config.toml", 0o600)
    for r in "ab":
        open(f"{RUN}/route-{r}.ok", "w").write(f"exit-{r}\n")
    open(f"{RUN}/preflight.ok", "w").close()
    listen_for_pack_downloads()
    # the server demands a resource pack from every client
    props = open(f"{SRV}/server.properties").read()
    for key, value in {"resource-pack": "http://127.0.0.1:25594/pack.zip", "require-resource-pack": "true"}.items():
        props = re.sub(rf"(?m)^{key}=.*$", f"{key}={value}", props) if re.search(rf"(?m)^{key}=", props) else props + f"{key}={value}\n"
    open(f"{SRV}/server.properties", "w").write(props)
    mock = subprocess.Popen([sys.executable, f"{TESTS}/mock_webhook.py", "25597", f"{RUN}/hooks.log"])
    start_socks()

    server("stop")
    for d in ("world", "world_nether", "world_the_end"):
        shutil.rmtree(f"{SRV}/{d}", ignore_errors=True)
    for f in os.listdir(f"{SRV}/plugins/SmartSpawner"):
        if f.startswith("spawners.db"):
            os.remove(f"{SRV}/plugins/SmartSpawner/{f}")
    # a file broken by an earlier run is regenerated by the plugin at start
    cfg = f"{SRV}/plugins/SmartSpawner/sell_integration.yml"
    if os.path.exists(cfg) and "prices: {}" in open(cfg).read():
        os.remove(cfg)
    restore_layout()
    server("start")
    # every item sells for 1, so the numbers in the tests are easy to reason about
    text = open(cfg).read()
    flat = re.sub(r"(?m)^(    [A-Z_]+): [\d.]+[ \t]*$", r"\1: 1.0", text)
    if flat != text:
        open(cfg, "w").write(flat)
        rc("ss reload")
    rc("op ovr00", "op ovr01", "op intr00", "op friend00")
    # everyone logs out where the tests expect to find them
    actor("ovr01", "/tp @s 301.5 -60 4.5\nsleep 2")
    actor("intr00", f"{at(500)}\nsleep 2")
    actor("friend00", f"{at(500)}\nsleep 2")
    out = subprocess.run([PROBE, "1"], capture_output=True, text=True, env={**os.environ, "HOLD": "2", "TP": "1.5 -60 4.5", "SETUP": "1", "SPAWNER": "3,-60,4"}).stdout
    assert "title:" in out, f"could not place the test spawner:\n{out}"
    start_daemon()
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "both workers online")


LAYOUT = f"{SRV}/plugins/SmartSpawner/gui_layouts/default/storage_gui.yml"


def restore_layout():
    text = open(LAYOUT).read()
    open(LAYOUT, "w").write(text.replace("slot_2:\n  material: GOLD_INGOT", "slot_5:\n  material: GOLD_INGOT"))


# ---------------------------------------------------------------- scenarios


def t_join():
    s = ov("status")
    check("join: two workers hold a session on the 26.2 server", len(re.findall(r"connected \d", s)) == 2, s)
    check("join: each worker is on its own route", "route-a" in s and "route-b" in s, s)
    r = ov("routes")
    check("join: routes checked and egress pinned before connecting", r.count(" ok ") == 2 and "pinned exit-a" in r and "pinned exit-b" in r, r)
    pid = daemon.pid
    cpus = subprocess.run(["taskset", "-cp", str(pid)], capture_output=True, text=True).stdout.split(":")[-1].strip()
    atom = open("/sys/devices/cpu_atom/cpus").read().strip() if os.path.exists("/sys/devices/cpu_atom/cpus") else None
    check("join: daemon is pinned to the efficiency cores", atom is None or cpus == atom, f"{cpus} vs {atom}")
    copies = os.listdir(f"{RUN}/backups") if os.path.isdir(f"{RUN}/backups") else []
    ok = len(copies) == 1 and os.stat(f"{RUN}/backups/{copies[0]}").st_mode & 0o077 == 0
    if ok:
        con = sqlite3.connect(f"{RUN}/backups/{copies[0]}")
        ok = con.execute("select count(*) from farms").fetchone()[0] == 1 and con.execute("pragma integrity_check").fetchone()[0] == "ok"
        con.close()
    check("join: today's copy of the state database exists, is private and opens cleanly", ok, copies)
    out = ov("exec", "alt-01", "/list")
    check("exec: a command runs as the worker and its chat reply comes back", "players online" in out and "ovr00 issued server command: /list" in server_log(), out)
    check("exec: an offline or unknown worker is refused", "unknown worker" in ov("exec", "nobody", "/list", ok=False), "")


def t_discovery():
    wait(lambda: farm()["state"] == "NEEDS_OPERATOR", 10, "unapproved farm to stop")
    check("discovery: an unapproved farm is not acted on", "NOT APPROVED" in ov("farms") and not sql("select 1 from audit_events where type='ExecuteMenuAction'"))
    check("discovery: operator is told why", new_hooks(0, level="HEALTH", title="no approved fingerprint"))
    # the plugin takes a while to start producing; the confirm menu needs something to sell
    wait(lambda: "ᴄᴏɴꜰɪʀᴍ" in ov("inspect", "zombies"), 90, "loot in the test spawner")
    shutil.rmtree(f"{RUN}/fixtures")
    out = ov("inspect", "zombies")
    files = sorted(os.listdir(f"{RUN}/fixtures"))
    check("discovery: fixtures recorded for all three menus", len(files) == 3 and out.count("menu ") >= 3, out)
    fx = json.load(open(f"{RUN}/fixtures/{files[1]}"))
    names = [s["name"] for s in fx["menu"]["slots"]]
    check("discovery: fixture holds type, title, slots, names, lore, state id and raw components",
          fx["menu"]["kind"] == "Generic9x6" and "ꜱᴛᴏʀᴀɢᴇ" in fx["menu"]["title"] and fx["menu"]["state_id"] > 0
          and any(n and "ꜱᴇʟʟ" in n for n in names) and fx["raw"]["title"] is not None and fx["raw"]["slots"][0]["stack"], str(fx)[:300])
    blob = "".join(open(f"{RUN}/fixtures/{f}").read() for f in files)
    check("discovery: fixtures are private and name no account", "ovr00" not in blob and all(os.stat(f"{RUN}/fixtures/{f}").st_mode & 0o077 == 0 for f in files))
    check("discovery: recording clicked navigation only, nothing was sold", not sql("select 1 from collection_attempts") and "ᴄᴏɴꜰɪʀᴍ" in out)


def t_collect():
    before = balance()
    out = ov("approve", "zombies")
    check("collect: approval learns a fingerprint per menu", out.count("approved:") == 3, out)
    wait(lambda: farm()["last"], 30, "first confirmed sale")
    f = farm()
    a = sql("select state, gauge_before, gauge_after from collection_attempts order by id desc limit 1")[0]
    check("collect: sale confirmed by the menu value dropping", a[0] == "SUCCEEDED" and a[2] < a[1], a)
    check("collect: the server's economy agrees", *sold_since(before, a[1]))
    check("collect: next run is the interval after the confirmed one", f["state"] == "WAITING" and f["due"] - f["last"] == 18000, f)
    corr = sql("select correlation_id from collection_attempts order by id desc limit 1")[0][0]
    kinds = [r[0] for r in sql("select type from audit_events where correlation_id=? order by id", corr)]
    check("collect: audit trail carries one correlation id through the run",
          kinds == ["OpenSpawner", "MenuSnapshot", "ExecuteMenuAction", "MenuSnapshot", "ExecuteMenuAction", "MenuSnapshot", "ExecuteMenuAction", "ActionResult"], kinds)
    n = len(sql("select 1 from audit_events"))
    check("collect: every audit row has its own event uuid", len(sql("select distinct uuid from audit_events")) == n)
    # Delayed sell scheduling (--in <dur>) and next-sell timer shown in status & dashboard
    bad = ov("collect", "zombies", "--in", "0s", ok=False)
    check("collect: delayed sell refuses invalid durations", "greater than zero" in bad, bad)
    mark = sql("select max(id) from audit_events")[0][0]
    out = ov("collect", "zombies", "--in", "6s")
    s_line = [l for l in ov("status").splitlines() if l.startswith("alt-01")][0]
    due_after = farm()["due"]
    check("collect: --in schedules the farm and status shows the sell timer",
          "scheduled in 6s" in out and "| sell in " in s_line and 3000 <= due_after - time.time() * 1000 <= 7000,
          f"out={out} s_line={s_line}")
    time.sleep(3)
    early = sql("select 1 from audit_events where id > ? and type='OpenSpawner'", mark)
    ran = wait(lambda: sql("select at from audit_events where id > ? and type='OpenSpawner' order by id limit 1", mark), 15, "delayed sell to start")
    wait(lambda: sql("select 1 from audit_events where id > ? and type='ActionResult'", mark), 20, "delayed sell to finish")
    check("collect: delayed sell waits until its timer expires and then runs",
          not early and ran[0][0] >= due_after - 100, (early, ran[0][0] - due_after))


def t_menu_change():
    """The server changes a menu: stop before the action, tell the operator."""
    # hold the schedule off and let loot build up, so the forced run has something to sell
    # and therefore reaches the menu that is about to change
    wait(lambda: idle(), 40, "idle farm")
    poke("update farms set next_due_at = ? where id='zombies'", int(time.time() * 1000) + 120000)
    time.sleep(20)
    text = open(LAYOUT).read()
    open(LAYOUT, "w").write(text.replace("slot_5:\n  material: GOLD_INGOT", "slot_2:\n  material: GOLD_INGOT"))
    rc("ss reload")
    mark, sold, h0 = len(sql("select 1 from audit_events")), balance(), len(hooks())
    poke("update farms set next_due_at = 0 where id='zombies'")
    try:
        wait(lambda: farm()["state"] == "NEEDS_OPERATOR", 40, "farm to give up")
        f = farm()
        check("menu change: refused, with the reason recorded", "differs from the approved one" in (f["reason"] or ""), f)
        clicks = sql("select body from audit_events where id > ? and type='ExecuteMenuAction'", mark)
        check("menu change: only navigation was clicked, never the action", clicks and all('"step":0' in c[0] for c in clicks), clicks)
        check("menu change: nothing was sold", balance() == sold)
        check("menu change: schedule did not advance", f["due"] == 0)
        check("menu change: operator alerted once", len(new_hooks(h0, level="HEALTH", title="needs you")) == 1)
        # the operator tries again while the menu is still wrong: it must give up again, and say so again
        ov("collect", "zombies")
        wait(lambda: len(new_hooks(h0, level="HEALTH", title="needs you")) == 2, 40, "the second give-up to be reported")
        check("menu change: trying again by hand and failing again is reported again", farm()["state"] == "NEEDS_OPERATOR" and balance() == sold)
    finally:
        restore_layout()
        rc("ss reload")
    n = last_attempt()
    ov("collect", "zombies")
    wait(lambda: sql("select 1 from collection_attempts where id > ? and state='SUCCEEDED'", n), 30, "a sale after the menu is back")
    check("menu change: the refused runs are on record as stopped before the action",
          [r[0] for r in sql("select detail from collection_attempts where state='FAILED'")] and all("stopped before the action" in r[0] for r in sql("select detail from collection_attempts where state='FAILED'")))
    wait(lambda: idle(), 10, "farm back on schedule")
    check("menu change: recovers once the menu is the approved one again: sold, and no incident left open",
          len(new_hooks(h0, level="RECOVERED", title="zombies queued again by operator")) == 2 and "health:operator" not in ov("incidents"), ov("incidents"))


def t_interrupted():
    """Kill the daemon mid-collection; the outcome must be settled by looking, not by clicking again."""
    # (a) cut off after the final click: the sale went through but we never saw it
    wait(lambda: idle(3), 40, "idle farm")
    stop_daemon()
    poke("update farms set next_due_at = ? where id='zombies'", int(time.time() * 1000) + 45000)
    due, sold = farm()["due"], balance()
    start_daemon(TAZZY_CRASH_AT="WAIT_FOR_CONFIRMATION")
    wait(lambda: daemon.poll() is not None, 80, "injected crash")
    os.remove(f"{RUN}/tazzyronth.sock")
    open_row = sql("select id, gauge_before from collection_attempts where finished_at is null")
    f = farm()
    check("interrupted: outcome recorded as unknown", len(open_row) == 1 and f["state"] == "WAIT_FOR_CONFIRMATION", (open_row, f))
    check("interrupted: schedule not advanced on an unconfirmed sale", f["due"] == due)
    time.sleep(1)
    after_crash = balance()
    check("interrupted: (the click had in fact reached the server)", *sold_since(sold, open_row[0][1]))
    mark = len(sql("select 1 from audit_events"))
    start_daemon()
    wait(lambda: farm()["state"] == "WAITING" and farm()["due"] != due, 40, "reconciliation")
    row = sql("select state, detail, gauge_after from collection_attempts where id=?", open_row[0][0])[0]
    check("interrupted: reconciled as done by re-reading the menu", row[0] == "SUCCEEDED" and "reconciled" in row[1] and row[2] < open_row[0][1], row)
    began = sql("select started_at from collection_attempts where id=?", open_row[0][0])[0][0]
    f = farm()
    check("interrupted: the interval runs from when the sale happened, not from when it was confirmed", f["last"] == began and f["due"] == began + 18000, (f, began))
    check("interrupted: the unclean stop is reported on the next start", new_hooks(0, level="HEALTH", title="did not shut down cleanly"))
    check("interrupted: no second sale", not sql("select 1 from audit_events where id > ? and type='ExecuteMenuAction'", mark) and balance() == after_crash)

    # (b) cut off before any click: nothing happened, so it must be done properly
    stop_daemon()
    poke("update farms set next_due_at = ? where id='zombies'", int(time.time() * 1000) + 20000)
    sold = balance()
    start_daemon(TAZZY_CRASH_AT="SELECT_ACTION")
    wait(lambda: daemon.poll() is not None, 60, "injected crash")
    os.remove(f"{RUN}/tazzyronth.sock")
    first = sql("select id from collection_attempts where finished_at is null")[0][0]
    check("interrupted early: nothing was sold", balance() == sold)
    start_daemon()
    wait(lambda: sql("select 1 from collection_attempts where id > ? and state='SUCCEEDED'", first), 40, "retry after early interruption")
    check("interrupted early: first attempt closed as not applied, then sold once",
          sql("select state from collection_attempts where id=?", first)[0][0] == "INTERRUPTED" and balance() > sold)


def t_restart():
    wait(lambda: idle(9), 40, "a quiet moment")
    # an intruder is inside the warning range across the restart
    h0 = len(hooks())
    intruder = actor("intr00", f"sleep 1\n{at(60)}\nsleep 16\n{at(500)}\nsleep 1", block=False)
    wait(lambda: new_hooks(h0, level="WARNING", title="intr00"), 10, "warning before restart")
    due = farm()["due"]
    stop_daemon()
    start_daemon()
    wait(lambda: connected("alt-01"), 15, "worker back")
    check("restart: due time survives", farm()["due"] == due, (farm()["due"], due))
    time.sleep(4)
    check("restart: the open incident is kept, not announced again", len(new_hooks(h0, level="WARNING", title="intr00")) == 1 and "prox:alt-01" in ov("incidents"))
    intruder.wait(60)
    wait(lambda: new_hooks(h0, level="RECOVERED", title="intr00"), 20, "recovery after restart")
    check("restart: and it still closes when the player leaves", "prox:" not in ov("incidents"))


def t_proximity():
    h0, a0, r0 = len(hooks()), alarms(), len(hooks(repeats=True))
    script = "\n".join(["sleep 1", at(120), "sleep 3", at(70), "sleep 3", at(83), "sleep 2", at(70), "sleep 2", at(25), "sleep 3", at(60), "sleep 2", at(500), "sleep 1"])
    actor("intr00", script)
    wait(lambda: new_hooks(h0, level="RECOVERED", title="intr00"), 20, "recovery")
    mine = [h for h in hooks()[h0:] if "intr00" in h["title"] and "alt-01" in h["title"]]
    check("proximity: exactly warning, critical, recovered for one pass", [h["level"] for h in mine] == ["WARNING", "CRITICAL", "RECOVERED"], [(h["level"], h["title"]) for h in mine])
    time.sleep(1.5)
    sent = sorted((h["level"], h["nth"], h["content"]) for h in hooks(repeats=True)[r0:] if "intr00" in h["title"] and "alt-01" in h["title"])
    check("proximity: a detection is posted three times (critical with the mention each time), the all-clear once",
          sent == sorted([("WARNING", n, "") for n in (1, 2, 3)] + [("CRITICAL", n, "<@operator>") for n in (1, 2, 3)] + [("RECOVERED", 1, "")]), sent)
    far = [h["title"] for h in hooks()[h0:] if "alt-02" in h["title"]]
    check("proximity: a worker 300 blocks away, which was sent none of it, raises nothing", not far, far)
    w, c, r = mine[0]["fields"], mine[1]["fields"], mine[2]["fields"]
    check("proximity: warning carries the specified fields",
          w["worker"] == "alt-01" and w["farms"] == "zombies" and w["player"] == "intr00" and len(w["uuid"]) == 36 and w["dimension"] == "minecraft:overworld"
          and w["distance"] == "70.0 blocks" and w["horizontal"] == "70.0 blocks" and w["vertical"] == "level" and "closing speed" in w and w["observed_at"].startswith("<t:") and w["observation_age_ms"].isdigit(), w)
    check("proximity: distances are right", c["distance"] == "25.0 blocks" and r["closest"] == "25.0 blocks", (c, r))
    check("proximity: critical mentions the operator and sounds the alarm once", mine[1]["content"] == "<@operator>" and alarms() == a0 + 1, (mine[1]["content"], alarms() - a0))
    text = json.dumps(hooks()[h0:])
    check("proximity: no coordinates in any alert", "-60" not in text and not re.search(r"-?\d+(\.\d+)?,\s*-?\d+(\.\d+)?,\s*-?\d+", text))
    rows = sql("select count(*), min(distance) from player_observations where player_name='intr00' and worker_id='alt-01'")[0]
    check("proximity: sightings are logged locally", rows[0] >= 3 and abs(rows[1] - 25.0) < 0.01, rows)

    # coming in fast from outside the range warns early
    h0 = len(hooks())
    steps = [at(131 - 3 * i) + "\nsleep 0.5" for i in range(10)]
    actor("intr00", "\n".join(["sleep 1", at(131), "sleep 2", *steps, at(500), "sleep 1"]))
    early = new_hooks(h0, level="WARNING", title="intr00 approaching alt-01")
    check("proximity: a fast approach warns before the 80-block range", early and float(early[0]["fields"]["distance"].split()[0]) > 92, [h["title"] for h in hooks()[h0:]])
    wait(lambda: new_hooks(h0, level="RECOVERED", title="intr00"), 20, "recovery")

    # the worst case for a base in a bedrock pocket: someone standing right on top of the worker
    # (a block is placed over its head for the visitor to land on)
    h0, a0 = len(hooks()), alarms()
    actor("intr00", "\n".join(["sleep 1", "/tp @s 1.5 -54.5 4.5", "/setblock 1 -57 4 minecraft:stone", "sleep 6", at(500), "sleep 1"]))
    up = new_hooks(h0, level="CRITICAL", title="intr00 near alt-01")
    f = up[0]["fields"] if up else {}
    # it is still settling onto the block when first seen, so the height is "about 4" and the distance is checked against it
    v, across = float(f.get("vertical", "0 x").split()[0]), float(f.get("horizontal", "99 x").split()[0])
    check("proximity: a player standing on top of the worker is critical at once, and the alert says how far above",
          len(up) == 1 and f["vertical"].endswith("blocks above") and 3.5 <= v <= 6.5 and across < 1 and abs(float(f["distance"].split()[0]) - (across ** 2 + v ** 2) ** 0.5) < 0.15
          and re.search(r"\(\d\.\d blocks away, \d\.\d above\)$", up[0]["title"]) and up[0]["content"] == "<@operator>" and not new_hooks(h0, level="WARNING"),
          [(h["level"], h["title"], h["fields"]) for h in hooks()[h0:]])
    wait(lambda: new_hooks(h0, level="RECOVERED", title="intr00"), 20, "recovery")
    check("proximity: and it sounds the alarm", alarms() == a0 + 1, alarms() - a0)
    seen = sql("select max(vertical) from player_observations where player_name='intr00'")[0][0]
    check("proximity: height is kept in the local sighting log", seen is not None and 3.5 <= seen <= 6.5, seen)

    # players on the ignore list never raise anything
    h0, a0 = len(hooks()), alarms()
    friend = actor("friend00", f"sleep 1\n{at(10)}\nsleep 6\n{at(500)}\nsleep 1", block=False)
    time.sleep(5)
    s = ov("status")
    friend.wait(60)
    time.sleep(2)
    check("proximity: an ignored player 10 blocks away raises nothing", not hooks()[h0:] and alarms() == a0 and "NO PLAYERS OBSERVED" in s.splitlines()[1], (hooks()[h0:], s))


def t_stale():
    h0, pid = len(hooks()), server_pid()
    os.kill(pid, signal.SIGSTOP)
    try:
        wait(lambda: len(new_hooks(h0, level="HEALTH", title="entity data is stale")) == 2, 15, "stale alerts")
        s = ov("status")
        check("stale: a silent connection reads as stale, not as nobody there", s.count("ENTITY DATA STALE") == 2 and "NO PLAYERS OBSERVED" not in s, s)
    finally:
        os.kill(pid, signal.SIGCONT)
    wait(lambda: len(new_hooks(h0, level="RECOVERED", title="fresh again")) == 2, 15, "fresh again")
    check("stale: clears when data flows again", "NO PLAYERS OBSERVED" in ov("status"))


def t_discord():
    h0, a0 = len(hooks()), alarms()
    ov("critical", "operator", "test")
    manual = wait(lambda: new_hooks(h0, level="CRITICAL", title="operator test"), 5, "manual critical")[0]
    # the alarm command is started before the post, but its log line may land a moment after
    wait(lambda: alarms() > a0, 3, "the alarm")
    time.sleep(0.5)
    check("discord: manual critical mentions the operator and sounds the alarm once", manual["content"] == "<@operator>" and alarms() == a0 + 1, alarms() - a0)
    levels = {h["level"] for h in hooks()}
    check("discord: warning, critical, recovery and health all delivered as embeds", levels == {"WARNING", "CRITICAL", "RECOVERED", "HEALTH"}, levels)
    # webhook down: the alarm takes over for an alert that would otherwise be silent
    a0 = alarms()
    open(f"{RUN}/webhook.fail", "w").close()
    try:
        ov("pause", "alt-02")
        os.remove(f"{RUN}/route-b.ok")
        time.sleep(12)
        check("discord: undeliverable alert falls back to the local alarm", alarms() == a0 + 1, alarms() - a0)
    finally:
        os.remove(f"{RUN}/webhook.fail")
        open(f"{RUN}/route-b.ok", "w").write("exit-b\n")
    wait(lambda: "route-b      ok" in ov("routes"), 10, "route-b back")
    ov("resume", "alt-02")
    wait(lambda: connected("alt-02"), 15, "alt-02 back")
    check("discord: the webhook address never reaches the log", "25597" not in open(f"{RUN}/daemon.log", errors="replace").read())


def joins():
    return server_log().count("ovr00 joined the game")


def t_takeover():
    h0 = len(hooks())
    out = ov("takeover", "alt-01")
    s = ov("status")
    check("takeover: worker is offline and the account reserved", "reserved for you" in out and re.search(r"alt-01\s+MANUAL_RESERVED\s+\S+\s+disconnected", s), out + s)
    check("takeover: the client launch was issued with the account and server", "launched alt-01 ovr00 127.0.0.1:25599 route-a" in open(f"{RUN}/launch.log").read())
    check("takeover: recorded", sql("select count(*) from takeovers where worker_id='alt-01' and released_at is null")[0][0] == 1
          and sql("select controller from accounts where id='offline:ovr00'")[0][0] == "manual")
    n = joins()
    stop_daemon()
    start_daemon()
    wait(lambda: connected("alt-02"), 15, "alt-02 back")
    time.sleep(6)
    check("takeover: the lease survives a restart, the worker does not rejoin", joins() == n and "MANUAL_RESERVED" in ov("status"))
    ov("collect", "zombies")
    time.sleep(4)
    check("takeover: its farms wait, nothing runs on a reserved account", farm()["state"] == "DUE", farm())

    human = actor("ovr00", "sleep 9", block=False)
    wait(lambda: joins() == n + 1, 10, "the human to join")
    time.sleep(2)
    refused = ov("release", "alt-01", ok=False)
    check("takeover: release is refused while the human is still online", "still online" in refused and joins() == n + 1, refused)
    human.wait(30)
    time.sleep(1)
    ov("release", "alt-01")
    wait(lambda: connected("alt-01"), 15, "worker back after release")
    check("takeover: release hands the account back", sql("select count(*) from takeovers where released_at is null")[0][0] == 0 and joins() == n + 2)
    wait(lambda: idle(), 30, "queued collection after release")

    # a worker that was paused before its account was taken over comes back paused, not online
    ov("pause", "alt-02")
    wait(lambda: not connected("alt-02"), 10, "alt-02 paused")
    ov("takeover", "alt-02")
    out = ov("release", "alt-02", "--force")
    time.sleep(3)
    check("takeover: release gives a worker back in the mode it had: one that was paused stays paused",
          "still paused" in out and re.search(r"alt-02\s+paused", ov("status")) and not connected("alt-02"), out + ov("status"))
    ov("resume", "alt-02")
    wait(lambda: connected("alt-02"), 15, "alt-02 back")

    # the human logs in without asking first: the worker must yield, not fight
    n, h0 = joins(), len(hooks())
    human = actor("ovr00", "sleep 8", block=False)
    wait(lambda: "MANUAL_RESERVED" in ov("status"), 10, "worker to yield")
    time.sleep(5)
    check("takeover: a login from elsewhere makes the worker yield", joins() == n + 1 and new_hooks(h0, level="HEALTH", title="logged in elsewhere"), joins() - n)
    human.wait(30)
    time.sleep(1)
    ov("release", "alt-01")
    wait(lambda: connected("alt-01"), 15, "worker back")


def t_route():
    h0 = len(hooks())
    # a check that fails to answer once says nothing about the route: it is asked again
    n = joins()
    open(f"{RUN}/route-a.once", "w").close()
    wait(lambda: not os.path.exists(f"{RUN}/route-a.once"), 10, "the check to fail once")
    time.sleep(4)
    check("route: a check that fails to answer once is asked again, and nothing happens to the worker",
          connected("alt-01") and joins() == n and re.search(r"route-a\s+ok", ov("routes")) and not new_hooks(h0, level="HEALTH", title="route route-a failed"), ov("routes"))
    os.remove(f"{RUN}/route-a.ok")
    wait(lambda: "ROUTE FAILED" in ov("status"), 10, "route failure to register")
    s = ov("status")
    check("route: a failed route takes only its own worker offline", re.search(r"alt-01 .*ROUTE FAILED", s) and connected("alt-02"), s)
    n = joins()
    time.sleep(5)
    check("route: no reconnect by another path while it is down", joins() == n)
    alerts = new_hooks(h0, level="HEALTH", title="route route-a failed")
    check("route: reported, without the egress address", len(alerts) == 1 and "exit-a" not in json.dumps(alerts), alerts)
    open(f"{RUN}/route-a.ok", "w").write("exit-a\n")
    wait(lambda: connected("alt-01"), 15, "worker back")
    check("route: worker resumes when the route is healthy", new_hooks(h0, level="RECOVERED", title="route route-a is healthy"))

    open(f"{RUN}/route-a.ok", "w").write("exit-x\n")
    wait(lambda: "ROUTE FAILED" in ov("status"), 10, "changed egress to register")
    check("route: an unexpected egress counts as failure", "not the pinned one" in json.dumps(new_hooks(h0, level="HEALTH")[-1]))
    ov("accept-route", "route-a")
    wait(lambda: connected("alt-01"), 15, "worker back")
    check("route: the operator can accept the new egress", "pinned exit-x" in ov("routes"))

    # an address another account has used is off limits, whatever the operator accepts
    n = joins()
    open(f"{RUN}/route-a.ok", "w").write("exit-b\n")
    wait(lambda: "ROUTE FAILED" in ov("status"), 10, "changed egress to register")
    ov("accept-route", "route-a")
    time.sleep(4)
    r = ov("routes")
    check("route: an address another account has used is refused, even once accepted",
          re.search(r"route-a\s+FAILED.*belongs to another account", r) and re.search(r"alt-01 .*ROUTE FAILED", ov("status")) and connected("alt-02") and joins() == n, r)
    g = ov("guard")
    check("route: the record of whose address it is does not move", re.search(r"address exit-b\s+belongs to alt-02", g) and re.search(r"address exit-x\s+belongs to alt-01", g), g)
    open(f"{RUN}/route-a.ok", "w").write("exit-a\n")
    time.sleep(3)
    ov("accept-route", "route-a")
    wait(lambda: connected("alt-01"), 15, "worker back")
    check("route: the account's own earlier address is still its own", "pinned exit-a" in ov("routes"))
    out = ov("forget-egress", "exit-x")
    check("route: the operator can free an address by hand", "again" in out and "exit-x" not in ov("guard"), out)

    # prefix enforcement: a different IPv6 /64 inside another account's /48, or a different IPv4 in its /24, is refused
    open(f"{RUN}/route-b.ok", "w").write("198.51.100.10 2001:db8:aaaa:1::1\n")
    wait(lambda: "ROUTE FAILED" in ov("status"), 10, "route-b dual-stack change to register")
    ov("accept-route", "route-b")
    wait(lambda: connected("alt-02"), 15, "alt-02 back on dual-stack")

    n = joins()
    open(f"{RUN}/route-a.ok", "w").write("203.0.113.20 2001:db8:aaaa:2::9\n")
    wait(lambda: re.search(r"alt-01 .*ROUTE FAILED", ov("status")), 10, "route-a shared v6 prefix to register")
    ov("accept-route", "route-a")
    time.sleep(3)
    r = ov("routes")
    check("route: a shared IPv6 /48 prefix is refused across accounts",
          re.search(r"route-a\s+FAILED.*IPv6 /48 prefix belongs to another account", r) and re.search(r"alt-01 .*ROUTE FAILED", ov("status")) and joins() == n, r)

    open(f"{RUN}/route-a.ok", "w").write("198.51.100.99 2001:db8:bbbb:1::1\n")
    time.sleep(3)
    ov("accept-route", "route-a")
    time.sleep(3)
    r = ov("routes")
    check("route: a shared IPv4 /24 prefix is refused across accounts",
          re.search(r"route-a\s+FAILED.*IPv4 /24 prefix belongs to another account", r) and re.search(r"alt-01 .*ROUTE FAILED", ov("status")) and joins() == n, r)

    # distinct /24 and /48 is accepted, shown with prefixes in guard, and forget-egress works on dual-stack entries
    open(f"{RUN}/route-a.ok", "w").write("203.0.113.20 2001:db8:bbbb:1::1\n")
    time.sleep(3)
    ov("accept-route", "route-a")
    wait(lambda: connected("alt-01"), 15, "alt-01 back on distinct prefixes")
    g = ov("guard")
    check("route: distinct IPv4 /24 and IPv6 /48 prefixes are accepted and shown in guard",
          "203.0.113.0/24, 2001:db8:bbbb::/48" in g and "198.51.100.0/24, 2001:db8:aaaa::/48" in g, g)

    # restore exit-a / exit-b and clean up temporary dual-stack records
    open(f"{RUN}/route-a.ok", "w").write("exit-a\n")
    open(f"{RUN}/route-b.ok", "w").write("exit-b\n")
    time.sleep(3)
    ov("accept-route", "route-a")
    ov("accept-route", "route-b")
    wait(lambda: connected("alt-01") and connected("alt-02"), 15, "workers restored to exit-a and exit-b")
    out1 = ov("forget-egress", "203.0.113.20", "2001:db8:bbbb:1::1")
    out2 = ov("forget-egress", "2001:db8:aaaa:1::1")
    g = ov("guard")
    check("route: forget-egress frees dual-stack records by full pair or single address",
          "again" in out1 and "again" in out2 and "2001:db8:aaaa" not in g and "2001:db8:bbbb" not in g, out1 + out2 + g)


class Side:
    """A small second daemon in a folder of its own, for settings the main test config cannot carry.
    It has no webhook, so its alerts never land among the main daemon's."""

    def __init__(self, name, config, **files):
        self.dir = f"{RUN}/{name}"
        os.makedirs(self.dir, exist_ok=True)
        for file, text in {"config.toml": config, **files}.items():
            with open(f"{self.dir}/{file}", "w") as f:
                f.write(text)
        os.chmod(f"{self.dir}/config.toml", 0o600)

    def ask(self, *args):
        p = subprocess.run([BIN, *args], cwd=self.dir, capture_output=True, text=True)
        return p.stdout + p.stderr

    def __enter__(self):
        self.proc = subprocess.Popen([BIN, "run"], cwd=self.dir, stdout=open(f"{self.dir}/daemon.log", "ab"), stderr=subprocess.STDOUT, env={**os.environ, "TAZZY_WEBHOOK": ""})
        wait(lambda: os.path.exists(f"{self.dir}/tazzyronth.sock") or self.proc.poll() is not None, 20, "the side daemon's socket")
        return self

    def __exit__(self, *_):
        if self.proc.poll() is None:
            self.ask("shutdown")
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.terminate()


def t_ipv6():
    """require_ipv6: the main test config's routes report names, not addresses."""
    config = ('server = "127.0.0.1:1"\nrequire_ipv6 = true\nroute_interval_secs = 1\n'
              '[[route]]\nid = "both"\ncheck_cmd = ["echo", "198.51.100.7 2001:db8:1::7"]\n'
              '[[route]]\nid = "v4only"\ncheck_cmd = ["echo", "198.51.100.8"]\n'
              '[[route]]\nid = "mapped"\ncheck_cmd = ["echo", "::ffff:198.51.100.9"]\n'
              '[[route]]\nid = "spare"\n')
    with Side("v6", config) as d:
        wait(lambda: d.ask("routes") and "unchecked" not in d.ask("routes"), 20, "the side daemon's routes to be checked")
        r, open_now = d.ask("routes"), d.ask("incidents")
        refused = lambda name: re.search(rf"{name}\s+FAILED.*no IPv6 egress address", r)
        check("ipv6: with IPv6 required, a route reporting only an IPv4 address, or an IPv4 address written as IPv6, is refused",
              refused("v4only") and refused("mapped"), r)
        check("ipv6: a route reporting both families passes", re.search(r"both\s+ok", r), r)
        check("ipv6: a spare route with nothing to check is not reported as failed", re.search(r"spare\s+ok", r) and "health:route:spare" not in open_now, r + open_now)


def t_lookup():
    """A server given by name is only looked up from a host that passes its preflight, and
    whatever is failing is looked at again soon, not at the next regular check (120 s here)."""
    config = ('server = "localhost:1"\nroute_interval_secs = 120\nroute_retry_secs = 1\n'
              "preflight_cmd = [\"sh\", \"-c\", \"test -e pre.ok || { echo 'the test preflight is off'; exit 1; }\"]\n"
              '[[route]]\nid = "r"\ncheck_cmd = ["sh", "-c", "cat r.ok"]\n')
    side = Side("lookup", config, **{"r.ok": "exit-r\n"})
    pre, r_ok = f"{side.dir}/pre.ok", f"{side.dir}/r.ok"
    if os.path.exists(pre):
        os.remove(pre)
    with side as d:
        wait(lambda: "health:preflight" in d.ask("incidents"), 10, "the failing preflight to register")
        check("lookup: with the preflight failing the daemon is up, and the server's name has not been looked up", d.ask("server").strip() == "server: localhost:1", d.ask("server"))
        refused = d.ask("server", "localhost:2")
        check("lookup: nor is a new name looked up then: the change is refused and nothing is saved",
              "cannot be looked up" in refused and d.ask("server").strip() == "server: localhost:1" and 'server = "localhost:1"' in open(f"{d.dir}/config.toml").read(), refused)
        t0 = time.time()
        open(pre, "w").close()
        wait(lambda: "->" in d.ask("server"), 15, "the name to be looked up")
        took, said = time.time() - t0, d.ask("server")
        check("lookup: once the preflight passes, that is noticed soon and the name is looked up",
              re.search(r"^server: localhost:1 -> \S+:1 \(IPv[46]\)$", said.strip()) and "health:preflight" not in d.ask("incidents") and took < 10, (said, took))
        wait(lambda: re.search(r"r\s+ok", d.ask("routes")), 10, "the route to be checked for the first time")
        os.remove(r_ok)
        d.ask("accept-route", "r")  # a check right now, which finds the route failing
        wait(lambda: re.search(r"r\s+FAILED", d.ask("routes")), 10, "the route to fail")
        t0 = time.time()
        open(r_ok, "w").write("exit-r\n")
        wait(lambda: re.search(r"r\s+ok", d.ask("routes")), 15, "the route to be looked at again")
        check("lookup: a failed route is looked at again soon, and recovers", time.time() - t0 < 10 and "health:route:r" not in d.ask("incidents"), time.time() - t0)
    # with no daemon running, the command line keeps to the same rule
    os.remove(pre)
    off = side.ask("server")
    open(pre, "w").close()
    on = side.ask("server")
    check("lookup: without a daemon, the command line only looks a name up when the preflight passes",
          "(not looked up: the network preflight fails (the test preflight is off))" in off and "->" not in off and re.search(r"localhost:1 -> \S+:1 \(IPv[46]\)", on), off + on)


def t_guard():
    """ExploitPreventer and OpSec for a headless client, plus the host preflight."""
    out = ov("guard")
    check("guard: a required server resource pack is acknowledged but never fetched",
          pack_hits == [] and re.search(r"alt-01\s+packs pushed [1-9]", out) and re.search(r"alt-02\s+packs pushed [1-9]", out) and connected("alt-01"), (pack_hits, out))
    check("guard: chat signing is off and one address per account is enforced", "chat signing: off" in out and "one address per account: enforced" in out, out)
    check("guard: each address is on record for the account that uses it", re.search(r"address exit-a\s+belongs to alt-01", out) and re.search(r"address exit-b\s+belongs to alt-02", out), out)
    h0 = len(hooks())
    rc("transfer 10.0.0.5 25565 ovr00")
    wait(lambda: new_hooks(h0, level="HEALTH", title="connect elsewhere"), 10, "transfer alert")
    first = new_hooks(h0, level="HEALTH", title="connect elsewhere")[0]
    time.sleep(3)
    check("guard: a transfer request is ignored and reported", first["fields"].get("target") == "10.0.0.5:25565" and connected("alt-01") and "transfer requests 1" in ov("guard"), first)
    rc("transfer 10.0.0.5 25565 ovr00")
    time.sleep(2)
    check("guard: a repeat inside the cooldown is counted but not alerted again", len(new_hooks(h0, level="HEALTH", title="connect elsewhere")) == 1 and "transfer requests 2" in ov("guard"))
    check("guard: it shows in the log and on the dashboard", "server probe: transfer requests" in ov("log", "20") and "transfer requests 2" in json.dumps(state()))

    h0, n = len(hooks()), joins()
    os.remove(f"{RUN}/preflight.ok")
    wait(lambda: ov("status").count("PREFLIGHT FAILED") == 2, 10, "preflight failure to register")
    time.sleep(5)
    alerts = new_hooks(h0, level="HEALTH", title="network preflight failed")
    check("preflight: when the host leaves the required state every worker goes offline, with one alert giving the reason",
          len(alerts) == 1 and "the test preflight is off" in alerts[0]["title"] and joins() == n, [a["title"] for a in alerts])
    open(f"{RUN}/preflight.ok", "w").close()
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    check("preflight: workers return when it passes again", new_hooks(h0, level="RECOVERED", title="preflight passes again"))


def t_proxy():
    """route-b goes through a SOCKS5 proxy: the worker must use it and must never go around it."""
    relayed = lambda: open(f"{RUN}/socks.log").read().count("127.0.0.1:25599")
    check("proxy: the worker on a proxied route connects through the proxy", relayed() >= 1 and "via socks5://127.0.0.1:25596" in ov("routes"))
    seen, n = relayed(), server_log().count("ovr01 joined the game")
    socks.terminate()
    socks.wait(5)
    rc("kick ovr01 proxy test")
    time.sleep(6)
    check("proxy: with its proxy down the worker stays offline instead of connecting directly", server_log().count("ovr01 joined the game") == n and not connected("alt-02"))
    start_socks()
    wait(lambda: connected("alt-02"), 20, "alt-02 back through the proxy")
    check("proxy: it returns through the proxy once that is back", relayed() > seen and server_log().count("ovr01 joined the game") == n + 1)

    # A join already on its way when the worker is told to stay off must not arrive later.
    # The proxy is made slow, so the connection is still being opened when `pause` comes.
    born = lambda: server_log().count("ovr01 joined the game")
    start_socks("slow", "5")
    n = born()
    rc("kick ovr01 slow proxy test")
    wait(lambda: not connected("alt-02"), 10, "alt-02 to drop")
    time.sleep(2.5)  # its reconnect is now inside the slow proxy
    ov("pause", "alt-02")
    time.sleep(8)  # well past the moment the slow connection would have completed
    check("proxy: a join in flight is cancelled by pause, it does not log in afterwards", born() == n and re.search(r"alt-02\s+paused\s+\S+\s+disconnected", ov("status")), (born() - n, ov("status")))
    start_socks()
    ov("resume", "alt-02")
    wait(lambda: connected("alt-02"), 20, "alt-02 back")

    # A proxy that takes the connection and then says nothing: the join is given up, not waited on for ever.
    h0, n = len(hooks()), born()
    start_socks("mute")
    rc("kick ovr01 mute proxy test")
    stuck = wait(lambda: [h for h in new_hooks(h0, level="HEALTH", title="alt-02 disconnected")], 10, "the kick to be noticed")
    time.sleep(9)  # join_secs is 6 in this config
    gave_up = sql("select count(*) from audit_events where worker_id='alt-02' and type='Disconnect' and body like '%the join got no answer%'")[0][0]
    check("proxy: a join that gets no answer is given up after the limit and tried again", gave_up >= 1 and not connected("alt-02") and "CRASH LOOP" not in ov("status") and stuck, gave_up)
    start_socks()
    wait(lambda: connected("alt-02"), 30, "alt-02 back once the proxy answers")
    check("proxy: and it recovers by itself when the proxy answers again", born() == n + 1 and new_hooks(h0, level="RECOVERED", title="alt-02 reconnected"))


def http(method, path, headers=None, body=None, host=None):
    import http.client
    con = http.client.HTTPConnection("127.0.0.1", 25595, timeout=10)
    con.putrequest(method, path, skip_host=host is not None)
    if host is not None:
        con.putheader("Host", host)
    for k, v in (headers or {}).items():
        con.putheader(k, v)
    data = (body or "").encode()
    con.putheader("Content-Length", str(len(data)))
    con.endheaders(data)
    r = con.getresponse()
    return r.status, r.read().decode()


def page_key():
    return open(f"{RUN}/dashboard.key").read().strip()


def page_token():
    """The command token, which only the page carries; the page itself needs the private key."""
    return re.search(r'const TOKEN = "([0-9a-f-]{36})"', http("GET", "/?key=" + page_key())[1]).group(1)


def state():
    return json.loads(http("GET", "/api/state", {"X-Tazzyronth-Token": page_token()})[1])


def t_dashboard():
    status, page = http("GET", "/?key=" + page_key())
    token = re.search(r'const TOKEN = "([0-9a-f-]{36})"', page)
    check("dashboard: page is served on loopback to someone holding its key", status == 200 and token and os.stat(f"{RUN}/dashboard.key").st_mode & 0o077 == 0, status)
    shut = [http("GET", "/")[0], http("GET", "/?key=" + "0" * 64)[0], http("GET", "/api/state")[0], http("GET", "/api/state", {"X-Tazzyronth-Token": "nope"})[0]]
    check("dashboard: without the key there is no page, and without the page's token no state", shut == [403, 403, 403, 403], shut)
    check("dashboard: the CLI prints the address with the key", ov("dashboard").strip() == f"http://127.0.0.1:25595/?key={page_key()}", ov("dashboard"))
    # The page's own script must run: a script error leaves it an empty frame (it did until 2026-11-21).
    p = subprocess.run(["node", f"{TESTS}/page.js"], input=page, capture_output=True, text=True, timeout=30)
    shown = json.loads(p.stdout) if p.returncode == 0 else {}
    check("dashboard: the page's script runs and fills the page", "alt-01" in shown.get("workers", {}).get("text", "") and shown["setup"]["hidden"], p.stderr[:300] or shown)
    s = state()
    body = json.dumps(s)
    check("dashboard: state lists every account with its status",
          [w["id"] for w in s["workers"]] == ["alt-01", "alt-02"] and s["workers"][0]["player"] == "ovr00" and s["workers"][0]["connected"]
          and s["farms"][0]["id"] == "zombies" and len(s["routes"]) == 2 and "rss_mb" in s["summary"], body[:300])
    check("dashboard: recent events are there, readable", any("connected" in e["text"] for e in s["events"]) and any(e["type"] == "ActionResult" for e in s["events"]))
    check("dashboard: no farm coordinates in what it serves", '"block"' not in body and "-60" not in body)
    check("dashboard: a command without the page's token is refused", http("POST", "/api/command", body="pause alt-02")[0] == 403 and connected("alt-02"))
    check("dashboard: a request under another host name is refused", http("GET", "/api/state", {"X-Tazzyronth-Token": token.group(1)}, host="evil.example")[0] == 403
          and http("POST", "/api/command", {"X-Tazzyronth-Token": token.group(1)}, "pause alt-02", host="evil.example")[0] == 403)
    out = http("POST", "/api/command", {"X-Tazzyronth-Token": token.group(1)}, "pause alt-02")
    check("dashboard: with the token a command runs", out == (200, "alt-02 paused") and re.search(r"alt-02\s+paused", ov("status")), out)
    blocked = http("POST", "/api/command", {"X-Tazzyronth-Token": token.group(1)}, f"backup {RUN}/via-dashboard.db")
    check("dashboard: it cannot be used to write files", blocked[0] == 403 and not os.path.exists(f"{RUN}/via-dashboard.db"), blocked)
    http("POST", "/api/command", {"X-Tazzyronth-Token": token.group(1)}, "resume alt-02")
    wait(lambda: connected("alt-02"), 15, "alt-02 back")
    log = ov("log", "15")
    check("cli: log shows the important lines in order", "> pause alt-02" in log and "> resume alt-02" in log and log.index("> pause alt-02") < log.index("> resume alt-02"), log)
    auth = {"X-Tazzyronth-Token": token.group(1)}
    check("activity: history requires the dashboard token", http("GET", "/api/activity")[0] == 403)
    ov("exec", "alt-01", "/list")
    rc('tellraw ovr00 {"text":"Sender paid you $ 42K"}',
       'tellraw ovr00 {"text":"You paid Sender $ 2.5K (+$ 50 tax)"}',
       'tellraw ovr00 {"text":"Unrelated was paid $ 999K by Sender"}')
    def activity(query):
        return json.loads(http("GET", "/api/activity?" + query, auth)[1])["events"]
    payments = wait(lambda: (rows if len(rows := activity("category=payments&worker=alt-01")) == 2 else None),
                    5, "both payment receipts")
    check("activity: incoming and outgoing receipts retain amounts and tax",
          [(p["kind"], p["amount"], p["tax"]) for p in payments] ==
          [("payment_out", -2500, 50), ("payment_in", 42000, None)], payments)
    before = payments[0]["id"]
    check("activity: account, search and cursor filter stored receipts",
          activity(f"category=payments&worker=alt-01&before={before}&q=42k") == payments[1:] and
          not activity("category=payments&worker=alt-02"), payments)
    command = activity("category=commands&worker=alt-01&q=%2Flist")
    check("activity: history records the dispatched game command separately from the request",
          any(e["kind"] == "command" and e["text"] == "/list" for e in command)
          and any(e["kind"] == "operator" and e["text"] == "> exec alt-01 /list" for e in command))
    sales = activity("category=spawners&worker=alt-01")
    check("activity: confirmed spawner sales retain the displayed money amount",
          any(e["kind"] == "spawner_sale" and e["amount"] > 0 and e["amount_basis"] in ("quoted", "reported") for e in sales), sales)


def t_accounts():
    """The sign-in itself needs a real Microsoft account; this covers what happens before it."""
    exists = ov("add-account", "alt-01", "someone@example.com", "route-a", ok=False)
    route = ov("add-account", "alt-09", "someone@example.com", "nowhere", ok=False)
    taken = ov("add-account", "alt-09", "someone@example.com", "route-a", ok=False)
    check("accounts: adding refuses a duplicate worker, an unknown route or a route already in use, before any sign-in",
          "already exists" in exists and "unknown route nowhere" in route and "already carries alt-01" in taken, exists + route + taken)
    check("accounts: and leaves the config untouched", open(f"{RUN}/config.toml").read() == open(f"{TESTS}/e2e.toml").read())


def t_server():
    """The server address can be read and changed at any time: CLI, dashboard, or the config when the daemon is off."""
    home, config = "127.0.0.1:25599", f"{RUN}/config.toml"
    left = lambda: server_log().count("ovr00 left the game")
    check("server: the CLI and status show the address and IP family in use",
          ov("server").strip() == f"server: {home} -> {home} (IPv4)" and ov("status").startswith(f"server {home} (IPv4) "),
          ov("server") + ov("status").splitlines()[0])
    lost = ov("server", "no-such-host.invalid", ok=False)
    odd = ov("server", 'x"y', ok=False)
    check("server: an address that cannot be found, or is not one, changes nothing",
          "cannot find" in lost and "not a server address" in odd and connected("alt-01") and f'server = "{home}"' in open(config).read(), lost + odd)
    n, gone, h0 = joins(), left(), len(hooks())
    out = ov("server", "127.0.0.1:25590")  # nothing listens there
    wait(lambda: left() == gone + 1 and not connected("alt-01") and not connected("alt-02"), 10, "workers to leave the old server")
    time.sleep(3)
    check("server: a change takes every worker off the old server and is saved to the config",
          "is now 127.0.0.1:25590" in out and 'server = "127.0.0.1:25590"' in open(config).read() and joins() == n, out)
    token = page_token()
    reply = http("POST", "/api/command", {"X-Tazzyronth-Token": token}, f"server {home}")
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers on the new server")
    check("server: the dashboard can change it too, and the workers join the new one",
          reply[0] == 200 and f"is now {home} -> {home} (IPv4)" in reply[1] and joins() == n + 1
          and state()["summary"]["server"] == home and state()["summary"]["server_family"] == "IPv4", reply)
    # the only "disconnected" alerts allowed here are the honest ones: the dead address refusing connections
    wrong = [h["fields"] for h in new_hooks(h0, level="HEALTH", title="disconnected") if not h["fields"].get("reason", "").startswith("connection failed")]
    check("server: leaving on purpose is not reported as a lost connection", not wrong, wrong)
    stop_daemon()
    out = ov("server", "play.example.net")
    check("server: without a daemon the CLI writes the config", "no daemon is running" in out and 'server = "play.example.net"' in open(config).read() and "play.example.net" in ov("server"), out)
    ov("server", home)
    check("server: nothing else in the config was touched", open(config).read() == open(f"{TESTS}/e2e.toml").read())
    start_daemon()
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")


def t_tokens():
    """Token renewal. A real renewal needs a Microsoft account; this covers everything around it."""
    out = ov("refresh")
    check("tokens: every account is checked and reports its state", re.search(r"alt-01\s+token good", out) and re.search(r"alt-02\s+token good", out), out)
    # renewal fails for the worker named in this file, for as long as the file is there
    flag = f"{RUN}/refresh-fail"
    open(flag, "w").write("alt-02")
    stop_daemon()
    start_daemon(TAZZY_TEST_REFRESH_FAIL=flag)
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    h0 = len(hooks())
    out = ov("refresh") + ov("refresh")
    alerts = new_hooks(h0, level="HEALTH", title="sign-in could not be renewed")
    check("tokens: a renewal that fails is reported once, names the fix, and leaves the worker online",
          out.count("RENEWAL FAILED") == 2 and len(alerts) == 1 and alerts[0]["fields"]["action"] == "tazzyronth login alt-02" and connected("alt-02") and "token good" in out, (out, alerts))
    check("tokens: the reason for the failure stays out of Discord", "refused" not in json.dumps(alerts))
    stop_daemon()
    start_daemon(TAZZY_TEST_REFRESH_FAIL=flag)
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    os.remove(flag)
    ov("refresh")
    # the alert is posted after the command has answered, so give it a moment to arrive
    try:
        cleared = wait(lambda: new_hooks(h0, level="RECOVERED", title="alt-02: sign-in works again"), 5, "the all-clear")
    except TimeoutError:
        cleared = []
    check("tokens: the alert clears when renewal works again", len(cleared) == 1, cleared)

    # The sign-in dies, then the worker drops and cannot get back in: it gives up. Signing in again
    # must be all it takes to bring it back, with no second command.
    open(flag, "w").write("alt-02")
    ov("refresh", "alt-02")
    socks.terminate()
    socks.wait(5)
    rc("kick ovr01 dead sign-in test")
    wait(lambda: re.search(r"alt-02.*CRASH LOOP", ov("status")), 60, "alt-02 to give up")
    open_then = ov("incidents")
    start_socks()
    os.remove(flag)
    ov("refresh", "alt-02")
    wait(lambda: connected("alt-02"), 20, "alt-02 back by itself")
    left = ov("incidents")
    check("tokens: a worker that gave up while its sign-in was dead rejoins by itself once the sign-in works",
          "health:signin:alt-02" in open_then and "health:crashloop:alt-02" in open_then and "CRASH LOOP" not in ov("status")
          and not re.search(r"health:(signin|crashloop|disconnect):alt-02", left), (open_then, left))


def gpus(attribute):
    """An attribute of every NVIDIA display device, from cached sysfs values only: nothing here wakes the card."""
    import glob
    out = {}
    for d in sorted(glob.glob("/sys/bus/pci/devices/*")):
        try:
            if open(f"{d}/vendor").read().strip() == "0x10de" and open(f"{d}/class").read().startswith("0x03"):
                out[os.path.basename(d)] = open(f"{d}/power/{attribute}").read().strip()
        except OSError:
            pass
    return out


def summary():
    return state()["summary"]


def t_resources():
    time.sleep(5)  # two samples
    u = summary()["usage"]
    atom = open("/sys/devices/cpu_atom/cpus").read().strip() if os.path.exists("/sys/devices/cpu_atom/cpus") else None
    kernel = int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{daemon.pid}/status").read()).group(1)) / 1024
    check("resources: the daemon's memory, cpu, threads and cores are reported",
          u["pid"] == daemon.pid and abs(u["rss_mb"] - kernel) < 5 and 0 < u["cpu_pct"] < 200 and abs(u["thread_count"] - len(os.listdir(f"/proc/{daemon.pid}/task"))) <= 1
          and (atom is None or u["allowed_cpus"] == atom) and any(t["name"] == "tazzyronth" for t in u["threads"]), u)
    check("resources: machine totals and both kinds of core are reported",
          u["mem_total_mb"] > u["mem_used_mb"] > 0 and u["cpu_count"] == os.cpu_count() and (atom is None or [g["name"] for g in u["core_groups"]] == ["P-cores", "E-cores"]), u)
    top = ov("top")
    check("resources: the CLI shows the same, with the average per worker", f"pid {daemon.pid}" in top and "2 workers online share that process" in top and "machine" in top and "total" in top, top)
    now = gpus("runtime_status")
    check("resources: the graphics card's sleep state is shown", {g["device"]: g["state"] for g in u["gpus"]} == now and (not now or "asleep" in top or "AWAKE" in top), (u["gpus"], now))
    held = [os.readlink(f"/proc/{daemon.pid}/fd/{f}") for f in os.listdir(f"/proc/{daemon.pid}/fd")]
    maps = open(f"/proc/{daemon.pid}/maps").read().lower()
    check("resources: the daemon has nothing of the graphics stack open or loaded",
          not [x for x in held if "nvidia" in x.lower() or "/dev/dri" in x] and not any(lib in maps for lib in ("nvidia", "libgl", "vulkan", "libegl")), held)


def t_control():
    n = joins()
    out = ov("restart", "alt-01")
    wait(lambda: joins() == n + 1 and connected("alt-01"), 15, "alt-01 back")
    check("control: a worker can be restarted: it leaves and joins again", "alt-01 restarted" in out, out)
    ov("stop", "alt-02")
    wait(lambda: not connected("alt-02"), 10, "alt-02 to stop")
    paused = re.search(r"alt-02\s+paused", ov("status"))
    ov("start", "alt-02")
    wait(lambda: connected("alt-02"), 15, "alt-02 back")
    check("control: stop and start work as names for pause and resume", paused)

    pid, born = daemon.pid, summary()["started_at_ms"]
    token = page_token()
    reply = http("POST", "/api/command", {"X-Tazzyronth-Token": token}, "restart")

    def reborn():
        try:
            return summary()["started_at_ms"] > born + 1000
        except (OSError, ValueError):
            return False

    wait(reborn, 20, "the daemon to come back")
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    check("control: the daemon restarts from the dashboard, as the same process, and the fleet comes back",
          reply == (200, "restarting the daemon") and daemon.poll() is None and os.path.exists(f"/proc/{pid}") and farm()["last"], reply)
    stale = http("POST", "/api/command", {"X-Tazzyronth-Token": token}, "pause alt-02")
    check("control: the old page's token no longer works after a restart", stale[0] == 403 and connected("alt-02"), stale)

    # an internal fault must end the daemon, loudly, instead of leaving it half alive
    h0 = len(hooks())
    ov("panic", ok=False)
    wait(lambda: daemon.poll() is not None, 10, "the daemon to stop after a fault")
    check("control: an internal fault stops the whole daemon with an error status and removes its socket",
          daemon.returncode == 101 and not os.path.exists(f"{RUN}/tazzyronth.sock") and "fatal:" in open(f"{RUN}/daemon.log", errors="replace").read(), daemon.returncode)
    start_daemon()
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    check("control: and the next start says that the last one did not end cleanly", new_hooks(h0, level="HEALTH", title="did not shut down cleanly"))

    out = ov("shutdown")
    wait(lambda: daemon.poll() is not None, 10, "the daemon to exit")
    check("control: shutdown ends the daemon cleanly and leaves no socket", "shutting down" in out and daemon.returncode == 0 and not os.path.exists(f"{RUN}/tazzyronth.sock"), daemon.returncode)
    start_daemon()
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")


def fake_client(player, log_age=0):
    """Something that looks to the daemon like a launcher-started game: a process named java whose
    working directory holds a game log naming the account."""
    d = f"{RUN}/fakeclient"
    os.makedirs(f"{d}/game/logs", exist_ok=True)
    shutil.copy("/usr/bin/sleep", f"{d}/java")
    log = f"{d}/game/logs/latest.log"
    open(log, "w").write(f"[12:00:00] [Render thread/INFO]: Setting user: {player}\n")
    os.utime(log, (time.time() - log_age, time.time() - log_age))
    return subprocess.Popen([f"{d}/java", "600"], cwd=f"{d}/game")


def t_client():
    """Starting the game yourself with one of the fleet's accounts (from Prism or anything else)."""
    n, h0 = joins(), len(hooks())
    # a log left behind by an earlier game says nothing about this process
    old = fake_client("ovr00", log_age=3600)
    time.sleep(6)
    old.terminate()
    old.wait(5)
    check("client: a stale log from an earlier game triggers nothing", connected("alt-01") and joins() == n)

    game = fake_client("ovr00")
    try:
        wait(lambda: "MANUAL_RESERVED" in ov("status"), 10, "the worker to step aside")
        s = ov("status")
        check("client: starting the game with a fleet account takes that worker offline by itself",
              re.search(r"alt-01\s+MANUAL_RESERVED\s+\S+\s+disconnected", s) and connected("alt-02"), s)
        time.sleep(3)
        told = new_hooks(h0, level="HEALTH", title="started in a game client")
        check("client: you are told once, with how to hand it back", len(told) == 1 and told[0]["fields"]["action"] == "tazzyronth release alt-01", told)
        check("client: the game shows up in the resource view", f"game client pid {game.pid}  ovr00" in ov("top") and summary()["usage"]["clients"][0]["player"] == "ovr00", ov("top"))
        refused = ov("release", "alt-01", ok=False)
        check("client: release is refused while that game is running", "running in a game client" in refused and joins() == n, refused)
    finally:
        game.terminate()
        game.wait(5)
    time.sleep(3)
    ov("release", "alt-01")
    wait(lambda: connected("alt-01"), 15, "the worker back")
    check("client: once the game is closed the worker can be handed back", joins() == n + 1)

    # the daemon starts while the human is already in the game on that account
    stop_daemon()
    n = joins()
    game = fake_client("ovr00")
    try:
        start_daemon()
        wait(lambda: connected("alt-02"), 20, "alt-02 online")
        time.sleep(4)
        check("client: a daemon started while the game is already running never connects that account",
              joins() == n and re.search(r"alt-01\s+MANUAL_RESERVED", ov("status")), (joins() - n, ov("status")))
    finally:
        game.terminate()
        game.wait(5)
    time.sleep(3)
    ov("release", "alt-01")
    wait(lambda: connected("alt-01"), 15, "the worker back")


def t_task():
    """A task as in the allay hunt: rounds of commands until an entity is in sight, then a FOUND post."""
    check("task: a worker that looks after farms cannot be given one", "looks after farms" in ov("task", "alt-01", "hunt", ok=False))
    check("task: an unknown task is refused", "unknown task" in ov("task", "alt-02", "nope", ok=False))
    pos = lambda: tuple(float(v) for v in re.search(r"pos: \(([-\d.]+), ([-\d.]+), ([-\d.]+)\)", ov("locate", "alt-02")).groups())
    home = pos()
    ov("exec", "alt-02", "/kill @e[type=minecraft:allay]")
    tps = lambda: re.findall(r"ovr01 issued server command: (/tp @s ~-?40 ~ ~)", server_log())
    n0, t0 = len(hooks()), len(tps())
    out = ov("task", "alt-02", "hunt")
    check("task: it starts, players still tracked, their alerts held", "task hunt started" in out and "players are still tracked" in out, out)
    wait(lambda: len(tps()) >= t0 + 3, 40, "three rounds of the hunt")
    s = ov("status")
    check("task: status shows the task, its round and its command", re.search(r"alt-02 .*TASK hunt round \d+ /tp @s ~-?40 ~ ~ \(.*player alerts held\)", s), s)
    w2 = next(w for w in state()["workers"] if w["id"] == "alt-02")
    check("task: the dashboard shows the run, the last command and still watches for players",
          w2["task"]["id"] == "hunt" and w2["task"]["round"] >= 3 and w2["task"]["command"].startswith("tp @s") and w2["last_command"]["text"].startswith("/tp @s")
          and w2["sight"] == "watching" and any(x["id"] == "hunt" and x["until"] == ["allay"] for x in state()["tasks"]), w2)
    sent = tps()[t0:]
    check("task: the rounds take the commands in turn", sent[:3] == ["/tp @s ~40 ~ ~", "/tp @s ~-40 ~ ~", "/tp @s ~40 ~ ~"], sent)
    check("task: nothing is posted while nothing is found", not new_hooks(n0, level="FOUND"))
    ov("exec", "alt-02", "/summon minecraft:allay ~ ~1 ~")
    found = wait(lambda: new_hooks(n0, level="FOUND"), 20, "the find to be posted")[0]
    where, tf = pos(), len(tps())
    me = " ".join(str(int(v // 1)) for v in where)
    check("task: the allay is posted with the mention", "allay found by alt-02 at " in found["title"] and found["content"] == "<@operator>" and "1 allay" == found["fields"].get("seen") and found["fields"].get("direction") == "above", found)
    check("task: the post carries the allay's and the worker's coordinates, world and server",
          found["fields"].get("worker at") == me and len(found["fields"].get("at", "").split()) == 3 and found["fields"].get("world") and "127.0.0.1:25599" in found["fields"].get("server", ""), found)
    time.sleep(3)
    check("task: it stops where it found it", len(tps()) == tf and "runs no task" in ov("task", "alt-02", "stop", ok=False) and pos() == where)
    kinds = [r[0] for r in sql("select body from audit_events where type='Task' order by id")]
    check("task: the log has its start and its find", any('"started"' in k for k in kinds) and any('"found"' in k and "allay" in k for k in kinds), kinds)
    # the operator ends a run; nothing is posted for that
    ov("exec", "alt-02", "/kill @e[type=minecraft:allay]")
    time.sleep(1)
    n1 = len(hooks())
    ov("task", "alt-02", "hunt")
    time.sleep(2)
    out = ov("task", "alt-02", "stop")
    t1 = len(tps())
    time.sleep(5)
    check("task: the operator stops it, and no round follows", "task hunt stopped" in out and len(tps()) == t1 and not new_hooks(n1, level="FOUND"), out)
    # a chat line can end a task too
    n2 = len(hooks())
    ov("task", "alt-02", "chat")
    found = wait(lambda: new_hooks(n2, level="FOUND"), 20, "the chat find")[0]
    check("task: a chat line matching until_chat ends it", "players online" in found["fields"].get("line", "").lower(), found)
    # random order: every command once per pass, never one twice running; max_rounds ends it with DONE
    shuf = lambda: re.findall(r"ovr01 issued server command: /(tp @s ~1? ~ ~(?:-?1)?)\n", server_log())
    s0, n3 = len(shuf()), len(hooks())
    ov("task", "alt-02", "shuffle")
    done = wait(lambda: new_hooks(n3, level="DONE"), 30, "the shuffle task to end")[0]
    sent = shuf()[s0:]
    check("task: random order goes through every command each pass and never repeats one",
          len(sent) == 6 and sorted(sent[:3]) == sorted(sent[3:]) == sorted(["tp @s ~ ~ ~1", "tp @s ~ ~ ~-1", "tp @s ~1 ~ ~"]) and all(a != b for a, b in zip(sent, sent[1:])) and "6 rounds" in done["fields"].get("search", ""), (sent, done))
    out = ov("complete", "alt-01", "gamemode ")
    check("complete: the server's tab completion comes back, nothing is run", "survival" in out and "creative" in out and "issued server command: /gamemode" not in server_log(), out)
    ov("exec", "alt-02", f"/tp @s {home[0]} {home[1]} {home[2]}")


def t_soak():
    """Short multi-worker run through reconnects. The 24-72 h soak is milestone M5."""
    h0 = len(hooks())
    rc("kick ovr00 test kick")
    wait(lambda: new_hooks(h0, level="HEALTH", title="alt-01 disconnected"), 10, "disconnect alert")
    wait(lambda: connected("alt-01"), 15, "reconnect after a kick")
    check("soak: a kicked worker reconnects by itself", new_hooks(h0, level="RECOVERED", title="alt-01 reconnected"))

    h0, mark = len(hooks()), len(sql("select 1 from audit_events"))
    server("stop")
    wait(lambda: len(new_hooks(h0, level="HEALTH", title="could not stay connected")) == 2, 60, "crash-loop alerts")
    s = ov("status")
    check("soak: repeated failures back off, then stop and ask for the operator", s.count("CRASH LOOP") == 2, s)
    drops = [r[0] for r in sql("select at from audit_events where id > ? and worker_id='alt-01' and type='ConnectionChanged' and body like '%\"connected\":false%' order by id", mark)]
    gaps = [round((b - a) / 1000, 1) for a, b in zip(drops, drops[1:])]
    # configured: 1 s doubling to a 4 s cap; the kick just before already used the first step
    steps = [min((1, 2, 4), key=lambda x: abs(g - x)) for g in gaps]
    check("soak: reconnects were spaced by a growing backoff",
          len(gaps) >= 3 and all(abs(g - x) < 0.8 for g, x in zip(gaps, steps)) and steps == sorted(steps) and steps[0] < steps[-1] == 4, gaps)
    server("start")
    time.sleep(3)
    check("soak: no reconnect storm after the server returns", not connected("alt-01"))
    ov("resume", "alt-01")
    ov("resume", "alt-02")
    wait(lambda: connected("alt-01") and connected("alt-02"), 20, "workers back")
    poke("update farms set next_due_at = 0 where id='zombies'")
    last = farm()["last"]
    wait(lambda: farm()["last"] != last, 60, "a sale after the server restart")
    check("soak: fleet is whole and collecting again", "0 open incidents" in ov("status"), ov("incidents"))
    # Colour codes sit around the level names, so they are stripped first. The only error-level
    # lines allowed are the faults this run injected on purpose; anything else fails the check.
    log = re.sub(r"\x1b\[[0-9;]*m", "", open(f"{RUN}/daemon.log", errors="replace").read())
    log = re.sub(r"fatal: panicked at [^\n]*\ninjected by the panic command\n", "", log)
    # Also allowed: the client library reporting, at error level, that a connection was cut. This run cuts
    # connections on purpose (server stopped, workers kicked, proxy killed); what the daemon did about each
    # is checked by the scenarios themselves.
    cut = re.compile(r"azalea_client::plugins::connection: Error (reading|writing) packet")
    bad = [l for l in log.splitlines() if re.search(r"\bERROR\b|panicked|fatal:", l) and "refused (test)" not in l and not cut.search(l)]
    check("soak: no fault in the daemon log other than the ones injected on purpose", not bad, bad[:5])
    rss = int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{daemon.pid}/status").read()).group(1)) / 1024
    print(f"      daemon RSS at the end: {rss:.0f} MB, threads: {len(os.listdir(f'/proc/{daemon.pid}/task'))}")


def t_sneak():
    """Toggle-sneak: single shift=true packet on join/toggle, uncrouches before spawner
    interaction, re-crouches after, and survives kick/reconnect."""
    def srv_sneaking(player):
        pred = '{"condition":"minecraft:entity_properties","entity":"this","predicate":{"flags":{"is_sneaking":true}}}'
        return "Test passed" in rc(f"execute as {player} if predicate {pred}")[0]

    def trace_lines(loc):
        out = []
        in_trace = False
        for line in loc.splitlines():
            if line.startswith("recent packets"):
                in_trace = True
                continue
            if in_trace:
                out.append(line.strip())
        return out

    wait(lambda: idle(4), 40, "idle farm before sneak test")
    check("sneak: workers default to standing when sneak is off",
          not srv_sneaking("ovr00") and "[sneaking]" not in ov("status"))

    out = ov("sneak", "alt-01", "on")
    wait(lambda: "[sneaking]" in ov("status") and srv_sneaking("ovr00"), 5, "alt-01 to sneak on server")
    time.sleep(2)
    loc = ov("locate", "alt-01")
    tr = trace_lines(loc)
    shifts = [l for l in tr if "send_input shift=" in l]
    m_pos = re.search(r"pos: \([^,]+, ([^,]+), [^)]+\) eye: \([^,]+, ([^,]+),", loc)
    eye_h = float(m_pos.group(2)) - float(m_pos.group(1)) if m_pos else 0.0
    check("sneak: toggle sends a single shift=true packet with no spam and server sees crouching",
          "alt-01 sneak on" in out and srv_sneaking("ovr00") and not srv_sneaking("ovr01")
          and "toggle=true interacting=false trying=true sent_shift=Some(true) tracked=true pose=Some(Crouching) crouching=Some(true)" in loc
          and abs(eye_h - 1.27) < 0.05 and len(shifts) == 1 and "shift=true" in shifts[0],
          f"eye_h={eye_h:.2f} shifts={shifts} loc={loc[:400]}")

    # Interacting with the spawner (inspect) must uncrouch before opening and re-crouch after.
    insp = ov("inspect", "zombies")
    wait(lambda: "[sneaking]" in ov("status") and srv_sneaking("ovr00"), 5, "alt-01 to re-crouch after inspect")
    loc2 = ov("locate", "alt-01")
    ev_all = [l.split(" ", 2)[2] for l in trace_lines(loc2) if "send_input shift=" in l or "open_screen " in l]
    last_uncrouch = max((i for i, x in enumerate(ev_all) if x == "send_input shift=false"), default=-1)
    ev = ev_all[last_uncrouch:] if last_uncrouch >= 0 else []
    first_open = next((i for i, x in enumerate(ev) if x.startswith("open_screen ")), -1)
    last_open = max((i for i, x in enumerate(ev) if x.startswith("open_screen ")), default=-1)
    check("sneak: spawner inspect uncrouches before opening, stays uncrouched across menus, and re-crouches after",
          insp.count("menu ") >= 2 and first_open == 1
          and ev[0] == "send_input shift=false"
          and not any(x == "send_input shift=true" for x in ev[first_open:last_open + 1])
          and ev[last_open + 1:] == ["send_input shift=true"]
          and srv_sneaking("ovr00"),
          f"ev_all={ev_all} ev={ev} insp={insp[:200]}")

    # Full scheduled/manual collection while sneak=true must sell cleanly and end crouched again.
    time.sleep(10)
    n_att, before = last_attempt(), balance()
    ov("collect", "zombies")
    wait(lambda: sql("select 1 from collection_attempts where id > ? and state='SUCCEEDED'", n_att), 40, "sale while sneak=true")
    wait(lambda: "[sneaking]" in ov("status") and srv_sneaking("ovr00"), 5, "alt-01 re-crouched after collect")
    check("sneak: full spawner collection succeeds while toggle-sneak is on and re-crouches after",
          balance() > before and srv_sneaking("ovr00") and "pose=Some(Crouching)" in ov("locate", "alt-01"),
          f"bal {before}->{balance()}")

    # Kick & reconnect must re-send shift=true (Azalea does not clear LastSentInput on disconnect).
    rc("kick ovr00 sneak reconnect test")
    wait(lambda: not connected("alt-01"), 10, "alt-01 disconnect")
    wait(lambda: connected("alt-01"), 20, "alt-01 reconnect")
    wait(lambda: "[sneaking]" in ov("status") and srv_sneaking("ovr00"), 5, "alt-01 crouched after reconnect")
    check("sneak: survives kick and reconnect",
          srv_sneaking("ovr00") and "sent_shift=Some(true)" in ov("locate", "alt-01"), ov("locate", "alt-01")[:300])

    # Config sneak = true works automatically from a fresh daemon start.
    # Reuse ignored player friend00 (parked 500 blocks away by setup) so alt-01 gets no proximity incident.
    side_cfg = ('server = "127.0.0.1:25599"\nunique_egress = false\n'
                '[[route]]\nid = "r"\n'
                '[[worker]]\nid = "sneaker"\naccount = "offline:friend00"\nroute = "r"\nsneak = true\n')
    with Side("sneak", side_cfg) as d:
        wait(lambda: re.search(r"^sneaker\s+active\s+r\s+connected", d.ask("status"), re.M), 20, "side sneaker online")
        wait(lambda: "[sneaking]" in d.ask("status") and srv_sneaking("friend00"), 5, "side sneaker crouched")
        time.sleep(1.5)
        sloc = d.ask("locate", "sneaker")
        sshifts = [l for l in trace_lines(sloc) if "send_input shift=" in l]
        check("sneak: config sneak = true engages toggle-sneak on spawn with one packet",
              srv_sneaking("friend00") and len(sshifts) == 1 and "shift=true" in sshifts[0], f"shifts={sshifts}")

    # Toggle off via command and no-arg toggle.
    ov("sneak", "alt-01", "off")
    wait(lambda: "[sneaking]" not in ov("status") and not srv_sneaking("ovr00"), 5, "alt-01 to stand")
    loc_off = ov("locate", "alt-01")
    check("sneak: off command stands the worker back up",
          "toggle=false interacting=false trying=false sent_shift=Some(false) tracked=false pose=Some(Standing) crouching=Some(false)" in loc_off,
          loc_off[:300])
    t1, t2 = ov("sneak", "alt-01"), ov("sneak", "alt-01")
    wait(lambda: not srv_sneaking("ovr00"), 5, "alt-01 standing after double toggle")
    check("sneak: bare command toggles on and off", "sneak on" in t1 and "sneak off" in t2, t1 + t2)


SCENARIOS = [("join", t_join), ("discovery", t_discovery), ("collect", t_collect), ("sneak", t_sneak), ("menu", t_menu_change), ("interrupted", t_interrupted), ("restart", t_restart),
             ("proximity", t_proximity), ("stale", t_stale), ("discord", t_discord), ("takeover", t_takeover), ("route", t_route), ("ipv6", t_ipv6), ("lookup", t_lookup), ("proxy", t_proxy), ("dashboard", t_dashboard), ("guard", t_guard), ("accounts", t_accounts), ("server", t_server), ("tokens", t_tokens),
             ("resources", t_resources), ("control", t_control), ("client", t_client), ("task", t_task), ("soak", t_soak)]

if __name__ == "__main__":
    only = sys.argv[1:]
    try:
        setup()
        for name, fn in SCENARIOS:
            # later scenarios need the farm approved
            if only and name not in only and name not in ("discovery", "collect"):
                continue
            try:
                fn()
            except Exception as e:
                check(f"{name}: scenario ran to the end", False, repr(e))
    finally:
        stop_daemon()
        for helper in (mock, socks):
            if helper:
                helper.terminate()
        if not os.environ.get("KEEP_SERVER"):
            server("stop")
    failed = [n for n, ok in results if not ok]
    print(f"\n{len(results) - len(failed)} passed, {len(failed)} failed")
    sys.exit(1 if failed else 0)
