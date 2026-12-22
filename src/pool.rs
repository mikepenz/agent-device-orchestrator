use crate::db::{self, Res};
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SYNC_THROTTLE_MS: i64 = 3_000;

#[derive(Deserialize, Default, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub pool: PoolCfg,
    /// `[live]` from before the devq-live app (≤0.2.x). Accepted and ignored so old configs keep working.
    #[allow(dead_code)]
    live: Option<toml::Value>,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct PoolCfg {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    #[serde(rename = "static")]
    pub statics: Vec<String>,
}

/// `$DEVQ_HOME` or `~/.devq`, created if missing. Exits (code 2) when neither is known: CLI use only.
pub fn devq_home() -> PathBuf {
    try_devq_home().unwrap_or_else(|e| {
        eprintln!("devq: {e}");
        std::process::exit(2);
    })
}

/// [`devq_home`] without exiting, for callers that must not die (the devq-live app).
pub fn try_devq_home() -> Result<PathBuf, String> {
    let p = match std::env::var_os("DEVQ_HOME").filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => crate::sys::home_dir()?.join(".devq"),
    };
    let _ = std::fs::create_dir_all(&p);
    Ok(p)
}

/// Missing file = defaults; a malformed file is an error.
pub fn load_config(home: &Path) -> Res<Config> {
    match std::fs::read_to_string(home.join("config.toml")) {
        Ok(s) => Ok(toml::from_str(&s)?),
        Err(_) => Ok(Config::default()),
    }
}

#[derive(Debug, PartialEq)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    pub model: String,
}

/// Parses `adb devices -l` output.
pub fn parse_adb(out: &str) -> Vec<AdbDevice> {
    const STATES: [&str; 8] = ["device", "offline", "unauthorized", "recovery", "bootloader", "sideload", "host", "no permissions"];
    out.lines()
        .filter(|l| !l.starts_with("List of devices") && !l.starts_with('*'))
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let serial = it.next()?.to_string();
            let rest: Vec<&str> = it.collect();
            // state is everything before the first key:value field ("no permissions" has two words)
            let n = rest.iter().position(|f| f.contains(':')).unwrap_or(rest.len());
            let state = rest[..n].join(" ");
            if !STATES.iter().any(|s| state == *s || state.starts_with(&format!("{s} ("))) {
                return None;
            }
            let model = rest.iter().find_map(|f| f.strip_prefix("model:")).unwrap_or("").to_string();
            Some(AdbDevice { serial, state, model })
        })
        .collect()
}

/// `*` wildcard match, anchored at both ends.
pub fn glob(pat: &str, s: &str) -> bool {
    match pat.split_once('*') {
        None => pat == s,
        Some((head, rest)) => {
            let Some(s) = s.strip_prefix(head) else { return false };
            (0..=s.len()).any(|i| s.is_char_boundary(i) && glob(rest, &s[i..]))
        }
    }
}

/// Drops devices hidden by config (see `visible`) from a `state_json` document.
pub fn filter_state(st: &mut serde_json::Value, cfg: &Config) {
    for k in ["devices", "per_device"] {
        if let Some(a) = st[k].as_array_mut() {
            a.retain(|d| visible(cfg, d["serial"].as_str().unwrap_or("")));
        }
    }
}

/// Shown to users: allowed by include/exclude, or a configured static.
pub fn visible(cfg: &Config, serial: &str) -> bool {
    allowed(&cfg.pool, serial) || cfg.pool.statics.iter().any(|s| s == serial)
}

fn allowed(cfg: &PoolCfg, serial: &str) -> bool {
    (cfg.include.is_empty() || cfg.include.iter().any(|p| glob(p, serial))) && !cfg.exclude.iter().any(|p| glob(p, serial))
}

/// Parses `xcrun simctl list devices --json` into `(udid, "name (iOS x.y)")` for booted iOS simulators.
/// `None` when the output is not the expected JSON (treated like a failed call).
pub fn parse_simctl(out: &str) -> Option<Vec<(String, String)>> {
    let v: serde_json::Value = serde_json::from_str(out).ok()?;
    let mut sims = vec![];
    for (runtime, devs) in v["devices"].as_object()? {
        // "com.apple.CoreSimulator.SimRuntime.iOS-27-2"; watchOS/tvOS/visionOS are not offered
        let Some((_, ver)) = runtime.split_once("SimRuntime.iOS-") else { continue };
        let ver = ver.split('-').take(2).collect::<Vec<_>>().join(".");
        for d in devs.as_array()?.iter().filter(|d| d["state"] == "Booted") {
            let (Some(udid), Some(name)) = (d["udid"].as_str(), d["name"].as_str()) else { continue };
            sims.push((udid.to_string(), format!("{name} (iOS {ver})")));
        }
    }
    Some(sims)
}

