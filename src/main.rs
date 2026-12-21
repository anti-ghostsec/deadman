//! deadman: sends prepared messages if the owner stops checking in.
//!
//! Check-ins are any message the owner sends in a control room. There can be a
//! control room on several homeservers (one account each; it may be the
//! owner's own account, since everything the tool sends is marked). Every runner
//! copies the newest check-in and all sending progress into every control room
//! it can reach, so the VPS and the home PC share one timer, never send twice,
//! and either can finish the job alone even if one homeserver is gone.

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    thread::sleep,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STATE_TYPE: &str = "deadman.switch";
/// Key added to every message this tool sends, so its own messages never
/// count as check-ins when it runs as the owner's account.
const MARK: &str = "deadman.switch";
const DAY_MS: i64 = 86_400_000;
const CLAIM_MS: i64 = 20 * 60_000;

// ---------- config ----------

#[derive(Deserialize)]
struct Config {
    runner: String,
    #[serde(rename = "account")]
    accounts: Vec<AcctCfg>,
    #[serde(default = "d_timeout")]
    timeout_days: f64,
    #[serde(default = "d_warn")]
    warn_days_left: Vec<f64>,
    /// Extra days past the deadline before a runner that reaches no
    /// homeserver at all sends the email from its own record.
    #[serde(default)]
    offline_grace_days: f64,
    /// Date the VPS runs out (YYYY-MM-DD, UTC). `deadman expires` overrides it.
    expires: Option<String>,
    #[serde(default = "d_one")]
    expiry_margin_days: f64,
    /// Fire a day before `expires` when that is sooner than the timeout.
    /// Off by default: the date is then only a reminder in the warnings.
    #[serde(default)]
    fire_before_expiry: bool,
    /// Never send unless the owner was warned at least this long before,
    /// and this runner stayed connected since. After an outage past the
    /// deadline this means a fresh warning and this much more time. 0 = off.
    #[serde(default = "d_one")]
    min_notice_days: f64,
    /// A runner that couldn't reach any homeserver for this long counts as
    /// having been cut off (see min_notice_days).
    #[serde(default = "d_gap")]
    gap_minutes: f64,
    /// Longest pause the owner can ask for, in days.
    #[serde(default = "d_max_pause")]
    max_pause_days: f64,
    /// Never fire sooner than this after a check-in, even near expiry.
    #[serde(default = "d_two")]
    min_silence_days: f64,
    messages_dir: PathBuf,
    state_file: PathBuf,
    dm_all: Option<DmAll>,
    announce: Option<Announce>,
    handover: Option<Handover>,
    matrix_room: Option<MatrixRoom>,
    email: Option<Email>,
}
fn d_timeout() -> f64 { 3.0 }
fn d_warn() -> Vec<f64> { vec![1.0, 0.25] }
fn d_one() -> f64 { 1.0 }
fn d_two() -> f64 { 2.0 }
fn d_max_pause() -> f64 { 30.0 }
fn d_gap() -> f64 { 60.0 }

#[derive(Deserialize)]
struct AcctCfg {
    name: String,
    homeserver: String,
    token_file: PathBuf,
    control_room: String,
    /// The owner's account on this homeserver.
    owner: String,
    /// More of the owner's accounts whose messages also count as check-ins.
    #[serde(default)]
    also_checkin: Vec<String>,
    /// Older control rooms: a message there still counts as a check-in, so
    /// moving to a new room can't miss one sent to the old room by habit.
    #[serde(default)]
    also_rooms: Vec<String>,
    /// Connect here (host:port) instead of resolving the homeserver's name,
    /// still checking its certificate for that name. For a runner on the
    /// homeserver's own machine, e.g. "127.0.0.1:8449".
    connect_to: Option<String>,
}

#[derive(Deserialize)]
struct DmAll {
    /// Name of the [[account]] that is an admin on its homeserver
    /// (the server's own bot works, see README).
    account: String,
    admin_room: String,
    #[serde(default)]
    also_servers: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    /// With an appservice token: send the list command as this admin user
    /// (the server ignores admin commands from its own bot).
    list_as: Option<String>,
}

/// A server-side "message everyone" endpoint: POST {"text"} (or
/// {"text", "to"} for one user) with an admin's access token, answering
/// {"sent": n, "failed": [{"user": ...}]}. Uses messages/announce.txt.
#[derive(Deserialize)]
struct Announce {
    url: String,
    token_file: PathBuf,
}

/// A private message (messages/handover.txt) sent as a DM to a few people,
/// `after_days` after the main messages, and never later than the day
/// before the VPS expires. A check-in before then stops it.
#[derive(Deserialize)]
struct Handover {
    #[serde(default)]
    to: Vec<String>,
    #[serde(default = "d_one")]
    after_days: f64,
}

#[derive(Deserialize)]
struct MatrixRoom {
    room: String,
}

#[derive(Deserialize, Clone)]
struct Email {
    host: String,
    port: u16,
    security: String,
    #[serde(default)]
    accept_invalid_certs: bool,
    username: String,
    password_file: PathBuf,
    from: String,
    to: Vec<String>,
    owner_email: String,
}

fn load_config(path: &str) -> Result<Config> {
    let s = fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let c: Config = toml::from_str(&s)?;
    if c.accounts.is_empty() {
        bail!("config needs at least one [[account]]");
    }
    Ok(c)
}

fn read_secret(p: &PathBuf) -> Result<String> {
    Ok(fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?.trim().to_string())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}
fn days(ms: i64) -> f64 { ms as f64 / DAY_MS as f64 }
fn dms(d: f64) -> i64 { (d * DAY_MS as f64) as i64 }
fn log(msg: &str) { eprintln!("[deadman] {msg}"); }

/// "YYYY-MM-DD" -> ms at 00:00 UTC that day.
fn parse_date(s: &str) -> Result<i64> {
    let p: Vec<i64> = s.trim().split('-').map(|x| x.parse()).collect::<Result<_, _>>()
        .map_err(|_| anyhow!("bad date {s}, want YYYY-MM-DD"))?;
    let [y, m, d] = p[..] else { bail!("bad date {s}, want YYYY-MM-DD") };
    // days from civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok((era * 146097 + doe - 719468) * DAY_MS)
}

