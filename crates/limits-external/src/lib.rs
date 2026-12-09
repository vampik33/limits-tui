//! Provider plugins as separate programs: each is a directory holding a
//! `plugin.json` (what the TUI shows, read without running anything) and the
//! program it names, which prints one JSON reply per fetch. See
//! `docs/plugins.md` for the protocol.

use std::ffi::OsString;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use limits_plugin::helper::{HelperError, OneAtATime, run_until};
use limits_plugin::{
    Brand, ErrorCode, FetchOk, ProbeError, ProbeResult, Provider, UsageWindow, child, inherit_safe_path, json_f64,
    json_int, read_small_file_until, unix_now,
};
use serde_json::Value;

/// The environment variable naming the plugin directory.
pub const PLUGIN_DIR_ENV: &str = "LIMITS_TUI_PLUGIN_DIR";
/// The protocol version this build speaks, in `plugin.json` and in each reply.
pub const PROTOCOL: i64 = 1;
/// Most plugins loaded; the rest are skipped. Each loaded one is leaked once.
pub const MAX_PLUGINS: usize = 16;
/// Most windows one reply may hold.
pub const MAX_WINDOWS: usize = 8;
/// Longest reply, in bytes. Under the runner's 64 KiB output cap, so output it
/// had to cut (keeping the tail) is always over this and refused, never read
/// as a whole reply.
pub const MAX_REPLY: usize = 32 * 1024;
/// Longest a whole discovery may take, so a stalled filesystem can't hold up
/// the start.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_TIMEOUT_SECS: f64 = 10.0;
const TIMEOUT_SECS: std::ops::RangeInclusive<f64> = 0.1..=300.0;
const DEFAULT_POLL_SECS: f64 = 300.0;
const POLL_SECS: std::ops::RangeInclusive<f64> = 15.0..=86_400.0;
/// Character caps of the text a plugin gives the TUI, so its row keeps the
/// layout of the built-in ones.
const MAX_ID: usize = 16;
const MAX_NAME: usize = 8;
const MAX_HINT: usize = 40;
const MAX_LABEL: usize = 4;
const MAX_PLAN: usize = 16;
const MAX_ENV_VARS: usize = 8;
const MAX_ENV_VAR: usize = 64;
const MAX_EXE: usize = 255;

/// A provider backed by a plugin program.
#[derive(Debug)]
pub struct ExternalProvider {
    id: &'static str,
    name: &'static str,
    icon: &'static str,
    rgb: (u8, u8, u8),
    /// The program, absolute, its symlinks resolved.
    exe: PathBuf,
    timeout: Duration,
    poll: Duration,
    stale_after: Option<i64>,
    no_data_hint: Option<&'static str>,
    env_vars: &'static [&'static str],
    /// One trust check at a time for this plugin: a check stuck on a stalled
    /// filesystem must not let each fetch add another stuck thread.
    checking: &'static OneAtATime,
}

impl Provider for ExternalProvider {
    fn id(&self) -> &'static str {
        self.id
    }
    fn brand(&self) -> Brand {
        Brand { icon: self.icon, name: self.name, rgb: self.rgb }
    }
    fn poll(&self) -> Duration {
        self.poll
    }
    fn stale_after(&self) -> Option<i64> {
        self.stale_after
    }
    fn no_data_hint(&self) -> Option<&'static str> {
        self.no_data_hint
    }
    fn env_vars(&self) -> &'static [&'static str] {
        self.env_vars
    }
    /// `<exe> fetch`, bounded like every probe child: in `/`, with a safe
    /// PATH, stdin and stderr closed, its group killed by the deadline. The
    /// program is checked again first, as at discovery, and must still be
    /// the same file path; that check is bounded by the same deadline.
    fn fetch(&self) -> ProbeResult {
        let deadline = Instant::now() + self.timeout;
        let exe = self.checked_exe(deadline)?;
        let mut cmd = Command::new(exe);
        cmd.arg("fetch").current_dir("/");
        inherit_safe_path(&mut cmd, std::env::var_os("PATH").as_deref());
        match child::run_bounded_timed(&mut cmd, deadline) {
            None => Err(ProbeError::new(ErrorCode::Failed, "the plugin could not be started")),
            Some(run) if run.timed_out => Err(ProbeError::new(ErrorCode::Timeout, "the plugin did not answer in time")),
            Some(run) => parse_reply(&run.stdout, unix_now()),
        }
    }
}

impl ExternalProvider {
    /// The program's trust check, run on a helper thread under `deadline`:
    /// `trusted` stats and canonicalizes, which a stalled filesystem can block
    /// on, so it is bounded like every other blocking probe step. One check at
    /// a time per plugin: while one is stuck, later ones fail at once instead of
    /// adding another stuck thread each.
    fn checked_exe(&self, deadline: Instant) -> Result<PathBuf, ProbeError> {
        let turn = self
            .checking
            .claim()
            .ok_or_else(|| ProbeError::new(ErrorCode::Failed, "an earlier plugin check is stuck"))?;
        let exe = self.exe.clone();
        let checked =
            run_until("plugin-check", deadline, turn, move || trusted(&exe, Kind::Program)).map_err(|e| match e {
                HelperError::TimedOut => ProbeError::new(ErrorCode::Timeout, "the plugin check timed out"),
                HelperError::Spawn(e) => ProbeError::new(ErrorCode::Failed, format!("the plugin check failed: {e}")),
                HelperError::Panicked => ProbeError::new(ErrorCode::Failed, "the plugin check failed"),
            })?;
        let real = checked.map_err(|reason| ProbeError::new(ErrorCode::Failed, reason))?;
        if real != self.exe {
            return Err(ProbeError::new(ErrorCode::Failed, "the plugin program has moved"));
        }
        Ok(real)
    }
}

/// What `discover` found.
#[derive(Debug, Default)]
pub struct Discovery {
    /// The loaded plugins, in folder-name order, leaked.
    pub providers: Vec<&'static ExternalProvider>,
    /// `(folder, reason)` for each plugin left out.
    pub skipped: Vec<(String, String)>,
}

/// Held while a discovery runs: one stuck on a stalled filesystem keeps later
/// ones from adding another stuck thread each.
static DISCOVERING: OneAtATime = OneAtATime::new();

