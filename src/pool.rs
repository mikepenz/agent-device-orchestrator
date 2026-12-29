use crate::db::{self, Res};
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SYNC_THROTTLE_MS: i64 = 3_000;
/// `meta` keys: when each source was last listed successfully.
pub const LISTED_ANDROID: &str = "listed_android";
const LISTED_IOS: &str = "listed_ios";

thread_local! {
    /// When this devq last failed to list a source. Kept out of the database on purpose: a failure here
    /// (no adb, a sandbox) must not stop another devq from listing.
    static ADB_FAILED: RefCell<Option<(i64, AdbError)>> = const { RefCell::new(None) };
    static SIMS_FAILED: Cell<Option<i64>> = const { Cell::new(None) };
}

/// Why the Android devices could not be listed.
#[derive(Debug, Clone, PartialEq)]
pub enum AdbError {
    NotFound,
    Failed(String),
}

impl std::fmt::Display for AdbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdbError::NotFound => f.write_str("adb not found on PATH, in ANDROID_HOME or in the default SDK folder"),
            AdbError::Failed(why) => f.write_str(why),
        }
    }
}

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

/// `adb` from PATH, else from the Android SDK: a shell that only gets `platform-tools` from an
/// interactive rc file (common for agents) has no `adb` on its PATH.
fn find_adb(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let dir = |k| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let default_sdk = if cfg!(windows) {
        dir("LOCALAPPDATA").map(|d| d.join("Android").join("Sdk"))
    } else if cfg!(target_os = "macos") {
        dir("HOME").map(|h| h.join("Library/Android/sdk"))
    } else {
        dir("HOME").map(|h| h.join("Android/Sdk"))
    };
    let sdks = [dir("ANDROID_HOME"), dir("ANDROID_SDK_ROOT"), default_sdk];
    let path = env("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|d| !d.as_os_str().is_empty())
        .chain(sdks.into_iter().flatten().map(|sdk| sdk.join("platform-tools")))
        .map(|d| d.join(format!("adb{}", std::env::consts::EXE_SUFFIX)))
        .find(|p| crate::sys::is_executable(p))
}

fn adb_devices() -> Result<Vec<AdbDevice>, AdbError> {
    let adb = find_adb(|k| std::env::var_os(k)).ok_or(AdbError::NotFound)?;
    tool_output(&adb, &["devices", "-l"])
        .map(|s| parse_adb(&s))
        .map_err(|why| AdbError::Failed(format!("`{} devices` {why}", adb.display())))
}

/// Booted iOS simulators. `None` off macOS, without Xcode, or when simctl failed.
fn ios_sims() -> Option<Vec<(String, String)>> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    // `/usr/bin/xcrun` pops an "install developer tools" dialog on a Mac without them: ask first.
    tool_output("xcode-select", &["-p"]).ok()?;
    parse_simctl(&tool_output("xcrun", &["simctl", "list", "devices", "booted", "--json"]).ok()?)
}

/// Stdout of a successful run, bounded to about 6s. The error says how it failed.
fn tool_output(program: impl AsRef<OsStr>, args: &[&str]) -> Result<String, String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut ch = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not be started: {e}"))?;
    let mut out = ch.stdout.take().ok_or("has no stdout")?;
    // drain on a thread so a full pipe can't stall the child
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let start = std::time::Instant::now();
    let status = loop {
        match ch.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = ch.kill();
                let _ = ch.wait();
                break None;
            }
        }
    };
    // A daemon may inherit the pipe and keep it open: bounded wait, reader thread abandoned on timeout.
    let s = rx.recv_timeout(Duration::from_secs(1));
    match status {
        Some(st) if st.success() => s.map_err(|_| "did not close its output".into()),
        Some(st) => Err(format!("failed ({st})")),
        None => Err("timed out".into()),
    }
}

/// One dashboard/status snapshot: grants due requests and returns the filtered state. It does not list
/// devices: `devq status` calls [`sync`] first, and the devq-live app never spawns adb.
/// Config is read per call, so edits apply without restart.
pub fn snapshot(conn: &mut Connection, home: &Path, window: i64) -> Res<serde_json::Value> {
    let cfg = load_config(home)?;
    let now = db::now_ms();
    let window = window.clamp(1, 604_800); // bounds write-lock time and response size
    let mut st = db::immediate(conn, |c| {
        db::tick(c, now)?;
        db::state_json(c, now, window)
    })?;
    filter_state(&mut st, &cfg);
    Ok(st)
}

/// Throttled (3s per source) sync of adb devices and iOS simulators. Call outside a transaction; it opens
/// its own. Returns why the Android list could not be refreshed, if it could not.
pub fn sync(conn: &mut Connection, now: i64, cfg: &Config) -> Res<Option<AdbError>> {
    sync_with(conn, now, cfg, adb_devices, ios_sims)
}

