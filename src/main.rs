mod ui;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use limits_plugin::{FetchOk, ProbeError, ProbeResult, Provider, unix_now};

const PROBE_RETRY: Duration = Duration::from_secs(60);
/// A running probe answers through a channel that `event::poll` can't watch,
/// so check it this often until the probe is done.
const PROBE_CHECK: Duration = Duration::from_millis(100);
/// Refetch just after a reset passes so the new window shows up promptly.
const AFTER_RESET: i64 = 15;
/// Width the `--help` env line wraps at.
const HELP_WIDTH: usize = 60;

/// The built-in providers, in row order: one per enabled provider feature.
fn builtins() -> Vec<&'static dyn Provider> {
    let providers: &[&'static dyn Provider] = &[
        #[cfg(feature = "claude")]
        &limits_claude::Claude,
        #[cfg(feature = "codex")]
        &limits_codex::Codex,
        #[cfg(feature = "devin")]
        &limits_devin::Devin,
    ];
    providers.to_vec()
}

/// The providers the app shows, in row order: the built-in ones, then the
/// plugins (feature `external`), found once.
fn providers() -> Vec<&'static dyn Provider> {
    merge(builtins(), discovered().0.clone())
}

/// The plugins found, and `(folder, reason)` for each one left out.
type Discovered = (Vec<&'static dyn Provider>, Vec<(String, String)>);

fn discovered() -> &'static Discovered {
    static FOUND: std::sync::OnceLock<Discovered> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        #[cfg(feature = "external")]
        {
            let found = limits_external::discover();
            (found.providers.into_iter().map(|p| p as &dyn Provider).collect(), found.skipped)
        }
        #[cfg(not(feature = "external"))]
        (Vec::new(), Vec::new())
    })
}

/// `builtins` with a plugin of the same id in that built-in's row, then the
/// other plugins in their order.
fn merge(builtins: Vec<&'static dyn Provider>, mut plugins: Vec<&'static dyn Provider>) -> Vec<&'static dyn Provider> {
    let mut rows: Vec<_> = builtins
        .into_iter()
        .map(|b| match plugins.iter().position(|p| p.id() == b.id()) {
            Some(i) => plugins.remove(i),
            None => b,
        })
        .collect();
    rows.extend(plugins);
    rows
}

/// Environment variables the app itself reads, for `--help`.
const APP_ENV_VARS: &[&str] = &[
    #[cfg(feature = "external")]
    limits_external::PLUGIN_DIR_ENV,
];

/// Result of one probe fetch, tagged with its source's index in `App::sources`.
struct FetchMsg {
    index: usize,
    result: ProbeResult,
}

struct SourceState {
    last: Option<FetchOk>,
    error: Option<ProbeError>,
    busy: bool,
    /// A manual refresh is in flight (for the "updating" dim).
    updating: bool,
    /// The user asked for a refresh while a probe ran: start one more when its result lands.
    pending_manual: bool,
    failures: u32,
    next_at: Instant,
    /// The provider's `poll()`.
    poll: Duration,
}

impl SourceState {
    fn new(poll: Duration) -> Self {
        Self {
            last: None,
            error: None,
            busy: false,
            updating: false,
            pending_manual: false,
            failures: 0,
            next_at: Instant::now(),
            poll,
        }
    }

    /// Mark a probe as started. Its result sets `next_at` through `apply`;
    /// until then `next_at` moves a poll ahead, so the source isn't due (and
    /// doesn't pin the loop's wakeup to the past) while the probe runs.
    fn start_probe(&mut self, manual: bool) {
        self.busy = true;
        self.updating = manual;
        self.next_at = Instant::now() + self.poll;
    }

