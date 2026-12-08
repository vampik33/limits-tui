//! Codex (ChatGPT plan) usage: ask the local `codex app-server` over stdio
//! (newline-delimited JSON-RPC): initialize -> initialized ->
//! account/rateLimits/read. Makes no model request and no network call of its
//! own; codex uses and refreshes its own login.
//!
//! Port of herdr-codex-limits' codex_limits.py.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use limits_plugin::child::{BoundedRun, CHILDREN, Pipe, RegisteredChild, run_bounded_timed};
use limits_plugin::{
    Brand, ErrorCode, FetchOk, ProbeError, ProbeResult, Provider, UsageWindow, absolute_dirs, inherit_safe_path,
    json_f64, json_int, safe_path, timeout_from_env, unix_now,
};

const DEFAULT_TIMEOUT_SECS: f64 = 15.0;
/// Printed by the login-shell lookup before its answer, so the login config's
/// own output (printed earlier) can't be mistaken for it.
const LOGIN_MARKER: &str = "@@limits-tui@@";

/// Longest unfinished line kept from the app server (it may grow by one
/// PIPE_READ_BURST past this before the check), so output that never ends a
/// line can't take memory without bound until the deadline.
const RPC_LINE_CAP: usize = 4 * 1024 * 1024;
/// How long the app server's stdout is still read once the server has exited
/// but a process it left behind holds stdout open. Everything the server wrote
/// is in the pipe by then (a write it was blocked in would have kept it from
/// exiting), so this only lets the reads catch up; run_bounded allows the same
/// after its child exits.
const RPC_EXIT_GRACE: Duration = Duration::from_millis(100);
/// Longest kill_tree waits, never past the probe's deadline, for the app
/// server to exit on SIGTERM before it kills the group.
const TERM_GRACE: Duration = Duration::from_secs(1);
/// The codex binary to run and, if it needs one, the PATH to run it with.
struct CodexBin {
    path: std::path::PathBuf,
    /// Set when codex came from the login shell, whose PATH ours lacks: that
    /// PATH, so an npm shim (`#!/usr/bin/env node`) finds node wherever the
    /// login config put it, even in another directory than the shim. Without
    /// the login PATH, codex's directory in front of ours.
    child_path: Option<std::ffi::OsString>,
}