/// The plugins in the plugin directory (`plugin_root`), given up after
/// DISCOVERY_TIMEOUT.
pub fn discover() -> Discovery {
    let root = match plugin_root(std::env::var_os(PLUGIN_DIR_ENV), dirs::config_dir()) {
        Ok(Some(root)) => root,
        Ok(None) => return Discovery::default(),
        Err(reason) => return Discovery { providers: Vec::new(), skipped: vec![(PLUGIN_DIR_ENV.into(), reason)] },
    };
    discover_with(root, &DISCOVERING, DISCOVERY_TIMEOUT)
}

/// `discover_in(root)` on a helper thread holding `slot`, given up after
/// `timeout` (the filesystem may be stalled). While an earlier discovery still
/// holds `slot`, `root` is skipped without starting another.
fn discover_with(root: PathBuf, slot: &'static OneAtATime, timeout: Duration) -> Discovery {
    let label = root.display().to_string();
    let found = slot.claim().ok_or_else(|| "an earlier plugin discovery is stuck".to_string()).and_then(|turn| {
        let deadline = Instant::now() + timeout;
        run_until("discover_plugins", deadline, turn, move || discover_in(&root, deadline)).map_err(|e| match e {
            HelperError::TimedOut => "plugin discovery timed out".to_string(),
            HelperError::Spawn(e) => format!("plugin discovery could not start: {e}"),
            HelperError::Panicked => "plugin discovery failed".to_string(),
        })
    });
    found.unwrap_or_else(|reason| Discovery { providers: Vec::new(), skipped: vec![(label, reason)] })
}

/// The plugin directory: `env` (LIMITS_TUI_PLUGIN_DIR) when set and not
/// empty, else `<config>/limits-tui/plugins`. A relative `env` is refused:
/// it would be read from the working directory, maybe an untrusted checkout.
pub fn plugin_root(env: Option<OsString>, config: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    match env.filter(|v| !v.is_empty()).map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => Ok(Some(dir)),
        Some(_) => Err("not an absolute path".into()),
        None => Ok(config.map(|c| c.join("limits-tui").join("plugins"))),
    }
}

/// The plugins in `root`: each folder in name order, checked and loaded, at
/// most MAX_PLUGINS. Two plugins with the same id are both skipped. No
/// `root` means no plugins and nothing skipped.
pub fn discover_in(root: &Path, deadline: Instant) -> Discovery {
    let mut found = Discovery::default();
    if !root.exists() {
        return found;
    }
    let skip_all =
        |reason: String| Discovery { providers: Vec::new(), skipped: vec![(root.display().to_string(), reason)] };
    let root = match trusted(root, Kind::Dir) {
        Ok(root) => root,
        Err(reason) => return skip_all(reason),
    };
    let mut dirs: Vec<(String, PathBuf)> = match std::fs::read_dir(&root) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(_, path)| path.is_dir())
            .collect(),
        Err(e) => return skip_all(format!("cannot list it: {e}")),
    };
    dirs.sort();
    let mut loaded: Vec<(String, ExternalProvider)> = Vec::new();
    for (name, dir) in dirs {
        if loaded.len() == MAX_PLUGINS {
            found.skipped.push((name, format!("more than {MAX_PLUGINS} plugins")));
            continue;
        }
        match load(&dir, deadline) {
            Ok(provider) => loaded.push((name, provider)),
            Err(reason) => found.skipped.push((name, reason)),
        }
    }
    let mut ids = std::collections::BTreeMap::new();
    for (_, provider) in &loaded {
        *ids.entry(provider.id).or_insert(0) += 1;
    }
    for (name, provider) in loaded {
        if ids[provider.id] > 1 {
            found.skipped.push((name, format!("another plugin also has the id \"{}\"", provider.id)));
        } else {
            found.providers.push(Box::leak(Box::new(provider)));
        }
    }
    found
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Dir,
    File,
    Program,
}

/// `path` with its symlinks resolved, if what it names is of `kind`, owned
/// by us or root, and not writable by group or others, and so is every folder
/// above it (or sticky, like `/tmp`): otherwise another user could rename
/// something in the path away and put their own file there.
fn trusted(path: &Path, kind: Kind) -> Result<PathBuf, String> {
    let shown = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let real = std::fs::canonicalize(path).map_err(|e| format!("{shown}: {e}"))?;
    let meta = std::fs::metadata(&real).map_err(|e| format!("{shown}: {e}"))?;
    let right_kind = match kind {
        Kind::Dir => meta.is_dir(),
        Kind::File | Kind::Program => meta.is_file(),
    };
    if !right_kind {
        return Err(format!("{shown}: not a {}", if kind == Kind::Dir { "directory" } else { "regular file" }));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if meta.uid() != me && meta.uid() != 0 {
        return Err(format!("{shown}: owned by another user"));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(format!("{shown}: writable by group or others"));
    }
    if kind == Kind::Program && meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("{shown}: not executable"));
    }
    for dir in real.ancestors().skip(1) {
        let meta = std::fs::metadata(dir).map_err(|e| format!("{shown}: {}: {e}", dir.display()))?;
        if meta.uid() != me && meta.uid() != 0 {
            return Err(format!("{shown}: {} is owned by another user", dir.display()));
        }
        let mode = meta.permissions().mode();
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            return Err(format!("{shown}: {} is writable by group or others", dir.display()));
        }
    }
    Ok(real)
}

/// The plugin in `dir`, checked: the folder, its `plugin.json` and its program.
fn load(dir: &Path, deadline: Instant) -> Result<ExternalProvider, String> {
    let dir = trusted(dir, Kind::Dir)?;
    let manifest = trusted(&dir.join("plugin.json"), Kind::File)?;
    let text = read_small_file_until(&manifest, deadline).map_err(|e| format!("plugin.json: {e}"))?;
    let json: Value = serde_json::from_str(&text).map_err(|e| format!("plugin.json: {e}"))?;
    let manifest = Manifest::parse(&json).map_err(|e| format!("plugin.json: {e}"))?;
    let exe = trusted(&dir.join(&manifest.exe), Kind::Program)?;
    Ok(manifest.into_provider(exe))
}

/// `plugin.json`, validated.
#[derive(Debug, PartialEq)]
struct Manifest {
    id: String,
    name: String,
    icon: String,
    rgb: (u8, u8, u8),
    exe: String,
    timeout_secs: f64,
    poll_secs: f64,
    stale_after_secs: Option<i64>,
    no_data_hint: Option<String>,
    env_vars: Vec<String>,
}