    fn apply(&mut self, result: ProbeResult) {
        self.busy = false;
        self.updating = false;
        match result {
            Ok(data) => {
                // Refetch soon after the next reset, but never later than the poll interval.
                let mut next = Instant::now() + self.poll;
                let now = unix_now();
                for w in &data.windows {
                    // A source may send any timestamp: saturate, then clamp.
                    let until = w
                        .resets_at
                        .saturating_add(AFTER_RESET)
                        .saturating_sub(now)
                        .clamp(0, self.poll.as_secs() as i64);
                    if until > 0 {
                        next = next.min(Instant::now() + Duration::from_secs(until as u64));
                    }
                }
                self.next_at = next;
                self.last = Some(data);
                self.error = None;
                self.failures = 0;
            }
            Err(e) => {
                self.error = Some(e);
                self.failures += 1;
                let backoff = PROBE_RETRY.saturating_mul(1u32 << self.failures.saturating_sub(1).min(3));
                self.next_at = Instant::now() + backoff.min(self.poll);
            }
        }
    }
}

struct Source {
    provider: &'static dyn Provider,
    state: SourceState,
}

struct App {
    sources: Vec<Source>,
}

impl App {
    fn new(providers: Vec<&'static dyn Provider>) -> Self {
        let sources =
            providers.into_iter().map(|p| Source { provider: p, state: SourceState::new(p.poll()) }).collect();
        Self { sources }
    }
}

/// Mark `src` busy and run its provider's fetch on a worker thread.
fn spawn_probe(index: usize, src: &mut Source, manual: bool, tx: &mpsc::Sender<FetchMsg>) {
    src.state.start_probe(manual);
    let (provider, tx) = (src.provider, tx.clone());
    std::thread::spawn(move || {
        let _ = tx.send(FetchMsg { index, result: provider.fetch() });
    });
}

fn refresh_due(app: &mut App, tx: &mpsc::Sender<FetchMsg>, manual: bool) {
    for (index, src) in app.sources.iter_mut().enumerate() {
        let state = &mut src.state;
        let due = manual || state.next_at <= Instant::now();
        if !due {
            continue;
        }
        if state.busy {
            if manual {
                state.updating = true;
                state.pending_manual = true;
            }
            continue;
        }
        spawn_probe(index, src, manual, tx);
    }
}

/// Apply a finished fetch. A manual refresh asked for while it ran may have
/// been answered with data sampled before the press, so start one follow-up probe.
fn apply_msg(app: &mut App, msg: FetchMsg, tx: &mpsc::Sender<FetchMsg>) {
    let Some(src) = app.sources.get_mut(msg.index) else { return };
    src.state.apply(msg.result);
    if std::mem::take(&mut src.state.pending_manual) {
        spawn_probe(msg.index, src, true, tx);
    }
}

/// The next fetch due from a source that isn't busy. A busy source can't
/// refetch until its probe ends, however long that takes, so its `next_at`
/// must not pin the wakeup; `poll_wait`'s PROBE_CHECK cap picks up the result.
fn next_wakeup(app: &App) -> Option<Instant> {
    app.sources.iter().map(|s| &s.state).filter(|s| !s.busy).map(|s| s.next_at).min()
}

/// How long to wait for a key: until the next due fetch, but at most 1 s (for
/// the countdown text), or PROBE_CHECK while a probe runs; at least 10 ms.
fn poll_wait(app: &App, now: Instant) -> Duration {
    let cap = if app.sources.iter().any(|s| s.state.busy) { PROBE_CHECK } else { Duration::from_secs(1) };
    next_wakeup(app).map_or(cap, |at| at.saturating_duration_since(now).min(cap)).max(Duration::from_millis(10))
}

/// One non-interactive snapshot for `--once` / unscripted checks (and for
/// terminals that can't host a TUI). Prints one line per source.
fn run_once() {
    for (folder, reason) in &discovered().1 {
        eprintln!("{}", printable(&format!("plugin {folder}: {reason}")));
    }
    for provider in providers() {
        println!("{}", once_line(provider.id(), &provider.fetch()));
    }
}

