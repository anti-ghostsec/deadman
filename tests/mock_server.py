"""Minimal fake Matrix homeserver (and, with --smtp, a fake SMTP server) for tests.

Usage: mock_server.py NAME PORT BOT_USER LOGFILE [--smtp PORT] [--admin]
Writing "1" to the file down-NAME (in the working directory) makes every
request fail with HTTP 502. GET /test/owner_says posts a message as the owner.
"""
import json, pathlib, socketserver, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote, urlparse

NAME, PORT, BOT, LOGF = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
SMTP_PORT = int(sys.argv[sys.argv.index("--smtp") + 1]) if "--smtp" in sys.argv else None
ADMIN = "--admin" in sys.argv
OWNER = f"@owner:{NAME}"
SERVER_BOT = f"@conduit:{NAME}"
CTL, ADM = f"!ctl:{NAME}", f"!admins:{NAME}"
lock = threading.Lock()
rooms, counter = {}, [0]
open(f"down-{NAME}", "w").write("0")


def log(*a):
    with open(LOGF, "a") as f:
        print(f"[{NAME}]", *a, file=f, flush=True)


def room(r):
    return rooms.setdefault(r, {"events": [], "state": {}, "txns": {}})


def add(r, sender, etype, content, txn=None, state_key=None):
    with lock:
        rm = room(r)
        if txn and (sender, txn) in rm["txns"]:
            return rm["txns"][(sender, txn)]
        counter[0] += 1
        eid = f"$e{counter[0]}"
        ev = {"event_id": eid, "type": etype, "sender": sender,
              "origin_server_ts": int(time.time() * 1000), "content": content}
        if state_key is not None:
            ev["state_key"] = state_key
        rm["events"].append(ev)
        if txn:
            rm["txns"][(sender, txn)] = eid
    if etype == "m.room.message":
        log(f"SEND {r} {sender}: {content.get('body', '')[:70]!r}")
        if ADMIN and r == ADM and content.get("body", "").startswith("!admin users list-users"):
            def reply():
                time.sleep(0.5)
                users = ["@alice", "@bob", "@owner", SERVER_BOT.split(":")[0]]
                body = f"Found {len(users)} local user account(s):\n```\n" + "\n".join(
                    f"{u}:{NAME}" for u in users) + "\n```"
                add(r, SERVER_BOT, "m.room.message", {"msgtype": "m.notice", "body": body})
            threading.Thread(target=reply).start()
    return eid