fn fmt_date(ms: i64) -> String {
    let z = ms.div_euclid(DAY_MS) + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------- matrix ----------

#[derive(Clone)]
struct Mx {
    base: String,
    token: String,
    agent: ureq::Agent,
    me: String,
    /// Appservice: act as this user (`?user_id=`).
    masq: Option<String>,
}

fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

impl Mx {
    fn new(base: &str, token: String, connect_to: Option<&str>) -> Result<Mx> {
        let mut b = ureq::AgentBuilder::new().timeout(Duration::from_secs(30));
        if let Some(to) = connect_to {
            let addrs: Vec<std::net::SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(to)
                .with_context(|| format!("connect_to {to}"))?
                .collect();
            b = b.resolver(move |_: &str| Ok(addrs.clone()));
        }
        let agent = b.build();
        let mut mx = Mx { base: base.trim_end_matches('/').to_string(), token, agent, me: String::new(), masq: None };
        let who = mx.req("GET", "/account/whoami", None)?;
        mx.me = who["user_id"].as_str().ok_or(anyhow!("whoami: no user_id"))?.to_string();
        Ok(mx)
    }

    fn req_opt(&self, method: &str, path: &str, body: Option<Value>) -> Result<Option<Value>> {
        let mut url = format!("{}/_matrix/client/v3{}", self.base, path);
        if let Some(u) = &self.masq {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&format!("user_id={}", enc(u)));
        }
        let r = self.agent.request(method, &url).set("Authorization", &format!("Bearer {}", self.token));
        let res = match body {
            Some(b) => r.send_json(b),
            None => r.call(),
        };
        match res {
            Ok(resp) => Ok(Some(resp.into_json()?)),
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, resp)) => {
                bail!("{method} {path}: HTTP {code}: {}", resp.into_string().unwrap_or_default())
            }
            Err(e) => bail!("{method} {path}: {e}"),
        }
    }

    fn req(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        self.req_opt(method, path, body)?.ok_or_else(|| anyhow!("{method} {path}: not found"))
    }

    fn resolve(&self, room: &str) -> Result<String> {
        if room.starts_with('#') {
            let v = self.req("GET", &format!("/directory/room/{}", enc(room)), None)?;
            Ok(v["room_id"].as_str().ok_or(anyhow!("alias {room} has no room_id"))?.to_string())
        } else {
            Ok(room.to_string())
        }
    }

    fn join(&self, room: &str) -> Result<String> {
        let v = self.req("POST", &format!("/join/{}", enc(room)), Some(json!({})))?;
        Ok(v["room_id"].as_str().unwrap_or(room).to_string())
    }

    /// A room by alias, ID, or name. A name is looked up among the rooms this
    /// account is in, then its pending invites (accepted here), so a private
    /// room with no address works once the account has been invited.
    fn enter(&self, room: &str) -> Result<String> {
        if room.starts_with('!') || room.starts_with('#') {
            return self.join(room);
        }
        let norm = |s: &str| s.trim().replace('\u{2019}', "'").to_lowercase();
        let want = norm(room);
        let filter = json!({
            "room": {"timeline": {"limit": 0}, "state": {"types": ["m.room.name"], "lazy_load_members": true},
                     "ephemeral": {"types": []}, "account_data": {"types": []}},
            "presence": {"types": []}, "account_data": {"types": []}
        });
        let v = self.req("GET", &format!("/sync?timeout=0&filter={}", enc(&filter.to_string())), None)?;
        let named = |evs: &Value| {
            evs.as_array().into_iter().flatten()
                .any(|e| e["type"] == "m.room.name" && e["content"]["name"].as_str().map(norm).as_deref() == Some(&want))
        };
        let mut hits: Vec<(String, bool)> = Vec::new();
        for (id, r) in v["rooms"]["join"].as_object().into_iter().flatten() {
            if named(&r["state"]["events"]) || named(&r["timeline"]["events"]) {
                hits.push((id.clone(), false));
            }
        }
        for (id, r) in v["rooms"]["invite"].as_object().into_iter().flatten() {
            if named(&r["invite_state"]["events"]) {
                hits.push((id.clone(), true));
            }
        }
        match hits.len() {
            0 => bail!("not in, or invited to, a room named '{room}'"),
            1 => {}
            n => bail!("{n} rooms are named '{room}'; put its !id in the config instead"),
        }
        let (id, invited) = hits.remove(0);
        if invited {
            self.join(&id)?;
        }
        Ok(id)
    }

    fn send(&self, room: &str, txn: &str, mut content: Value) -> Result<String> {
        content[MARK] = json!(true);
        let v = self.req("PUT", &format!("/rooms/{}/send/m.room.message/{}", enc(room), enc(txn)), Some(content))?;
        Ok(v["event_id"].as_str().unwrap_or("").to_string())
    }

    fn text(&self, room: &str, txn: &str, body: &str) -> Result<String> {
        self.send(room, txn, json!({"msgtype": "m.text", "body": body}))
    }

    fn get_state(&self, room: &str, key: &str) -> Result<Option<Value>> {
        self.req_opt("GET", &format!("/rooms/{}/state/{}/{}", enc(room), STATE_TYPE, enc(key)), None)
    }

    fn put_state(&self, room: &str, key: &str, content: Value) -> Result<()> {
        self.req("PUT", &format!("/rooms/{}/state/{}/{}", enc(room), STATE_TYPE, enc(key)), Some(content))?;
        Ok(())
    }

    fn messages(&self, room: &str, from: Option<&str>, limit: u32) -> Result<Value> {
        let mut p = format!("/rooms/{}/messages?dir=b&limit={limit}", enc(room));
        if let Some(f) = from {
            p.push_str(&format!("&from={}", enc(f)));
        }
        self.req("GET", &p, None)
    }

    /// The time of `user`'s newest message, and their newest pause/resume
    /// command among the last 100 events (time, text).
    fn latest_from(&self, room: &str, user: &str) -> Result<(Option<i64>, Option<(i64, String)>)> {
        let mut from: Option<String> = None;
        let mut newest = None;
        let mut cmd = None;
        for page in 0..50 {
            let v = self.messages(room, from.as_deref(), 100)?;
            let chunk = v["chunk"].as_array().cloned().unwrap_or_default();
            for ev in &chunk {
                let ours = ev.get("state_key").is_some()
                    || ev["type"].as_str().is_some_and(|t| t.starts_with(STATE_TYPE))
                    || ev["content"][MARK].as_bool() == Some(true);
                if ev["sender"].as_str() != Some(user) || ours {
                    continue;
                }
                let ts = ev["origin_server_ts"].as_i64();
                if newest.is_none() {
                    newest = ts;
                }
                if page == 0 && cmd.is_none() {
                    let body = ev["content"]["body"].as_str().unwrap_or("");
                    if pause_word(body) {
                        cmd = ts.map(|t| (t, body.to_string()));
                    }
                }
            }
            if newest.is_some() {
                return Ok((newest, cmd));
            }
            match v["end"].as_str() {
                Some(e) if !chunk.is_empty() => from = Some(e.to_string()),
                _ => break,
            }
        }
        Ok((newest, cmd))
    }
}

struct Acct {
    name: String,
    owner: String,
    also: Vec<String>,
    mx: Mx,
    room: String,
    old_rooms: Vec<String>,
}