fn sync_with(
    conn: &mut Connection,
    now: i64,
    cfg: &Config,
    adb: impl FnOnce() -> Result<Vec<AdbDevice>, AdbError>,
    ios: impl FnOnce() -> Option<Vec<(String, String)>> + Send,
) -> Res<Option<AdbError>> {
    let recent = |t: i64| now >= t && now - t < SYNC_THROTTLE_MS;
    let listed = |k: &str| conn.query_row("SELECT v FROM meta WHERE k=?", [k], |r| r.get(0)).ok().is_some_and(recent);
    let adb_failed = ADB_FAILED.with_borrow(|f| f.clone()).filter(|f| recent(f.0)).map(|f| f.1);
    let want_adb = adb_failed.is_none() && !listed(LISTED_ANDROID);
    let want_ios = !SIMS_FAILED.get().is_some_and(recent) && !listed(LISTED_IOS);
    if !want_adb && !want_ios {
        return Ok(adb_failed);
    }
    // In parallel: one slow tool must not push a waiter's poll gap past the tick's liveness window.
    let (devs, sims) = std::thread::scope(|s| {
        let sims = want_ios.then(|| s.spawn(ios));
        (want_adb.then(adb), sims.and_then(|t| t.join().ok()).flatten())
    });
    let (devs, error) = match devs {
        Some(Ok(d)) => (Some(d), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, adb_failed),
    };
    if want_adb {
        ADB_FAILED.set(error.clone().map(|e| (now, e)));
    }
    if want_ios {
        SIMS_FAILED.set(sims.is_none().then_some(now));
    }
    db::immediate(conn, |c| {
        apply(c, now, devs.as_deref(), sims.as_deref(), &cfg.pool)?;
        for (key, ok) in [(LISTED_ANDROID, devs.is_some()), (LISTED_IOS, sims.is_some())] {
            if ok {
                c.execute("INSERT OR REPLACE INTO meta VALUES(?1,?2)", params![key, now])?;
            }
        }
        Ok(())
    })?;
    Ok(error)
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
        sync(&mut conn, db::now_ms(), &load_config(&dir).unwrap()).unwrap();
        let st = snapshot(&mut conn, &dir, 3600).unwrap();
        let rig = st["devices"].as_array().unwrap().iter().find(|d| d["serial"] == "rig-a").unwrap();
        assert_eq!(rig["slot"]["agent"], "a");
        std::fs::write(dir.join("config.toml"), "[pool]\nexcluded=[\"a\"]\n").unwrap();
        assert!(snapshot(&mut conn, &dir, 3600).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adb_is_found_on_path_then_in_the_sdk() {
        let root = std::env::temp_dir().join(format!("devq-adb-{}", std::process::id()));
        let exe = format!("adb{}", std::env::consts::EXE_SUFFIX);
        let install = |dir: &str| {
            let p = root.join(dir).join(&exe);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };
        let home_sdk = if cfg!(windows) {
            "home/Android/Sdk/platform-tools"
        } else if cfg!(target_os = "macos") {
            "home/Library/Android/sdk/platform-tools"
        } else {
            "home/Android/Sdk/platform-tools"
        };
        let find = |vars: &[(&str, &str)]| find_adb(|k| vars.iter().find(|v| v.0 == k).map(|v| root.join(v.1).into_os_string()));
        let vars = [("PATH", "bin"), ("ANDROID_HOME", "sdk"), ("HOME", "home"), ("LOCALAPPDATA", "home")];
        assert_eq!(find(&vars), None);
        let by_default = install(home_sdk);
        assert_eq!(find(&vars), Some(by_default));
        let by_env = install("sdk/platform-tools");
        assert_eq!(find(&vars), Some(by_env));
        let on_path = install("bin");
        assert_eq!(find(&vars), Some(on_path.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&on_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_ne!(find(&vars), Some(on_path), "a file that cannot run is skipped");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_listing_keeps_states_and_does_not_throttle_others() {
        let mut c = db::test_conn(&[]);
        let cfg = Config::default();
        let ok = || Ok(parse_adb(OUT));
        let gone = || Err(AdbError::NotFound);
        let unused = || -> Result<Vec<AdbDevice>, AdbError> { panic!("adb must not run while throttled") };
        let listed_at =
            |c: &Connection| -> Option<i64> { c.query_row("SELECT v FROM meta WHERE k=?", [LISTED_ANDROID], |r| r.get(0)).ok() };

        assert_eq!(sync_with(&mut c, 10_000, &cfg, ok, || None).unwrap(), None);
        assert_eq!(sync_with(&mut c, 11_000, &cfg, unused, || None).unwrap(), None);

        assert_eq!(sync_with(&mut c, 20_000, &cfg, gone, || None).unwrap(), Some(AdbError::NotFound));
        assert_eq!(listed_at(&c), Some(10_000), "a failure is not a listing");
        let state: String = c.query_row("SELECT state FROM devices WHERE serial='emulator-5554'", [], |r| r.get(0)).unwrap();
        assert_eq!(state, "online");
        // the failing devq backs off and keeps reporting it
        assert_eq!(sync_with(&mut c, 21_000, &cfg, unused, || None).unwrap(), Some(AdbError::NotFound));
        // another devq (its own thread here) lists right away
        std::thread::scope(|s| {
            s.spawn(|| assert_eq!(sync_with(&mut c, 21_500, &cfg, || Ok(vec![]), || None).unwrap(), None)).join().unwrap();
        });
        assert_eq!(listed_at(&c), Some(21_500));
        assert_eq!(sync_with(&mut c, 30_000, &cfg, ok, || None).unwrap(), None);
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