add(CTL, OWNER, "m.room.message", {"msgtype": "m.text", "body": "room created"})


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def j(self, code, o):
        b = json.dumps(o).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def body(self):
        n = int(self.headers.get("Content-Length", 0))
        return json.loads(self.rfile.read(n) or b"{}")

    def route(self, m):
        u = urlparse(self.path)
        if u.path == "/test/owner_says":
            q = dict(x.split("=", 1) for x in u.query.split("&") if "=" in x)
            add(CTL, OWNER, "m.room.message", {"msgtype": "m.text", "body": unquote(q.get("body", "alive"))})
            return self.j(200, {})
        if open(f"down-{NAME}").read().strip() == "1":
            return self.j(502, {"error": "down"})
        if self.headers.get("Authorization") != "Bearer test-token":
            return self.j(401, {"errcode": "M_UNKNOWN_TOKEN"})
        if u.path == "/announce":
            if m == "GET":
                return self.j(200, {"people": 3})
            b = self.body()
            if b.get("to"):
                log(f"ANNOUNCE to {b['to']}: {b['text'][:40]!r}")
                return self.j(200, {"sent": 1, "failed": []})
            log(f"ANNOUNCE everyone: {b['text'][:40]!r}")
            # the first send to everyone misses one person, so retries get tested
            first = not (pathlib.Path(f"announced-{NAME}").exists())
            pathlib.Path(f"announced-{NAME}").write_text("1")
            return self.j(200, {"sent": 2, "failed": [{"user": f"@bob:{NAME}", "error": "x"}] if first else []})
        p = u.path.replace("/_matrix/client/v3", "")
        parts = [unquote(x) for x in p.split("/")[1:]]
        if p == "/account/whoami":
            return self.j(200, {"user_id": BOT})
        if parts[0] == "directory":
            m_ = {f"#ctl:{NAME}": CTL, f"#admins:{NAME}": ADM}
            return self.j(200, {"room_id": m_[parts[2]]}) if parts[2] in m_ else self.j(404, {"errcode": "M_NOT_FOUND"})
        if parts[0] == "sync":
            name = {"m.room.name": {"type": "m.room.name", "state_key": "", "content": {"name": "Friends\u2019 Room"}}}
            if NAME == "main":
                return self.j(200, {"rooms": {"invite": {"!named:elsewhere": {"invite_state": {"events": [name["m.room.name"]]}}},
                                              "join": {CTL: {"state": {"events": []}}}}})
            return self.j(200, {"rooms": {"join": {"!named:elsewhere": {"state": {"events": [name["m.room.name"]]}},
                                                   CTL: {"state": {"events": []}}}}})
        if parts[0] == "join":
            log(f"JOIN {parts[1]}")
            return self.j(200, {"room_id": "!target:elsewhere" if parts[1].startswith("#") else parts[1]})
        if parts[0] == "createRoom":
            b = self.body()
            with lock:
                counter[0] += 1
                r = f"!dm{counter[0]}:{NAME}"
            log(f"CREATE {r} invite={b.get('invite')}")
            return self.j(200, {"room_id": r})
        if parts[0] == "rooms":
            r = parts[1]
            if parts[2] == "send":
                return self.j(200, {"event_id": add(r, BOT, parts[3], self.body(), parts[4])})
            if parts[2] == "state" and len(parts) == 3:
                return self.j(200, [{"type": t, "state_key": k, "content": c} for (t, k), c in room(r)["state"].items()])
            if parts[2] == "state":
                k = parts[4] if len(parts) > 4 else ""
                if m == "PUT":
                    c = self.body()
                    room(r)["state"][(parts[3], k)] = c
                    add(r, BOT, parts[3], c, state_key=k)  # state shows in the timeline too
                    return self.j(200, {"event_id": "$s"})
                v = room(r)["state"].get((parts[3], k))
                return self.j(200, v) if v is not None else self.j(404, {"errcode": "M_NOT_FOUND"})
            if parts[2] == "messages":
                ev = list(reversed(room(r)["events"]))[:100]
                return self.j(200, {"chunk": ev})
        self.j(404, {"errcode": "M_UNRECOGNIZED"})

    def do_GET(self):
        self.route("GET")

    def do_PUT(self):
        self.route("PUT")

    def do_POST(self):
        self.route("POST")


class SMTP(socketserver.StreamRequestHandler):
    def handle(self):
        w = lambda s: self.wfile.write((s + "\r\n").encode())
        w("220 mock")
        rcpt = []
        while True:
            line = self.rfile.readline().decode().strip()
            if not line:
                return
            c = line.upper()
            if open("down-smtp").read().strip() == "1" and c.startswith("MAIL"):
                w("451 try later")
            elif c.startswith("EHLO"):
                w("250-mock"); w("250 AUTH PLAIN LOGIN")
            elif c.startswith("AUTH"):
                w("235 ok")
            elif c.startswith("RCPT"):
                rcpt.append(line.split(":", 1)[1].strip("<> ")); w("250 ok")
            elif c == "DATA":
                w("354 go")
                subj = ""
                while True:
                    x = self.rfile.readline().decode()
                    if x.strip() == ".":
                        break
                    if x.startswith("Subject:"):
                        subj = x.strip()
                log(f"MAIL to={','.join(rcpt)} {subj}")
                rcpt = []
                w("250 queued")
            elif c == "QUIT":
                w("221 bye"); return
            else:
                w("250 ok")


if SMTP_PORT:
    open("down-smtp", "w").write("0")
    socketserver.ThreadingTCPServer.allow_reuse_address = True
    threading.Thread(target=socketserver.ThreadingTCPServer(("127.0.0.1", SMTP_PORT), SMTP).serve_forever,
                     daemon=True).start()
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