/// `--help`: the providers' names and the environment variables they and the
/// app (`app_vars`) read.
fn help_text(providers: &[&'static dyn Provider], app_vars: &[&str]) -> String {
    let names: Vec<&str> = providers.iter().map(|p| p.brand().name).collect();
    let vars: Vec<&str> =
        providers.iter().flat_map(|p| p.env_vars()).copied().chain(app_vars.iter().copied()).collect();
    let mut env = String::from("Runs fine over SSH.");
    if !vars.is_empty() {
        env.push_str(&format!(" Env: {}.", vars.join(", ")));
    }
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in env.split(' ') {
        if !line.is_empty() && line.len() + 1 + word.len() > HELP_WIDTH {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    lines.push(line);
    let title = if names.is_empty() {
        "usage limits in one TUI (no providers built in)".to_string()
    } else {
        format!("{} usage limits in one TUI", names.join(" / "))
    };
    format!(
        "limits-tui — {title}\n\
         \n\
         Usage: limits-tui [--once]\n\
         \n\
         Keys: r refresh all · q / Esc / Ctrl-C quit\n\
         \n\
         {}",
        lines.join("\n")
    )
}

fn once_line(name: &str, result: &ProbeResult) -> String {
    let line = match result {
        Ok(d) => {
            let windows: Vec<String> = d
                .windows
                .iter()
                .map(|w| format!("{}={}% (resets {})", w.label, w.used_percent.round(), w.resets_at))
                .collect();
            let mut extra = String::new();
            if let Some(p) = &d.plan {
                extra.push_str(&format!(" plan={p}"));
            }
            if let Some(m) = d.overage_micros {
                extra.push_str(&format!(" overage=${:.2}", m as f64 / 1e6));
            }
            format!("{name}: {}{}", windows.join(" "), extra)
        }
        Err(e) => format!("{name}: error {:?} {}", e.code, e.detail),
    };
    printable(&line)
}

/// `text` with control characters escaped (`\u{1b}`): plan names and error
/// details come from servers, and raw escape sequences would drive the terminal.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

fn main() -> std::io::Result<()> {
    // First, so no argument of the Devin probe's lookup child can read as a flag.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // Built-ins only: plugins have no hidden mode, and a child must not scan the plugin directory.
    for (arg, run) in builtins().iter().filter_map(|p| p.hidden_mode()) {
        if args.get(1).is_some_and(|a| a == arg) {
            std::process::exit(run(&args[2..]));
        }
    }
    if std::env::args().any(|a| a == "--once" || a == "-1") {
        run_once();
        return Ok(());
    }
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!("{}", help_text(&providers(), APP_ENV_VARS));
        return Ok(());
    }

    let mut terminal = ratatui::init();
    let result = run(&mut terminal);
    // Probes still running are on detached threads that die with us.
    limits_plugin::kill_children();
    ratatui::restore();
    result
}

fn run(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    let (tx, rx) = mpsc::channel::<FetchMsg>();
    let mut app = App::new(providers());
    refresh_due(&mut app, &tx, false);

    loop {
        // Drain finished fetches.
        while let Ok(msg) = rx.try_recv() {
            apply_msg(&mut app, msg, &tx);
        }
        refresh_due(&mut app, &tx, false);

        terminal.draw(|f| ui::draw(f, &app))?;

        if !event::poll(poll_wait(&app, Instant::now()))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                KeyCode::Char('r') => refresh_due(&mut app, &tx, true),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use limits_plugin::{Brand, DEFAULT_POLL, ErrorCode, UsageWindow};

    /// An app with every source due a minute after `now`.

    #[test]
    fn start_probe_marks_busy_and_moves_next_at_ahead() {
        let now = Instant::now();
        let mut src = SourceState::new(DEFAULT_POLL);
        src.next_at = now - Duration::from_secs(1);
        src.start_probe(true);
        assert!(src.busy && src.updating);
        assert!(src.next_at >= now + DEFAULT_POLL, "a running probe must not stay due");
        src.start_probe(false);
        assert!(!src.updating);
    }

    fn ok(plan: Option<&str>, overage_micros: Option<i64>) -> ProbeResult {
        Ok(FetchOk {
            windows: vec![UsageWindow { label: "day".into(), used_percent: 30.4, resets_at: 1_800_000_000 }],
            plan: plan.map(String::from),
            overage_micros,
            fetched_at: 0,
        })
    }

    #[test]
    fn once_line_shows_plan_and_overage_independently() {
        let base = "devin: day=30% (resets 1800000000)";
        assert_eq!(once_line("devin", &ok(Some("Pro"), Some(2_500_000))), format!("{base} plan=Pro overage=$2.50"));
        assert_eq!(once_line("devin", &ok(Some("Pro"), None)), format!("{base} plan=Pro"));
        assert_eq!(once_line("devin", &ok(None, Some(2_500_000))), format!("{base} overage=$2.50"));
        assert_eq!(once_line("devin", &ok(None, None)), base);
    }

    #[test]
    fn once_line_shows_errors() {
        let err = Err(ProbeError::new(ErrorCode::Timeout, "slow"));
        assert_eq!(once_line("codex", &err), "codex: error Timeout slow");
    }

    #[test]
    fn once_line_escapes_control_characters_from_sources() {
        let line = once_line("codex", &ok(Some("plus\x1b]0;x\x07\u{9b}2J é"), None));
        assert!(line.ends_with(r" plan=plus\u{1b}]0;x\u{7}\u{9b}2J é"), "{line}");
        let err = Err(ProbeError::new(ErrorCode::Failed, "boom\x1b[2J\nnext"));
        assert_eq!(once_line("devin", &err), r"devin: error Failed boom\u{1b}[2J\u{a}next");
        assert!(!once_line("devin", &err).chars().any(char::is_control));
    }

    fn window_resetting_at(resets_at: i64) -> ProbeResult {
        Ok(FetchOk {
            windows: vec![UsageWindow { label: "5h".into(), used_percent: 1.0, resets_at }],
            plan: None,
            overage_micros: None,
            fetched_at: 0,
        })
    }

    #[test]
    fn apply_survives_extreme_reset_times() {
        for resets_at in [i64::MAX, i64::MAX - 10, i64::MIN, i64::MIN + 10, -1] {
            let before = Instant::now();
            let mut src = SourceState::new(DEFAULT_POLL);
            src.apply(window_resetting_at(resets_at));
            let wait = src.next_at.saturating_duration_since(before);
            assert!(wait <= DEFAULT_POLL + Duration::from_secs(1), "{resets_at}: {wait:?}");
            assert!(src.last.is_some(), "{resets_at}");
        }
    }

    #[test]
    fn apply_still_refetches_just_after_a_near_reset() {
        let before = Instant::now();
        let mut src = SourceState::new(DEFAULT_POLL);
        src.apply(window_resetting_at(unix_now() + 30));
        let wait = src.next_at.saturating_duration_since(before);
        assert!(wait >= Duration::from_secs(40) && wait <= Duration::from_secs(50), "{wait:?}");
    }

    /// A fresh fetch with one 5h window at `percent`.
    fn canned(percent: f64) -> ProbeResult {
        Ok(FetchOk {
            windows: vec![UsageWindow { label: "5h".into(), used_percent: percent, resets_at: unix_now() + 3600 }],
            plan: None,
            overage_micros: None,
            fetched_at: unix_now(),
        })
    }

    /// A provider with a canned answer, for the generic paths.
    pub(crate) struct Fake {
        pub(crate) id: &'static str,
        pub(crate) name: &'static str,
        pub(crate) percent: f64,
    }

    impl Provider for Fake {
        fn id(&self) -> &'static str {
            self.id
        }
        fn brand(&self) -> Brand {
            Brand { icon: "*", name: self.name, rgb: (1, 2, 3) }
        }
        fn fetch(&self) -> ProbeResult {
            canned(self.percent)
        }
    }

    pub(crate) static FAKES: [Fake; 4] = [
        Fake { id: "a", name: "Alpha", percent: 10.0 },
        Fake { id: "b", name: "Bravo", percent: 20.0 },
        Fake { id: "c", name: "Charlie", percent: 30.0 },
        Fake { id: "d", name: "Delta", percent: 40.0 },
    ];

    pub(crate) fn fakes() -> Vec<&'static dyn Provider> {
        FAKES.iter().map(|f| f as &dyn Provider).collect()
    }

    #[test]
    fn registry_has_exactly_the_enabled_features_in_order() {
        let ids: Vec<_> = builtins().iter().map(|p| p.id()).collect();
        let want: Vec<_> = [
            ("claude", cfg!(feature = "claude")),
            ("codex", cfg!(feature = "codex")),
            ("devin", cfg!(feature = "devin")),
        ]
        .into_iter()
        .filter_map(|(id, on)| on.then_some(id))
        .collect();
        assert_eq!(ids, want);
    }

    #[test]
    fn help_text_with_no_providers_says_so() {
        assert_eq!(
            help_text(&[], &[]),
            "limits-tui — usage limits in one TUI (no providers built in)\n\
             \n\
             Usage: limits-tui [--once]\n\
             \n\
             Keys: r refresh all · q / Esc / Ctrl-C quit\n\
             \n\
             Runs fine over SSH."
        );
    }

    #[test]
    fn help_text_without_env_vars_has_no_env_list() {
        let help = help_text(&fakes()[..1], &[]);
        assert!(help.starts_with("limits-tui — Alpha usage limits in one TUI\n"), "{help}");
        assert!(help.ends_with("\nRuns fine over SSH."), "{help}");
        assert!(help_text(&[], &[]).ends_with("\nRuns fine over SSH."));
    }

    #[test]
    fn help_text_lists_the_apps_own_env_vars_after_the_providers() {
        let help = help_text(&fakes()[..1], &["APP_VAR"]);
        assert!(help.ends_with("\nRuns fine over SSH. Env: APP_VAR."), "{help}");
        assert_eq!(APP_ENV_VARS.contains(&"LIMITS_TUI_PLUGIN_DIR"), cfg!(feature = "external"));
    }

    #[test]
    fn a_plugin_takes_the_row_of_the_built_in_with_its_id_and_the_rest_follow() {
        let [a, b, c, d] = [0, 1, 2, 3].map(|i| &FAKES[i] as &dyn Provider);
        static B_PLUGIN: Fake = Fake { id: "b", name: "Plugin", percent: 0.0 };
        let rows = merge(vec![a, b, c], vec![d, &B_PLUGIN]);
        let names: Vec<_> = rows.iter().map(|p| p.brand().name).collect();
        assert_eq!(names, ["Alpha", "Plugin", "Charlie", "Delta"]);
        let names: Vec<_> = merge(vec![a], Vec::new()).iter().map(|p| p.brand().name).collect();
        assert_eq!(names, ["Alpha"]);
        let names: Vec<_> = merge(Vec::new(), vec![d]).iter().map(|p| p.brand().name).collect();
        assert_eq!(names, ["Delta"]);
    }

    #[test]
    fn refresh_routes_each_result_to_its_own_source() {
        let mut app = App::new(fakes());
        let (tx, rx) = mpsc::channel();
        refresh_due(&mut app, &tx, false);
        assert!(app.sources.iter().all(|s| s.state.busy), "every new source is due at once");
        for _ in 0..FAKES.len() {
            let msg = rx.recv_timeout(Duration::from_secs(10)).expect("a fake answers at once");
            app.sources[msg.index].state.apply(msg.result);
        }
        for (src, fake) in app.sources.iter().zip(&FAKES) {
            assert!(!src.state.busy);
            assert_eq!(src.state.last.as_ref().unwrap().windows[0].used_percent, fake.percent, "{}", fake.id);
        }
    }

    #[test]
    fn manual_refresh_of_a_busy_source_marks_it_updating_without_a_second_probe() {
        let mut app = App::new(fakes());
        let (tx, rx) = mpsc::channel();
        app.sources[1].state.start_probe(false);
        for (i, s) in app.sources.iter_mut().enumerate() {
            if i != 1 {
                s.state.next_at = Instant::now() + Duration::from_secs(60);
            }
        }
        refresh_due(&mut app, &tx, true);
        assert!(app.sources[1].state.updating && app.sources[1].state.busy);
        // The three idle sources probe; the busy one doesn't.
        let mut seen: Vec<usize> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap().index).collect();
        seen.sort();
        assert_eq!(seen, [0, 2, 3]);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    /// A provider whose fetch blocks until the test releases it; `percent` is
    /// the fetch's 1-based sequence number.
    struct Gated {
        name: &'static str,
        /// (fetches started, releases granted)
        gate: std::sync::Mutex<(u32, u32)>,
        cv: std::sync::Condvar,
    }

    impl Gated {
        const fn new(name: &'static str) -> Self {
            Self { name, gate: std::sync::Mutex::new((0, 0)), cv: std::sync::Condvar::new() }
        }
        fn wait_started(&self, n: u32) {
            let g = self.gate.lock().unwrap();
            let (_guard, timeout) =
                self.cv.wait_timeout_while(g, Duration::from_secs(10), |(started, _)| *started < n).unwrap();
            assert!(!timeout.timed_out(), "{}: fetch {n} never started", self.name);
        }
        fn started(&self) -> u32 {
            self.gate.lock().unwrap().0
        }
        fn release(&self) {
            self.gate.lock().unwrap().1 += 1;
            self.cv.notify_all();
        }
    }

    impl Provider for Gated {
        fn id(&self) -> &'static str {
            self.name
        }
        fn brand(&self) -> Brand {
            Brand { icon: "*", name: self.name, rgb: (1, 2, 3) }
        }
        fn fetch(&self) -> ProbeResult {
            let mut g = self.gate.lock().unwrap();
            g.0 += 1;
            let seq = g.0;
            self.cv.notify_all();
            let _g = self.cv.wait_while(g, |(_, released)| *released < seq).unwrap();
            canned(seq as f64)
        }
    }

    /// An auto probe is in flight when the user presses r `presses` times: its
    /// result is applied, then exactly one follow-up probe runs and lands.
    fn manual_refresh_during_a_probe_runs_one_follow_up(gated: &'static Gated, presses: usize) {
        let mut app = App::new(vec![gated as &dyn Provider]);
        let (tx, rx) = mpsc::channel();
        refresh_due(&mut app, &tx, false);
        gated.wait_started(1);
        for _ in 0..presses {
            refresh_due(&mut app, &tx, true);
        }
        assert_eq!(gated.started(), 1, "no second probe while the first runs");
        assert!(app.sources[0].state.busy && app.sources[0].state.updating);

        gated.release();
        let msg = rx.recv_timeout(Duration::from_secs(10)).expect("first probe answers");
        apply_msg(&mut app, msg, &tx);
        let state = &app.sources[0].state;
        assert_eq!(state.last.as_ref().unwrap().windows[0].used_percent, 1.0);
        assert!(state.busy && state.updating, "the press must start a follow-up probe, still dimmed");
        gated.wait_started(2);

        gated.release();
        let msg = rx.recv_timeout(Duration::from_secs(10)).expect("follow-up answers");
        apply_msg(&mut app, msg, &tx);
        let state = &app.sources[0].state;
        assert_eq!(state.last.as_ref().unwrap().windows[0].used_percent, 2.0);
        assert!(!state.busy && !state.updating && !state.pending_manual);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "no third probe");
        assert_eq!(gated.started(), 2);
    }

    #[test]
    fn manual_refresh_during_a_probe_is_not_dropped() {
        static GATED: Gated = Gated::new("one-press");
        manual_refresh_during_a_probe_runs_one_follow_up(&GATED, 1);
    }

    #[test]
    fn several_presses_during_a_probe_give_one_follow_up() {
        static GATED: Gated = Gated::new("three-presses");
        manual_refresh_during_a_probe_runs_one_follow_up(&GATED, 3);
    }

    /// The generic `apply` keeps Claude's old fixed 15 s cadence: whatever the
    /// reset times or failure count, the next fetch is at most `poll` away.
    #[test]
    fn apply_never_waits_past_the_poll_interval() {
        let poll = Duration::from_secs(15);
        let resets = [i64::MIN, -1, 0, 1, 10, 14, 15, 16, 30, 3600, i64::MAX - 10, i64::MAX];
        for resets_at in resets {
            for offset in [true, false] {
                let resets_at = if offset { unix_now().saturating_add(resets_at) } else { resets_at };
                let before = Instant::now();
                let mut src = SourceState::new(poll);
                src.apply(window_resetting_at(resets_at));
                let wait = src.next_at.saturating_duration_since(before);
                assert!(wait <= poll + Duration::from_secs(1), "{resets_at}: {wait:?}");
            }
        }
        let mut src = SourceState::new(poll);
        for failures in 1..=40 {
            let before = Instant::now();
            src.apply(Err(ProbeError::new(ErrorCode::Failed, "x")));
            assert_eq!(src.failures, failures);
            let wait = src.next_at.saturating_duration_since(before);
            assert!(wait <= poll + Duration::from_secs(1), "{failures}: {wait:?}");
        }
    }

    #[test]
    fn error_backoff_doubles_up_to_the_poll_interval() {
        let mut src = SourceState::new(DEFAULT_POLL);
        for want in [60, 120, 240, 300, 300] {
            let before = Instant::now();
            src.apply(Err(ProbeError::new(ErrorCode::Timeout, "x")));
            let wait = src.next_at.saturating_duration_since(before).as_secs();
            assert!((want - 1..=want).contains(&wait), "want {want}, got {wait}");
        }
    }

    #[test]
    fn start_probe_uses_the_sources_own_poll() {
        let now = Instant::now();
        let mut src = SourceState::new(Duration::from_secs(15));
        src.start_probe(false);
        assert!(src.next_at >= now + Duration::from_secs(15) && src.next_at < now + Duration::from_secs(16));
    }

    /// The tests of the built-in providers (rows, order, `--help`): they need every provider feature.
    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    mod builtin {
        use super::*;

        const CLAUDE: usize = 0;

        const CODEX: usize = 1;

        const DEVIN: usize = 2;

        fn app_at(now: Instant) -> App {
            let mut app = App::new(builtins());
            for s in app.sources.iter_mut() {
                s.state.next_at = now + Duration::from_secs(60);
            }
            app
        }

        #[test]
        fn poll_wait_checks_often_while_a_probe_runs() {
            let now = Instant::now();
            let mut app = app_at(now);
            // Codex was due; starting its probe must not leave the wakeup in the past.
            app.sources[CODEX].state.next_at = now - Duration::from_secs(1);
            app.sources[CODEX].state.start_probe(false);
            assert_eq!(poll_wait(&app, now), PROBE_CHECK);
        }

        #[test]
        fn poll_wait_is_one_second_when_idle() {
            let now = Instant::now();
            assert_eq!(poll_wait(&app_at(now), now), Duration::from_secs(1));
        }

        #[test]
        fn poll_wait_is_short_for_a_due_fetch_but_never_zero() {
            let now = Instant::now();
            let mut app = app_at(now);
            app.sources[CLAUDE].state.next_at = now + Duration::from_millis(40);
            assert_eq!(poll_wait(&app, now), Duration::from_millis(40));
            app.sources[CLAUDE].state.next_at = now - Duration::from_secs(1);
            assert_eq!(poll_wait(&app, now), Duration::from_millis(10));
        }

        #[test]
        fn busy_overdue_source_does_not_pin_the_wakeup() {
            let now = Instant::now();
            let mut app = app_at(now);
            // A probe that outran DEFAULT_POLL (a timeout above 300 s): its next_at has passed.
            app.sources[CODEX].state.busy = true;
            app.sources[CODEX].state.next_at = now - Duration::from_secs(1);
            assert_eq!(next_wakeup(&app), Some(now + Duration::from_secs(60)));
            assert_eq!(poll_wait(&app, now), PROBE_CHECK, "must not spin at the 10 ms floor");
            // Once the probe's result is applied, its next fetch counts again.
            app.sources[CODEX].state.apply(window_resetting_at(unix_now() + 30));
            assert!(!app.sources[CODEX].state.busy);
            assert_eq!(next_wakeup(&app), Some(app.sources[CODEX].state.next_at));
        }

        #[test]
        fn busy_source_due_soon_does_not_shorten_the_probe_check() {
            let now = Instant::now();
            let mut app = app_at(now);
            app.sources[DEVIN].state.busy = true;
            app.sources[DEVIN].state.next_at = now + Duration::from_millis(40);
            assert_eq!(poll_wait(&app, now), PROBE_CHECK);
        }

        #[test]
        fn idle_overdue_source_still_wakes_at_once_beside_a_busy_one() {
            let now = Instant::now();
            let mut app = app_at(now);
            app.sources[CODEX].state.busy = true;
            app.sources[CODEX].state.next_at = now - Duration::from_secs(1);
            app.sources[DEVIN].state.next_at = now - Duration::from_secs(1);
            assert_eq!(next_wakeup(&app), Some(app.sources[DEVIN].state.next_at));
            assert_eq!(poll_wait(&app, now), Duration::from_millis(10));
            app.sources[DEVIN].state.next_at = now + Duration::from_millis(40);
            assert_eq!(poll_wait(&app, now), Duration::from_millis(40));
        }

        #[test]
        fn all_sources_busy_waits_probe_check() {
            let now = Instant::now();
            let mut app = app_at(now);
            for s in app.sources.iter_mut().map(|s| &mut s.state) {
                s.busy = true;
                s.next_at = now - Duration::from_secs(1);
            }
            assert_eq!(next_wakeup(&app), None);
            assert_eq!(poll_wait(&app, now), PROBE_CHECK);
        }

        #[test]
        fn registry_keeps_the_row_order_ids_and_the_resolve_mode() {
            let ids: Vec<_> = builtins().iter().map(|p| p.id()).collect();
            assert_eq!(ids, ["claude", "codex", "devin"]);
            let modes: Vec<_> = builtins().iter().filter_map(|p| p.hidden_mode()).map(|(arg, _)| arg).collect();
            assert_eq!(modes, [limits_devin::RESOLVE_ARG]);
            let polls: Vec<_> = builtins().iter().map(|p| p.poll()).collect();
            assert_eq!(polls, [Duration::from_secs(15), DEFAULT_POLL, DEFAULT_POLL]);
        }

        #[test]
        fn help_text_is_unchanged_for_the_built_in_providers() {
            assert_eq!(
                help_text(&builtins(), &[]),
                "limits-tui — Claude / Codex / Devin usage limits in one TUI\n\
                 \n\
                 Usage: limits-tui [--once]\n\
                 \n\
                 Keys: r refresh all · q / Esc / Ctrl-C quit\n\
                 \n\
                 Runs fine over SSH. Env: CODEX_BIN, CODEX_LIMITS_TIMEOUT,\n\
                 DEVIN_CREDENTIALS, DEVIN_LIMITS_TIMEOUT."
            );
        }
    }
}
