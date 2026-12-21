#!/usr/bin/env python3
"""End-to-end tests: runs the real deadman binary against two fake homeservers
and a fake SMTP server, with the timeout shrunk to seconds.

    cargo build --release && python3 tests/run_tests.py

Homeserver "main" uses the server's own bot (@conduit:main), which sends the
admin command and the reply itself. Homeserver "backup" uses the owner's own
account, so the tool's messages there must never count as check-ins.
"""
import os, subprocess, sys, tempfile, time, datetime, pathlib

ROOT = pathlib.Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "release" / "deadman"
MOCK = ROOT / "tests" / "mock_server.py"
MAIN, BACKUP, SMTP = 18448, 18449, 12525
DAY = 86400.0
TIMEOUT = 16  # seconds
WARN = 8      # seconds left when the warning goes out
HANDOVER = 40  # seconds after the deadline (a full send takes ~15 s)

work = pathlib.Path(tempfile.mkdtemp(prefix="deadman-test-"))
os.chdir(work)
LOG = work / "mock.log"
procs = []
failures = 0


def check(name, cond, detail=""):
    global failures
    print(("  ok   " if cond else "  FAIL ") + name + ("" if cond else f"  {detail}"))
    if not cond:
        failures += 1


def start():
    stop()
    LOG.write_text("")
    for f in [*work.glob("state-*.json"), *work.glob("announced-*")]:
        f.unlink()
    procs.append(subprocess.Popen([sys.executable, "-I", str(MOCK), "main", str(MAIN), "@conduit:main", str(LOG),
                                   "--smtp", str(SMTP), "--admin"]))
    procs.append(subprocess.Popen([sys.executable, "-I", str(MOCK), "backup", str(BACKUP), "@owner:backup", str(LOG)]))
    time.sleep(1.0)


def stop():
    while procs:
        p = procs.pop()
        p.terminate()
        p.wait()


def down(name, on):
    (work / f"down-{name}").write_text("1" if on else "0")


def config(runner, extra=""):
    p = work / f"{runner}.toml"
    p.write_text(f'''
runner = "{runner}"
timeout_days = {TIMEOUT / DAY}
warn_days_left = [{WARN / DAY}]
min_silence_days = 0
min_notice_days = 0
gap_minutes = {12 / 60}  # longer than the notice wait, shorter than an outage
messages_dir = "{work}/msgs"
state_file = "{work}/state-{runner}.json"
{extra}

[[account]]
name = "main"
homeserver = "http://127.0.0.1:{MAIN}"
token_file = "{work}/token"
control_room = "#ctl:main"
owner = "@owner:main"

[[account]]
name = "backup"
homeserver = "http://127.0.0.1:{BACKUP}"
token_file = "{work}/token"
control_room = "#ctl:backup"
owner = "@owner:backup"

[dm_all]
account = "main"
admin_room = "#admins:main"
also_servers = ["twin"]

[announce]
url = "http://127.0.0.1:{MAIN}/announce"
token_file = "{work}/token"

[handover]
to = ["@carol:main"]
after_days = {HANDOVER / DAY}

[matrix_room]
room = "friends' room"  # matched by name, case and apostrophe style ignored

[email]
host = "127.0.0.1"
port = {SMTP}
security = "none"
username = "u"
password_file = "{work}/pw"
from = "me@example.org"
to = ["a@example.org", "b@example.org"]
owner_email = "owner@example.org"
''')
    return p


def run(cfg, *args):
    r = subprocess.run([str(BIN), "-c", str(cfg), *args], capture_output=True, text=True)
    return r.returncode, r.stdout + r.stderr