fn connect_one(a: &AcctCfg) -> Result<Acct> {
    let token = read_secret(&a.token_file)?;
    // connect_to is only a shortcut: if the local copy isn't serving (say it
    // failed over to another machine), go the normal way
    let mx = match a.connect_to.as_deref() {
        Some(to) => Mx::new(&a.homeserver, token.clone(), Some(to)).or_else(|e| {
            log(&format!("account {}: via {to}: {e:#}; trying the public address", a.name));
            Mx::new(&a.homeserver, token, None)
        })?,
        None => Mx::new(&a.homeserver, token, None)?,
    };
    let room = mx.resolve(&a.control_room)?;
    let old_rooms = a.also_rooms.iter().filter_map(|r| mx.resolve(r).map_err(|e|
        log(&format!("account {}: old room {r}: {e:#}", a.name))).ok()).collect();
    Ok(Acct { name: a.name.clone(), owner: a.owner.clone(), also: a.also_checkin.clone(), mx, room, old_rooms })
}

/// Every account that answers. Errors are logged.
fn connect_all(c: &Config) -> Vec<Acct> {
    let mut v = Vec::new();
    for a in &c.accounts {
        match connect_one(a) {
            Ok(x) => v.push(x),
            Err(e) => log(&format!("account {}: unreachable: {e:#}", a.name)),
        }
    }
    v
}

// ---------- shared state across all reachable control rooms ----------

struct Shared<'a> {
    accts: &'a [Acct],
}

impl Shared<'_> {
    fn get_all(&self, key: &str) -> Vec<Value> {
        self.accts.iter().filter_map(|a| a.mx.get_state(&a.room, key).ok().flatten()).collect()
    }

    fn put_all(&self, key: &str, v: Value) -> Result<()> {
        let mut ok = false;
        for a in self.accts {
            match a.mx.put_state(&a.room, key, v.clone()) {
                Ok(()) => ok = true,
                Err(e) => log(&format!("account {}: writing {key}: {e:#}", a.name)),
            }
        }
        if ok { Ok(()) } else { bail!("could not write {key} anywhere") }
    }

    /// Newest (by `at`) of a state that every writer stamps.
    fn newest(&self, key: &str) -> Option<Value> {
        self.get_all(key).into_iter().filter(|v| v["at"].is_i64()).max_by_key(|v| v["at"].as_i64().unwrap())
    }

    fn post_all(&self, txn: &str, body: &str, mention: bool) {
        for a in self.accts {
            let mut content = json!({"msgtype": "m.text", "body": body.replace("{owner}", &a.owner)});
            if mention {
                content["m.mentions"] = json!({"user_ids": [a.owner]});
            }
            if let Err(e) = a.mx.send(&a.room, txn, content) {
                log(&format!("account {}: posting: {e:#}", a.name));
            }
        }
    }
}

// ---------- local state ----------

#[derive(serde::Serialize, Deserialize, Default)]
struct Local {
    last_checkin_ms: i64,
    armed: bool,
    expires_ms: Option<i64>,
    #[serde(default)]
    pause_until: i64,
    #[serde(default)]
    pause_at: i64,
    /// last run that reached a homeserver
    #[serde(default)]
    last_ok_ms: i64,
    /// when this runner got back after being cut off
    #[serde(default)]
    resumed_at: i64,
    email_for_checkin: i64,
    email_done: Vec<String>,
}

fn load_local(c: &Config) -> Local {
    fs::read_to_string(&c.state_file).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_local(c: &Config, l: &Local) {
    if let Some(d) = c.state_file.parent() {
        let _ = fs::create_dir_all(d);
    }
    let tmp = c.state_file.with_extension("tmp");
    if fs::write(&tmp, serde_json::to_string_pretty(l).unwrap()).is_ok() {
        let _ = fs::rename(&tmp, &c.state_file);
    }
}

// ---------- messages ----------

fn read_msg(c: &Config, name: &str) -> Result<String> {
    let p = c.messages_dir.join(name);
    let s = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let s = s.trim().to_string();
    if s.is_empty() || s.contains("WRITE YOUR") {
        bail!("{} has not been written yet", p.display());
    }
    Ok(s)
}

fn read_email(c: &Config) -> Result<(String, String)> {
    let s = read_msg(c, "email.txt")?;
    let (first, rest) = s.split_once('\n').unwrap_or((&s, ""));
    let subject = first.strip_prefix("Subject:").ok_or(anyhow!("email.txt must start with 'Subject:'"))?;
    Ok((subject.trim().to_string(), rest.trim().to_string()))
}

// ---------- email ----------

fn smtp(e: &Email) -> Result<lettre::SmtpTransport> {
    use lettre::transport::smtp::{authentication::Credentials, client::{Tls, TlsParameters}};
    let tls = TlsParameters::builder(e.host.clone()).dangerous_accept_invalid_certs(e.accept_invalid_certs).build()?;
    let tls = match e.security.as_str() {
        "starttls" => Tls::Required(tls),
        "tls" => Tls::Wrapper(tls),
        "none" => Tls::None,
        s => bail!("email.security must be starttls, tls or none, not {s}"),
    };
    Ok(lettre::SmtpTransport::builder_dangerous(&e.host)
        .port(e.port)
        .tls(tls)
        .credentials(Credentials::new(e.username.clone(), read_secret(&e.password_file)?))
        .timeout(Some(Duration::from_secs(60)))
        .build())
}

fn send_email(e: &Email, to: &str, subject: &str, body: &str) -> Result<()> {
    use lettre::{message::header::ContentType, Message, Transport};
    let msg = Message::builder()
        .from(e.from.parse()?)
        .to(to.parse()?)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())?;
    smtp(e)?.send(&msg)?;
    Ok(())
}

fn email_check(e: &Email) -> Result<()> {
    if smtp(e)?.test_connection()? { Ok(()) } else { bail!("SMTP server did not answer") }
}

// ---------- users to DM ----------

fn list_users(mx: &Mx, a: &DmAll) -> Result<Vec<String>> {
    let room = mx.resolve(&a.admin_room)?;
    let txn = format!("deadman-list-{}", now_ms());
    let sender = match &a.list_as {
        Some(u) => Mx { masq: Some(u.clone()), ..mx.clone() },
        None => mx.clone(),
    };
    let my_event = sender.text(&room, &txn, "!admin users list-users")?;
    for _ in 0..30 {
        sleep(Duration::from_secs(2));
        let v = mx.messages(&room, None, 30)?;
        for ev in v["chunk"].as_array().cloned().unwrap_or_default() {
            if ev["event_id"].as_str() == Some(&my_event) {
                break;
            }
            let body = ev["content"]["body"].as_str().unwrap_or("");
            // no sender check: the server's own bot sends the command and the reply
            if body.contains("local user account(s)") {
                return Ok(body
                    .split_whitespace()
                    .filter(|w| w.starts_with('@') && w.contains(':'))
                    .map(|w| w.trim_matches('`').to_string())
                    .collect());
            }
        }
    }
    bail!("no reply to '!admin users list-users' in {} (is the bot an admin?)", a.admin_room)
}