/// `None` when adb itself failed (spawn error / non-zero exit).
fn adb_devices() -> Option<Vec<AdbDevice>> {
    tool_output("adb", &["devices", "-l"]).map(|s| parse_adb(&s))
}

/// Booted iOS simulators. `None` off macOS, without Xcode, or when simctl failed.
fn ios_sims() -> Option<Vec<(String, String)>> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // `/usr/bin/xcrun` pops an "install developer tools" dialog on a Mac without them: ask first.
    tool_output("xcode-select", &["-p"])?;
    parse_simctl(&tool_output("xcrun", &["simctl", "list", "devices", "booted", "--json"])?)
}

/// Stdout of a successful run, bounded to about 6s. `None` on spawn error, non-zero exit or timeout.
fn tool_output(program: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut ch =
        std::process::Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = ch.stdout.take()?;
    // drain on a thread so a full pipe can't stall the child
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let start = std::time::Instant::now();
    let ok = loop {
        match ch.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = ch.kill();
                let _ = ch.wait();
                break false;
            }
        }
    };
    // A daemon may inherit the pipe and keep it open: bounded wait, reader thread abandoned on timeout.
    let s = rx.recv_timeout(Duration::from_secs(1)).ok()?;
    ok.then_some(s)
}

/// One dashboard/status snapshot: optionally syncs devices (adb), grants due requests, returns the filtered state.
/// The devq-live app passes `sync: false` so it never spawns adb; agents' devq commands keep devices fresh.
/// Config is read per call, so edits apply without restart.
pub fn snapshot(conn: &mut Connection, home: &Path, window: i64, sync_adb: bool) -> Res<serde_json::Value> {
    let cfg = load_config(home)?;
    if sync_adb {
        sync(conn, db::now_ms(), &cfg)?;
    }
    let now = db::now_ms(); // after sync (adb can be slow), right before the tx
    let window = window.clamp(1, 604_800); // bounds write-lock time and response size
    let mut st = db::immediate(conn, |c| {
        db::tick(c, now)?;
        db::state_json(c, now, window)
    })?;
    filter_state(&mut st, &cfg);
    Ok(st)
}

/// Throttled (3s) sync of adb devices and iOS simulators. Call outside a transaction; it opens its own.
pub fn sync(conn: &mut Connection, now: i64, cfg: &Config) -> Res<()> {
    let last: Option<i64> = conn.query_row("SELECT v FROM meta WHERE k='last_sync'", [], |r| r.get(0)).ok();
    if last.is_some_and(|l| now - l < SYNC_THROTTLE_MS && now >= l) {
        return Ok(());
    }
    // In parallel: one slow tool must not push a waiter's poll gap past the tick's liveness window.
    let (devs, sims) = std::thread::scope(|s| {
        let sims = s.spawn(ios_sims);
        (adb_devices(), sims.join().unwrap_or(None))
    });
    db::immediate(conn, |c| {
        apply(c, now, devs.as_deref(), sims.as_deref(), &cfg.pool)?;
        c.execute("INSERT OR REPLACE INTO meta VALUES('last_sync',?)", [now])?;
        Ok(())
    })
}

