# deadman

A dead man's switch for Matrix and email. If you stop checking in for 3 days,
it sends messages you wrote in advance:

- a DM to every user of your homeserver (and the same usernames on other
  servers, if you list them)
- a post in one Matrix room
- an email to each address on a list, one by one

## Checking in

Send any message in a private `deadman` control room, from any device. There
is one on each homeserver you configure, and a message in any of them counts.
Reactions and edits count too. Each check-in is confirmed with the new
deadline. At the times in `warn_days_left` it posts a warning in every control
room (mentioning you) and emails you.

## Pausing

Send one of these in a control room:

```
pause                  7 days
pause 10               10 days (also "pause 10d", "pause 10 days")
pause until 2027-01-05
resume                 end the pause now
```

During a pause nothing is sent. When it ends, the normal timeout starts.
Pauses are capped at `max_pause_days` (30). A runner that can reach no
homeserver keeps the last pause it saw.

## How it stays reliable

- The same binary runs every 15 minutes from a systemd timer on two machines,
  for example a VPS and a home PC. Either one can do all the sending alone.
- It uses an account on two or more homeservers, ideally not hosted on the same
  machine. Check-ins and progress are stored as room state
  (`deadman.switch`), and each run copies them into every control room it can
  reach. If one homeserver or machine dies, the other runner still has the
  timer and sends the room post through the remaining account.
- `expires` is the VPS paid-until date. Warnings in its last week remind you
  to renew. With `fire_before_expiry = true` the messages go out a day before
  it if that is sooner, but never sooner than 2 days after a check-in. Run
  `deadman expires DATE` after renewing.
- A runner claims a channel before sending, and every recipient is recorded
  as it goes out, so nothing is sent twice and a crash halfway resumes where
  it stopped. Matrix sends use fixed transaction IDs, so a retried request
  doesn't post a second copy.
- Everything is marked as done only once every channel has finished. A run
  that fails retries 15 minutes later, for as long as it takes.
- Nothing goes out without notice. Sending needs a warning posted at least
  `min_notice_days` (default 1) earlier, with the runner connected ever
  since. If the deadline passes while a runner can't reach the server (an
  outage, a failover, the machine off), it posts a fresh warning when it
  gets back and waits that long again.
- `connect_to` is only a shortcut. If the local copy of the server isn't
  answering (for example after a failover to another machine), the runner
  uses the public address.
- A runner that reaches no homeserver at all never sends early. At the
  deadline worked out from the last check-in it saw, it sends the email from
  its own record (`offline_grace_days` adds a delay).
- The timer is `Persistent=true`, so a machine that was off runs the check as
  soon as it boots.

What it can't cover: if every machine running it is off, nothing is sent.

## Message everyone through the server

Instead of `[dm_all]`, a server that has a "message everyone" admin endpoint
can be used through `[announce]` (`url`, `token_file`). deadman POSTs
`{"text": ...}` once, then retries one by one (`{"text", "to"}`) for anyone the
answer lists under `failed`, so nobody gets it twice. The text is
`messages/announce.txt`.

## Appservice tokens

An account can use an appservice `as_token`. Requests then act as the
appservice's sender. `connect_to = "host:port"` makes a runner on the
homeserver's own machine connect locally while still checking the
certificate for the homeserver's name. `[dm_all] list_as` sends the user-list
command as another (admin) user in the appservice's namespace.

## The room post

`[matrix_room] room` can be an alias (`#room:server`), a room ID, or the room's
name. A name is matched (ignoring case) against rooms each account is in, and
against pending invites, which deadman accepts. So for a private room with no
address, invite the account and put the room's name in the config.

## Accounts

Each `[[account]]` needs an access token. Any account works, including your own
(everything deadman sends carries a `deadman.switch` key and never counts as a
check-in).

The `[dm_all]` account must be a server admin, because it lists users with
`!admin users list-users` in the admin room. On conduit-family servers
(conduwuit, tuwunel) the server's own bot can be used: it can only sign in
while `emergency_password` is set in the server config, so that must stay set
for as long as deadman uses it. Treat that password as full control of the
server.

## Commands

```
deadman setup-room NAME   create the control room for account NAME (prints its ID).
                          It is invite-only and not encrypted: the bot has no keys,
                          so in an encrypted room it sees that you wrote but can't
                          read "pause". `check` warns if the control room is encrypted.
                          After moving rooms, list the old one in `also_rooms` so a
                          message there still counts as a check-in.
deadman check             test every part without sending anything
deadman test              send every message to the owner only
deadman arm               start the timer (now counts as a check-in)
deadman disarm            stop it
deadman status            time since the last check-in and time left
deadman expires DATE      set the VPS paid-until date (YYYY-MM-DD) everywhere
deadman run               what the timer runs
```

All take `-c /path/to/config.toml` (default `/etc/deadman/config.toml`).

## Install

```
cargo build --release
cp target/release/deadman deploy/
sudo sh deploy/install.sh
```

Then fill in `/etc/deadman/config.toml` (see `deploy/config.example.toml`;
`runner` must differ per machine), the three message files, the token files
and the SMTP password file, and run `sudo -u deadman deadman check`.

## Message files

`dm-all.txt` and `matrix-room.txt` are plain text. `email.txt` starts with
`Subject: ...`, then a blank line, then the body. A file still containing
"WRITE YOUR" counts as unwritten, and `check` fails on it.

## Tests

```
cargo build --release
python3 tests/run_tests.py
```

Runs the real binary against two fake homeservers and a fake SMTP server with
the timeout shrunk to seconds: warnings, check-ins on either server, two
runners firing at once, a homeserver dying before the deadline, SMTP failing
and recovering, both homeservers down, disarming, pausing, and the expiry date.

## License

MIT