fn recipients(mx: &Mx, a: &DmAll, owners: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let skip = |u: &str| {
        u == mx.me || owners.iter().any(|o| o == u) || a.exclude.iter().any(|x| x == u)
            || a.list_as.as_deref() == Some(u)
            || u.starts_with("@conduit:") || u.starts_with("@tuwunel:")
    };
    for u in list_users(mx, a)? {
        if skip(&u) {
            continue;
        }
        let local = u.trim_start_matches('@').split(':').next().unwrap_or("").to_string();
        out.push(u);
        for s in &a.also_servers {
            let alt = format!("@{local}:{s}");
            if !out.contains(&alt) && !skip(&alt) {
                out.push(alt);
            }
        }
    }
    Ok(out)
}

fn dm(mx: &Mx, user: &str, txn: &str, body: &str) -> Result<()> {
    let v = mx.req("POST", "/createRoom",
        Some(json!({"preset": "trusted_private_chat", "is_direct": true, "invite": [user]})))?;
    let room = v["room_id"].as_str().ok_or(anyhow!("createRoom: no room_id"))?;
    mx.text(room, txn, body)?;
    Ok(())
}

fn announce_post(an: &Announce, body: Value) -> Result<Value> {
    // sending to everyone takes a while
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(900)).build();
    let token = read_secret(&an.token_file)?;
    match agent.post(&an.url).set("Authorization", &format!("Bearer {token}")).send_json(body) {
        Ok(r) => Ok(r.into_json()?),
        Err(ureq::Error::Status(code, r)) => bail!("HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => bail!("{e}"),
    }
}

fn announce_count(an: &Announce) -> Result<String> {
    let token = read_secret(&an.token_file)?;
    let v: Value = ureq::get(&an.url).set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(30)).call()?.into_json()?;
    Ok(format!("would reach {} people", v["people"]))
}

// ---------- timer ----------

struct Timer {
    /// the owner's last check-in
    checkin: i64,
    /// when the countdown started: the check-in, or the end of a pause.
    /// Progress records are keyed by it.
    cycle: i64,
    deadline: i64,
    expires: Option<i64>,
    pause_until: i64,
}

fn timer(c: &Config, checkin: i64, expires: Option<i64>, pause_until: i64) -> Timer {
    let cycle = checkin.max(pause_until);
    let mut deadline = cycle + dms(c.timeout_days);
    if let (true, Some(x)) = (c.fire_before_expiry, expires) {
        let early = x - dms(c.expiry_margin_days);
        if early < deadline {
            deadline = early.max(cycle + dms(c.min_silence_days));
        }
    }
    Timer { checkin, cycle, deadline, expires, pause_until }
}

/// Is this message a pause or resume command?
fn pause_word(body: &str) -> bool {
    let w = body.trim().to_lowercase();
    let first = w.split_whitespace().next().unwrap_or("");
    matches!(first, "pause" | "resume" | "unpause")
}

/// "pause" (7 days), "pause 10", "pause 10 days", "pause until 2027-01-05",
/// "resume". Returns when the pause ends (`at` for resume).
fn parse_pause(body: &str, at: i64, max_days: f64) -> Option<i64> {
    let w = body.trim().to_lowercase();
    let mut it = w.split_whitespace();
    match it.next()? {
        "resume" | "unpause" => Some(at),
        "pause" => {
            let rest: Vec<&str> = it.collect();
            let until = match rest.as_slice() {
                [] => at + dms(7.0),
                ["until", d, ..] => parse_date(d).ok()?,
                [n, ..] => at + dms(n.trim_end_matches('d').parse::<f64>().ok().filter(|n| *n > 0.0)?),
            };
            Some(until.min(at + dms(max_days)))
        }
        _ => None,
    }
}

fn config_expiry(c: &Config) -> Result<Option<i64>> {
    c.expires.as_deref().map(parse_date).transpose()
}

/// Newest check-in seen anywhere: owner events, the shared record, arming, local memory.
struct Seen {
    checkin: i64,
    expires: Option<i64>,
    pause_until: i64,
    pause_at: i64,
    /// a pause/resume command first seen on this run
    new_pause: Option<String>,
}

fn gather(c: &Config, sh: &Shared, local: &Local) -> Result<Option<Seen>> {
    let armed = sh.newest("armed");
    let Some(armed) = armed else { return Ok(None) };
    if armed["armed"].as_bool() != Some(true) {
        return Ok(None);
    }
    let armed_at = armed["at"].as_i64().unwrap_or(0);
    let mut ck = armed_at.max(local.last_checkin_ms);
    let mut cmd: Option<(i64, String)> = None;
    for a in sh.accts {
        for (room, who) in std::iter::once(&a.room).chain(a.old_rooms.iter())
            .flat_map(|r| std::iter::once(&a.owner).chain(a.also.iter()).map(move |w| (r, w))) {
            match a.mx.latest_from(room, who) {
                Ok((t, c)) => {
                    if let Some(t) = t {
                        ck = ck.max(t);
                    }
                    if let Some(c) = c {
                        if cmd.as_ref().is_none_or(|x| c.0 > x.0) {
                            cmd = Some(c);
                        }
                    }
                }
                Err(e) => log(&format!("account {}: reading check-ins: {e:#}", a.name)),
            }
        }
    }
    // pauses: the newest command wins; one from before arming doesn't count
    let stored = sh.newest("pause");
    let mut stored_at = stored.as_ref().and_then(|v| v["at"].as_i64()).unwrap_or(0);
    let mut pause_until = stored.as_ref().and_then(|v| v["until"].as_i64()).unwrap_or(0);
    // a pause this runner saw that the server lost (failover restores a backup)
    if local.pause_at > stored_at {
        let _ = sh.put_all("pause", json!({"until": local.pause_until, "at": local.pause_at}));
        stored_at = local.pause_at;
        pause_until = local.pause_until;
    }
    if stored_at < armed_at {
        pause_until = 0;
    }
    let mut new_pause = None;
    if let Some((at, body)) = cmd {
        if at > stored_at && at > armed_at {
            if let Some(until) = parse_pause(&body, at, c.max_pause_days) {
                sh.put_all("pause", json!({"until": until, "at": at}))?;
                pause_until = until;
                stored_at = at;
                new_pause = Some(if until > at {
                    format!("Paused until {} UTC.", fmt_ts(until))
                } else {
                    "Pause ended.".to_string()
                });
            }
        }
    }
    for v in sh.get_all("checkin") {
        ck = ck.max(v["ts"].as_i64().unwrap_or(0));
    }
    let expires = match sh.newest("expires") {
        Some(v) => v["ms"].as_i64(),
        None => config_expiry(c)?,
    };
    Ok(Some(Seen { checkin: ck, expires, pause_until, pause_at: stored_at, new_pause }))
}

// ---------- sending ----------

struct Run<'a> {
    c: &'a Config,
    sh: &'a Shared<'a>,
    checkin: i64,
}