def runs_parallel(*cfgs):
    ps = [subprocess.Popen([str(BIN), "-c", str(c), "run"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
          for c in cfgs]
    return [p.communicate()[0] for p in ps]


def lines(pred):
    return [l for l in LOG.read_text().splitlines() if pred(l)]


def count_sent():
    """How many times each final message went out."""
    dms = lines(lambda l: "CREATE" in l and "@carol" not in l)
    room = lines(lambda l: "!named:elsewhere" in l and "SEND" in l and "TEST" not in l)
    mails = lines(lambda l: "MAIL to=" in l and "Goodbye" in l)
    return dms, room, mails


def expect_all_once(label):
    dms, room, mails = count_sent()
    want = sorted(["@alice:main", "@alice:twin", "@bob:main", "@bob:twin"])
    got = sorted(l.split("invite=['")[1].rstrip("']") for l in dms)
    check(f"{label}: each user DMed exactly once", got == want, got)
    check(f"{label}: room message sent exactly once", len(room) == 1, room)
    ann = lines(lambda l: "ANNOUNCE" in l and "TEST" not in l)
    check(f"{label}: announce once to everyone, then once to the one it missed",
          sorted(x.split("ANNOUNCE ")[1].split(":")[0] for x in ann) == ["everyone", "to @bob"], ann)
    mail_to = sorted(l.split("to=")[1].split()[0] for l in mails)
    check(f"{label}: each email sent exactly once", mail_to == ["a@example.org", "b@example.org"], mail_to)


(work / "token").write_text("test-token\n")
(work / "pw").write_text("pw\n")
(work / "msgs").mkdir()
(work / "msgs" / "dm-all.txt").write_text("Message to every user.\n")
(work / "msgs" / "announce.txt").write_text("Message to everyone.\n")
(work / "msgs" / "handover.txt").write_text("Logins for you.\n")
(work / "msgs" / "matrix-room.txt").write_text("Message to the room.\n")
(work / "msgs" / "email.txt").write_text("Subject: Goodbye\n\nEmail body.\n")
home, vps = config("home"), config("vps")

try:
    print("not armed")
    start()
    code, out = run(home, "run")
    check("does nothing", "not armed" in out and not lines(lambda l: "CREATE" in l or "MAIL" in l), out)

    print("check / test")
    code, out = run(home, "check")
    check("check passes", code == 0, out)
    check("finds 4 users to DM (owner and server bot skipped)", "4 would get a DM" in out, out)
    LOG.write_text("")
    code, out = run(home, "test")
    invites = lines(lambda l: "CREATE" in l)
    mails = lines(lambda l: "MAIL" in l)
    check("test only reaches the owner",
          code == 0 and len(invites) == 1 and "@owner:main" in invites[0]
          and len(mails) == 1 and "owner@example.org" in mails[0]
          and not lines(lambda l: "!named:elsewhere" in l), LOG.read_text())

    print("own account on backup: the tool's messages are not check-ins")
    start()
    run(home, "arm")
    end = time.time() + TIMEOUT + 1
    while time.time() < end:  # warnings, state and arming are all posted as @owner:backup
        run(home, "run")
        time.sleep(2)
    code, out = run(home, "run")
    check("fires on time despite its own posts", len(lines(lambda l: "Goodbye" in l)) == 2, out)

    print("warning, check-in reset, firing")
    start()
    run(home, "arm")
    time.sleep(TIMEOUT - WARN + 1)
    run(home, "run"); run(vps, "run"); run(home, "run")
    warns = lines(lambda l: "deadman switch. Last check-in" in l)
    check("warning posted once per homeserver", len(warns) == 2, warns)
    check("warning emailed once", len(lines(lambda l: "please check in" in l)) == 1)
    import urllib.request
    urllib.request.urlopen(f"http://127.0.0.1:{BACKUP}/test/owner_says").read()
    time.sleep(TIMEOUT - 4)
    code, out = run(vps, "run")
    check("check-in on backup only delays the deadline", "deadline reached" not in out, out)
    acks = lines(lambda l: "Checked in." in l)
    check("check-in confirmed once in each control room", len(acks) == 2, acks)
    time.sleep(5)
    outs = runs_parallel(home, vps)
    time.sleep(1)
    outs += runs_parallel(home, vps)
    expect_all_once("two runners at once")
    check("'all messages sent' posted", len(lines(lambda l: "all messages sent" in l)) >= 1)

    print("main homeserver (VPS) dies before the deadline")
    start()
    run(home, "arm")
    run(home, "run")
    down("main", True)
    time.sleep(TIMEOUT + 1)
    code, out = run(home, "run")
    check("home sends room message via backup and the emails",
          len(lines(lambda l: "!named:elsewhere" in l and "@owner:backup" in l)) == 1
          and len(lines(lambda l: "Goodbye" in l)) == 2, out)
    check("run reports the DMs as not done", code != 0)
    down("main", False)
    run(home, "run"); run(vps, "run"); run(home, "run")
    expect_all_once("after main returns")

    print("SMTP fails, then recovers")
    start()
    run(home, "arm")
    time.sleep(TIMEOUT + 1)
    (work / "down-smtp").write_text("1")
    code, out = run(home, "run")
    check("failure reported", code != 0 and "will retry" in out, out)
    (work / "down-smtp").write_text("0")
    run(vps, "run"); run(home, "run")
    expect_all_once("after retry")

    print("both homeservers down")
    start()
    run(home, "arm")
    run(home, "run")
    down("main", True); down("backup", True)
    code, out = run(home, "run")
    check("nothing sent before the deadline", not lines(lambda l: "Goodbye" in l), out)
    time.sleep(TIMEOUT + 1)
    run(home, "run"); run(home, "run")
    mails = lines(lambda l: "Goodbye" in l)
    check("email sent once from the local record", len(mails) == 2, mails)
    check("nothing else sent", not lines(lambda l: "CREATE" in l))

    print("disarm")
    start()
    run(home, "arm")
    run(vps, "disarm")
    time.sleep(TIMEOUT + 1)
    run(home, "run")
    check("disarmed switch sends nothing", not lines(lambda l: "CREATE" in l or "Goodbye" in l))

    print("handover")
    start()
    run(home, "arm")
    time.sleep(TIMEOUT + 1)
    run(home, "run")
    handover = lambda: lines(lambda l: "CREATE" in l and "@carol:main" in l)
    check("not sent with the main messages", not handover())
    time.sleep(HANDOVER + 1)
    runs_parallel(home, vps); runs_parallel(home, vps)
    check("sent once after the delay", len(handover()) == 1, handover())
    start()
    run(home, "arm")
    time.sleep(TIMEOUT + 1)
    run(home, "run")
    urllib.request.urlopen(f"http://127.0.0.1:{MAIN}/test/owner_says").read()
    time.sleep(HANDOVER + 1)
    run(home, "run")
    check("a check-in after the main messages stops it", not handover())

    print("pause")
    say = lambda body: urllib.request.urlopen(
        f"http://127.0.0.1:{MAIN}/test/owner_says?body={urllib.parse.quote(body)}").read()
    import urllib.parse
    start()
    run(home, "arm")
    say(f"pause {30 / DAY}")
    code, out = run(home, "run")
    check("pause confirmed in the room", len(lines(lambda l: "Paused until" in l)) >= 1, out)
    time.sleep(TIMEOUT + 2)
    runs_parallel(home, vps)
    check("nothing sent during the pause + timeout", not lines(lambda l: "Goodbye" in l))
    time.sleep(30 + 2)
    runs_parallel(home, vps); runs_parallel(home, vps)
    check("sent once the pause and timeout run out", len(lines(lambda l: "Goodbye" in l)) == 2,
          lines(lambda l: "Goodbye" in l))
    start()
    run(home, "arm")
    say("pause 5")
    run(home, "run")
    say("resume")
    run(home, "run")
    check("resume ends the pause", len(lines(lambda l: "Pause ended" in l)) >= 1)
    time.sleep(TIMEOUT + 2)
    run(home, "run")
    check("after resume it fires on the normal timeout", len(lines(lambda l: "Goodbye" in l)) == 2)
    start()
    run(home, "arm")
    say("pause 400")
    code, out = run(home, "status")
    left = float(out.split("go out in ")[1].split(" days")[0])
    check("pause capped at 30 days", abs(left - 30 - TIMEOUT / DAY) < 0.01, out)

    print("notice period")
    NOTICE = 6
    def gated(name, extra=""):
        cfg = config(name, extra)
        cfg.write_text(cfg.read_text().replace("min_notice_days = 0", f"min_notice_days = {NOTICE / DAY}"))
        return cfg
    g = gated("g")
    start()
    run(g, "arm")
    end = time.time() + TIMEOUT + NOTICE + 3
    while time.time() < end:
        run(g, "run")
        time.sleep(1)
    check("normal flow: warned, then sent once", len(lines(lambda l: "Goodbye" in l)) == 2
          and not lines(lambda l: "deadline passed while" in l), LOG.read_text()[-500:])
    start()
    g = gated("g2", "offline_grace_days = 1000")
    run(g, "arm")
    run(g, "run")
    down("main", True); down("backup", True)
    time.sleep(TIMEOUT + 2)
    run(g, "run")
    down("main", False); down("backup", False)
    run(g, "run"); run(g, "run")
    check("servers back after the deadline: nothing sent at once", not lines(lambda l: "Goodbye" in l))
    check("... a fresh warning instead", len(lines(lambda l: "deadline passed while" in l)) >= 1)
    say("still here")
    time.sleep(NOTICE + 1)
    run(g, "run")
    check("... and a check-in then stops it", not lines(lambda l: "Goodbye" in l))
    start()
    g = gated("g3", "offline_grace_days = 1000")
    run(g, "arm")
    run(g, "run")
    down("main", True); down("backup", True)
    time.sleep(TIMEOUT + 2)
    run(g, "run")
    down("main", False); down("backup", False)
    run(g, "run")
    time.sleep(NOTICE + 1)
    run(g, "run")
    check("without a check-in it sends after the notice period", len(lines(lambda l: "Goodbye" in l)) == 2)

    print("VPS expiry")
    start()
    today = datetime.datetime.now(datetime.timezone.utc).date()
    for days_ahead, guard, want in [(2, 0, 1.0), (10, 0, None), (1, 2, 2.0)]:
        x = today + datetime.timedelta(days=days_ahead)
        cfg = config("exp", f'expires = "{x}"\nexpiry_margin_days = 1\nfire_before_expiry = true')
        txt = cfg.read_text().replace(f"timeout_days = {TIMEOUT / DAY}", "timeout_days = 3")
        txt = txt.replace("min_silence_days = 0", f"min_silence_days = {guard}")
        cfg.write_text(txt)
        run(cfg, "arm")
        code, out = run(cfg, "status")
        left = float(out.split("go out in ")[1].split(" days")[0])
        now = datetime.datetime.now(datetime.timezone.utc)
        midnight = datetime.datetime.combine(x, datetime.time(), datetime.timezone.utc)
        if want is None:
            check(f"expiry in {days_ahead}d: normal 3-day timeout", abs(left - 3) < 0.01, out)
        elif guard:
            check(f"expiry in {days_ahead}d: never sooner than {guard}d after a check-in", abs(left - guard) < 0.01, out)
        else:
            exp_left = (midnight - now).total_seconds() / DAY - 1
            check(f"expiry in {days_ahead}d: a day before expiry", abs(left - exp_left) < 0.01, f"{out} want {exp_left:.2f}")
    x = today + datetime.timedelta(days=2)
    cfg = config("exp2", f'expires = "{x}"')
    cfg.write_text(cfg.read_text().replace(f"timeout_days = {TIMEOUT / DAY}", "timeout_days = 3"))
    run(cfg, "arm")
    code, out = run(cfg, "status")
    left = float(out.split("go out in ")[1].split(" days")[0])
    check("by default the VPS date doesn't bring it forward", abs(left - 3) < 0.01, out)
finally:
    stop()

print("\nall passed" if failures == 0 else f"\n{failures} FAILED")
sys.exit(1 if failures else 0)