impl Manifest {
    fn parse(json: &Value) -> Result<Self, String> {
        if !json.is_object() {
            return Err("not a JSON object".into());
        }
        if json_int(&json["protocol"]) != Some(PROTOCOL) {
            return Err(format!("\"protocol\" is not {PROTOCOL}"));
        }
        let id = text(json, "id", MAX_ID)?.ok_or("no \"id\"")?;
        if !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err("\"id\" may hold only a-z, 0-9 and -".into());
        }
        let name = text(json, "name", MAX_NAME)?.ok_or("no \"name\"")?;
        let icon = text(json, "icon", 1)?.ok_or("no \"icon\"")?;
        let byte = |v: &Value| json_int(v).and_then(|v| u8::try_from(v).ok());
        let rgb = match json["rgb"].as_array().map(Vec::as_slice) {
            Some([r, g, b]) => match (byte(r), byte(g), byte(b)) {
                (Some(r), Some(g), Some(b)) => (r, g, b),
                _ => return Err("\"rgb\" is not three integers 0-255".into()),
            },
            _ => return Err("\"rgb\" is not three integers 0-255".into()),
        };
        let exe = text(json, "exe", MAX_EXE)?.ok_or("no \"exe\"")?;
        if exe.contains('/') || exe == "." || exe == ".." {
            return Err("\"exe\" must be a file name in the plugin's folder".into());
        }
        let secs = |key: &str, default: f64, range: std::ops::RangeInclusive<f64>| match &json[key] {
            Value::Null => Ok(default),
            v => json_f64(v)
                .filter(|s| !s.is_nan())
                .map(|s| s.clamp(*range.start(), *range.end()))
                .ok_or(format!("\"{key}\" is not a number")),
        };
        let timeout_secs = secs("timeout_secs", DEFAULT_TIMEOUT_SECS, TIMEOUT_SECS)?;
        let poll_secs = secs("poll_secs", DEFAULT_POLL_SECS, POLL_SECS)?;
        let stale_after_secs = match &json["stale_after_secs"] {
            Value::Null => None,
            v => Some(json_int(v).filter(|s| *s >= 0).ok_or("\"stale_after_secs\" is not a whole number of seconds")?),
        };
        let no_data_hint = text(json, "no_data_hint", MAX_HINT)?;
        let env_vars = match &json["env_vars"] {
            Value::Null => Vec::new(),
            Value::Array(vars) if vars.len() <= MAX_ENV_VARS => vars
                .iter()
                .map(|v| match v.as_str() {
                    Some(s)
                        if (1..=MAX_ENV_VAR).contains(&s.len())
                            && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') =>
                    {
                        Ok(s.to_string())
                    }
                    _ => Err("\"env_vars\" holds a name that is not A-Z, 0-9 and _".to_string()),
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(format!("\"env_vars\" is not a list of at most {MAX_ENV_VARS} names")),
        };
        Ok(Self { id, name, icon, rgb, exe, timeout_secs, poll_secs, stale_after_secs, no_data_hint, env_vars })
    }

    /// The provider, its text leaked: it lives as long as the app.
    fn into_provider(self, exe: PathBuf) -> ExternalProvider {
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let checking: &'static OneAtATime = Box::leak(Box::new(OneAtATime::new()));
        ExternalProvider {
            id: leak(self.id),
            name: leak(self.name),
            icon: leak(self.icon),
            rgb: self.rgb,
            exe,
            timeout: Duration::from_secs_f64(self.timeout_secs),
            poll: Duration::from_secs_f64(self.poll_secs),
            stale_after: self.stale_after_secs,
            no_data_hint: self.no_data_hint.map(leak),
            env_vars: Box::leak(self.env_vars.into_iter().map(leak).collect::<Vec<_>>().into_boxed_slice()),
            checking,
        }
    }
}

/// `json[key]` as text of 1..=max chars with no control character; Ok(None)
/// when absent or null.
fn text(json: &Value, key: &str, max: usize) -> Result<Option<String>, String> {
    match &json[key] {
        Value::Null => Ok(None),
        Value::String(s) if (1..=max).contains(&s.chars().count()) && !s.chars().any(char::is_control) => {
            Ok(Some(s.clone()))
        }
        _ => Err(format!("\"{key}\" is not text of 1 to {max} characters without control characters")),
    }
}

/// A plugin's reply (its stdout) as a fetch result. Anything malformed is
/// `Failed`; a valid reply without windows is `NoQuota`; `now` stands in for
/// a missing `fetched_at`.
pub fn parse_reply(stdout: &[u8], now: i64) -> ProbeResult {
    let failed = |detail: String| Err(ProbeError::new(ErrorCode::Failed, detail));
    if stdout.len() > MAX_REPLY {
        return failed(format!("the reply is over {} KiB", MAX_REPLY / 1024));
    }
    let Ok(text) = std::str::from_utf8(stdout) else { return failed("the reply is not UTF-8".into()) };
    let json: Value = match serde_json::from_str(text.trim()) {
        Ok(json @ Value::Object(_)) => json,
        Ok(_) => return failed("the reply is not a JSON object".into()),
        Err(e) => return failed(format!("the reply is not JSON: {e}")),
    };
    if json_int(&json["protocol"]) != Some(PROTOCOL) {
        return failed(format!("the reply's \"protocol\" is not {PROTOCOL}"));
    }
    match (&json["ok"], &json["error"]) {
        (Value::Object(_), Value::Null) => parse_ok(&json["ok"], now),
        (Value::Null, Value::Object(error)) => {
            let detail = match error.get("detail") {
                None | Some(Value::Null) => "",
                Some(Value::String(detail)) => detail,
                Some(_) => return failed("the error's \"detail\" is not text".into()),
            };
            let code = match error.get("code").and_then(Value::as_str) {
                Some("not_signed_in") => ErrorCode::NotSignedIn,
                Some("missing") => ErrorCode::Missing,
                Some("no_quota") => ErrorCode::NoQuota,
                Some("timeout") => ErrorCode::Timeout,
                Some("no_data") => ErrorCode::NoData,
                _ => ErrorCode::Failed,
            };
            Err(ProbeError::new(code, detail))
        }
        _ => failed("the reply needs exactly one of \"ok\" and \"error\"".into()),
    }
}

fn parse_ok(ok: &Value, now: i64) -> ProbeResult {
    let fields = parse_ok_fields(ok, now).map_err(|detail| ProbeError::new(ErrorCode::Failed, detail))?;
    if fields.windows.is_empty() {
        return Err(ProbeError::new(ErrorCode::NoQuota, "the reply has no usage windows"));
    }
    Ok(fields)
}

fn parse_ok_fields(ok: &Value, now: i64) -> Result<FetchOk, String> {
    let windows = match &ok["windows"] {
        Value::Null => &[][..],
        Value::Array(w) if w.len() <= MAX_WINDOWS => w.as_slice(),
        _ => return Err(format!("\"windows\" is not a list of at most {MAX_WINDOWS}")),
    };
    let windows = windows
        .iter()
        .map(|w| {
            let label = text(w, "label", MAX_LABEL)?.ok_or("a window has no \"label\"")?;
            let used = json_f64(&w["used_percent"]).ok_or("a window's \"used_percent\" is not a number")?;
            let resets_at = json_int(&w["resets_at"]).ok_or("a window's \"resets_at\" is not a whole number")?;
            UsageWindow::new(label, used, resets_at)
                .ok_or_else(|| "a window's \"used_percent\" is not finite".to_string())
        })
        .collect::<Result<Vec<_>, String>>()?;
    let plan = text(ok, "plan", MAX_PLAN)?;
    let int = |key: &str| match &ok[key] {
        Value::Null => Ok(None),
        v => json_int(v).map(Some).ok_or(format!("\"{key}\" is not a whole number")),
    };
    let overage_micros = int("overage_micros")?;
    let fetched_at = int("fetched_at")?.unwrap_or(now);
    Ok(FetchOk { windows, plan, overage_micros, fetched_at })
}

#[cfg(test)]
mod tests {
    use super::*;
    use limits_plugin::test_support::{SCRIPTS, Scratch, live_with, promptly, sleep_token, wait_until};
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn reply(v: &Value) -> ProbeResult {
        parse_reply(v.to_string().as_bytes(), NOW)
    }