impl Run<'_> {
    fn done(&self, ch: &str) -> (Vec<String>, bool) {
        let mut items: Vec<String> = Vec::new();
        let mut complete = false;
        for s in self.sh.get_all(&format!("sent-{ch}")) {
            if s["for_checkin"].as_i64() != Some(self.checkin) {
                continue;
            }
            complete |= s["complete"].as_bool() == Some(true);
            for v in s["items"].as_array().cloned().unwrap_or_default() {
                if let Some(x) = v.as_str() {
                    if !items.iter().any(|i| i == x) {
                        items.push(x.to_string());
                    }
                }
            }
        }
        (items, complete)
    }

    fn mark(&self, ch: &str, items: &[String], complete: bool) -> Result<()> {
        self.sh.put_all(&format!("sent-{ch}"),
            json!({"for_checkin": self.checkin, "items": items, "complete": complete, "by": self.c.runner, "ts": now_ms()}))
    }

    /// Every runner's claim on a channel (each runner has its own state key,
    /// so simultaneous claims can't overwrite each other).
    fn claims(&self, ch: &str) -> Vec<Value> {
        let prefix = format!("claim-{ch}-");
        let mut out = Vec::new();
        for a in self.sh.accts {
            let Ok(v) = a.mx.req("GET", &format!("/rooms/{}/state", enc(&a.room)), None) else { continue };
            for ev in v.as_array().into_iter().flatten() {
                if ev["type"] == STATE_TYPE && ev["state_key"].as_str().is_some_and(|k| k.starts_with(&prefix)) {
                    out.push(ev["content"].clone());
                }
            }
        }
        out
    }

    fn live_other(&self, s: &Value) -> bool {
        s["by"].as_str().is_some_and(|o| o != self.c.runner)
            && s["for_checkin"].as_i64() == Some(self.checkin)
            && now_ms() - s["ts"].as_i64().unwrap_or(0) < CLAIM_MS
    }

    /// Only one runner works on a channel at a time.
    fn claim(&self, ch: &str) -> Result<bool> {
        if self.claims(ch).iter().any(|s| self.live_other(s)) {
            return Ok(false);
        }
        let key = format!("claim-{ch}-{}", self.c.runner);
        self.sh.put_all(&key, json!({"by": self.c.runner, "ts": now_ms(), "for_checkin": self.checkin}))?;
        sleep(Duration::from_secs(3));
        // Runners that claimed at once all see each other: the one whose name
        // sorts first goes ahead, the others withdraw.
        let me = self.c.runner.as_str();
        let beaten = self.claims(ch).iter()
            .any(|s| self.live_other(s) && s["by"].as_str().is_some_and(|o| o < me));
        if beaten {
            self.release_mine(ch);
        }
        Ok(!beaten)
    }

    fn release_mine(&self, ch: &str) {
        let _ = self.sh.put_all(&format!("claim-{ch}-{}", self.c.runner), json!({}));
    }

    fn release(&self, ch: &str) {
        self.release_mine(ch);
    }

    /// Ok(true) once every item has gone out; Ok(false) if another runner holds it.
    fn channel<F>(&self, ch: &str, items: Vec<String>, mut send: F) -> Result<bool>
    where
        F: FnMut(&str) -> Result<()>,
    {
        let (mut done, complete) = self.done(ch);
        if complete {
            return Ok(true);
        }
        if !self.claim(ch)? {
            log(&format!("{ch}: another runner is sending"));
            return Ok(false);
        }
        let mut failed = 0;
        for it in &items {
            if done.contains(it) {
                continue;
            }
            match send(it) {
                Ok(()) => {
                    done.push(it.clone());
                    self.mark(ch, &done, false)?;
                    log(&format!("{ch}: sent to {it}"));
                }
                Err(e) => {
                    failed += 1;
                    log(&format!("{ch}: {it}: {e:#}"));
                }
            }
        }
        if failed == 0 {
            self.mark(ch, &done, true)?;
        }
        self.release(ch);
        if failed > 0 {
            bail!("{ch}: {failed} failed, will retry next run");
        }
        Ok(true)
    }

    fn handover(&self, h: &Handover) -> Result<bool> {
        let body = read_msg(self.c, "handover.txt")?;
        let acct = self.sh.accts.first().ok_or(anyhow!("handover: no account reachable"))?;
        let ck = self.checkin;
        self.channel("handover", h.to.clone(), |u| dm(&acct.mx, u, &format!("deadman-{ck}-handover-{u}"), &body))
    }

    /// One post to everyone, then one by one to whoever it failed for.
    /// Progress items: "everyone", "retry:USER", "ok:USER".
    fn announce(&self, an: &Announce, body: &str) -> Result<bool> {
        const CH: &str = "announce";
        let (mut done, complete) = self.done(CH);
        if complete {
            return Ok(true);
        }
        if !self.claim(CH)? {
            log("announce: another runner is sending");
            return Ok(false);
        }
        let r = (|| -> Result<bool> {
            if !done.iter().any(|d| d == "everyone") {
                let v = announce_post(an, json!({"text": body}))?;
                done.push("everyone".into());
                for f in v["failed"].as_array().into_iter().flatten() {
                    if let Some(u) = f["user"].as_str() {
                        done.push(format!("retry:{u}"));
                    }
                }
                self.mark(CH, &done, false)?;
                log(&format!("announce: sent to {} people", v["sent"]));
            }
            let retry: Vec<String> = done.iter().filter_map(|d| d.strip_prefix("retry:").map(String::from)).collect();
            let mut left = 0;
            for u in retry {
                if done.iter().any(|d| *d == format!("ok:{u}")) {
                    continue;
                }
                match announce_post(an, json!({"text": body, "to": u})) {
                    Ok(v) if v["failed"].as_array().map_or(true, |f| f.is_empty()) => {
                        done.push(format!("ok:{u}"));
                        self.mark(CH, &done, false)?;
                        log(&format!("announce: sent to {u}"));
                    }
                    Ok(v) => { left += 1; log(&format!("announce: {u}: {}", v["failed"])) }
                    Err(e) => { left += 1; log(&format!("announce: {u}: {e:#}")) }
                }
            }
            if left > 0 {
                bail!("announce: {left} people not reached yet, will retry");
            }
            self.mark(CH, &done, true)?;
            Ok(true)
        })();
        self.release(CH);
        r
    }

    /// Ok(true) when every channel is complete.
    fn fire(&self) -> Result<bool> {
        let c = self.c;
        let ck = self.checkin;
        let mut errors = Vec::new();
        let mut all = true;
        let mut note = |r: Result<bool>| match r {
            Ok(d) => all &= d,
            Err(e) => errors.push(format!("{e:#}")),
        };

        if let Some(a) = &c.dm_all {
            note((|| {
                if self.done("dm-all").1 {
                    return Ok(true);
                }
                let acct = self.sh.accts.iter().find(|x| x.name == a.account)
                    .ok_or(anyhow!("dm-all: account {} unreachable", a.account))?;
                let body = read_msg(c, "dm-all.txt")?;
                let owners: Vec<String> = c.accounts.iter().map(|x| x.owner.clone()).collect();
                let users = recipients(&acct.mx, a, &owners)?;
                self.channel("dm-all", users, |u| dm(&acct.mx, u, &format!("deadman-{ck}-dm-{u}"), &body))
            })());
        }

        if let Some(an) = &c.announce {
            note((|| {
                let body = read_msg(c, "announce.txt")?;
                self.announce(an, &body)
            })());
        }

        if let Some(m) = &c.matrix_room {
            note((|| {
                let body = read_msg(c, "matrix-room.txt")?;
                self.channel("matrix-room", vec![m.room.clone()], |room| {
                    // any account that can get in will do
                    let mut last = anyhow!("no account reachable");
                    for a in self.sh.accts {
                        match a.mx.enter(room).and_then(|id| a.mx.text(&id, &format!("deadman-{ck}-room"), &body)) {
                            Ok(_) => return Ok(()),
                            Err(e) => last = anyhow!("via {}: {e:#}", a.name),
                        }
                    }
                    Err(last)
                })
            })());
        }

        if let Some(e) = &c.email {
            note((|| {
                let (subject, body) = read_email(c)?;
                self.channel("email", e.to.clone(), |to| send_email(e, to, &subject, &body))
            })());
        }

        if !errors.is_empty() {
            bail!(errors.join("\n"));
        }
        if all {
            self.sh.put_all("fired", json!({"for_checkin": ck, "ts": now_ms(), "by": c.runner}))?;
        }
        Ok(all)
    }
}