fn is_exe(p: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.is_file() && p.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// The last OUTPUT_CAP bytes of stdout of `shell -lc`, printing LOGIN_MARKER,
/// the exported PATH (an empty line if unset) and `command -v codex`, and
/// whether its deadline cut it short, or None if the shell could not be
/// started. The shell inherits `ours` (our PATH)
/// as inherit_safe_path leaves it. Bounded by `shell_deadline` as
/// `run_bounded` describes; that includes background jobs the login config
/// leaves in the shell's process group.
fn login_shell_lookup(
    shell: &std::ffi::OsStr,
    ours: Option<&std::ffi::OsStr>,
    shell_deadline: Instant,
) -> Option<BoundedRun> {
    // printenv joins PATH with colons in any shell (fish's "$PATH" uses
    // spaces); `|| echo` keeps the PATH line when PATH is unset.
    let lookup = format!("printf '%s\\n' '{LOGIN_MARKER}'; printenv PATH || echo; command -v codex");
    let mut command = Command::new(shell);
    command.args(["-lc", &lookup]);
    inherit_safe_path(&mut command, ours);
    run_bounded_timed(&mut command, shell_deadline)
}

/// `dir` followed by `current` (a PATH value), skipping an empty `current`:
/// an empty entry would mean the working directory.
fn path_with(dir: &std::path::Path, current: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut path = dir.as_os_str().to_owned();
    if let Some(current) = current.filter(|c| !c.is_empty()) {
        path.push(":");
        path.push(current);
    }
    path
}

/// Set while a codex lookup runs. Fetches of one source never overlap, so a
/// lookup still running when the next one starts has outlived its fetch.
static LOOKING_UP: AtomicBool = AtomicBool::new(false);

/// find_codex_now, given up at `deadline` with a Timeout. Its checks stat
/// files (CODEX_BIN, each PATH dir, the login shell's answer), and a stat on
/// a stalled filesystem (a hard NFS mount) blocks with no timeout, so the
/// lookup runs on a helper thread. That stat can't be cancelled: a stuck
/// helper runs on past the probe, and until it returns, later lookups fail at
/// once instead of adding another stuck thread each.
fn find_codex(deadline: Instant) -> Result<CodexBin, ProbeError> {
    lookup_until(&LOOKING_UP, deadline, move || find_codex_now(deadline))
}

/// `lookup` on a helper thread, waited for until `deadline`; `busy` is set
/// while it runs, and while it is set this fails without starting another.
fn lookup_until(
    busy: &'static AtomicBool,
    deadline: Instant,
    lookup: impl FnOnce() -> Result<CodexBin, ProbeError> + Send + 'static,
) -> Result<CodexBin, ProbeError> {
    /// Clears `busy` when the helper ends, also if the lookup panics.
    struct Running(&'static AtomicBool);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let timed_out = || ProbeError::new(ErrorCode::Timeout, "codex lookup timed out");
    if busy.swap(true, Ordering::AcqRel) {
        return Err(ProbeError::new(ErrorCode::Failed, "an earlier codex lookup is stuck"));
    }
    let running = Running(busy);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("find_codex".into())
        .spawn(move || {
            let running = running;
            // The probe gave up before this thread ran: start no stat nobody waits for.
            let result = if Instant::now() >= deadline { Err(timed_out()) } else { lookup() };
            // Free the slot before answering: a caller with its answer may start the next lookup at once.
            drop(running);
            let _ = tx.send(result);
        })
        .map_err(|e| ProbeError::new(ErrorCode::Failed, format!("codex lookup failed: {e}")))?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(timed_out()),
        // The helper ended without an answer: it panicked, which is no timeout.
        Err(RecvTimeoutError::Disconnected) => Err(ProbeError::new(ErrorCode::Failed, "codex lookup failed")),
    }
}

/// CODEX_BIN, else PATH, else the login shell's PATH (desktop launches may
/// lack it) — same order as the Python probe. Our working directory may be an
/// untrusted checkout: codex_on_path keeps this lookup out of it, and running
/// the children in `/` with only absolute PATH entries keeps their own
/// lookups out of it and out of `/`.
fn find_codex_now(deadline: Instant) -> Result<CodexBin, ProbeError> {
    if let Ok(override_) = std::env::var("CODEX_BIN") {
        return codex_from_override(&override_);
    }
    if let Some(p) = std::env::var("PATH").ok().and_then(|path| codex_on_path(&path)) {
        return Ok(CodexBin { path: p, child_path: None });
    }
    if let Ok(shell) = std::env::var("SHELL")
        && let Some(codex) = codex_from_login_shell(shell.as_ref(), std::env::var_os("PATH"), deadline)?
    {
        return Ok(codex);
    }
    Err(ProbeError::new(ErrorCode::Missing, "codex not found on PATH"))
}

/// Codex as `shell`'s login config finds it (login_shell_lookup, run with
/// `ours`, our PATH, by `deadline` and within 5 s), or None. Fails without
/// starting the shell while an earlier lookup's shell is stuck
/// (`Children::spawn` refuses it), and times out when the bound cuts the
/// lookup short before it named codex (a slow login config): either way codex
/// may be installed all the same.
fn codex_from_login_shell(
    shell: &std::ffi::OsStr,
    ours: Option<std::ffi::OsString>,
    deadline: Instant,
) -> Result<Option<CodexBin>, ProbeError> {
    if CHILDREN.is_stuck(shell) {
        return Err(ProbeError::new(ErrorCode::Failed, "an earlier login shell is stuck"));
    }
    // The login shell may source slow config; bound it like the Python probe.
    let shell_deadline = Instant::now() + (deadline - Instant::now()).min(Duration::from_secs(5));
    let Some(run) = login_shell_lookup(shell, ours.as_deref(), shell_deadline) else { return Ok(None) };
    match codex_from_login_output(&run.stdout, ours) {
        Some(codex) => Ok(Some(codex)),
        None if run.timed_out => Err(ProbeError::new(ErrorCode::Timeout, "login shell lookup timed out")),
        None => Ok(None),
    }
}

/// Codex as named by CODEX_BIN, made absolute against our working directory:
/// the app server runs in `/`, where a relative path would name another file.
fn codex_from_override(value: &str) -> Result<CodexBin, ProbeError> {
    match std::path::absolute(value) {
        Ok(path) if is_exe(&path) => Ok(CodexBin { path, child_path: None }),
        _ => Err(ProbeError::new(ErrorCode::Missing, "CODEX_BIN is not an executable")),
    }
}

/// The first executable `codex` in the absolute dirs of `path` (a PATH value).
/// Empty and relative entries are skipped: they name the working directory.
fn codex_on_path(path: &str) -> Option<std::path::PathBuf> {
    absolute_dirs(path.as_ref()).map(|dir| dir.join("codex")).find(|p| is_exe(p))
}

/// Codex as found by login_shell_lookup: what follows the last LOGIN_MARKER
/// line is the login PATH, then the lookup's answer. Without a marker our
/// command never ran (e.g. the login config exec'd another shell), so there is
/// no answer: the output is the login config's own, and a path in it is not
/// codex. Codex is the answer's last absolute, executable path, to be run with
/// the login PATH or, if that is missing or empty, with its directory in front
/// of `current` (our PATH, which lacks it).
fn codex_from_login_output(stdout: &[u8], current: Option<std::ffi::OsString>) -> Option<CodexBin> {
    use std::os::unix::ffi::OsStrExt;
    let lines: Vec<&[u8]> = stdout.split(|&b| b == b'\n').collect();
    let i = lines.iter().rposition(|line| line.trim_ascii() == LOGIN_MARKER.as_bytes())?;
    let login_path = lines.get(i + 1).filter(|p| !p.is_empty());
    let answer = lines.get(i + 2..).unwrap_or_default();
    let path = answer
        .iter()
        .rev()
        .map(|line| std::path::PathBuf::from(std::ffi::OsStr::from_bytes(line.trim_ascii())))
        .find(|p| p.is_absolute() && is_exe(p))?;
    let child_path = match login_path {
        Some(login_path) => Some(std::ffi::OsStr::from_bytes(login_path).to_owned()),
        None => path.parent().map(|dir| path_with(dir, current)),
    };
    Some(CodexBin { path, child_path })
}

/// `codex app-server` with piped stdio, in its own process group so kill_tree
/// can take down npm-shim children. It runs in `/` with only the absolute
/// entries of its PATH (codex's `child_path`, else `ours`, our PATH), so the
/// shim's `node`, or what codex itself starts, can't resolve to a program in
/// our working directory or in a directory under `/` such as `tmp/bin`.
fn app_server_command(codex: &CodexBin, ours: Option<&std::ffi::OsStr>) -> Command {
    let mut command = Command::new(&codex.path);
    command
        .arg("app-server")
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    match &codex.child_path {
        Some(path) => {
            command.env("PATH", safe_path(path));
        }
        None => inherit_safe_path(&mut command, ours),
    }
    command
}

/// Lowercase words of `text`, split at non-alphanumerics and, with `camel`,
/// also where a lowercase letter or digit meets an uppercase one
/// ("NotLoggedIn" -> not, logged, in).
fn words(text: &str, camel: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut prev_lower = false;
    for c in text.chars() {
        if (!c.is_alphanumeric() || (camel && prev_lower && c.is_uppercase())) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// auth, authentication, unauthorized, reauthenticate, authorization...
/// but not author, authored, authority.
fn is_auth_word(word: &str) -> bool {
    let w = word.strip_prefix("un").or_else(|| word.strip_prefix("re")).unwrap_or(word);
    w.starts_with("auth") && (!w.starts_with("author") || w.starts_with("authoriz") || w.starts_with("authoris"))
}

/// Errors whose message hints the account isn't signed in. Matches whole
/// words, so "assign", "author" or "4012" don't count. Words are taken both
/// as written and split at camelCase, so "ChatGPT account" and "NotLoggedIn"
/// both match.
fn auth_hint(text: &str) -> bool {
    const WORDS: &[&str] = &["oauth", "login", "signin", "401"];
    const PHRASES: &[&[&str]] = &[
        &["log", "in"],
        &["logged", "in"],
        &["logged", "out"],
        &["sign", "in"],
        &["signed", "in"],
        &["signed", "out"],
        &["api", "key"],
        &["chatgpt", "account"],
    ];
    [false, true].into_iter().any(|camel| {
        let words = words(text, camel);
        words.iter().any(|w| WORDS.contains(&w.as_str()) || is_auth_word(w))
            || PHRASES.iter().any(|p| words.windows(p.len()).any(|w| w.iter().zip(p.iter()).all(|(a, b)| a == b)))
    })
}

/// A JSON-RPC error response as a ProbeError. Only the server's message is
/// classified: without one, the serialized object (keys like "authMode")
/// would say nothing about sign-in, so it is just the detail.
fn rpc_error(err: &serde_json::Value) -> ProbeError {
    match err.get("message").and_then(|m| m.as_str()) {
        Some(text) => ProbeError::new(if auth_hint(text) { ErrorCode::NotSignedIn } else { ErrorCode::Failed }, text),
        None => ProbeError::new(ErrorCode::Failed, err.to_string()),
    }
}

/// The result of a JSON-RPC response, or its error. A response with neither
/// is a protocol failure, not an empty result.
fn response_result(msg: &serde_json::Value) -> Result<serde_json::Value, ProbeError> {
    if let Some(err) = msg.get("error") {
        return Err(rpc_error(err));
    }
    msg.get("result")
        .cloned()
        .ok_or_else(|| ProbeError::new(ErrorCode::Failed, "codex app-server sent a response without a result"))
}

/// Stop the child and anything it started (the npm shim runs node, which runs
/// codex) by signalling its process group: SIGTERM, up to TERM_GRACE but never
/// past `deadline` for the child to exit, then SIGKILL for what is left of the
/// group, so nothing it started outlives the probe. At or past `deadline` the
/// SIGKILL follows at once. Then reaps the child, with its status, unless it
/// doesn't exit within REAP_WAIT (`RegisteredChild::kill`): a reaper thread
/// reaps it then, so this returns by `deadline` plus that wait.
fn kill_tree(mut child: RegisteredChild, deadline: Instant) -> Option<ExitStatus> {
    drop(child.take_stdin());
    let pgid = child.id() as libc::pid_t;
    // SAFETY: killpg only sends a signal. The group id is the pid of our child,
    // which leads the group Children::spawn created; the handle holds it
    // unreaped until `kill` below, so the id cannot have been reused.
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
    let grace_end = (Instant::now() + TERM_GRACE).min(deadline);
    // has_exited doesn't reap, so the group id stays ours for the SIGKILL.
    while !child.has_exited().unwrap_or(true) {
        let left = grace_end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
    child.kill()
}

/// Newline-delimited JSON-RPC with the app server over its stdio. Its stdout
/// is read on this thread, so dropping the Rpc releases it completely.
struct Rpc {
    stdin: std::process::ChildStdin,
    stdout: Pipe,
    /// Output read but not yet split into lines.
    pending: Vec<u8>,
    deadline: Instant,
}

impl Rpc {
    fn spawn(child: &mut RegisteredChild, deadline: Instant) -> Result<Self, ProbeError> {
        let stdin = child.take_stdin().ok_or_else(|| ProbeError::new(ErrorCode::Failed, "no stdin"))?;
        let stdout = child.take_stdout().ok_or_else(|| ProbeError::new(ErrorCode::Failed, "no stdout"))?;
        let stdout = Pipe::new(stdout);
        if stdout.closed() {
            return Err(ProbeError::new(ErrorCode::Failed, "cannot read codex app-server output without blocking"));
        }
        Ok(Self { stdin, stdout, pending: Vec::new(), deadline })
    }

    fn send(&mut self, msg: &serde_json::Value) -> Result<(), ProbeError> {
        writeln!(self.stdin, "{msg}")
            .and_then(|()| self.stdin.flush())
            .map_err(|_| ProbeError::new(ErrorCode::Failed, "codex app-server closed its input"))
    }

    /// The response with this id; notifications and other lines are skipped.
    /// Waits on `child`, the app server, by its exit, not by stdout closing:
    /// once it has exited, what it left in the pipe is read for up to
    /// RPC_EXIT_GRACE and once more when that ends (a process it started may
    /// hold stdout open for longer), and with no response by then this fails.
    /// `child` is never reaped here, so kill_tree can still signal its group.
    fn wait_for(&mut self, child: &RegisteredChild, request_id: i64) -> Result<serde_json::Value, ProbeError> {
        // When reading stops once the server has exited; None while it runs.
        let mut exit_grace_end = None;
        // Whether the grace has ended: what the server left has been read.
        let mut ended = false;
        loop {
            // Complete lines, consumed in one drain after the scan.
            let mut start = 0;
            let mut response = None;
            while let Some(len) = self.pending[start..].iter().position(|&b| b == b'\n') {
                response = response_line(&self.pending[start..start + len], request_id);
                start += len + 1;
                if response.is_some() {
                    break;
                }
            }
            self.pending.drain(..start);
            if let Some(response) = response {
                return response;
            }
            // What is left is one unfinished line.
            if self.pending.len() > RPC_LINE_CAP {
                return Err(ProbeError::new(ErrorCode::Failed, "codex app-server sent an over-long line"));
            }
            if self.stdout.closed() || ended {
                if self.pending.is_empty() {
                    return Err(ProbeError::new(ErrorCode::Failed, "codex app-server exited"));
                }
                // EOF, or the server's exit, ends the last line too.
                self.pending.push(b'\n');
                continue;
            }
            // Failing to check on the server counts as not exited: the
            // deadline still bounds the wait.
            if exit_grace_end.is_none() && child.has_exited().unwrap_or(false) {
                exit_grace_end = Some((Instant::now() + RPC_EXIT_GRACE).min(self.deadline));
            }
            let pending = &mut self.pending;
            if self.stdout.step(exit_grace_end.unwrap_or(self.deadline), |chunk| pending.extend_from_slice(chunk)) {
                continue;
            }
            if exit_grace_end.is_none() {
                return Err(ProbeError::new(ErrorCode::Timeout, "codex app-server did not answer in time"));
            }
            // The grace is over. A thread stalled past it has not read what
            // the server left: read the pipe once more, then end as at EOF.
            let pending = &mut self.pending;
            self.stdout.drain(|chunk| pending.extend_from_slice(chunk));
            ended = true;
        }
    }
}

/// The outcome of the request with this id, if `line` is its response.
fn response_line(line: &[u8], request_id: i64) -> Option<Result<serde_json::Value, ProbeError>> {
    let msg: serde_json::Value = serde_json::from_slice(line).ok()?;
    (msg.get("id").and_then(|i| i.as_i64()) == Some(request_id)).then(|| response_result(&msg))
}

fn normalize(result: &serde_json::Value) -> Result<FetchOk, ProbeError> {
    let limits = result.get("rateLimits");
    let Some(limits) = limits.filter(|l| l.is_object()) else {
        // The schema requires the object; a signed-out account gets an RPC error.
        return Err(ProbeError::new(ErrorCode::Failed, "response has no rate limits object"));
    };
    let mut windows = Vec::new();
    // A window was sent but can't be shown: a format change, not a lack of quota.
    let mut unrecognized = false;
    for slot in ["primary", "secondary"] {
        let Some(w) = limits.get(slot).filter(|w| !w.is_null()) else { continue };
        let label = match json_int(&w["windowDurationMins"]) {
            Some(300) => "5h",
            Some(10080) => "wk",
            _ => {
                unrecognized = true;
                continue;
            }
        };
        let Some(window) = json_f64(&w["usedPercent"])
            .zip(json_int(&w["resetsAt"]))
            .and_then(|(used, resets)| UsageWindow::new(label, used, resets))
        else {
            unrecognized = true;
            continue;
        };
        windows.push(window);
    }
    if windows.is_empty() {
        return Err(if unrecognized {
            ProbeError::new(ErrorCode::Failed, "usage windows in an unrecognized format")
        } else {
            ProbeError::new(ErrorCode::NoQuota, "no usage windows for this account")
        });
    }
    // Order: short window first.
    windows.sort_by_key(|w| w.label != "5h");
    Ok(FetchOk {
        windows,
        plan: limits.get("planType").and_then(|p| p.as_str()).map(String::from),
        overage_micros: None,
        fetched_at: unix_now(),
    })
}

pub struct Codex;

impl Provider for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn brand(&self) -> Brand {
        Brand { icon: "✱", name: "Codex", rgb: (116, 185, 155) }
    }
    fn env_vars(&self) -> &'static [&'static str] {
        &["CODEX_BIN", "CODEX_LIMITS_TIMEOUT"]
    }
    fn fetch(&self) -> ProbeResult {
        fetch()
    }
}

pub fn fetch() -> ProbeResult {
    let deadline = Instant::now() + timeout_from_env("CODEX_LIMITS_TIMEOUT", DEFAULT_TIMEOUT_SECS);

    let codex = find_codex(deadline)?;
    read_rate_limits(&codex, deadline)
}

/// Ask `codex app-server` for the account's rate limits, by `deadline`, then
/// stop it. Fails without starting it while an earlier one is stuck
/// (`Children::spawn` refuses it).
fn read_rate_limits(codex: &CodexBin, deadline: Instant) -> ProbeResult {
    let mut child =
        CHILDREN.spawn(&mut app_server_command(codex, std::env::var_os("PATH").as_deref()), deadline).map_err(|e| {
            match e.kind() {
                // Refused, not missing: codex may be installed all the same.
                std::io::ErrorKind::ResourceBusy => {
                    ProbeError::new(ErrorCode::Failed, "an earlier codex app-server is stuck")
                }
                std::io::ErrorKind::TimedOut => {
                    ProbeError::new(ErrorCode::Timeout, "codex app-server did not start in time")
                }
                _ => ProbeError::new(ErrorCode::Missing, format!("cannot start codex: {e}")),
            }
        })?;

    let result = (|| {
        let mut rpc = Rpc::spawn(&mut child, deadline)?;
        rpc.send(&serde_json::json!({
            "method": "initialize",
            "id": 0,
            "params": {"clientInfo": {"name": "limits-tui", "title": "Limits TUI", "version": "0.1.0"}},
        }))?;
        rpc.wait_for(&child, 0)?;
        rpc.send(&serde_json::json!({"method": "initialized", "params": {}}))?;
        rpc.send(&serde_json::json!({"method": "account/rateLimits/read", "id": 1}))?;
        normalize(&rpc.wait_for(&child, 1)?)
    })();

    kill_tree(child, deadline);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    use limits_plugin::child::{hold_next_reap, run_bounded};
    use limits_plugin::test_support::{OUTPUT_CAP, REAP_WAIT, SCRIPTS, isolated_children, wait_until};
    use limits_plugin::test_support::{is_our_zombie, observe_exit, promptly, unreaped_exit_status};

    /// Per-test temp dir, removed on drop.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        /// A fresh dir only we can use: created here (never one that already
        /// exists, which another user could have planted in a shared /tmp),
        /// mode 0700, with a random suffix so planting can't block it either.
        fn new(test: &str) -> Self {
            use std::hash::BuildHasher;
            use std::os::unix::fs::DirBuilderExt;
            let random = std::collections::hash_map::RandomState::new().hash_one(test);
            let dir = std::env::temp_dir().join(format!("limits-tui-{}-{test}-{random:016x}", std::process::id()));
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }

        /// Write `body` as an executable `/bin/sh` script and return its path;
        /// the fake "login shell" ignores its arguments.
        fn shell(&self, body: &str) -> std::path::PathBuf {
            self.script("shell", &format!("#!/bin/sh\n{body}\n"))
        }

        /// Write `contents` as executable file `name` (relative, its parent
        /// dirs created) and return its path.
        fn script(&self, name: &str, contents: &str) -> std::path::PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let _writing = SCRIPTS.write().unwrap_or_else(|e| e.into_inner());
            let path = self.path(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn lookup(shell: &std::path::Path, budget: Duration) -> (Option<Vec<u8>>, Duration) {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let out = login_shell_lookup(shell.as_os_str(), std::env::var_os("PATH").as_deref(), start + budget);
        (out.map(|run| run.stdout), start.elapsed())
    }

    /// The pid a test script wrote. Never 0 or negative: `kill` would read
    /// those as a process group or as every process we may signal.
    fn read_pid(path: &std::path::Path) -> libc::pid_t {
        let pid = std::fs::read_to_string(path).unwrap().trim().parse().unwrap();
        assert!(pid > 0, "bad pid {pid} in {}", path.display());
        pid
    }

    /// Whether `pid` is gone (or a zombie awaiting init) within about 2s.
    fn is_gone(pid: libc::pid_t) -> bool {
        let stat = std::path::PathBuf::from(format!("/proc/{pid}/stat"));
        wait_until(40, || !std::fs::read_to_string(&stat).is_ok_and(|s| !s.contains(") Z ")))
    }

    #[test]
    fn plain_shell_returns_its_output() {
        let scratch = Scratch::new("plain");
        let (out, elapsed) = lookup(&scratch.shell("echo /bin/sh"), Duration::from_secs(5));
        assert_eq!(out.as_deref(), Some(&b"/bin/sh\n"[..]));
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn login_shell_runs_in_root() {
        let scratch = Scratch::new("shellcwd");
        let (out, _) = lookup(&scratch.shell("pwd"), Duration::from_secs(5));
        assert_eq!(out.as_deref(), Some(&b"/\n"[..]));
    }

    #[test]
    fn background_job_holding_stdout_does_not_delay_lookup() {
        let scratch = Scratch::new("bg");
        let (out, elapsed) = lookup(&scratch.shell("sleep 30 &\necho /bin/sh"), Duration::from_secs(5));
        // The shell exits at once; waiting for the job to release stdout
        // would take the whole budget.
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
        assert_eq!(out.as_deref(), Some(&b"/bin/sh\n"[..]));
    }

    #[test]
    fn background_job_holding_stdout_is_killed() {
        let scratch = Scratch::new("bgkill");
        let pidfile = scratch.path("pid");
        let shell = scratch.shell(&format!("sleep 30 &\necho $! > {}\necho /bin/sh", pidfile.display()));
        let (_, elapsed) = lookup(&shell, Duration::from_secs(5));
        // Without the bound, a lookup that waits out the job would pass too.
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
        let pid = read_pid(&pidfile);
        assert!(is_gone(pid), "background sleep {pid} is still running");
    }

    #[test]
    fn background_job_that_released_stdout_is_killed() {
        let scratch = Scratch::new("bgquiet");
        let pidfile = scratch.path("pid");
        // The job sends its output elsewhere, so the shell exits and stdout
        // closes while the job still runs in the shell's group.
        let shell =
            scratch.shell(&format!("sleep 30 >/dev/null 2>&1 &\necho $! > {}\necho /bin/sh", pidfile.display()));
        let (out, elapsed) = lookup(&shell, Duration::from_secs(5));
        let pid = read_pid(&pidfile);
        let gone = is_gone(pid);
        if !gone {
            // SAFETY: plain signal to the test's own background sleep.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        assert!(gone, "background sleep {pid} outlived the lookup");
        assert_eq!(out.as_deref(), Some(&b"/bin/sh\n"[..]));
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
    }

    #[test]
    fn holder_outside_the_process_group_keeps_the_path() {
        let scratch = Scratch::new("setsid");
        let pidfile = scratch.path("pid");
        // setsid moves the job out of the shell's group, beyond killpg.
        let shell = scratch.shell(&format!("setsid sleep 10 &\necho $! > {}\necho /bin/sh", pidfile.display()));
        let (out, elapsed) = lookup(&shell, Duration::from_secs(5));
        let pid = read_pid(&pidfile);
        // SAFETY: plain signal to the test's own background sleep.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
        assert_eq!(out.as_deref(), Some(&b"/bin/sh\n"[..]));
    }

    #[test]
    fn output_is_capped() {
        let scratch = Scratch::new("cap");
        let shell = scratch.shell("head -c 100000 /dev/zero | tr '\\0' a\necho\necho /bin/sh");
        let (out, elapsed) = lookup(&shell, Duration::from_secs(5));
        let out = out.unwrap();
        assert!(!out.is_empty());
        assert!(out.len() <= OUTPUT_CAP, "read {} bytes", out.len());
        // The path printed after the startup noise survives the cap.
        assert!(
            out.ends_with(b"\n/bin/sh\n"),
            "tail: {:?}",
            String::from_utf8_lossy(&out[out.len().saturating_sub(32)..])
        );
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn read_end_is_closed_on_return() {
        let scratch = Scratch::new("epipe");
        let marker = scratch.path("epipe");
        // The holder leaves the shell's group, so killpg can't reach it; it
        // writes after the lookup returned and sees EPIPE only if nothing
        // still holds the pipe's read end.
        let shell = scratch.shell(&format!(
            "setsid sh -c 'trap \"\" PIPE; sleep 1; echo late || touch {}' &\necho /bin/sh",
            marker.display()
        ));
        let (out, elapsed) = lookup(&shell, Duration::from_secs(5));
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
        assert_eq!(out.as_deref(), Some(&b"/bin/sh\n"[..]));
        assert!(
            wait_until(60, || marker.exists()),
            "the holder's late write succeeded: the read end outlived the lookup"
        );
    }

    #[test]
    fn shell_that_never_exits_is_bounded() {
        let scratch = Scratch::new("hang");
        let (out, elapsed) = lookup(&scratch.shell("sleep 30"), Duration::from_secs(1));
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
        assert!(out.unwrap_or_default().is_empty());
    }

    #[test]
    fn shell_that_closes_stdout_but_keeps_running_is_bounded() {
        let scratch = Scratch::new("closed");
        let (out, elapsed) = lookup(&scratch.shell("exec >/dev/null\nsleep 30"), Duration::from_secs(1));
        assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
        // Some (not None) shows the shell really ran and closed its stdout.
        assert_eq!(out.as_deref(), Some(&b""[..]));
    }

    #[test]
    fn failing_shell_returns_no_path() {
        let scratch = Scratch::new("fail");
        let (out, elapsed) = lookup(&scratch.shell("exit 1"), Duration::from_secs(5));
        assert_eq!(out.as_deref(), Some(&b""[..]));
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn deadline_already_passed_returns_promptly() {
        let scratch = Scratch::new("late");
        let (_, elapsed) = lookup(&scratch.shell("sleep 30"), Duration::ZERO);
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn missing_shell_returns_none() {
        let (out, _) = lookup(std::path::Path::new("/nonexistent/shell"), Duration::from_secs(1));
        assert!(out.is_none());
    }

    // --- child PATH for a codex found by the login shell ---

    #[test]
    fn path_with_puts_dir_first() {
        let dir = std::path::Path::new("/home/u/.nvm/versions/node/v22/bin");
        assert_eq!(path_with(dir, Some("/usr/bin:/bin".into())), "/home/u/.nvm/versions/node/v22/bin:/usr/bin:/bin");
    }

    #[test]
    fn path_with_skips_missing_or_empty_path() {
        let dir = std::path::Path::new("/opt/codex/bin");
        assert_eq!(path_with(dir, None), "/opt/codex/bin");
        assert_eq!(path_with(dir, Some("".into())), "/opt/codex/bin");
    }

    /// Run `prog` with PATH set to `path` and return its stdout, or None if it
    /// failed.
    fn run_with_path(prog: &std::path::Path, path: &std::ffi::OsStr) -> Option<String> {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let out = Command::new(prog).env("PATH", path).stderr(Stdio::null()).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn npm_shim_finds_the_node_next_to_it() {
        let scratch = Scratch::new("shim");
        // An npm-style shim and its interpreter in one dir, as nvm installs them.
        scratch.script("fakenode", "#!/bin/sh\necho ran-by-fakenode\n");
        let shim = scratch.script("codex", "#!/usr/bin/env fakenode\n");
        // The process's own PATH lacks the dir: the shim fails...
        assert_eq!(run_with_path(&shim, "/usr/bin:/bin".as_ref()), None);
        // ...and runs once the dir comes first.
        let path = path_with(shim.parent().unwrap(), Some("/usr/bin:/bin".into()));
        assert_eq!(run_with_path(&shim, &path).as_deref(), Some("ran-by-fakenode\n"));
    }

    #[test]
    fn npm_shim_finds_node_in_another_dir_through_the_login_path() {
        let scratch = Scratch::new("shimsplit");
        // An npm global prefix apart from node's own bin dir.
        let shim = scratch.script("npmg/codex", "#!/usr/bin/env fakenode\n");
        scratch.script("node/fakenode", "#!/bin/sh\necho ran-by-fakenode\n");
        let (npmg, node) = (scratch.path("npmg"), scratch.path("node"));
        // A login config that puts both on PATH. It runs the command with a
        // plain `sh -c`: `sh -l` would source this host's real profile.
        let shell = scratch.shell(&format!(
            "PATH={}:{}:/usr/bin:/bin; export PATH\nexec /bin/sh -c \"$2\"",
            npmg.display(),
            node.display()
        ));
        let (out, _) = lookup(&shell, Duration::from_secs(5));
        let found = codex_from_login_output(&out.unwrap(), Some("/usr/bin:/bin".into())).unwrap();
        assert_eq!(found.path, shim);
        let child_path = found.child_path.unwrap();
        assert_eq!(child_path, format!("{}:{}:/usr/bin:/bin", npmg.display(), node.display()).as_str());
        assert_eq!(run_with_path(&shim, &child_path).as_deref(), Some("ran-by-fakenode\n"));
        // The shim's dir in front of our PATH is not enough in this layout.
        assert_eq!(run_with_path(&shim, &path_with(&npmg, Some("/usr/bin:/bin".into()))), None);
    }

    #[test]
    fn codex_on_path_finds_codex_in_an_absolute_dir() {
        let scratch = Scratch::new("onpath");
        let codex = scratch.script("bin/codex", "#!/bin/sh\n");
        let bin = scratch.path("bin");
        assert_eq!(codex_on_path(&format!("/nonexistent:{}", bin.display())), Some(codex));
        assert_eq!(codex_on_path("/nonexistent"), None);
    }

    /// `path` (absolute, existing) spelled relative to the working directory.
    fn relative_to_cwd(path: &std::path::Path) -> String {
        let up = "../".repeat(std::env::current_dir().unwrap().components().count() - 1);
        let relative = format!("{up}{}", path.strip_prefix("/").unwrap().display());
        assert!(std::path::Path::new(&relative).exists(), "{relative}");
        relative
    }

    #[test]
    fn codex_on_path_skips_empty_and_relative_dirs() {
        let scratch = Scratch::new("relpath");
        scratch.script("bin/codex", "#!/bin/sh\n");
        let relative = relative_to_cwd(&scratch.path("bin"));
        assert_eq!(codex_on_path(&relative), None);
        assert_eq!(codex_on_path(&format!(":.:{relative}:")), None);
    }

    #[test]
    fn relative_codex_override_is_made_absolute() {
        let scratch = Scratch::new("override");
        let codex = scratch.script("bin/codex", "#!/bin/sh\n");
        let relative = relative_to_cwd(&codex);
        let found = codex_from_override(&relative).unwrap();
        assert!(found.path.is_absolute(), "{}", found.path.display());
        assert_eq!(std::fs::canonicalize(&found.path).unwrap(), std::fs::canonicalize(&codex).unwrap());
        assert_eq!(found.child_path, None);
        // An absolute override is kept as it is.
        assert_eq!(codex_from_override(codex.to_str().unwrap()).unwrap().path, codex);
    }

    #[test]
    fn codex_override_that_is_not_executable_is_missing() {
        let scratch = Scratch::new("overridebad");
        let not_exe = scratch.path("codex");
        std::fs::write(&not_exe, "").unwrap();
        for value in [not_exe.to_str().unwrap(), "/nonexistent/codex", "nonexistent/codex", ""] {
            let e = codex_from_override(value).err().unwrap();
            assert_eq!(e.code, ErrorCode::Missing, "{value:?}");
        }
    }

    // --- the codex lookup's deadline ---

    fn codex_at(path: &str) -> Result<CodexBin, ProbeError> {
        Ok(CodexBin { path: path.into(), child_path: None })
    }

    #[test]
    fn a_stalled_lookup_times_out_by_its_deadline() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        // The lookup blocks until `release` is dropped, as a stat on a hung mount blocks.
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let budget = Duration::from_millis(300);
        let (result, elapsed) = promptly(move || {
            let start = Instant::now();
            let result = lookup_until(&BUSY, start + budget, move || {
                let _ = stalled.recv();
                codex_at("/bin/true")
            });
            (result, start.elapsed())
        });
        assert_eq!(result.err().expect("a stalled lookup finds nothing").code, ErrorCode::Timeout);
        assert!(elapsed >= budget && elapsed < budget + Duration::from_millis(500), "took {elapsed:?}");
        drop(release);
        assert!(wait_until(100, || !BUSY.load(Ordering::Acquire)), "the stalled lookup never let go");
    }

    #[test]
    fn a_stuck_lookup_holds_off_the_next_until_it_ends() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            lookup_until(&BUSY, Instant::now() + Duration::from_secs(60), move || {
                let _ = entered_tx.send(());
                let _ = stalled.recv();
                codex_at("/bin/true")
            })
        });
        entered.recv_timeout(Duration::from_secs(5)).expect("the first lookup never started");

        // While it is stuck, the next lookup fails at once and runs nothing.
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let result = lookup_until(&BUSY, start + Duration::from_secs(60), {
            let ran = ran.clone();
            move || {
                ran.store(true, Ordering::SeqCst);
                codex_at("/bin/true")
            }
        });
        let e = result.err().expect("refused while the first is stuck");
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::Failed, "an earlier codex lookup is stuck"));
        assert!(start.elapsed() < Duration::from_secs(1), "took {:?}", start.elapsed());
        assert!(!ran.load(Ordering::SeqCst), "a refused lookup ran");

        // Once it answers, the slot is already free: the next lookup runs at once.
        drop(release);
        assert_eq!(first.join().unwrap().unwrap().path, std::path::Path::new("/bin/true"));
        assert!(!BUSY.load(Ordering::Acquire), "the slot outlived the answer");
        let found = lookup_until(&BUSY, Instant::now() + Duration::from_secs(60), || codex_at("/bin/sh"));
        assert_eq!(found.unwrap().path, std::path::Path::new("/bin/sh"));
    }

    #[test]
    fn a_lookup_past_its_deadline_runs_nothing() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let ran = std::sync::Arc::new(AtomicBool::new(false));
        let result = lookup_until(&BUSY, Instant::now(), {
            let ran = ran.clone();
            move || {
                ran.store(true, Ordering::SeqCst);
                codex_at("/bin/true")
            }
        });
        assert_eq!(result.err().expect("past its deadline").code, ErrorCode::Timeout);
        assert!(wait_until(100, || !BUSY.load(Ordering::Acquire)), "the helper never let go");
        assert!(!ran.load(Ordering::SeqCst), "the lookup ran past its deadline");
    }

    #[test]
    fn a_lookup_that_panics_fails_and_lets_the_next_one_run() {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let result = promptly(|| lookup_until(&BUSY, Instant::now() + Duration::from_secs(60), || panic!("lookup")));
        let e = result.err().expect("a panicked lookup finds nothing");
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::Failed, "codex lookup failed"));
        assert!(!BUSY.load(Ordering::Acquire), "the slot outlived the answer");
        assert!(lookup_until(&BUSY, Instant::now() + Duration::from_secs(60), || codex_at("/bin/sh")).is_ok());
    }

    #[test]
    fn find_codex_fails_at_once_while_an_earlier_lookup_is_stuck() {
        // No other test looks codex up through LOOKING_UP.
        assert!(!LOOKING_UP.swap(true, Ordering::AcqRel), "a lookup is running");
        let start = Instant::now();
        let result = find_codex(start + Duration::from_secs(60));
        let elapsed = start.elapsed();
        LOOKING_UP.store(false, Ordering::Release);
        let e = result.err().expect("refused while the earlier lookup is stuck");
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::Failed, "an earlier codex lookup is stuck"));
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }

    #[test]
    fn login_output_after_marker_runs_codex_with_the_login_path() {
        let scratch = Scratch::new("loginmarker");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        let stdout = format!("welcome!\n{LOGIN_MARKER}\n/a/bin:/b/bin\n{}\n", codex.display());
        let found = codex_from_login_output(stdout.as_bytes(), Some("/usr/bin".into())).unwrap();
        assert_eq!(found.path, codex);
        assert_eq!(found.child_path.unwrap(), "/a/bin:/b/bin");
    }

    #[test]
    fn login_output_uses_only_what_follows_the_last_marker() {
        let scratch = Scratch::new("loginlast");
        let old = scratch.script("old/codex", "#!/bin/sh\n");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        // Login-config noise that looks like our own output comes first.
        let stdout =
            format!("{LOGIN_MARKER}\n/noise/bin\n{}\n{LOGIN_MARKER}\n/login/bin\n{}\n", old.display(), codex.display());
        let found = codex_from_login_output(stdout.as_bytes(), None).unwrap();
        assert_eq!(found.path, codex);
        assert_eq!(found.child_path.unwrap(), "/login/bin");
    }

    #[test]
    fn login_output_with_empty_path_puts_codex_dir_first() {
        let scratch = Scratch::new("loginempty");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        let stdout = format!("{LOGIN_MARKER}\n\n{}\n", codex.display());
        let found = codex_from_login_output(stdout.as_bytes(), Some("/usr/bin".into())).unwrap();
        assert_eq!(found.path, codex);
        assert_eq!(found.child_path.unwrap(), format!("{}:/usr/bin", scratch.0.display()).as_str());
    }

    #[test]
    fn login_output_with_marker_but_no_codex_gives_none() {
        let scratch = Scratch::new("loginnocodex");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        // An executable printed before the marker is login-config noise.
        let stdout = format!("{}\n{LOGIN_MARKER}\n/usr/bin:/bin\n", codex.display());
        assert!(codex_from_login_output(stdout.as_bytes(), None).is_none());
        assert!(codex_from_login_output(format!("{LOGIN_MARKER}\n").as_bytes(), None).is_none());
    }

    #[test]
    fn response_result_is_the_result_the_error_or_failed() {
        let e = response_result(&serde_json::json!({"id": 1})).err().unwrap();
        assert_eq!(e.code, ErrorCode::Failed);
        let ok = response_result(&serde_json::json!({"id": 1, "result": {"rateLimits": {}}})).unwrap();
        assert_eq!(ok, serde_json::json!({"rateLimits": {}}));
        let e = response_result(&serde_json::json!({"id": 1, "error": {"message": "Not logged in"}})).err().unwrap();
        assert_eq!(e.code, ErrorCode::NotSignedIn);
    }

    #[test]
    fn rpc_error_reads_codex_sign_in_errors_as_not_signed_in() {
        for message in [
            "codex account authentication required to read rate limits",
            "chatgpt authentication required to read rate limits",
        ] {
            let e = rpc_error(&serde_json::json!({"code": -32600, "message": message}));
            assert_eq!(e.code, ErrorCode::NotSignedIn, "{message}");
        }
    }

    #[test]
    fn rpc_error_classifies_the_message() {
        let e = rpc_error(&serde_json::json!({"code": -32600, "message": "Not logged in"}));
        assert_eq!((e.code, e.detail.as_str()), (ErrorCode::NotSignedIn, "Not logged in"));
        let e = rpc_error(&serde_json::json!({"code": -32603, "message": "failed to assign thread"}));
        assert_eq!(e.code, ErrorCode::Failed);
    }

    #[test]
    fn rpc_error_without_message_is_failed_whatever_its_keys() {
        let err = serde_json::json!({"code": -32603, "data": {"authMode": "chatgpt"}});
        let e = rpc_error(&err);
        assert_eq!(e.code, ErrorCode::Failed);
        assert_eq!(e.detail, err.to_string());
    }

    #[test]
    fn login_output_gives_last_executable_path_with_its_dir_on_path() {
        let scratch = Scratch::new("loginout");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        let stdout = format!("welcome!\n{LOGIN_MARKER}\n\n{}\nrelative/codex\n/nonexistent/codex\n", codex.display());
        let found = codex_from_login_output(stdout.as_bytes(), Some("/usr/bin".into())).unwrap();
        assert_eq!(found.path, codex);
        assert_eq!(found.child_path.unwrap(), format!("{}:/usr/bin", scratch.0.display()).as_str());
    }

    #[test]
    fn login_output_without_marker_gives_none_whatever_it_prints() {
        let scratch = Scratch::new("loginnomarker");
        let codex = scratch.script("codex", "#!/bin/sh\n");
        // Our command never ran: an executable path here is the login
        // config's output, not the lookup's answer.
        for stdout in [format!("{}\n", codex.display()), format!("welcome\n/usr/bin:/bin\n{}\n", codex.display())] {
            assert!(codex_from_login_output(stdout.as_bytes(), Some("/usr/bin".into())).is_none(), "{stdout}");
        }
    }

    #[test]
    fn login_output_without_an_executable_path_gives_none() {
        let scratch = Scratch::new("loginnone");
        let not_exe = scratch.path("codex");
        std::fs::write(&not_exe, "").unwrap();
        let stdout = format!("{LOGIN_MARKER}\n/usr/bin\n{}\nrelative/codex\n/nonexistent/codex\n", not_exe.display());
        assert!(codex_from_login_output(stdout.as_bytes(), None).is_none());
        assert!(codex_from_login_output(b"", None).is_none());
    }

    /// The PATH app_server_command sets with our PATH `ours`: None if the
    /// child inherits ours.
    fn path_env(codex: &CodexBin, ours: &str) -> Option<Option<std::ffi::OsString>> {
        app_server_command(codex, Some(ours.as_ref()))
            .get_envs()
            .find(|(k, _)| *k == "PATH")
            .map(|(_, v)| v.map(std::ffi::OsStr::to_owned))
    }

    #[test]
    fn app_server_command_sets_path_only_when_needed() {
        let plain = CodexBin { path: "/usr/bin/codex".into(), child_path: None };
        assert_eq!(path_env(&plain, "/usr/bin:/bin"), None);
        let shell = CodexBin { path: "/n/bin/codex".into(), child_path: Some("/n/bin:/usr/bin".into()) };
        assert_eq!(path_env(&shell, "/usr/bin:/bin"), Some(Some("/n/bin:/usr/bin".into())));
        let cmd = app_server_command(&shell, Some("/usr/bin:/bin".as_ref()));
        assert_eq!(cmd.get_program(), "/n/bin/codex");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["app-server"]);
    }

    #[test]
    fn app_server_command_runs_in_root() {
        for child_path in [None, Some("/n/bin:/usr/bin".into())] {
            let codex = CodexBin { path: "/n/bin/codex".into(), child_path };
            assert_eq!(app_server_command(&codex, None).get_current_dir(), Some(std::path::Path::new("/")));
        }
    }

    #[test]
    fn app_server_command_drops_empty_and_relative_path_entries() {
        let plain = CodexBin { path: "/usr/bin/codex".into(), child_path: None };
        assert_eq!(path_env(&plain, ".::tmp/bin:/usr/bin:"), Some(Some("/usr/bin".into())));
        let shell = CodexBin { path: "/n/bin/codex".into(), child_path: Some(":/n/bin:tmp/bin:.:/usr/bin".into()) };
        assert_eq!(path_env(&shell, "/usr/bin"), Some(Some("/n/bin:/usr/bin".into())));
        let relative = CodexBin { path: "/n/bin/codex".into(), child_path: Some("tmp/bin:".into()) };
        assert_eq!(path_env(&relative, "/usr/bin"), Some(Some(limits_plugin::FALLBACK_PATH.into())));
    }

    /// `path` (absolute) spelled relative to `/`, where the children run.
    fn relative_to_root(path: &std::path::Path) -> String {
        path.strip_prefix("/").unwrap().display().to_string()
    }

    /// What `codex app-server` as app_server_command starts it prints, by 5 s.
    fn run_app_server(codex: &CodexBin, ours: &str) -> Vec<u8> {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let mut command = app_server_command(codex, Some(ours.as_ref()));
        run_bounded(&mut command, Instant::now() + Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn app_server_cannot_run_a_program_found_only_through_a_relative_path_entry() {
        let scratch = Scratch::new("relshim");
        let shim = scratch.script("npmg/codex", "#!/usr/bin/env fakenode\n");
        scratch.script("node/fakenode", "#!/bin/sh\necho ran-by-fakenode\n");
        let node = scratch.path("node");
        // From `/`, where the child runs, this names the node dir, as `tmp/bin`
        // names `/tmp/bin`.
        let relative = format!("{}:/usr/bin:/bin", relative_to_root(&node));
        let absolute = format!("{}:/usr/bin:/bin", node.display());
        let login = |path: &str| CodexBin { path: shim.clone(), child_path: Some(path.into()) };
        let plain = CodexBin { path: shim.clone(), child_path: None };
        // The shim finds fakenode through an absolute entry of the login PATH,
        // but not through the relative one.
        assert_eq!(run_app_server(&login(&absolute), "/usr/bin:/bin"), b"ran-by-fakenode\n");
        assert_eq!(run_app_server(&login(&relative), "/usr/bin:/bin"), b"");
        // The same with ours. It gets a trailing empty entry so that PATH is
        // set, not left to inherit the test's own.
        assert_eq!(run_app_server(&plain, &format!("{absolute}:")), b"ran-by-fakenode\n");
        assert_eq!(run_app_server(&plain, &relative), b"");
    }

    #[test]
    fn login_shell_cannot_run_a_program_found_only_through_a_relative_path_entry() {
        let scratch = Scratch::new("relshell");
        scratch.script("node/fakenode", "#!/bin/sh\necho ran-by-fakenode\n");
        let node = scratch.path("node");
        let shell = scratch.shell("printf '%s\\n' \"$PATH\"; fakenode || echo not-found");
        let run = |ours: &str| {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            login_shell_lookup(shell.as_os_str(), Some(ours.as_ref()), Instant::now() + Duration::from_secs(5))
                .unwrap()
                .stdout
        };
        let relative = format!(".::{}:/usr/bin:/bin:", relative_to_root(&node));
        assert_eq!(run(&relative), b"/usr/bin:/bin\nnot-found\n");
        // Found through an absolute entry. A trailing empty entry, so that PATH
        // is set, not left to inherit the test's own.
        let absolute = format!("{}:/usr/bin:/bin", node.display());
        assert_eq!(run(&format!("{absolute}:")), format!("{absolute}\nran-by-fakenode\n").as_bytes());
    }

    // --- kill_tree ---

    /// `kill_tree(child, deadline)`, and how the child ended, whether
    /// kill_tree reaped it or, the child taking longer than REAP_WAIT to exit
    /// (a busy machine), left it to a reaper thread. The reap is held until the
    /// status has been read from the exited child (`observe_exit`), so
    /// neither reap can take it first; the status kill_tree returns, if any,
    /// must be that one. A child that exited well inside REAP_WAIT before
    /// kill_tree returned (as the observer saw it: seen late, it only counts
    /// as later) must have been reaped by kill_tree itself.
    fn kill_tree_status(child: RegisteredChild, deadline: Instant) -> ExitStatus {
        let (returned, observed, exited_at, returned_at) = kill_tree_and_status(child, deadline);
        if returned.is_none() {
            let early = returned_at.saturating_duration_since(exited_at);
            assert!(
                early < REAP_WAIT / 2,
                "left a child that exited {early:?} before kill_tree returned to a reaper thread"
            );
        }
        observed
    }

    /// `kill_tree_status` without the check that a child exiting in time was
    /// reaped by kill_tree, with what kill_tree returned, when the observer
    /// saw the child exit and when kill_tree returned.
    fn kill_tree_and_status(
        child: RegisteredChild,
        deadline: Instant,
    ) -> (Option<ExitStatus>, ExitStatus, Instant, Instant) {
        let pid = child.id() as libc::pid_t;
        assert!(pid > 1, "bad pid {pid}");
        let exit = observe_exit(move || Some(pid), child.hold_reap());
        let start = Instant::now();
        let returned = kill_tree(child, deadline);
        let returned_at = Instant::now();
        let elapsed = returned_at - start;
        // A child that never exits fails the test instead of hanging it; the
        // observer keeps its reap held until the child does exit.
        let (observed, exited_at) = exit
            .recv_timeout(Duration::from_secs(10))
            .expect("the child never exited")
            .expect("the child could not be waited on");
        match returned {
            Some(returned) => assert_eq!(returned, observed, "kill_tree returned another status"),
            None => assert!(elapsed >= REAP_WAIT, "left the reap to a reaper thread after {elapsed:?}"),
        }
        (returned, observed, exited_at, returned_at)
    }

    /// `script` run by /bin/sh in a registry of its own: a child a test leaves
    /// to a reaper thread doesn't refuse /bin/sh to other tests.
    fn spawn_group(script: &str) -> RegisteredChild {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        isolated_children()
            .spawn(
                Command::new("/bin/sh").args(["-c", script]).stdin(Stdio::piped()).stdout(Stdio::null()),
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap()
    }

    #[test]
    fn kill_tree_kills_a_group_member_that_ignores_sigterm() {
        let scratch = Scratch::new("killtree");
        let pidfile = scratch.path("pid");
        // The leader dies on SIGTERM; the background holder ignores it.
        let child =
            spawn_group(&format!("sh -c 'trap \"\" TERM; echo $$ > {}; exec sleep 30' &\nsleep 30", pidfile.display()));
        assert!(wait_until(40, || std::fs::read_to_string(&pidfile).is_ok_and(|s| s.ends_with('\n'))));
        let holder = read_pid(&pidfile);
        let start = Instant::now();
        kill_tree(child, start + Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_secs(3), "took {:?}", start.elapsed());
        assert!(is_gone(holder), "holder {holder} survived kill_tree");
    }

    #[test]
    fn kill_tree_kills_a_leader_that_ignores_sigterm() {
        use std::os::unix::process::ExitStatusExt;
        let scratch = Scratch::new("killleader");
        let child = spawn_sigterm_ignoring_group(&scratch);
        let start = Instant::now();
        let status = kill_tree_status(child, start + Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_secs(3), "took {:?}", start.elapsed());
        // SIGTERM was ignored, so only the SIGKILL can have ended it.
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn kill_tree_on_an_exited_child_returns_promptly() {
        let child = spawn_group("exit 0");
        assert!(wait_until(40, || child.has_exited().unwrap_or(false)));
        let start = Instant::now();
        kill_tree(child, start + Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());
    }

    /// A child whose shell ignores SIGTERM, as `spawn_group` started it, once
    /// its trap is in place.
    fn spawn_sigterm_ignoring_group(scratch: &Scratch) -> RegisteredChild {
        let ready = scratch.path("ready");
        let child = spawn_group(&format!("trap '' TERM\ntouch {}\nsleep 30", ready.display()));
        assert!(wait_until(40, || ready.exists()), "the shell never installed its trap");
        child
    }

    #[test]
    fn kill_tree_at_its_deadline_kills_at_once() {
        use std::os::unix::process::ExitStatusExt;
        let scratch = Scratch::new("killnow");
        let child = spawn_sigterm_ignoring_group(&scratch);
        let start = Instant::now();
        let status = kill_tree_status(child, start);
        // The SIGTERM grace alone would take a second.
        assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn kill_tree_past_its_deadline_kills_at_once() {
        use std::os::unix::process::ExitStatusExt;
        let scratch = Scratch::new("killlate");
        let child = spawn_sigterm_ignoring_group(&scratch);
        let start = Instant::now();
        let status =
            kill_tree_status(child, start.checked_sub(Duration::from_secs(5)).expect("the clock started 5 s ago"));
        assert!(start.elapsed() < Duration::from_millis(500), "took {:?}", start.elapsed());
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn kill_tree_ends_the_sigterm_grace_at_the_deadline() {
        use std::os::unix::process::ExitStatusExt;
        let scratch = Scratch::new("killnear");
        let child = spawn_sigterm_ignoring_group(&scratch);
        let start = Instant::now();
        let grace = Duration::from_millis(300);
        let status = kill_tree_status(child, start + grace);
        let elapsed = start.elapsed();
        assert!(elapsed >= grace, "cut the grace short, after {elapsed:?}");
        assert!(elapsed < grace + Duration::from_millis(500), "took {elapsed:?}");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    /// A leader SIGKILL can't end (held as if in uninterruptible sleep) holds
    /// kill_tree only REAP_WAIT past the kill. Its group stays in CHILDREN for
    /// a quit to kill until a reaper thread reaps it.
    #[test]
    fn kill_tree_returns_when_the_leader_cannot_be_reaped() {
        // A program of its own: while its leader is stuck, CHILDREN refuses
        // that program, here to no other test.
        let scratch = Scratch::new("killstuck");
        let sh = scratch.path("sh");
        std::os::unix::fs::symlink("/bin/sh", &sh).unwrap();
        let child = {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            CHILDREN
                .spawn(
                    Command::new(&sh)
                        .args(["-c", "sleep 30"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::null())
                        .process_group(0),
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap()
        };
        let pid = child.id();
        let release = CHILDREN.hold_reap(pid);
        // On another thread: a reap that blocks fails the test instead of
        // hanging it, and the release, dropped as the test unwinds, frees it.
        let (status, elapsed) = promptly(move || {
            let start = Instant::now();
            (kill_tree(child, start), start.elapsed())
        });
        // Checked before the release, asserted after: a failed check must not
        // leave the reaper waiting.
        let recorded = CHILDREN.contains(pid);
        // Exited, however long a busy machine takes SIGKILL to end it, and
        // still unreaped while held.
        let unreaped = wait_until(200, || is_our_zombie(pid as libc::pid_t));
        drop(release);
        assert_eq!(status, None, "a held leader was reaped");
        assert!(elapsed >= REAP_WAIT, "gave up after {elapsed:?}");
        assert!(elapsed < REAP_WAIT + Duration::from_millis(500), "took {elapsed:?}");
        assert!(recorded, "{pid} was forgotten before it was reaped");
        assert!(unreaped, "{pid} was reaped while held, or never killed");
        assert!(wait_until(40, || !CHILDREN.contains(pid)), "{pid} is still in CHILDREN once released");
        assert!(wait_until(40, || !is_our_zombie(pid as libc::pid_t)), "the reaper never reaped {pid}");
    }

    #[test]
    fn kill_tree_before_its_deadline_lets_the_child_exit_on_sigterm() {
        let scratch = Scratch::new("killterm");
        let ready = scratch.path("ready");
        // The shell takes a while to exit on SIGTERM: a SIGKILL sent without
        // the grace would cut its trap short.
        let child = spawn_group(&format!("trap 'sleep 0.2; exit 3' TERM\ntouch {}\nsleep 30 &\nwait", ready.display()));
        assert!(wait_until(40, || ready.exists()), "the shell never installed its trap");
        let status = kill_tree_status(child, Instant::now() + Duration::from_secs(10));
        assert_eq!(status.code(), Some(3), "the SIGTERM trap did not finish");
    }

    #[test]
    fn unreaped_exit_status_reads_how_a_child_ended_without_reaping_it() {
        use std::os::unix::process::ExitStatusExt;
        let spawn = |script| {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            Command::new("/bin/sh").args(["-c", script]).current_dir("/").stdout(Stdio::null()).spawn().unwrap()
        };
        let (mut killed, mut exited) = (spawn("exec sleep 30"), spawn("exit 3"));
        let (killed_pid, exited_pid) = (killed.id() as libc::pid_t, exited.id() as libc::pid_t);
        assert!(killed_pid > 1 && exited_pid > 1, "bad pids {killed_pid}, {exited_pid}");
        let running = unreaped_exit_status(killed_pid);
        // SAFETY: kill only sends a signal. `killed_pid` is our child, which
        // only the wait below reaps, so the id is still its own.
        unsafe {
            libc::kill(killed_pid, libc::SIGKILL);
        }
        let mut statuses = [None, None];
        for (status, pid) in statuses.iter_mut().zip([killed_pid, exited_pid]) {
            assert!(
                wait_until(200, || {
                    *status = unreaped_exit_status(pid);
                    status.is_some()
                }),
                "{pid} never exited"
            );
        }
        let unreaped = [is_our_zombie(killed_pid), is_our_zombie(exited_pid)];
        let waited = [killed.wait().unwrap(), exited.wait().unwrap()];
        let after = [unreaped_exit_status(killed_pid), unreaped_exit_status(exited_pid)];
        assert_eq!(running, None, "read a status while the child ran");
        assert_eq!(statuses[0].and_then(|s| s.signal()), Some(libc::SIGKILL));
        assert_eq!(statuses[1].and_then(|s| s.code()), Some(3));
        assert_eq!(unreaped, [true, true], "reading the status reaped the child");
        assert_eq!(statuses, waited.map(Some), "the status read is not the one wait reports");
        assert_eq!(after, [None, None], "read a status once the child was reaped");
    }

    /// The status of a child kill_tree leaves to a reaper thread is still
    /// read, and only then is the child reaped. Its pid is held twice, by
    /// this test and by kill_tree_and_status: `is_held` holds it while either
    /// hold is live, and the reaper, which drops released holds first, waits
    /// for this test's.
    #[test]
    fn kill_tree_status_reads_a_child_left_to_a_reaper_thread() {
        use std::os::unix::process::ExitStatusExt;
        let scratch = Scratch::new("killreaper");
        let child = spawn_sigterm_ignoring_group(&scratch);
        let pid = child.id();
        // Kept past kill_tree, unlike kill_tree_and_status's own hold, so the
        // reap is left to a reaper thread.
        let release = child.hold_reap();
        // On another thread: a reap that blocks fails the test instead of
        // hanging it, and the release, dropped as the test unwinds, frees it.
        let (returned, status, _, _) = promptly(move || kill_tree_and_status(child, Instant::now()));
        drop(release);
        assert_eq!(returned, None, "a held child was reaped");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(wait_until(40, || !is_our_zombie(pid as libc::pid_t)), "the reaper never reaped {pid}");
    }

    // --- read_rate_limits against a fake app server ---

    const INIT_REPLY: &str = r#"{"id":0,"result":{}}"#;
    const LIMITS_REPLY: &str = r#"{"id":1,"result":{"rateLimits":{"primary":{"windowDurationMins":300,"usedPercent":5,"resetsAt":1800000000}}}}"#;

    /// `read_rate_limits` with the `/bin/sh` script `body` as `codex
    /// app-server`; `$INIT` and `$LIMITS` in it hold the two replies.
    fn rate_limits_from(scratch: &Scratch, body: &str, budget: Duration) -> (ProbeResult, Duration) {
        let codex =
            scratch.script("codex", &format!("#!/bin/sh\nINIT='{INIT_REPLY}'\nLIMITS='{LIMITS_REPLY}'\n{body}\n"));
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let result = read_rate_limits(&CodexBin { path: codex, child_path: None }, start + budget);
        (result, start.elapsed())
    }

    fn expect_ok(result: ProbeResult) -> FetchOk {
        match result {
            Ok(d) => d,
            Err(e) => panic!("expected rate limits, got {e:?}"),
        }
    }

    fn expect_err(result: ProbeResult) -> ProbeError {
        result.err().expect("expected an error, got rate limits")
    }

    #[test]
    fn app_server_replies_are_read_past_noise_and_split_writes() {
        let scratch = Scratch::new("rpcok");
        // Startup noise, a notification first, the init reply in two writes,
        // and a notification sharing a write with the limits reply.
        let (result, elapsed) = rate_limits_from(
            &scratch,
            "echo starting up\nread line\necho '{\"method\":\"remoteControl/status/changed\",\"params\":{}}'\n\
             printf '%s' '{\"id\":0,'\nsleep 0.1\necho '\"result\":{}}'\nread line\nread line\n\
             printf '%s\\n%s\\n' '{\"method\":\"account/updated\",\"params\":{}}' \"$LIMITS\"\nsleep 30",
            Duration::from_secs(10),
        );
        let d = expect_ok(result);
        assert_eq!(d.windows.len(), 1);
        assert_eq!((&*d.windows[0].label, d.windows[0].used_percent), ("5h", 5.0));
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn last_reply_without_newline_is_read_at_exit() {
        let scratch = Scratch::new("rpceof");
        let (result, _) = rate_limits_from(
            &scratch,
            "read line\necho \"$INIT\"\nread line\nread line\nprintf '%s' \"$LIMITS\"",
            Duration::from_secs(10),
        );
        expect_ok(result);
    }

    #[test]
    fn app_server_runs_in_root() {
        let scratch = Scratch::new("rpccwd");
        let (result, _) = rate_limits_from(
            &scratch,
            "[ \"$(pwd)\" = / ] || exit 1\nread line\necho \"$INIT\"\nread line\nread line\necho \"$LIMITS\"",
            Duration::from_secs(10),
        );
        expect_ok(result);
    }

    #[test]
    fn app_server_that_exits_without_answering_fails_at_once() {
        let scratch = Scratch::new("rpcexit");
        let (result, elapsed) = rate_limits_from(&scratch, "read line\nexit 0", Duration::from_secs(10));
        let err = expect_err(result);
        assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    /// `read_rate_limits` against a server that starts `sleep 30` in the
    /// background, holding its stdout, then runs `body`; checks that it took
    /// under 3 s and that the holder is gone afterwards. The budget is far past
    /// that bound: waiting for stdout to close would take all of it.
    fn rate_limits_with_holder(test: &str, body: &str) -> ProbeResult {
        let scratch = Scratch::new(test);
        let pidfile = scratch.path("pid");
        let (result, elapsed) = rate_limits_from(
            &scratch,
            &format!("sleep 30 &\necho $! > {}\n{body}", pidfile.display()),
            Duration::from_secs(20),
        );
        let holder = read_pid(&pidfile);
        let gone = is_gone(holder);
        if !gone {
            // SAFETY: plain signal to the test's own background sleep.
            unsafe {
                libc::kill(holder, libc::SIGKILL);
            }
        }
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert!(gone, "the background holder outlived the probe");
        result
    }

    #[test]
    fn app_server_that_exits_before_initialize_reply_fails_despite_a_stdout_holder() {
        let result = rate_limits_with_holder("rpcexitinit", "read line\nexit 0");
        let err = expect_err(result);
        assert_eq!((err.code, err.detail.as_str()), (ErrorCode::Failed, "codex app-server exited"), "{err:?}");
    }

    #[test]
    fn app_server_that_exits_before_rate_limits_reply_fails_despite_a_stdout_holder() {
        let result =
            rate_limits_with_holder("rpcexitlimits", "read line\necho \"$INIT\"\nread line\nread line\nexit 0");
        let err = expect_err(result);
        assert_eq!((err.code, err.detail.as_str()), (ErrorCode::Failed, "codex app-server exited"), "{err:?}");
    }

    #[test]
    fn reply_written_just_before_exit_is_used_despite_a_stdout_holder() {
        let result = rate_limits_with_holder(
            "rpcexitreply",
            "read line\necho \"$INIT\"\nread line\nread line\necho \"$LIMITS\"\nexit 0",
        );
        expect_ok(result);
    }

    #[test]
    fn reply_without_newline_before_exit_is_used_despite_a_stdout_holder() {
        // Only the server's exit ends this line: stdout stays open.
        let result = rate_limits_with_holder(
            "rpcexitnonl",
            "read line\necho \"$INIT\"\nread line\nread line\nprintf '%s' \"$LIMITS\"\nexit 0",
        );
        expect_ok(result);
    }

    #[test]
    fn partial_line_before_exit_fails_despite_a_stdout_holder() {
        let result = rate_limits_with_holder("rpcexitpartial", "read line\nprintf '%s' '{\"id\":0,'\nexit 0");
        let err = expect_err(result);
        assert_eq!((err.code, err.detail.as_str()), (ErrorCode::Failed, "codex app-server exited"), "{err:?}");
    }

    /// What `wait_for(0)` gives once the `/bin/sh` app server `body` has
    /// answered the initialize request and exited, with `pending` read
    /// before and the exit grace already passed at the first step, as after
    /// a stall of the probing thread.
    fn reply_after_the_exit_grace(test: &str, body: &str, pending: &[u8]) -> Result<serde_json::Value, ProbeError> {
        let scratch = Scratch::new(test);
        let codex = scratch.script("codex", &format!("#!/bin/sh\n{body}\n"));
        let mut child = {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            CHILDREN
                .spawn(
                    &mut app_server_command(
                        &CodexBin { path: codex, child_path: None },
                        std::env::var_os("PATH").as_deref(),
                    ),
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap()
        };
        let mut rpc = Rpc::spawn(&mut child, Instant::now() + Duration::from_secs(5)).unwrap();
        rpc.send(&serde_json::json!({"method": "initialize", "id": 0})).unwrap();
        let exited = wait_until(40, || child.has_exited().unwrap_or(false));
        rpc.pending = pending.to_vec();
        rpc.deadline = Instant::now();
        let result = if exited { Some(rpc.wait_for(&child, 0)) } else { None };
        drop(rpc);
        kill_tree(child, Instant::now() + Duration::from_secs(10));
        result.expect("the fake app server did not exit")
    }

    #[test]
    fn reply_in_the_pipe_is_read_when_the_exit_grace_has_passed() {
        let result = reply_after_the_exit_grace("rpclapse", &format!("read line\necho '{INIT_REPLY}'\nexit 0"), b"");
        assert_eq!(result.unwrap(), serde_json::json!({}));
    }

    #[test]
    fn partial_line_read_before_the_exit_grace_passed_is_completed() {
        let result =
            reply_after_the_exit_grace("rpclapsepartial", "read line\necho '\"result\":{}}'\nexit 0", br#"{"id":0,"#);
        assert_eq!(result.unwrap(), serde_json::json!({}));
    }

    #[test]
    fn live_app_server_with_a_stdout_holder_still_times_out() {
        let scratch = Scratch::new("rpcsilentholder");
        // The server stays up after reading the request: no exit, no grace.
        let (result, elapsed) =
            rate_limits_from(&scratch, "sleep 30 &\nread line\nsleep 30", Duration::from_millis(1500));
        assert_eq!(expect_err(result).code, ErrorCode::Timeout);
        assert!(elapsed >= Duration::from_millis(1500), "gave up early, after {elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn silent_app_server_times_out_by_the_deadline() {
        let scratch = Scratch::new("rpcsilent");
        let (result, elapsed) = rate_limits_from(&scratch, "sleep 30", Duration::from_secs(1));
        assert_eq!(expect_err(result).code, ErrorCode::Timeout);
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn app_server_that_ignores_sigterm_is_killed_by_the_deadline() {
        let scratch = Scratch::new("rpctermdeadline");
        let (pidfile, jobfile) = (scratch.path("pid"), scratch.path("job"));
        // The server never answers, and neither it nor the background job in
        // its group (which inherits the ignored signal) exits on SIGTERM.
        let budget = Duration::from_millis(1500);
        let (result, elapsed) = rate_limits_from(
            &scratch,
            &format!(
                "trap '' TERM\nsleep 30 &\necho $! > {job}\necho $$ > {pid}\nread line\nsleep 30",
                job = jobfile.display(),
                pid = pidfile.display()
            ),
            budget,
        );
        let (server, job) = (read_pid(&pidfile), read_pid(&jobfile));
        let (server_gone, job_gone) = (is_gone(server), is_gone(job));
        if !job_gone {
            // SAFETY: plain signal to the test's own background sleep.
            unsafe {
                libc::kill(job, libc::SIGKILL);
            }
        }
        assert_eq!(expect_err(result).code, ErrorCode::Timeout);
        assert!(elapsed >= budget, "gave up early, after {elapsed:?}");
        // A SIGTERM grace that ran past the deadline would add a second.
        assert!(elapsed < budget + Duration::from_millis(500), "took {elapsed:?}");
        assert!(server_gone, "app server {server} outlived the probe");
        assert!(job_gone, "background job {job} outlived the probe");
    }

    #[test]
    fn app_server_that_answered_in_time_gets_the_sigterm_grace() {
        let scratch = Scratch::new("rpctermgrace");
        let marker = scratch.path("termed");
        // The server takes a while to exit on SIGTERM: a SIGKILL sent without
        // the grace would cut its trap short.
        let (result, elapsed) = rate_limits_from(
            &scratch,
            &format!(
                "trap 'sleep 0.2; echo > {}; exit 0' TERM\nread line\necho \"$INIT\"\nread line\nread line\n\
                 echo \"$LIMITS\"\nsleep 30 &\nwait",
                marker.display()
            ),
            Duration::from_secs(10),
        );
        expect_ok(result);
        assert!(marker.exists(), "the app server was killed before its SIGTERM trap finished");
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn running_app_server_is_in_children_for_a_quit_to_kill() {
        let scratch = Scratch::new("rpcrecord");
        let pidfile = scratch.path("pid");
        let codex = scratch.script("codex", &format!("#!/bin/sh\necho $$ > {}\nsleep 30", pidfile.display()));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            let deadline = Instant::now() + Duration::from_secs(30);
            let _ = tx.send(read_rate_limits(&CodexBin { path: codex, child_path: None }, deadline));
        });
        assert!(wait_until(40, || std::fs::read_to_string(&pidfile).is_ok_and(|s| s.ends_with('\n'))));
        let pid = read_pid(&pidfile);
        // Checked before the kill, asserted after: a failed check must not
        // leave read_rate_limits holding SCRIPTS for its 30 s. Waited for: the
        // server can write its pid before `spawn`, which records it once
        // exec has returned, gets to run again on a loaded host. It runs
        // until the kill below, so it is recorded while it runs.
        let recorded = wait_until(200, || CHILDREN.contains(pid as u32));
        assert!(pid > 1, "bad pid {pid}");
        // End the app server, as a quit would.
        // SAFETY: killpg only sends a signal. `pid` (the shell, `$$`) leads
        // the group process_group(0) created, and read_rate_limits reaps it
        // only once it has exited (this signal; it never answers before its
        // 30 s deadline), so the id is still its own.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        assert!(recorded, "app server {pid} is not in CHILDREN");
        let result = rx.recv_timeout(Duration::from_secs(10)).expect("read_rate_limits never returned");
        // "codex app-server exited", or "closed its input" if it died before
        // the first request was written.
        assert_eq!(expect_err(result).code, ErrorCode::Failed);
        assert!(!CHILDREN.contains(pid as u32), "app server {pid} is still in CHILDREN once reaped");
        assert!(is_gone(pid), "app server {pid} is still running");
    }

    /// The probe still times out on time when its app server can't be reaped
    /// (issue #35: the Codex row stayed busy for good), and the server's group
    /// stays in CHILDREN until a reaper thread reaps it.
    #[test]
    fn app_server_that_cannot_be_reaped_still_times_out_on_time() {
        let scratch = Scratch::new("rpcstuck");
        let codex = scratch.script("codex", "#!/bin/sh\nsleep 30");
        let budget = Duration::from_millis(1500);
        let (tx, rx) = std::sync::mpsc::channel();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            // The start is taken here, not before the thread runs: how late a
            // busy machine runs it is no part of how long the probe takes.
            let start = Instant::now();
            // Held from its spawn on: a busy machine can pass the deadline,
            // and kill and reap the server, before this test could read its
            // pid.
            let _ = hold_tx.send((hold_next_reap(), start));
            let _ = tx.send(read_rate_limits(&CodexBin { path: codex, child_path: None }, start + budget));
        });
        let ((release, spawned), start) =
            hold_rx.recv_timeout(Duration::from_secs(10)).expect("the probe never started");
        let pid = spawned.recv_timeout(Duration::from_secs(10)).expect("the probe spawned no app server");
        assert!(pid > 1, "bad pid {pid}");
        let result = rx.recv_timeout(budget + REAP_WAIT + Duration::from_secs(3));
        let elapsed = start.elapsed();
        let recorded = CHILDREN.contains(pid as u32);
        // Exited, however long a busy machine takes SIGKILL to end it, and
        // still unreaped while held.
        let unreaped = wait_until(200, || is_our_zombie(pid));
        drop(release);
        let result = result.expect("read_rate_limits never returned");
        assert_eq!(expect_err(result).code, ErrorCode::Timeout);
        assert!(elapsed < budget + REAP_WAIT + Duration::from_secs(1), "took {elapsed:?}");
        assert!(recorded, "app server {pid} was forgotten before it was reaped");
        assert!(unreaped, "app server {pid} was reaped while held, or never killed");
        assert!(
            wait_until(40, || !CHILDREN.contains(pid as u32)),
            "app server {pid} is still in CHILDREN once released"
        );
        assert!(wait_until(40, || !is_our_zombie(pid)), "the reaper never reaped app server {pid}");
    }

    /// Lines in `path`, a file test scripts append their pid to.
    fn runs(path: &std::path::Path) -> Vec<libc::pid_t> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.split_terminator('\n').map(|pid| pid.trim().parse().unwrap()).collect()
    }

    /// How many runs `path` logs besides that of `first`, which SIGKILL at
    /// its deadline can cut off before a loaded host has run it.
    fn runs_besides(path: &std::path::Path, first: libc::pid_t) -> usize {
        runs(path).into_iter().filter(|&pid| pid != first).count()
    }

    /// Issue #40: while an app server SIGKILL couldn't end waits for its
    /// reap, the probe fails at once, as "update failed", without starting
    /// another; another codex still starts, and once the stuck one is reaped,
    /// the next probe starts it again.
    #[test]
    fn app_server_is_not_started_again_while_an_earlier_one_is_stuck() {
        assert_app_server_not_started_again_while_stuck("rpcagain", |_, reap| reap);
    }

    /// The same when the server exits but a process it started can't be ended
    /// (the npm shim's node exits, the native codex under it is stuck).
    #[test]
    fn app_server_is_not_started_again_while_a_process_it_started_is_stuck() {
        assert_app_server_not_started_again_while_stuck("rpcmember", |group, reap| {
            // Its group held instead; the reap, held until then, can go.
            let hold = CHILDREN.hold_group(group);
            drop(reap);
            hold
        });
    }

    /// An app server that starts a process (as the npm shim does), with `hold`
    /// making it stuck once SIGKILL reaches it; the probes as the tests above
    /// describe. `hold` gets the server's pid and the hold on its reap,
    /// placed from its spawn on, and returns the hold to keep. Scratch dirs
    /// are named after `test`.
    fn assert_app_server_not_started_again_while_stuck(
        test: &str,
        hold: impl Fn(u32, std::sync::mpsc::Sender<()>) -> std::sync::mpsc::Sender<()>,
    ) {
        let scratch = Scratch::new(test);
        let log = scratch.path("runs");
        let codex = scratch.script("codex", &format!("#!/bin/sh\necho $$ >> {}\nsleep 30", log.display()));
        let other_log = scratch.path("other-runs");
        let other = scratch.script("other/codex", &format!("#!/bin/sh\necho $$ >> {}\nsleep 30", other_log.display()));
        let probe = |path: &std::path::PathBuf, budget: Duration| {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            let start = Instant::now();
            let result = read_rate_limits(&CodexBin { path: path.clone(), child_path: None }, start + budget);
            (result, start.elapsed())
        };
        let budget = Duration::from_millis(1000);
        let (tx, rx) = std::sync::mpsc::channel();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel();
        let first_codex = codex.clone();
        std::thread::spawn(move || {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            // Held from its spawn on: a busy machine can pass the deadline,
            // and kill and reap the server, before this test could read its
            // pid.
            let _ = hold_tx.send(hold_next_reap());
            let deadline = Instant::now() + budget;
            let _ = tx.send(read_rate_limits(&CodexBin { path: first_codex, child_path: None }, deadline));
        });
        let (reap, spawned) = hold_rx.recv_timeout(Duration::from_secs(10)).expect("the probe never started");
        let pid = spawned.recv_timeout(Duration::from_secs(10)).expect("the probe spawned no app server");
        assert!(pid > 1, "bad pid {pid}");
        let release = hold(pid as u32, reap);
        let first = rx.recv_timeout(budget + REAP_WAIT + Duration::from_secs(3));
        let (second, second_took) = probe(&codex, Duration::from_secs(2));
        let started_while_stuck = runs_besides(&log, pid);
        let (other_result, _) = probe(&other, Duration::from_millis(300));
        drop(release);
        assert_eq!(expect_err(first.expect("read_rate_limits never returned")).code, ErrorCode::Timeout);
        assert_eq!(started_while_stuck, 0, "a second app server was started while the first was stuck");
        let second = expect_err(second);
        assert_eq!((second.code, second.detail.as_str()), (ErrorCode::Failed, "an earlier codex app-server is stuck"));
        assert!(second_took < Duration::from_millis(500), "the refusal took {second_took:?}");
        assert_eq!(expect_err(other_result).code, ErrorCode::Timeout);
        assert_eq!(runs(&other_log).len(), 1, "another codex was not started");
        assert!(
            wait_until(40, || !CHILDREN.contains(pid as u32)),
            "app server {pid} is still in CHILDREN once released"
        );
        let (third, _) = probe(&codex, Duration::from_millis(300));
        assert_eq!(expect_err(third).code, ErrorCode::Timeout);
        assert_eq!(runs_besides(&log, pid), 1, "the app server was not started again once reaped");
    }

    /// The same for the login-shell lookup: while its shell is stuck, the
    /// probe fails (codex may be installed all the same) instead of reporting
    /// codex missing, without starting the shell again.
    #[test]
    fn login_shell_is_not_started_again_while_an_earlier_one_is_stuck() {
        let scratch = Scratch::new("shellagain");
        let log = scratch.path("runs");
        let shell = scratch.shell(&format!("echo $$ >> {}; exec sleep 30", log.display()));
        let found = scratch.script("bin/codex", "#!/bin/sh\n");
        let other = scratch.script(
            "other/shell",
            &format!("#!/bin/sh\nprintf '%s\\n' '{LOGIN_MARKER}' /usr/bin:/bin {}\n", found.display()),
        );
        let lookup = |shell: &std::path::PathBuf, budget: Duration| {
            let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
            let start = Instant::now();
            let result = codex_from_login_shell(shell.as_os_str(), Some("/usr/bin:/bin".into()), start + budget);
            (result, start.elapsed())
        };
        let budget = Duration::from_millis(1000);
        let (tx, rx) = std::sync::mpsc::channel();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel();
        let first_shell = shell.clone();
        std::thread::spawn(move || {
            // Held from its spawn on: a busy machine can pass the deadline,
            // and kill and reap the shell, before this test could read its
            // pid.
            let _ = hold_tx.send(hold_next_reap());
            let _ = tx.send(lookup(&first_shell, budget).0);
        });
        let (release, spawned) = hold_rx.recv_timeout(Duration::from_secs(10)).expect("the lookup never started");
        let pid = spawned.recv_timeout(Duration::from_secs(10)).expect("the lookup spawned no shell");
        assert!(pid > 1, "bad pid {pid}");
        let first = rx.recv_timeout(budget + REAP_WAIT + Duration::from_secs(3));
        let (second, second_took) = lookup(&shell, Duration::from_secs(2));
        let started_while_stuck = runs_besides(&log, pid);
        let (other_result, _) = lookup(&other, Duration::from_secs(5));
        drop(release);
        let first = first.expect("the lookup never returned");
        let first = first.map(|c| c.map(|c| c.path)).expect_err("a shell killed at its bound gave an answer");
        assert_eq!(first.code, ErrorCode::Timeout, "killed at its bound: {first:?}");
        assert_eq!(started_while_stuck, 0, "a second shell was started while the first was stuck");
        let second = second.map(|c| c.map(|c| c.path)).expect_err("the stuck shell's lookup did not fail");
        assert_eq!((second.code, second.detail.as_str()), (ErrorCode::Failed, "an earlier login shell is stuck"));
        assert!(second_took < Duration::from_millis(500), "the refusal took {second_took:?}");
        let other_codex = other_result.expect("another shell was held up").expect("another shell found no codex");
        assert_eq!(other_codex.path, found);
        assert_eq!(other_codex.child_path.as_deref(), Some("/usr/bin:/bin".as_ref()));
        assert!(wait_until(40, || !CHILDREN.contains(pid as u32)), "shell {pid} is still in CHILDREN once released");
        let (third, _) = lookup(&shell, Duration::from_millis(300));
        assert_eq!(third.map(|c| c.map(|c| c.path)).map_err(|e| e.code).expect_err("no timeout"), ErrorCode::Timeout);
        assert_eq!(runs_besides(&log, pid), 1, "the shell was not started again once reaped");
    }

    /// What codex_from_login_shell finds through `shell` with `budget`, as a
    /// path, and how long it took.
    fn login_codex(
        shell: &std::path::Path,
        budget: Duration,
    ) -> (Result<Option<std::path::PathBuf>, ProbeError>, Duration) {
        let _forking = SCRIPTS.read().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let found = codex_from_login_shell(shell.as_os_str(), Some("/usr/bin:/bin".into()), start + budget);
        (found.map(|c| c.map(|c| c.path)), start.elapsed())
    }

    /// A login shell cut off at its bound before it named codex (a slow login
    /// config) times out rather than reporting codex missing: codex may be
    /// installed all the same. Whether it printed nothing, only the login
    /// config's output, our marker and PATH but not yet the answer, closed
    /// its stdout, or left a job running in its group.
    #[test]
    fn login_shell_cut_off_at_its_bound_times_out_instead_of_missing() {
        let budget = Duration::from_millis(500);
        for body in [
            "sleep 30".to_owned(),
            "echo welcome\nsleep 30".to_owned(),
            format!("printf '%s\\n' '{LOGIN_MARKER}' /usr/bin:/bin\nsleep 30"),
            "exec >/dev/null\nsleep 30".to_owned(),
            "sleep 30 &\nwait".to_owned(),
        ] {
            let scratch = Scratch::new("shellcut");
            let (found, elapsed) = login_codex(&scratch.shell(&body), budget);
            let Err(e) = found else { panic!("{body:?}: gave an answer: {found:?}") };
            assert_eq!((e.code, e.detail.as_str()), (ErrorCode::Timeout, "login shell lookup timed out"), "{body:?}");
            assert!(elapsed >= budget, "{body:?}: returned after {elapsed:?}");
            assert!(elapsed < budget + REAP_WAIT + Duration::from_secs(1), "{body:?}: took {elapsed:?}");
        }
    }

    /// With no time left, the lookup reads nothing and times out.
    #[test]
    fn login_shell_with_no_time_left_times_out() {
        let scratch = Scratch::new("shellnotime");
        let codex = scratch.script("bin/codex", "#!/bin/sh\n");
        let shell = scratch.shell(&format!("printf '%s\\n' '{LOGIN_MARKER}' /usr/bin:/bin {}", codex.display()));
        let (found, _) = login_codex(&shell, Duration::ZERO);
        assert_eq!(found.map_err(|e| e.code), Err(ErrorCode::Timeout));
    }

    /// A login shell that finishes in time without naming codex still means
    /// codex is missing: no marker (the login config exec'd another shell, or
    /// it failed), or the marker but no codex after it.
    #[test]
    fn login_shell_that_finishes_without_codex_is_still_missing() {
        for body in [
            "exit 0".to_owned(),
            "exit 1".to_owned(),
            "echo welcome".to_owned(),
            "echo /bin/sh".to_owned(),
            "exec >/dev/null\nexit 0".to_owned(),
            format!("printf '%s\\n' '{LOGIN_MARKER}' /usr/bin:/bin"),
            "sleep 30 &\necho welcome".to_owned(),
        ] {
            let scratch = Scratch::new("shellnocodex");
            let (found, elapsed) = login_codex(&scratch.shell(&body), Duration::from_secs(5));
            assert!(matches!(found, Ok(None)), "{body:?}: {found:?}");
            assert!(elapsed < Duration::from_secs(2), "{body:?}: took {elapsed:?}");
        }
        // A shell that can't be started too.
        let (found, _) = login_codex(std::path::Path::new("/nonexistent/shell"), Duration::from_secs(5));
        assert!(matches!(found, Ok(None)), "{found:?}");
    }

    /// A login shell that names codex resolves it, even when it then keeps
    /// running until its bound cuts it off: the answer is complete.
    #[test]
    fn login_shell_that_names_codex_resolves_even_if_then_cut_off() {
        let budget = Duration::from_millis(500);
        for tail in ["", "\nexec sleep 30"] {
            let scratch = Scratch::new("shellcodex");
            let codex = scratch.script("bin/codex", "#!/bin/sh\n");
            let shell = scratch
                .shell(&format!("printf '%s\\n' welcome '{LOGIN_MARKER}' /usr/bin:/bin {}{tail}", codex.display()));
            let (found, _) = login_codex(&shell, budget);
            assert_eq!(found.map_err(|e| e.code), Ok(Some(codex)), "{tail:?}");
        }
    }

    #[test]
    fn writer_that_never_pauses_cannot_hold_past_the_deadline() {
        let scratch = Scratch::new("rpcflood");
        let (result, elapsed) =
            rate_limits_from(&scratch, "read line\nyes '{\"method\":\"noise\"}'", Duration::from_secs(1));
        assert_eq!(expect_err(result).code, ErrorCode::Timeout);
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn line_that_never_ends_is_cut_off_at_the_cap() {
        let scratch = Scratch::new("rpclongline");
        // No newline ever: without the cap this would buffer until the deadline.
        let (result, elapsed) =
            rate_limits_from(&scratch, "read line\ntr '\\0' x < /dev/zero", Duration::from_secs(20));
        let err = expect_err(result);
        assert_eq!(err.code, ErrorCode::Failed, "{err:?}");
        assert!(err.detail.contains("over-long"), "{err:?}");
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }

    #[test]
    fn long_line_under_the_cap_is_still_read() {
        let scratch = Scratch::new("rpcbigline");
        // A 1 MiB notification ahead of the replies is noise, not an error.
        let (result, _) = rate_limits_from(
            &scratch,
            "read line\nprintf '{\"method\":\"big\",\"params\":\"'\nhead -c 1048576 /dev/zero | tr '\\0' x\n\
             echo '\"}'\necho \"$INIT\"\nread line\nread line\necho \"$LIMITS\"\nsleep 30",
            Duration::from_secs(20),
        );
        expect_ok(result);
    }

    #[test]
    fn setsid_holder_of_stdout_keeps_nothing_of_the_probe_alive() {
        let scratch = Scratch::new("rpcsetsid");
        let (ready, go, marker, pidfile) =
            (scratch.path("ready"), scratch.path("go"), scratch.path("epipe"), scratch.path("pid"));
        // The holder leaves the app server's process group, beyond kill_tree,
        // with its stdout; the server answers only once it has (else killpg
        // would take the holder down before setsid ran). Once told to, the
        // holder writes: that fails with EPIPE only if nothing of the probe
        // (a reader thread) still holds the pipe's read end.
        let (result, elapsed) = rate_limits_from(
            &scratch,
            &format!(
                "setsid sh -c 'touch {ready}; trap \"\" PIPE; i=0; while [ ! -e {go} ] && [ $i -lt 100 ]; do \
                 sleep 0.1; i=$((i+1)); done; echo late || touch {marker}' &\necho $! > {pid}\n\
                 i=0; while [ ! -e {ready} ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done\n\
                 read line\necho \"$INIT\"\nread line\nread line\necho \"$LIMITS\"\nsleep 30",
                ready = ready.display(),
                go = go.display(),
                marker = marker.display(),
                pid = pidfile.display()
            ),
            Duration::from_secs(10),
        );
        expect_ok(result);
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
        assert!(ready.exists(), "the holder never left the process group");
        std::fs::write(&go, "").unwrap();
        let reached_epipe = wait_until(60, || marker.exists());
        let holder = read_pid(&pidfile);
        // SAFETY: plain signal to the test's own holder, in case it lingers.
        unsafe {
            libc::kill(holder, libc::SIGKILL);
        }
        assert!(reached_epipe, "the holder's late write succeeded: the read end outlived the probe");
    }

    // --- normalize ---

    fn window(mins: i64) -> serde_json::Value {
        serde_json::json!({"windowDurationMins": mins, "usedPercent": 12.5, "resetsAt": 1_800_000_000})
    }

    #[test]
    fn normalize_reads_known_windows_short_first() {
        let d = normalize(&serde_json::json!({
            "rateLimits": {"primary": window(10080), "secondary": window(300), "planType": "plus"}
        }))
        .unwrap();
        let labels: Vec<_> = d.windows.iter().map(|w| &*w.label).collect();
        assert_eq!(labels, ["5h", "wk"]);
        assert_eq!(d.plan.as_deref(), Some("plus"));
    }

    #[test]
    fn normalize_unknown_window_length_is_failed_not_signed_out() {
        let err = normalize(&serde_json::json!({"rateLimits": {"primary": window(1440)}})).err().unwrap();
        assert_eq!(err.code, ErrorCode::Failed);
    }

    #[test]
    fn normalize_incomplete_window_is_failed_not_signed_out() {
        let err =
            normalize(&serde_json::json!({"rateLimits": {"primary": {"windowDurationMins": 300}}})).err().unwrap();
        assert_eq!(err.code, ErrorCode::Failed);
    }

    #[test]
    fn normalize_keeps_known_window_next_to_unknown_one() {
        let d =
            normalize(&serde_json::json!({"rateLimits": {"primary": window(300), "secondary": window(1440)}})).unwrap();
        assert_eq!(d.windows.len(), 1);
        assert_eq!(d.windows[0].label, "5h");
    }

    #[test]
    fn normalize_fractional_or_huge_window_number_is_failed() {
        for (field, bad) in [
            ("windowDurationMins", serde_json::json!(0.5)),
            ("windowDurationMins", serde_json::json!(300.5)),
            ("windowDurationMins", serde_json::json!(1e30)),
            ("resetsAt", serde_json::json!(0.5)),
            ("resetsAt", serde_json::json!(-0.5)),
            ("resetsAt", serde_json::json!(1_800_000_000.5)),
            ("resetsAt", serde_json::json!(1e30)),
            ("resetsAt", serde_json::json!(-1e30)),
        ] {
            let mut w = window(300);
            w[field] = bad.clone();
            let err = normalize(&serde_json::json!({"rateLimits": {"primary": w}})).err().expect("should fail");
            assert_eq!(err.code, ErrorCode::Failed, "{field}: {bad}");
            assert!(err.detail.contains("unrecognized format"), "{field}: {bad}: {}", err.detail);
        }
    }

    #[test]
    fn normalize_keeps_known_window_next_to_fractional_one() {
        let mut bad = window(300);
        bad["resetsAt"] = serde_json::json!(0.5);
        let d = normalize(&serde_json::json!({"rateLimits": {"primary": bad, "secondary": window(10080)}})).unwrap();
        let labels: Vec<_> = d.windows.iter().map(|w| &*w.label).collect();
        assert_eq!(labels, ["wk"]);
    }

    #[test]
    fn normalize_reads_whole_float_window_numbers() {
        let d = normalize(&serde_json::json!({"rateLimits": {
            "primary": {"windowDurationMins": 300.0, "usedPercent": 12.5, "resetsAt": 1_800_000_000.0},
            "secondary": {"windowDurationMins": 10080.0, "usedPercent": 40, "resetsAt": 1_800_500_000.0},
        }}))
        .unwrap();
        let windows: Vec<_> = d.windows.iter().map(|w| (&*w.label, w.resets_at)).collect();
        assert_eq!(windows, [("5h", 1_800_000_000), ("wk", 1_800_500_000)]);
    }

    /// The rate-limits reply to request 1 with a 5h window whose `field` is
    /// the JSON number `token`, read from the response line's text as the
    /// probe does.
    fn raw_window_reply(field: &str, token: &str) -> Result<FetchOk, ProbeError> {
        let mut w = window(300);
        w[field] = "RAW-TOKEN".into();
        let line = serde_json::json!({"id": 1, "result": {"rateLimits": {"primary": w}}}).to_string();
        let result = response_line(line.replace(r#""RAW-TOKEN""#, token).as_bytes(), 1).expect("the response");
        normalize(&result.unwrap_or_else(|e| panic!("{field}: {token}: {}", e.detail)))
    }

    #[test]
    fn normalize_judges_reset_time_by_its_exact_decimal() {
        for (token, int) in limits_plugin::test_support::EDGE_INT_TOKENS {
            let result = raw_window_reply("resetsAt", token);
            match int {
                Some(reset) => {
                    let d = result.unwrap_or_else(|e| panic!("{token}: {}", e.detail));
                    assert_eq!(d.windows[0].resets_at, reset, "{token}");
                }
                None => {
                    let err = result.err().expect("should fail");
                    assert_eq!(err.code, ErrorCode::Failed, "{token}");
                    assert!(err.detail.contains("unrecognized format"), "{token}: {}", err.detail);
                }
            }
        }
    }

    #[test]
    fn normalize_judges_window_length_by_its_exact_decimal() {
        for (token, label) in [("3e2", "5h"), ("300.000", "5h"), ("30000e-2", "5h"), ("1.008e4", "wk")] {
            let d = raw_window_reply("windowDurationMins", token).unwrap_or_else(|e| panic!("{token}: {}", e.detail));
            assert_eq!(d.windows[0].label, label, "{token}");
        }
        let near = ["300.00000000000001", "299.99999999999999", "10080.000000000000001"];
        for token in near.into_iter().chain(limits_plugin::test_support::EDGE_INT_TOKENS.map(|(token, _)| token)) {
            let err = raw_window_reply("windowDurationMins", token).err().expect("should fail");
            assert_eq!(err.code, ErrorCode::Failed, "{token}");
            assert!(err.detail.contains("unrecognized format"), "{token}: {}", err.detail);
        }
    }

    /// A number past f64's range is read as JSON, so the reply is answered
    /// (Failed) rather than skipped as not being a response.
    #[test]
    fn normalize_percent_past_f64_range_is_failed() {
        for token in ["1e400", "-1e400"] {
            let err = raw_window_reply("usedPercent", token).err().expect("should fail");
            assert_eq!(err.code, ErrorCode::Failed, "{token}");
            assert!(err.detail.contains("unrecognized format"), "{token}: {}", err.detail);
        }
    }

    #[test]
    fn normalize_without_rate_limits_object_is_failed() {
        for result in [
            serde_json::json!({}),
            serde_json::json!(null),
            serde_json::json!({"rateLimits": null}),
            serde_json::json!({"rateLimits": []}),
            serde_json::json!({"rateLimits": "x"}),
        ] {
            assert_eq!(normalize(&result).err().unwrap().code, ErrorCode::Failed, "{result}");
        }
    }

    #[test]
    fn normalize_without_windows_is_no_quota() {
        for result in [
            serde_json::json!({"rateLimits": {}}),
            serde_json::json!({"rateLimits": {"primary": null, "secondary": null}}),
        ] {
            assert_eq!(normalize(&result).err().unwrap().code, ErrorCode::NoQuota, "{result}");
        }
    }

    fn window_used(used: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"windowDurationMins": 300, "usedPercent": used, "resetsAt": 1_800_000_000})
    }

    #[test]
    fn normalize_non_finite_percent_is_failed_not_signed_out() {
        for used in ["NaN", "inf", "-inf"] {
            let result = normalize(&serde_json::json!({"rateLimits": {"primary": window_used(used.into())}}));
            assert_eq!(result.err().expect(used).code, ErrorCode::Failed, "{used}");
        }
    }

    #[test]
    fn normalize_keeps_known_window_next_to_non_finite_one() {
        let d = normalize(&serde_json::json!({
            "rateLimits": {"primary": window_used("NaN".into()), "secondary": window(10080)}
        }))
        .unwrap();
        let labels: Vec<_> = d.windows.iter().map(|w| &*w.label).collect();
        assert_eq!(labels, ["wk"]);
    }

    #[test]
    fn normalize_clamps_percent_to_0_100() {
        for (used, want) in [
            (serde_json::json!(-5), 0.0),
            (serde_json::json!("-0"), 0.0),
            (serde_json::json!(150), 100.0),
            (serde_json::json!("1e300"), 100.0),
            (serde_json::json!(0), 0.0),
            (serde_json::json!(100), 100.0),
            (serde_json::json!(12.5), 12.5),
            (serde_json::json!("42"), 42.0),
        ] {
            let d = normalize(&serde_json::json!({"rateLimits": {"primary": window_used(used.clone())}})).unwrap();
            assert_eq!(d.windows[0].used_percent.to_bits(), f64::to_bits(want), "{used}");
        }
    }

    // --- auth_hint ---

    #[test]
    fn auth_hint_matches_sign_in_errors() {
        for msg in [
            "Not logged in",
            "please log in to ChatGPT",
            "Sign in required",
            "sign-in expired",
            "You are signed out",
            "HTTP 401 Unauthorized",
            "unauthorised",
            "auth token expired",
            "OAuth refresh token was rejected: invalid_grant",
            "Authorization failed",
            "not authorized",
            "please reauthenticate",
            "AuthRequired",
            "NotLoggedIn",
            "ChatGPT account required",
            "Authentication failed",
            "missing API key",
            "no ChatGPT account",
            "login required",
        ] {
            assert!(auth_hint(msg), "{msg}");
        }
    }

    #[test]
    fn auth_hint_ignores_lookalike_words() {
        for msg in [
            "failed to assign thread",
            "invalid signal handler",
            "bad signature",
            "design error",
            "unknown field `author`",
            "request id 74012",
            "port 4010 refused",
            "log rotated in /var/log",
            "certificate authority unknown",
            "authored by codex",
            "AuthorName missing",
            "Catalog index in progress",
        ] {
            assert!(!auth_hint(msg), "{msg}");
        }
    }

    #[test]
    fn scratch_dir_is_private_and_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = (Scratch::new("fresh"), Scratch::new("fresh"));
        assert_ne!(a.0, b.0, "the same test name must not share a dir");
        assert_eq!(std::fs::metadata(&a.0).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn read_pid_refuses_group_and_broadcast_pids() {
        let scratch = Scratch::new("badpid");
        let pidfile = scratch.path("pid");
        for bad in ["0", "-1", "-42"] {
            std::fs::write(&pidfile, bad).unwrap();
            assert!(std::panic::catch_unwind(|| read_pid(&pidfile)).is_err(), "{bad}");
        }
        std::fs::write(&pidfile, "123\n").unwrap();
        assert_eq!(read_pid(&pidfile), 123);
    }

    #[test]
    fn scratch_dir_is_removed() {
        let dir = {
            let scratch = Scratch::new("cleanup");
            scratch.shell("true");
            scratch.0.clone()
        };
        assert!(!dir.exists());
    }
}