    fn error_of(result: ProbeResult) -> ProbeError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(e) => e,
        }
    }

    fn ok_of(result: ProbeResult) -> FetchOk {
        match result {
            Ok(d) => d,
            Err(e) => panic!("expected data, got {e:?}"),
        }
    }

    fn windows(d: &FetchOk) -> Vec<(String, f64, i64)> {
        d.windows.iter().map(|w| (w.label.to_string(), w.used_percent, w.resets_at)).collect()
    }

    #[test]
    fn reply_with_every_field_is_read() {
        let d = ok_of(reply(&json!({"protocol": 1, "ok": {
            "windows": [{"label": "5h", "used_percent": 42.5, "resets_at": NOW + 60},
                        {"label": "week", "used_percent": 7, "resets_at": NOW + 600}],
            "plan": "pro", "overage_micros": 2_500_000, "fetched_at": NOW - 5}})));
        assert_eq!(windows(&d), [("5h".into(), 42.5, NOW + 60), ("week".into(), 7.0, NOW + 600)]);
        assert_eq!((d.plan.as_deref(), d.overage_micros, d.fetched_at), (Some("pro"), Some(2_500_000), NOW - 5));
    }

    #[test]
    fn absent_or_null_optional_fields_are_not_errors() {
        let window = json!({"label": "day", "used_percent": 1, "resets_at": NOW});
        for ok in [
            json!({"windows": [window]}),
            json!({"windows": [window], "plan": null, "overage_micros": null, "fetched_at": null}),
        ] {
            let d = ok_of(reply(&json!({"protocol": 1, "ok": ok, "error": null})));
            assert_eq!((d.plan, d.overage_micros, d.fetched_at), (None, None, NOW));
        }
    }

    #[test]
    fn percent_out_of_range_is_clamped() {
        let d = ok_of(reply(&json!({"protocol": 1, "ok": {"windows": [
            {"label": "a", "used_percent": 150, "resets_at": 0}, {"label": "b", "used_percent": -3, "resets_at": 0}]}})));
        assert_eq!(windows(&d), [("a".into(), 100.0, 0), ("b".into(), 0.0, 0)]);
    }

    #[test]
    fn reply_without_windows_is_no_quota() {
        for ok in [json!({}), json!({"windows": null}), json!({"windows": [], "plan": "free"})] {
            assert_eq!(error_of(reply(&json!({"protocol": 1, "ok": ok}))).code, ErrorCode::NoQuota, "{ok}");
        }
    }

    #[test]
    fn error_replies_keep_their_code_and_detail() {
        for (code, want) in [
            ("not_signed_in", ErrorCode::NotSignedIn),
            ("missing", ErrorCode::Missing),
            ("no_quota", ErrorCode::NoQuota),
            ("timeout", ErrorCode::Timeout),
            ("no_data", ErrorCode::NoData),
            ("failed", ErrorCode::Failed),
            ("something_new", ErrorCode::Failed),
        ] {
            let e = error_of(reply(&json!({"protocol": 1, "error": {"code": code, "detail": "why"}})));
            assert_eq!((e.code, e.detail.as_str()), (want, "why"), "{code}");
        }
        let e = error_of(reply(&json!({"protocol": 1, "error": {}})));
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::Failed, ""));
        let e = error_of(reply(&json!({"protocol": 1, "error": {"code": "not_signed_in", "detail": null}})));
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::NotSignedIn, ""));
    }

    #[test]
    fn an_error_whose_detail_is_not_text_is_failed_whatever_its_code() {
        for detail in [json!({"why": "x"}), json!(5), json!(["x"]), json!(true)] {
            let e = error_of(reply(&json!({"protocol": 1, "error": {"code": "not_signed_in", "detail": detail}})));
            assert_eq!(e.code, ErrorCode::Failed, "{detail}");
        }
    }

    #[test]
    fn a_reply_over_the_size_limit_is_failed_even_if_it_ends_in_a_valid_one() {
        const { assert!(MAX_REPLY < limits_plugin::test_support::OUTPUT_CAP) };
        let good = format!("{REPLY}\n");
        assert!(parse_reply(good.as_bytes(), NOW).is_ok());
        let padded = format!("{}{good}", " ".repeat(MAX_REPLY - good.len()));
        assert!(parse_reply(padded.as_bytes(), NOW).is_ok(), "exactly the limit is read");
        let over = format!(" {padded}");
        assert_eq!(error_of(parse_reply(over.as_bytes(), NOW)).code, ErrorCode::Failed);
    }

    #[test]
    fn malformed_replies_are_failed() {
        let w = |extra: Value| {
            let mut window = json!({"label": "5h", "used_percent": 1, "resets_at": NOW});
            for (k, v) in extra.as_object().unwrap() {
                window[k] = v.clone();
            }
            json!({"protocol": 1, "ok": {"windows": [window]}}).to_string()
        };
        let good = json!({"protocol": 1, "ok": {"windows": [{"label": "5h", "used_percent": 1, "resets_at": NOW}]}})
            .to_string();
        let many: Vec<Value> =
            (0..=MAX_WINDOWS).map(|_| json!({"label": "x", "used_percent": 1, "resets_at": 0})).collect();
        let cases: Vec<(&str, String)> = vec![
            ("empty", String::new()),
            ("not JSON", "plugin says hi".into()),
            ("a list", "[]".into()),
            ("no protocol", r#"{"ok": {}}"#.into()),
            ("protocol 2", r#"{"protocol": 2, "ok": {}}"#.into()),
            ("both", r#"{"protocol": 1, "ok": {}, "error": {}}"#.into()),
            ("neither", r#"{"protocol": 1}"#.into()),
            ("ok not an object", r#"{"protocol": 1, "ok": 1}"#.into()),
            ("error not an object", r#"{"protocol": 1, "error": "bad"}"#.into()),
            ("no label", w(json!({"label": null}))),
            ("empty label", w(json!({"label": ""}))),
            ("long label", w(json!({"label": "12345"}))),
            ("control in label", w(json!({"label": "a\u{1b}"}))),
            ("label not text", w(json!({"label": 5}))),
            ("no percent", w(json!({"used_percent": null}))),
            ("percent not a number", w(json!({"used_percent": "lots"}))),
            ("no reset", w(json!({"resets_at": null}))),
            ("fractional reset", w(json!({"resets_at": 1.5}))),
            ("too many windows", json!({"protocol": 1, "ok": {"windows": many}}).to_string()),
            ("windows not a list", r#"{"protocol": 1, "ok": {"windows": {}}}"#.into()),
            ("long plan", good.replace(r#""windows""#, r#""plan": "seventeen-chars-x", "windows""#)),
            ("control in plan", good.replace(r#""windows""#, r#""plan": "p\u0007", "windows""#)),
            ("fractional overage", good.replace(r#""windows""#, r#""overage_micros": 0.5, "windows""#)),
            ("fetched_at not a number", good.replace(r#""windows""#, r#""fetched_at": "x", "windows""#)),
            ("cut short", good[..good.len() / 2].to_string()),
        ];
        assert!(reply(&serde_json::from_str(&good).unwrap()).is_ok());
        for (name, raw) in cases {
            assert_eq!(error_of(parse_reply(raw.as_bytes(), NOW)).code, ErrorCode::Failed, "{name}: {raw}");
        }
        assert_eq!(error_of(parse_reply(b"{\"protocol\": 1, \xff}", NOW)).code, ErrorCode::Failed);
    }

    /// xorshift64*: fixed seed, so a failing case is reproducible.
    fn next_u64(state: &mut u64) -> u64 {
        *state ^= *state >> 12;
        *state ^= *state << 25;
        *state ^= *state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    #[test]
    fn any_valid_reply_reads_back_what_was_sent() {
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move |n: u64| next_u64(&mut state) % n;
        let word = |max: u64, rand: &mut dyn FnMut(u64) -> u64| -> String {
            (0..=rand(max - 1)).map(|_| CHARS[rand(CHARS.len() as u64) as usize] as char).collect()
        };
        for case in 0..2000 {
            let sent: Vec<(String, f64, i64)> = (0..rand(MAX_WINDOWS as u64 + 1))
                .map(|_| (word(MAX_LABEL as u64, &mut rand), rand(100_001) as f64 / 1000.0, rand(u64::MAX) as i64))
                .collect();
            let plan = (rand(2) == 0).then(|| word(MAX_PLAN as u64, &mut rand));
            let overage = (rand(2) == 0).then(|| rand(u64::MAX) as i64);
            let fetched = (rand(2) == 0).then(|| rand(u64::MAX) as i64);
            let ws: Vec<Value> =
                sent.iter().map(|(l, p, r)| json!({"label": l, "used_percent": p, "resets_at": r})).collect();
            let result = reply(
                &json!({"protocol": 1, "ok": {"windows": ws, "plan": plan, "overage_micros": overage, "fetched_at": fetched}}),
            );
            if sent.is_empty() {
                assert_eq!(error_of(result).code, ErrorCode::NoQuota, "case {case}");
                continue;
            }
            let d = ok_of(result);
            assert_eq!(windows(&d), sent, "case {case}");
            assert_eq!(
                (d.plan, d.overage_micros, d.fetched_at),
                (plan, overage, fetched.unwrap_or(NOW)),
                "case {case}"
            );
        }
    }

    fn manifest(extra: &Value) -> Value {
        let mut m =
            json!({"protocol": 1, "id": "acme", "name": "Acme", "icon": "◆", "rgb": [255, 128, 0], "exe": "fetch"});
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        m
    }

    #[test]
    fn manifest_with_only_the_required_fields_gets_the_defaults() {
        let m = Manifest::parse(&manifest(&json!({}))).unwrap();
        assert_eq!(
            m,
            Manifest {
                id: "acme".into(),
                name: "Acme".into(),
                icon: "◆".into(),
                rgb: (255, 128, 0),
                exe: "fetch".into(),
                timeout_secs: DEFAULT_TIMEOUT_SECS,
                poll_secs: DEFAULT_POLL_SECS,
                stale_after_secs: None,
                no_data_hint: None,
                env_vars: Vec::new(),
            }
        );
    }

    #[test]
    fn manifest_optional_fields_are_read_and_clamped() {
        let m = Manifest::parse(&manifest(&json!({"timeout_secs": 2.5, "poll_secs": 60, "stale_after_secs": 900,
            "no_data_hint": "run acme login", "env_vars": ["ACME_TOKEN", "ACME_URL"], "unknown_key": true})))
        .unwrap();
        assert_eq!((m.timeout_secs, m.poll_secs, m.stale_after_secs), (2.5, 60.0, Some(900)));
        assert_eq!(
            (m.no_data_hint.as_deref(), m.env_vars),
            (Some("run acme login"), vec!["ACME_TOKEN".into(), "ACME_URL".into()])
        );
        for (timeout, poll, want) in [
            (json!(0.0), json!(1.0), (0.1, 15.0)),
            (json!(1e300), json!(1e300), (300.0, 86_400.0)),
            (json!(-5.0), json!(-5.0), (0.1, 15.0)),
            (json!("inf"), json!("infinity"), (300.0, 86_400.0)),
            (json!("-inf"), json!("-inf"), (0.1, 15.0)),
        ] {
            let m = Manifest::parse(&manifest(&json!({"timeout_secs": timeout, "poll_secs": poll}))).unwrap();
            assert_eq!((m.timeout_secs, m.poll_secs), want, "{timeout} {poll}");
        }
    }

    #[test]
    fn invalid_manifests_are_refused() {
        let cases = [
            json!({"protocol": 2}),
            json!({"protocol": null}),
            json!({"id": null}),
            json!({"id": ""}),
            json!({"id": "Acme"}),
            json!({"id": "a_b"}),
            json!({"id": "x".repeat(MAX_ID + 1)}),
            json!({"name": null}),
            json!({"name": "Ninechars"}),
            json!({"name": "a\nb"}),
            json!({"icon": "ab"}),
            json!({"icon": ""}),
            json!({"rgb": [1, 2]}),
            json!({"rgb": [1, 2, 256]}),
            json!({"rgb": [1, 2, -1]}),
            json!({"rgb": "red"}),
            json!({"exe": null}),
            json!({"exe": "bin/fetch"}),
            json!({"exe": "../fetch"}),
            json!({"exe": ".."}),
            json!({"exe": "."}),
            json!({"exe": "/bin/sh"}),
            json!({"timeout_secs": "soon"}),
            json!({"timeout_secs": "NaN"}),
            json!({"poll_secs": "nan"}),
            json!({"poll_secs": []}),
            json!({"stale_after_secs": -1}),
            json!({"stale_after_secs": 1.5}),
            json!({"no_data_hint": "x".repeat(MAX_HINT + 1)}),
            json!({"env_vars": "ACME"}),
            json!({"env_vars": ["acme"]}),
            json!({"env_vars": [""]}),
            json!({"env_vars": vec!["A"; MAX_ENV_VARS + 1]}),
        ];
        for extra in cases {
            assert!(Manifest::parse(&manifest(&extra)).is_err(), "{extra}");
        }
        assert!(Manifest::parse(&json!([])).is_err());
    }

    #[test]
    fn plugin_root_prefers_an_absolute_env_value() {
        let config = Some(PathBuf::from("/home/u/.config"));
        assert_eq!(plugin_root(Some("/opt/p".into()), config.clone()), Ok(Some("/opt/p".into())));
        assert_eq!(plugin_root(Some("".into()), config.clone()), Ok(Some("/home/u/.config/limits-tui/plugins".into())));
        assert_eq!(plugin_root(None, config), Ok(Some("/home/u/.config/limits-tui/plugins".into())));
        assert_eq!(plugin_root(None, None), Ok(None));
        assert!(plugin_root(Some("plugins".into()), None).is_err());
        assert!(plugin_root(Some("./plugins".into()), Some("/c".into())).is_err());
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Writes a plugin folder `dir` under `root` with id `id` and program `script`.
    fn plugin(root: &Path, dir: &str, id: &str, script: &str, extra: &Value) -> PathBuf {
        let _writing = SCRIPTS.write().unwrap_or_else(|e| e.into_inner());
        let dir = root.join(dir);
        std::fs::create_dir(&dir).unwrap();
        set_mode(&dir, 0o755);
        let mut m = manifest(&json!({"id": id}));
        for (k, v) in extra.as_object().unwrap() {
            m[k] = v.clone();
        }
        std::fs::write(dir.join("plugin.json"), m.to_string()).unwrap();
        set_mode(&dir.join("plugin.json"), 0o644);
        std::fs::write(dir.join("fetch"), format!("#!/bin/sh\n{script}\n")).unwrap();
        set_mode(&dir.join("fetch"), 0o755);
        dir
    }

    fn discover_at(root: &Path) -> Discovery {
        discover_in(root, Instant::now() + Duration::from_secs(5))
    }

    fn ids(found: &Discovery) -> Vec<&str> {
        found.providers.iter().map(|p| p.id()).collect()
    }

    fn skipped(found: &Discovery) -> Vec<&str> {
        found.skipped.iter().map(|(dir, _)| dir.as_str()).collect()
    }

    const REPLY: &str =
        r#"{"protocol":1,"ok":{"windows":[{"label":"5h","used_percent":25,"resets_at":1800000000}],"plan":"pro"}}"#;

    #[test]
    fn plugins_load_in_folder_order_and_other_files_are_ignored() {
        let scratch = Scratch::new("ext-order");
        plugin(&scratch.0, "b-second", "second", "true", &json!({}));
        plugin(&scratch.0, "a-first", "first", "true", &json!({"name": "First", "poll_secs": 60, "env_vars": ["A_B"]}));
        std::fs::write(scratch.path("README"), "not a plugin").unwrap();
        let found = discover_at(&scratch.0);
        assert_eq!(ids(&found), ["first", "second"]);
        assert!(found.skipped.is_empty(), "{:?}", found.skipped);
        let first = found.providers[0];
        assert_eq!(
            (first.brand().name, first.poll(), first.env_vars()),
            ("First", Duration::from_secs(60), &["A_B"][..])
        );
        assert_eq!(first.exe, std::fs::canonicalize(scratch.path("a-first/fetch")).unwrap());
    }

    #[test]
    fn discovery_is_skipped_while_an_earlier_one_is_stuck() {
        static SLOT: OneAtATime = OneAtATime::new();
        let scratch = Scratch::new("ext-stuck");
        plugin(&scratch.0, "p", "p", "true", &json!({}));
        let turn = SLOT.claim().expect("free at first");
        let start = Instant::now();
        let found = discover_with(scratch.0.clone(), &SLOT, Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(1), "took {:?}", start.elapsed());
        assert!(found.providers.is_empty());
        assert_eq!(
            found.skipped,
            [(scratch.0.display().to_string(), "an earlier plugin discovery is stuck".to_string())]
        );
        assert!(SLOT.is_held(), "the refused discovery let go of the stuck one's slot");
        // Once the stuck one ends, discovery runs again and lets go when done.
        drop(turn);
        let found = discover_with(scratch.0.clone(), &SLOT, Duration::from_secs(5));
        assert_eq!(ids(&found), ["p"]);
        assert!(!SLOT.is_held(), "the slot outlived the discovery");
    }

    #[test]
    fn discovery_past_its_timeout_reads_nothing() {
        static SLOT: OneAtATime = OneAtATime::new();
        let scratch = Scratch::new("ext-late");
        plugin(&scratch.0, "p", "p", "true", &json!({}));
        let found = discover_with(scratch.0.clone(), &SLOT, Duration::ZERO);
        assert!(found.providers.is_empty());
        assert_eq!(found.skipped, [(scratch.0.display().to_string(), "plugin discovery timed out".to_string())]);
        assert!(wait_until(100, || !SLOT.is_held()), "the discovery never let go");
    }

    #[test]
    fn a_missing_plugin_directory_is_no_plugins() {
        let scratch = Scratch::new("ext-missing");
        let found = discover_at(&scratch.path("nope"));
        assert!(found.providers.is_empty() && found.skipped.is_empty());
    }

    #[test]
    fn plugins_sharing_an_id_are_both_skipped() {
        let scratch = Scratch::new("ext-dup");
        for dir in ["one", "two"] {
            plugin(&scratch.0, dir, "same", "true", &json!({}));
        }
        plugin(&scratch.0, "three", "other", "true", &json!({}));
        let found = discover_at(&scratch.0);
        assert_eq!(ids(&found), ["other"]);
        assert_eq!(skipped(&found), ["one", "two"]);
    }

    #[test]
    fn plugins_past_the_cap_are_skipped() {
        let scratch = Scratch::new("ext-cap");
        for n in 0..=MAX_PLUGINS {
            plugin(&scratch.0, &format!("p{n:02}"), &format!("p{n:02}"), "true", &json!({}));
        }
        let found = discover_at(&scratch.0);
        assert_eq!(found.providers.len(), MAX_PLUGINS);
        assert_eq!(skipped(&found), [format!("p{MAX_PLUGINS:02}")]);
    }

    #[test]
    fn a_writable_plugin_directory_loads_nothing() {
        let scratch = Scratch::new("ext-root-writable");
        plugin(&scratch.0, "p", "p", "true", &json!({}));
        set_mode(&scratch.0, 0o777);
        let found = discover_at(&scratch.0);
        set_mode(&scratch.0, 0o700);
        assert!(found.providers.is_empty());
        assert!(found.skipped[0].1.contains("writable by group or others"), "{:?}", found.skipped);
    }

    #[test]
    fn untrusted_or_invalid_plugins_are_skipped_and_the_rest_load() {
        let scratch = Scratch::new("ext-untrusted");
        let root = &scratch.0;
        plugin(root, "good", "good", "true", &json!({}));
        let dir = plugin(root, "dir-writable", "a", "true", &json!({}));
        set_mode(&dir, 0o775);
        let dir = plugin(root, "manifest-writable", "b", "true", &json!({}));
        set_mode(&dir.join("plugin.json"), 0o666);
        let dir = plugin(root, "exe-writable", "c", "true", &json!({}));
        set_mode(&dir.join("fetch"), 0o775);
        let dir = plugin(root, "exe-not-executable", "d", "true", &json!({}));
        set_mode(&dir.join("fetch"), 0o644);
        plugin(root, "exe-missing", "e", "true", &json!({"exe": "nope"}));
        let dir = plugin(root, "bad-json", "f", "true", &json!({}));
        std::fs::write(dir.join("plugin.json"), "{").unwrap();
        plugin(root, "bad-manifest", "g", "true", &json!({"rgb": [1]}));
        let dir = plugin(root, "no-manifest", "h", "true", &json!({}));
        std::fs::remove_file(dir.join("plugin.json")).unwrap();
        // A program that is a symlink is judged by its target.
        let dir = plugin(root, "exe-link-to-writable", "i", "true", &json!({}));
        let writable = scratch.path("writable-target");
        std::fs::write(&writable, "#!/bin/sh\ntrue\n").unwrap();
        set_mode(&writable, 0o777);
        std::fs::remove_file(dir.join("fetch")).unwrap();
        std::os::unix::fs::symlink(&writable, dir.join("fetch")).unwrap();
        let dir = plugin(root, "exe-link-to-good", "j", "true", &json!({}));
        let good = scratch.path("good-target");
        std::fs::write(&good, "#!/bin/sh\ntrue\n").unwrap();
        set_mode(&good, 0o755);
        std::fs::remove_file(dir.join("fetch")).unwrap();
        std::os::unix::fs::symlink(&good, dir.join("fetch")).unwrap();

        let found = discover_at(root);
        assert_eq!(ids(&found), ["j", "good"]);
        let reasons: std::collections::BTreeMap<_, _> = found.skipped.iter().cloned().collect();
        let want = [
            ("bad-json", "plugin.json:"),
            ("bad-manifest", "\"rgb\""),
            ("dir-writable", "writable by group or others"),
            ("exe-link-to-writable", "writable by group or others"),
            ("exe-missing", "nope:"),
            ("exe-not-executable", "not executable"),
            ("exe-writable", "writable by group or others"),
            ("manifest-writable", "writable by group or others"),
            ("no-manifest", "plugin.json:"),
        ];
        assert_eq!(reasons.keys().map(String::as_str).collect::<Vec<_>>(), want.map(|(dir, _)| dir));
        for (dir, reason) in want {
            assert!(reasons[dir].contains(reason), "{dir}: {}", reasons[dir]);
        }
        assert_eq!(found.providers[0].exe, std::fs::canonicalize(&good).unwrap());
    }

    #[test]
    fn plugins_under_a_folder_others_can_write_are_skipped_unless_it_is_sticky() {
        let scratch = Scratch::new("ext-ancestor");
        let shared = scratch.path("shared");
        std::fs::create_dir(&shared).unwrap();
        let root = shared.join("plugins");
        std::fs::create_dir(&root).unwrap();
        set_mode(&root, 0o755);
        plugin(&root, "p", "p", "true", &json!({}));
        set_mode(&shared, 0o777);
        let found = discover_at(&root);
        assert!(found.providers.is_empty());
        assert!(found.skipped[0].1.contains("shared is writable by group or others"), "{:?}", found.skipped);
        set_mode(&shared, 0o1777);
        assert_eq!(ids(&discover_at(&root)), ["p"], "a sticky folder can't have its entries swapped");
        set_mode(&shared, 0o755);
        assert_eq!(ids(&discover_at(&root)), ["p"]);
    }

    #[test]
    fn a_program_linked_into_a_folder_others_can_write_is_skipped() {
        let scratch = Scratch::new("ext-link-ancestor");
        let shared = scratch.path("shared");
        std::fs::create_dir(&shared).unwrap();
        let tool = shared.join("tool");
        std::fs::write(
            &tool,
            "#!/bin/sh
true
",
        )
        .unwrap();
        set_mode(&tool, 0o755);
        set_mode(&shared, 0o777);
        let root = scratch.path("plugins");
        std::fs::create_dir(&root).unwrap();
        set_mode(&root, 0o755);
        let dir = plugin(&root, "p", "p", "true", &json!({}));
        std::fs::remove_file(dir.join("fetch")).unwrap();
        std::os::unix::fs::symlink(&tool, dir.join("fetch")).unwrap();
        let found = discover_at(&root);
        set_mode(&shared, 0o700);
        assert!(found.providers.is_empty());
        assert!(found.skipped[0].1.contains("shared is writable by group or others"), "{:?}", found.skipped);
    }

    /// The only plugin in a fresh root, running `script`.
    fn one_plugin(scratch: &Scratch, script: &str, extra: &Value) -> &'static ExternalProvider {
        let root = scratch.path("plugins");
        std::fs::create_dir(&root).unwrap();
        set_mode(&root, 0o755);
        plugin(&root, "p", "p", script, extra);
        let found = discover_at(&root);
        assert!(found.skipped.is_empty(), "{:?}", found.skipped);
        found.providers[0]
    }

    fn fetch(provider: &'static ExternalProvider) -> (ProbeResult, Duration) {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let result = promptly(move || provider.fetch());
        (result, start.elapsed())
    }

    #[test]
    fn fetch_reads_the_plugins_reply_and_runs_it_in_root() {
        let scratch = Scratch::new("ext-fetch");
        let provider =
            one_plugin(&scratch, &format!("[ \"$1\" = fetch ] && [ \"$PWD\" = / ] && echo '{REPLY}'"), &json!({}));
        let d = ok_of(fetch(provider).0);
        assert_eq!(windows(&d), [("5h".into(), 25.0, 1_800_000_000)]);
        assert_eq!(d.plan.as_deref(), Some("pro"));
    }

    #[test]
    fn fetch_checks_the_program_again_and_refuses_it_once_it_fails() {
        let scratch = Scratch::new("ext-recheck");
        let provider = one_plugin(&scratch, &format!("echo '{REPLY}'"), &json!({}));
        assert!(fetch(provider).0.is_ok());
        set_mode(&provider.exe, 0o775);
        let e = error_of(fetch(provider).0);
        assert!(e.code == ErrorCode::Failed && e.detail.contains("writable by group or others"), "{e:?}");
        set_mode(&provider.exe, 0o755);
        set_mode(provider.exe.parent().unwrap(), 0o777);
        assert_eq!(error_of(fetch(provider).0).code, ErrorCode::Failed, "a folder above it changed too");
        set_mode(provider.exe.parent().unwrap(), 0o755);
        // Moved: the path now leads elsewhere through a symlink.
        let elsewhere = scratch.path("elsewhere");
        std::fs::rename(&provider.exe, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &provider.exe).unwrap();
        let e = error_of(fetch(provider).0);
        assert!(e.detail.contains("moved"), "{e:?}");
    }

    #[test]
    fn fetch_fails_fast_while_an_earlier_check_is_stuck() {
        let scratch = Scratch::new("ext-check-stuck");
        let provider = one_plugin(&scratch, &format!("echo '{REPLY}'"), &json!({}));
        let held = provider.checking.claim().expect("free at first");
        let (result, took) = fetch(provider);
        let e = error_of(result);
        assert_eq!(e.code, ErrorCode::Failed);
        assert!(e.detail.contains("an earlier plugin check is stuck"), "{e:?}");
        assert!(took < Duration::from_secs(1), "{took:?}");
        drop(held);
        assert!(fetch(provider).0.is_ok());
    }

    #[test]
    fn a_check_past_its_deadline_is_a_timeout_and_lets_go() {
        let scratch = Scratch::new("ext-check-deadline");
        let provider = one_plugin(&scratch, &format!("echo '{REPLY}'"), &json!({}));
        let e = provider.checked_exe(Instant::now()).expect_err("checked past its deadline");
        assert_eq!(e.code, ErrorCode::Timeout, "{e:?}");
        assert!(e.detail.contains("the plugin check timed out"), "{e:?}");
        assert!(wait_until(100, || !provider.checking.is_held()), "the check never let go");
        assert_eq!(provider.checked_exe(Instant::now() + Duration::from_secs(5)).unwrap(), provider.exe);
    }

    #[test]
    fn fetch_refuses_output_over_the_limit_that_ends_in_a_valid_reply() {
        let scratch = Scratch::new("ext-oversized");
        let provider = one_plugin(
            &scratch,
            &format!(
                "head -c 100000 /dev/zero | tr '\\0' x
echo
echo '{REPLY}'"
            ),
            &json!({}),
        );
        let e = error_of(fetch(provider).0);
        assert!(e.code == ErrorCode::Failed && e.detail.contains("over 32 KiB"), "{e:?}");
    }

    #[test]
    fn fetch_of_a_plugin_that_cannot_start_fails() {
        let scratch = Scratch::new("ext-gone");
        let provider = one_plugin(&scratch, "true", &json!({}));
        std::fs::remove_file(&provider.exe).unwrap();
        assert_eq!(error_of(fetch(provider).0).code, ErrorCode::Failed);
    }

    #[test]
    fn fetch_of_a_hanging_plugin_times_out_and_kills_its_group() {
        let scratch = Scratch::new("ext-hang");
        let token = sleep_token("ext-hang");
        let provider =
            one_plugin(&scratch, &format!("sleep 30 {token} &\nsleep 30 {token}"), &json!({"timeout_secs": 0.5}));
        let (result, took) = fetch(provider);
        assert_eq!(error_of(result).code, ErrorCode::Timeout);
        assert!(took < Duration::from_secs(3), "{took:?}");
        assert!(wait_until(60, || live_with(&token).is_empty()), "left running: {:?}", live_with(&token));
    }

    #[test]
    fn fetch_returns_when_the_plugin_exits_though_a_setsid_holder_keeps_stdout() {
        let scratch = Scratch::new("ext-setsid");
        let provider = one_plugin(&scratch, &format!("setsid sleep 3 &\necho '{REPLY}'"), &json!({"timeout_secs": 10}));
        let (result, took) = fetch(provider);
        assert_eq!(ok_of(result).plan.as_deref(), Some("pro"));
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn fetch_of_a_flooding_plugin_fails_without_holding_its_output() {
        let scratch = Scratch::new("ext-flood");
        let provider = one_plugin(&scratch, "head -c 20000000 /dev/zero | tr '\\0' x", &json!({"timeout_secs": 10}));
        let (result, took) = fetch(provider);
        assert_eq!(error_of(result).code, ErrorCode::Failed);
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
}