// ---------- commands ----------

fn cmd_run(c: &Config) -> Result<()> {
    let mut local = load_local(c);
    let accts = connect_all(c);
    if accts.is_empty() {
        return offline(c, &mut local);
    }
    let sh = Shared { accts: &accts };
    let now = now_ms();
    if local.last_ok_ms != 0 && now - local.last_ok_ms > (c.gap_minutes * 60_000.0) as i64 {
        log(&format!("reached a homeserver again after {:.1} hours", (now - local.last_ok_ms) as f64 / 3.6e6));
        local.resumed_at = now;
    }
    local.last_ok_ms = now;
    save_local(c, &local);
    let Some(seen) = gather(c, &sh, &local)? else {
        log("not armed");
        local.armed = false;
        save_local(c, &local);
        return Ok(());
    };

    let (checkin, expires, pause_until) = (seen.checkin, seen.expires, seen.pause_until);
    // spread the newest check-in and expiry to every homeserver we reach
    let mut prev = 0;
    for a in &accts {
        let have = a.mx.get_state(&a.room, "checkin").ok().flatten().and_then(|v| v["ts"].as_i64()).unwrap_or(0);
        prev = prev.max(have);
        if have < checkin {
            let _ = a.mx.put_state(&a.room, "checkin", json!({"ts": checkin}));
        }
    }
    // a new check-in (not the first record after arming): confirm it. The
    // fixed transaction ID keeps a second runner from posting it again.
    if (prev != 0 && checkin > prev) || seen.new_pause.is_some() {
        let t = timer(c, checkin, expires, pause_until);
        let head = seen.new_pause.clone().unwrap_or_else(|| "Checked in.".into());
        sh.post_all(
            &format!("deadman-ack-{checkin}"),
            &format!("{head} The messages now go out on {} UTC unless you check in again.", fmt_ts(t.deadline)),
            false,
        );
        log("new check-in confirmed");
    }
    local.armed = true;
    local.last_checkin_ms = checkin;
    local.expires_ms = expires;
    local.pause_until = pause_until;
    local.pause_at = seen.pause_at;
    let cycle = checkin.max(pause_until);
    for s in sh.get_all("sent-email") {
        if s["for_checkin"].as_i64() == Some(cycle) {
            local.email_for_checkin = cycle;
            for v in s["items"].as_array().cloned().unwrap_or_default() {
                if let Some(x) = v.as_str() {
                    if !local.email_done.iter().any(|d| d == x) {
                        local.email_done.push(x.to_string());
                    }
                }
            }
        }
    }
    save_local(c, &local);

    let t = timer(c, checkin, expires, pause_until);
    let checkin = cycle;
    let left = t.deadline - now_ms();
    log(&format!("last check-in {:.2} days ago, {:.2} days left (via {})",
        days(now_ms() - t.checkin), days(left), accts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")));

    if left > 0 {
        warn(c, &sh, &t, left, local.resumed_at)?;
        return Ok(());
    }
    let fired = sh.get_all("fired").iter().any(|f| f["for_checkin"].as_i64() == Some(checkin));
    if !fired && !notice_given(c, &sh, &t, local.resumed_at)? {
        return Ok(());
    }
    let run = Run { c, sh: &sh, checkin };
    let res = if fired {
        log("main messages already sent for this check-in");
        Ok(true)
    } else {
        log("deadline reached: sending messages");
        let res = run.fire();
        if let Ok(true) = res {
            let mut note = "Deadman switch: all messages sent.".to_string();
            if let Some(h) = c.handover.as_ref().filter(|h| !h.to.is_empty()) {
                note.push_str(&format!(
                    " The handover goes out on {} UTC unless you send a message here before then.",
                    fmt_ts(handover_at(c, h, &t))
                ));
            }
            sh.post_all(&format!("deadman-done-{checkin}"), &note, true);
            if let Some(e) = &c.email {
                local.email_for_checkin = checkin;
                local.email_done = e.to.clone();
                save_local(c, &local);
            }
        }
        res
    };
    let mut res = res.map(|_| ());
    if let Some(h) = c.handover.as_ref().filter(|h| !h.to.is_empty()) {
        if now_ms() >= handover_at(c, h, &t) {
            if let Err(e) = run.handover(h) {
                res = res.and(Err(e));
            }
        }
    }
    res
}

/// When the handover is due: after_days past the deadline, but no later than
/// the day before expiry (and never before the deadline).
fn handover_at(c: &Config, h: &Handover, t: &Timer) -> i64 {
    let mut at = t.deadline + dms(h.after_days);
    if let (true, Some(x)) = (c.fire_before_expiry, t.expires) {
        at = at.min((x - dms(c.expiry_margin_days)).max(t.deadline));
    }
    at
}

fn fmt_ts(ms: i64) -> String {
    let m = ms.rem_euclid(DAY_MS) / 60_000;
    format!("{} {:02}:{:02}", fmt_date(ms), m / 60, m % 60)
}

fn warn(c: &Config, sh: &Shared, t: &Timer, left: i64, resumed_at: i64) -> Result<()> {
    let mut levels = c.warn_days_left.clone();
    levels.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let Some(level) = levels.iter().find(|w| days(left) <= **w) else { return Ok(()) };
    let key = format!("warn-{level}");
    if sh.get_all(&key).iter().any(|s| s["for_checkin"].as_i64() == Some(t.cycle)) {
        return Ok(());
    }
    let mut text = format!(
        "{{owner}}: deadman switch. Last check-in {:.1} days ago. The messages go out in {:.1} days ({} UTC). Send any message here to reset it.",
        days(now_ms() - t.checkin), days(left), fmt_date(t.deadline)
    );
    if t.pause_until > t.checkin {
        text.push_str(" (That includes your pause.)");
    }
    if let Some(x) = t.expires {
        if t.deadline < t.cycle + dms(c.timeout_days) {
            text.push_str(&format!(
                " This is early because the VPS expires on {}. After renewing, run: deadman expires NEW-DATE",
                fmt_date(x)
            ));
        } else if x - now_ms() < dms(7.0) {
            text.push_str(&format!(
                " Reminder: the VPS runs out on {}. To hold off the switch, send \"pause 7\" here.",
                fmt_date(x)
            ));
        }
    }
    sh.post_all(&format!("deadman-warn-{}-{level}", t.cycle), &text, true);
    if let Some(e) = &c.email {
        let plain = text.replace("{owner}", "Hi");
        if let Err(err) = send_email(e, &e.owner_email, "Deadman switch: please check in", &plain) {
            log(&format!("warning email failed: {err:#}"));
        }
    }
    sh.put_all(&key, json!({"for_checkin": t.cycle, "ts": now_ms()}))?;
    // the notice period counts from the first warning since this runner
    // was last cut off
    let first = sh.get_all("last-call").iter()
        .filter(|v| v["for_checkin"].as_i64() == Some(t.cycle))
        .filter_map(|v| v["ts"].as_i64())
        .any(|ts| ts >= resumed_at);
    if !first {
        sh.put_all("last-call", json!({"for_checkin": t.cycle, "ts": now_ms()}))?;
    }
    log(&format!("sent warning ({level} days)"));
    Ok(())
}

/// Past the deadline. True once the owner was warned at least
/// min_notice_days ago and this runner hasn't been cut off since. Otherwise
/// posts (and emails) a last warning when there's no usable one yet.
fn notice_given(c: &Config, sh: &Shared, t: &Timer, resumed_at: i64) -> Result<bool> {
    if c.min_notice_days <= 0.0 {
        return Ok(true);
    }
    let now = now_ms();
    let last = sh.get_all("last-call").iter()
        .filter(|v| v["for_checkin"].as_i64() == Some(t.cycle))
        .filter_map(|v| v["ts"].as_i64())
        .filter(|ts| *ts >= resumed_at)
        .min();
    if let Some(ts) = last {
        if now - ts >= dms(c.min_notice_days) {
            return Ok(true);
        }
        log(&format!("deadline passed; waiting until {} UTC (notice period)", fmt_ts(ts + dms(c.min_notice_days))));
        return Ok(false);
    }
    let text = format!(
        "{{owner}}: deadman switch. The deadline passed while this couldn't reach the server, so you get extra time: \
         the messages go out on {} UTC unless you send any message here (or \"pause 7\").",
        fmt_ts(now + dms(c.min_notice_days))
    );
    sh.post_all(&format!("deadman-lastcall-{}-{now}", t.cycle), &text, true);
    if let Some(e) = &c.email {
        if let Err(err) = send_email(e, &e.owner_email, "Deadman switch: please check in", &text.replace("{owner}", "Hi")) {
            log(&format!("warning email failed: {err:#}"));
        }
    }
    sh.put_all("last-call", json!({"for_checkin": t.cycle, "ts": now}))?;
    log("deadline passed without a recent warning: posted one, waiting");
    Ok(false)
}

/// No homeserver answers. Sends the email from this machine's own record once
/// that record's deadline (plus offline_grace_days) has passed.
fn offline(c: &Config, local: &mut Local) -> Result<()> {
    log("no homeserver reachable");
    let Some(e) = &c.email else { bail!("no homeserver reachable") };
    if !local.armed || local.last_checkin_ms == 0 {
        bail!("no homeserver reachable (and never armed here)");
    }
    let expires = local.expires_ms.or(config_expiry(c)?);
    let t = timer(c, local.last_checkin_ms, expires, local.pause_until);
    let left = t.deadline + dms(c.offline_grace_days) - now_ms();
    if left > 0 {
        bail!("no homeserver reachable; offline email in {:.2} days if nothing changes", days(left));
    }
    if local.email_for_checkin < t.cycle {
        local.email_for_checkin = t.cycle;
        local.email_done.clear();
    }
    let (subject, body) = read_email(c)?;
    let mut failed = 0;
    for to in e.to.clone() {
        if local.email_done.contains(&to) {
            continue;
        }
        match send_email(e, &to, &subject, &body) {
            Ok(()) => {
                local.email_done.push(to.clone());
                save_local(c, local);
                log(&format!("email (offline): sent to {to}"));
            }
            Err(x) => {
                failed += 1;
                log(&format!("email (offline): {to}: {x:#}"));
            }
        }
    }
    if failed > 0 { bail!("{failed} emails failed, will retry") } else { Ok(()) }
}

fn need(c: &Config) -> Result<Vec<Acct>> {
    let a = connect_all(c);
    if a.is_empty() { bail!("no homeserver reachable") } else { Ok(a) }
}

fn cmd_status(c: &Config) -> Result<()> {
    let accts = need(c)?;
    let sh = Shared { accts: &accts };
    for a in &accts {
        println!("{}: {} in {}", a.name, a.mx.me, a.room);
    }
    match gather(c, &sh, &load_local(c))? {
        None => println!("NOT ARMED"),
        Some(seen) => {
            let (ck, x) = (seen.checkin, seen.expires);
            let t = timer(c, ck, x, seen.pause_until);
            println!("armed. last check-in {:.2} days ago. messages go out in {:.2} days ({} UTC)",
                days(now_ms() - ck), days(t.deadline - now_ms()), fmt_date(t.deadline));
            if t.pause_until > now_ms() {
                println!("paused until {} UTC", fmt_ts(t.pause_until));
            }
            if let Some(x) = x {
                println!("VPS expires {}", fmt_date(x));
            }
        }
    }
    Ok(())
}

fn cmd_arm(c: &Config, on: bool) -> Result<()> {
    let accts = need(c)?;
    let sh = Shared { accts: &accts };
    sh.put_all("armed", json!({"armed": on, "at": now_ms(), "by": c.runner}))?;
    sh.post_all(&format!("deadman-arm-{}", now_ms()),
        if on { "Deadman switch ARMED. Send any message here to check in." } else { "Deadman switch DISARMED." }, false);
    println!("{} on {}", if on { "armed" } else { "disarmed" }, accts.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", "));
    Ok(())
}

fn cmd_expires(c: &Config, date: &str) -> Result<()> {
    let ms = parse_date(date)?;
    let accts = need(c)?;
    Shared { accts: &accts }.put_all("expires", json!({"ms": ms, "at": now_ms()}))?;
    println!("VPS expiry set to {}", fmt_date(ms));
    Ok(())
}

fn cmd_check(c: &Config) -> Result<()> {
    let mut ok = true;
    let mut step = |name: &str, r: Result<String>| match r {
        Ok(s) => println!("  ok   {name}: {s}"),
        Err(e) => { ok = false; println!("  FAIL {name}: {e:#}") }
    };
    let mut accts = Vec::new();
    for a in &c.accounts {
        match connect_one(a) {
            Ok(x) => { step(&format!("account {}", a.name), Ok(format!("{} in {}", x.mx.me, x.room))); accts.push(x) }
            Err(e) => step(&format!("account {}", a.name), Err(e)),
        }
    }
    for x in &accts {
        let path = format!("/rooms/{}/state/m.room.encryption/", enc(&x.room));
        step(&format!("control room via {}", x.name), match x.mx.req("GET", &path, None) {
            Ok(_) => Err(anyhow!("encrypted, so pause and resume can't be read (make a new room with setup-room)")),
            Err(_) => Ok("not encrypted, commands can be read".into()),
        });
    }
    step("expiry", config_expiry(c).map(|x| x.map(fmt_date).unwrap_or("not set".into())));
    if let Some(a) = &c.dm_all {
        let owners: Vec<String> = c.accounts.iter().map(|x| x.owner.clone()).collect();
        match accts.iter().find(|x| x.name == a.account) {
            Some(x) => step("dm-all users", recipients(&x.mx, a, &owners).map(|u| format!("{} would get a DM", u.len()))),
            None => step("dm-all users", Err(anyhow!("account {} unreachable", a.account))),
        }
        step("dm-all.txt", read_msg(c, "dm-all.txt").map(|s| format!("{} chars", s.len())));
    }
    if let Some(an) = &c.announce {
        step("announce", announce_count(an));
        step("announce.txt", read_msg(c, "announce.txt").map(|s| format!("{} chars", s.len())));
    }
    if let Some(h) = &c.handover {
        step("handover", if h.to.is_empty() { Ok("no one listed yet, so it sends nothing".into()) }
            else { read_msg(c, "handover.txt").map(|s| format!("{} chars to {}, {} day(s) after", s.len(), h.to.join(", "), h.after_days)) });
    }
    if let Some(m) = &c.matrix_room {
        for x in &accts {
            step(&format!("matrix room via {}", x.name), x.mx.enter(&m.room).map(|id| format!("in {id}")));
        }
        step("matrix-room.txt", read_msg(c, "matrix-room.txt").map(|s| format!("{} chars", s.len())));
    }
    if let Some(e) = &c.email {
        step("smtp login", email_check(e).map(|_| format!("{}:{}", e.host, e.port)));
        step("email.txt", read_email(c).map(|(s, _)| format!("subject '{s}'")));
        step("recipients", Ok(e.to.join(", ")));
    }
    if ok { Ok(()) } else { bail!("check failed") }
}

fn cmd_test(c: &Config) -> Result<()> {
    let accts = need(c)?;
    let t = now_ms();
    if let Some(a) = &c.dm_all {
        if let Some(x) = accts.iter().find(|x| x.name == a.account) {
            dm(&x.mx, &x.owner, &format!("deadman-test-{t}-dm"), &format!("[TEST] {}", read_msg(c, "dm-all.txt")?))?;
            println!("dm-all test DM sent to {}", x.owner);
        }
    }
    if let Some(an) = &c.announce {
        let owner = &accts[0].owner;
        announce_post(an, json!({"text": format!("[TEST] {}", read_msg(c, "announce.txt")?), "to": owner}))?;
        println!("announce test sent to {owner}");
    }
    if c.matrix_room.is_some() {
        let body = format!("[TEST, would go to the Matrix room]\n{}", read_msg(c, "matrix-room.txt")?);
        for x in &accts {
            x.mx.text(&x.room, &format!("deadman-test-{t}-room"), &body)?;
            println!("matrix room text posted in the {} control room", x.name);
        }
    }
    if let Some(e) = &c.email {
        let (s, b) = read_email(c)?;
        send_email(e, &e.owner_email, &format!("[TEST] {s}"), &b)?;
        println!("email sent to {}", e.owner_email);
    }
    Ok(())
}

fn cmd_setup_room(c: &Config, name: &str) -> Result<()> {
    let a = c.accounts.iter().find(|a| a.name == name).ok_or(anyhow!("no account named {name}"))?;
    let mx = Mx::new(&a.homeserver, read_secret(&a.token_file)?, a.connect_to.as_deref())?;
    let invite: Vec<&str> = std::iter::once(&a.owner).chain(a.also_checkin.iter())
        .map(String::as_str).filter(|u| *u != mx.me).collect();
    let v = mx.req("POST", "/createRoom", Some(json!({
        "name": "deadman",
        "topic": "Send any message here to check in.",
        // public_chat keeps the server from turning on encryption (which it
        // forces on private_chat rooms); join and guest rules close it again.
        // The bot has no keys, so it could not read "pause" in an encrypted room.
        "preset": "public_chat",
        "visibility": "private",
        "initial_state": [
            {"type": "m.room.join_rules", "state_key": "", "content": {"join_rule": "invite"}},
            {"type": "m.room.history_visibility", "state_key": "", "content": {"history_visibility": "joined"}},
            {"type": "m.room.guest_access", "state_key": "", "content": {"guest_access": "forbidden"}}
        ],
        "invite": invite,
        // the creator already has full power (and room v12 refuses listing it)
        "power_level_content_override": {"users": {a.owner.clone(): 100}}
    })))?;
    println!("{}", v["room_id"].as_str().unwrap_or("?"));
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg = "/etc/deadman/config.toml".to_string();
    let mut rest = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "-c" && i + 1 < args.len() {
            cfg = args[i + 1].clone();
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    let cmd = rest.first().cloned().unwrap_or("run".into());
    let arg = rest.get(1).cloned().unwrap_or_default();
    let r = load_config(&cfg).and_then(|c| match cmd.as_str() {
        "run" => cmd_run(&c),
        "status" => cmd_status(&c),
        "check" => cmd_check(&c),
        "test" => cmd_test(&c),
        "arm" => cmd_arm(&c, true),
        "disarm" => cmd_arm(&c, false),
        "expires" => cmd_expires(&c, &arg),
        "setup-room" => cmd_setup_room(&c, &arg),
        _ => Err(anyhow!("usage: deadman [-c config] run|status|check|test|arm|disarm|expires YYYY-MM-DD|setup-room ACCOUNT")),
    });
    if let Err(e) = r {
        eprintln!("[deadman] error: {e:#}");
        std::process::exit(1);
    }
}