/// Marks devices offline, then upserts allowed adb devices, iOS simulators and statics.
/// A source that failed (`None`) leaves its rows as they were.
fn apply(conn: &Connection, now: i64, devs: Option<&[AdbDevice]>, sims: Option<&[(String, String)]>, cfg: &PoolCfg) -> Res<()> {
    for (kind, listed) in [("android", devs.is_some()), ("ios", sims.is_some()), ("static", true)] {
        if listed {
            conn.execute("UPDATE devices SET state='offline' WHERE kind=?", [kind])?;
            continue;
        }
        // keep rows as they were, but never leave config-disallowed devices grantable
        let rows: Vec<String> =
            conn.prepare("SELECT serial FROM devices WHERE kind=?")?.query_map([kind], |r| r.get(0))?.collect::<Result<_, _>>()?;
        for s in rows.iter().filter(|s| !allowed(cfg, s)) {
            conn.execute("UPDATE devices SET state='offline' WHERE serial=?", [s])?;
        }
    }
    let up = |serial: &str, kind: &str, model: &str, state: &str| {
        conn.execute(
            "INSERT INTO devices(serial,kind,model,state,first_seen,last_seen) VALUES(?1,?2,?3,?4,?5,?5)
             ON CONFLICT(serial) DO UPDATE SET kind=?2, state=?4, last_seen=?5,
               model=CASE WHEN ?3!='' THEN ?3 ELSE model END",
            params![serial, kind, model, state, now],
        )
    };
    for d in devs.unwrap_or(&[]).iter().filter(|d| allowed(cfg, &d.serial)) {
        let state = if d.state == "device" { "online" } else { "offline" };
        up(&d.serial, "android", &d.model, state)?;
    }
    for (udid, name) in sims.unwrap_or(&[]).iter().filter(|(u, _)| allowed(cfg, u)) {
        up(udid, "ios", name, "online")?;
    }
    for s in &cfg.statics {
        up(s, "static", "", "online")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "List of devices attached\n\
emulator-5554          device product:sdk_gphone64_arm64 model:sdk_gphone64_arm64 device:emu64a transport_id:1\n\
\n\
R5CT1234ABC            unauthorized transport_id:2\n\
0123456789             offline\n\
* daemon started successfully\n";

    #[test]
    fn parse_adb_lines() {
        let d = parse_adb(OUT);
        assert_eq!(d.len(), 3);
        assert_eq!((d[0].serial.as_str(), d[0].state.as_str(), d[0].model.as_str()), ("emulator-5554", "device", "sdk_gphone64_arm64"));
        assert_eq!(d[1].state, "unauthorized");
        assert_eq!(d[2].state, "offline");
        assert!(parse_adb("").is_empty());
        let banner = "adb server version (41) doesn't match this client (39); killing...\nfoo bar\nR5 no permissions (udev) usb:1\n";
        let d = parse_adb(banner);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].serial, "R5");
    }

    #[test]
    fn glob_filter() {
        assert!(glob("emulator-*", "emulator-5554"));
        assert!(!glob("emulator-*", "xemulator-5554"));
        assert!(glob("*-5554", "emulator-5554"));
        assert!(glob("a*c*e", "abcde"));
        assert!(glob("*", ""));
        assert!(!glob("abc", "abcd"));
        let cfg = PoolCfg { include: vec!["emulator-*".into()], exclude: vec!["emulator-5556".into()], statics: vec![] };
        assert!(allowed(&cfg, "emulator-5554"));
        assert!(!allowed(&cfg, "emulator-5556"));
        assert!(!allowed(&cfg, "R5CT"));
    }

    #[test]
    fn apply_online_offline_static_and_vanish() {
        let c = db::test_conn(&[]);
        let cfg = PoolCfg { include: vec![], exclude: vec!["0123456789".into()], statics: vec!["rig-a".into()] };
        apply(&c, 10, Some(&parse_adb(OUT)), None, &cfg).unwrap();
        let q = |s: &str| -> (String, String) {
            c.query_row("SELECT kind,state FROM devices WHERE serial=?", [s], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        assert_eq!(q("emulator-5554"), ("android".into(), "online".into()));
        assert_eq!(q("R5CT1234ABC").1, "offline");
        assert_eq!(q("rig-a"), ("static".into(), "online".into()));
        assert!(c.query_row("SELECT 1 FROM devices WHERE serial='0123456789'", [], |_| Ok(())).is_err());
        apply(&c, 15, None, None, &cfg).unwrap(); // adb failed: nothing flips offline
        assert_eq!(q("emulator-5554").1, "online");
        let cfg2 = PoolCfg { include: vec![], exclude: vec!["emulator-5554".into()], statics: vec![] };
        apply(&c, 16, None, None, &cfg2).unwrap(); // adb failed, but config now disallows these
        assert_eq!(q("emulator-5554").1, "offline");
        assert_eq!(q("rig-a").1, "offline");
        apply(&c, 17, None, None, &cfg).unwrap();
        apply(&c, 20, Some(&[]), None, &cfg).unwrap(); // adb ok, device gone
        assert_eq!(q("emulator-5554").1, "offline");
        assert_eq!(q("rig-a").1, "online");
    }

    #[test]
    fn parse_simctl_booted_ios_only() {
        let out = r#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-27-2":[
                {"udid":"AAAA","name":"iPhone 18 Pro","state":"Booted"},
                {"udid":"BBBB","name":"off","state":"Shutdown"}],
            "com.apple.CoreSimulator.SimRuntime.iOS-27-2-iPhone19-4":[{"udid":"CCCC","name":"Duo","state":"Booted"}],
            "com.apple.CoreSimulator.SimRuntime.watchOS-12-0":[{"udid":"DDDD","name":"Watch","state":"Booted"}]}}"#;
        let mut s = parse_simctl(out).unwrap();
        s.sort();
        assert_eq!(s, [("AAAA".into(), "iPhone 18 Pro (iOS 27.2)".into()), ("CCCC".into(), "Duo (iOS 27.2)".into())]);
        assert!(parse_simctl("xcrun: error").is_none());
    }

    #[test]
    fn apply_tracks_each_source_separately() {
        let c = db::test_conn(&[]);
        let cfg = PoolCfg::default();
        let sims = [("AAAA".to_string(), "iPhone".to_string())];
        let state = |s: &str| c.query_row("SELECT state FROM devices WHERE serial=?", [s], |r| r.get::<_, String>(0)).unwrap();
        apply(&c, 1, Some(&parse_adb(OUT)), Some(&sims), &cfg).unwrap();
        assert_eq!((state("AAAA").as_str(), state("emulator-5554").as_str()), ("online", "online"));
        apply(&c, 2, Some(&[]), None, &cfg).unwrap(); // simctl failed: the simulator stays
        assert_eq!((state("AAAA").as_str(), state("emulator-5554").as_str()), ("online", "offline"));
        apply(&c, 3, None, Some(&[]), &cfg).unwrap(); // simulator shut down
        assert_eq!(state("AAAA"), "offline");
    }

    #[test]
    fn legacy_live_section_is_ignored() {
        let cfg: Config = toml::from_str("[pool]\nexclude=[\"x\"]\n[live]\nport = 47878\n").unwrap();
        assert_eq!(cfg.pool.exclude, ["x"]);
        assert!(toml::from_str::<Config>("[bogus]\n").is_err()); // other unknown sections still fail
    }

    #[test]
    fn visible_and_filter() {
        let cfg =
            Config { pool: PoolCfg { include: vec![], exclude: vec!["x".into()], statics: vec!["rig".into()] }, ..Default::default() };
        assert!(visible(&cfg, "emulator-1") && visible(&cfg, "rig") && !visible(&cfg, "x"));
        let mut st = serde_json::json!({"devices":[{"serial":"x"},{"serial":"rig"}],"per_device":[{"serial":"x"}]});
        filter_state(&mut st, &cfg);
        assert_eq!(st["devices"].as_array().unwrap().len(), 1);
        assert_eq!(st["per_device"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn snapshot_grants_queued_request() {
        let dir = std::env::temp_dir().join(format!("devq-snap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "[pool]\nstatic=[\"rig-a\"]\n").unwrap();
        let mut conn = db::open(&dir).unwrap();
        let s = db::NewSlot {
            agent: "a".into(),
            purpose: "p".into(),
            description: "d".into(),
            want_device: Some("rig-a".into()), // pin: a host adb device may also be online
            platform: None,
            expect_secs: 60,
            max_secs: 120,
            holder_pid: None,
            command: None,
        };
        db::enqueue(&conn, &s, db::now_ms()).unwrap();
        let st = snapshot(&mut conn, &dir, 3600, true).unwrap();
        let rig = st["devices"].as_array().unwrap().iter().find(|d| d["serial"] == "rig-a").unwrap();
        assert_eq!(rig["slot"]["agent"], "a");
        std::fs::write(dir.join("config.toml"), "[pool]\nexcluded=[\"a\"]\n").unwrap();
        assert!(snapshot(&mut conn, &dir, 3600, true).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_defaults_and_parse() {
        let dir = std::env::temp_dir().join(format!("devq-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_config(&dir).unwrap().pool.include.is_empty());
        std::fs::write(dir.join("config.toml"), "[pool]\nexclude=[\"a\"]\nstatic=[\"rig\"]\n").unwrap();
        let c = load_config(&dir).unwrap();
        assert_eq!((c.pool.exclude, c.pool.statics), (vec!["a".to_string()], vec!["rig".to_string()]));
        let mut conn = db::open(&dir).unwrap();
        sync(&mut conn, 1, &Config::default()).unwrap();
        sync(&mut conn, 2, &Config::default()).unwrap(); // throttled
        std::fs::write(dir.join("config.toml"), "[pool]\nexcluded=[\"a\"]\n").unwrap();
        assert!(load_config(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
