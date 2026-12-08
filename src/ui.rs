use ratatui::{
    Frame,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

use crate::{App, SourceState};
use limits_plugin::{Provider, unix_now};

const METER_W: usize = 12;
const NAME_W: usize = 8;

/// "48m", "4h 48m", "2d 2h" — same shapes as the mods.
fn countdown(secs: i64) -> String {
    let m = secs.max(0) / 60;
    if m < 60 {
        format!("{m}m")
    } else if m < 1440 {
        format!("{}h {}m", m / 60, m % 60)
    } else {
        format!("{}d {}h", m / 1440, (m % 1440) / 60)
    }
}

/// "5m", "3h", "2d" — age of a fetch/capture.
fn age(secs: i64) -> String {
    let m = (secs / 60).max(1);
    if m < 60 {
        format!("{m}m")
    } else if m < 1440 {
        format!("{}h", m / 60)
    } else {
        format!("{}d", m / 1440)
    }
}

fn level_color(pct: f64) -> Option<Color> {
    if pct >= 95.0 {
        Some(Color::Red)
    } else if pct >= 80.0 {
        Some(Color::Yellow)
    } else {
        None
    }
}

fn meter(pct: f64) -> String {
    let filled = ((pct.clamp(0.0, 100.0) / 100.0) * METER_W as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(METER_W - filled))
}

fn dim_style() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn source_row(provider: &dyn Provider, state: &SourceState) -> Line<'static> {
    let b = provider.brand();
    let (r, g, blue) = b.rgb;
    let now = unix_now();

    // A source whose data carries its own age (Claude's capture) dims when it
    // is old; the others dim on stale-after-error. Any source dims while a
    // manual refresh is in flight.
    let stale = match provider.stale_after() {
        Some(secs) => state.last.as_ref().is_some_and(|d| now.saturating_sub(d.fetched_at) > secs),
        None => state.error.is_some() && state.last.is_some(),
    };
    let dimmed = stale || (state.updating && state.busy);
    let fg = if dimmed { Color::DarkGray } else { Color::White };

    let mut spans = vec![
        Span::styled(
            format!(" {} ", b.icon),
            Style::default().fg(if dimmed { Color::DarkGray } else { Color::Rgb(r, g, blue) }),
        ),
        Span::styled(
            format!("{:<width$}", b.name, width = NAME_W),
            Style::default().fg(fg).add_modifier(Modifier::BOLD),
        ),
    ];

    match (&state.last, &state.error) {
        (Some(data), error) => {
            // The last refresh failed: say why, next to the name so a narrow
            // terminal can't clip it, and a sign-in problem doesn't look like
            // ordinary staleness.
            if let Some(e) = error {
                let msg = if e.code == limits_plugin::ErrorCode::Failed { "update failed" } else { e.code.label() };
                spans.push(Span::styled(format!("{msg}  ·  "), dim_style()));
            }
            let live: Vec<_> = data.windows.iter().filter(|w| w.resets_at > now).collect();
            if live.is_empty() {
                spans.push(Span::styled("…", dim_style()));
            }
            for (i, w) in live.iter().enumerate() {
                if i > 0 {
                    spans.push(Span::styled("  ·  ", dim_style()));
                }
                let pct = w.used_percent;
                let level = if dimmed { Some(Color::DarkGray) } else { level_color(pct) };
                let bar_color = level.unwrap_or(if dimmed { Color::DarkGray } else { Color::Gray });
                spans.push(Span::styled(format!("{} ", w.label), dim_style()));
                spans.push(Span::styled(meter(pct), Style::default().fg(bar_color)));
                spans.push(Span::styled(
                    format!(" {:>3}%", pct.round() as i64),
                    Style::default().fg(level.unwrap_or(fg)),
                ));
                spans.push(Span::styled(format!(" {}", countdown(w.resets_at - now)), Style::default().fg(fg)));
            }
            if let Some(micros) = data.overage_micros.filter(|m| *m > 0) {
                spans.push(Span::styled("  ·  ", dim_style()));
                spans.push(Span::styled(format!("${:.2} over", micros as f64 / 1e6), dim_style()));
            }
            if let Some(plan) = &data.plan {
                spans.push(Span::styled("  ·  ", dim_style()));
                spans.push(Span::styled(plan.clone(), dim_style()));
            }
        }
        (None, Some(e)) => {
            let msg = match provider.no_data_hint() {
                Some(hint) if e.code == limits_plugin::ErrorCode::NoData => hint,
                _ => e.code.label(),
            };
            spans.push(Span::styled(msg, dim_style()));
        }
        (None, None) => spans.push(Span::styled("…", dim_style())),
    }

    if let Some(d) = &state.last {
        if stale {
            spans.push(Span::styled(format!("  ·  {} ago", age(now.saturating_sub(d.fetched_at))), dim_style()));
        }
    } else if state.busy {
        spans.push(Span::styled("  updating…", dim_style()));
    }

    Line::from(spans)
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let outer = Block::default().borders(Borders::ALL).title(" limits ");
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let n = app.sources.len();
    let mut constraints = vec![Constraint::Length(1)]; // padding
    constraints.extend(std::iter::repeat_n(Constraint::Length(1), n)); // one row per source
    constraints.push(Constraint::Min(1)); // gap
    constraints.push(Constraint::Length(1)); // help
    let rows = Layout::vertical(constraints).split(inner);

    for (src, row) in app.sources.iter().zip(&rows[1..=n]) {
        f.render_widget(Paragraph::new(source_row(src.provider, &src.state)), *row);
    }

    let help = Line::from(vec![
        Span::styled(" r", Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        Span::styled(" refresh   ", dim_style()),
        Span::styled("q", Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        Span::styled(" quit", dim_style()),
    ]);
    f.render_widget(Paragraph::new(help), rows[n + 2]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fakes;
    // The tests gated on every provider feature check the built-in providers'
    // rows; the rest run in every build.
    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    use limits_claude::{CLAUDE_STALE_SECS, Claude};
    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    use limits_codex::Codex;
    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    use limits_devin::Devin;
    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    use limits_plugin::{DEFAULT_POLL, ErrorCode, FetchOk, ProbeError, UsageWindow};

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    fn cached(resets_in: i64, fetched_ago: i64) -> FetchOk {
        let now = unix_now();
        FetchOk {
            windows: vec![UsageWindow { label: "5h", used_percent: 42.0, resets_at: now + resets_in }],
            plan: None,
            overage_micros: None,
            fetched_at: now - fetched_ago,
        }
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    fn row_text(provider: &dyn Provider, last: Option<FetchOk>, error: Option<ErrorCode>) -> String {
        let mut state = SourceState::new(DEFAULT_POLL);
        state.last = last;
        state.error = error.map(|code| ProbeError::new(code, "detail"));
        source_row(provider, &state).spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn codex_cached_with_auth_error_shows_not_signed_in() {
        let text = row_text(&Codex, Some(cached(3600, 60)), Some(ErrorCode::NotSignedIn));
        assert!(text.contains("42%"), "{text}");
        assert!(text.contains("not signed in"), "{text}");
        assert!(text.contains("ago"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn codex_cached_with_generic_error_shows_update_failed() {
        let text = row_text(&Codex, Some(cached(3600, 60)), Some(ErrorCode::Failed));
        assert!(text.contains("update failed"), "{text}");
        assert!(text.contains("ago"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn devin_cached_with_timeout_shows_timeout() {
        let text = row_text(&Devin, Some(cached(3600, 60)), Some(ErrorCode::Timeout));
        assert!(text.contains("timeout"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn codex_expired_windows_with_auth_error_shows_not_signed_in() {
        let text = row_text(&Codex, Some(cached(-10, 600)), Some(ErrorCode::NotSignedIn));
        assert!(text.contains('…'), "{text}");
        assert!(text.contains("not signed in"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn claude_fresh_with_error_shows_update_failed_without_age() {
        let text = row_text(&Claude, Some(cached(3600, 60)), Some(ErrorCode::Failed));
        assert!(text.contains("update failed"), "{text}");
        assert!(!text.contains("ago"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn claude_stale_with_error_shows_label_and_age() {
        let text = row_text(&Claude, Some(cached(3600, CLAUDE_STALE_SECS + 60)), Some(ErrorCode::Failed));
        assert!(text.contains("update failed"), "{text}");
        assert!(text.contains("ago"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn cached_without_error_shows_no_error_label() {
        for provider in [&Claude as &dyn Provider, &Codex, &Devin] {
            let text = row_text(provider, Some(cached(3600, 60)), None);
            assert!(text.contains("42%"), "{text}");
            for label in ["update failed", "not signed in", "timeout", "ago"] {
                assert!(!text.contains(label), "{text}");
            }
        }
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn error_label_is_visible_on_a_narrow_terminal() {
        let mut last = cached(3 * 3600, 600);
        last.windows.push(UsageWindow { label: "wk", used_percent: 63.0, resets_at: unix_now() + 4 * 86400 });
        last.plan = Some("plus".into());
        let mut codex = SourceState::new(DEFAULT_POLL);
        codex.last = Some(last);
        codex.error = Some(ProbeError::new(ErrorCode::NotSignedIn, "detail"));
        let mut app = App::new(crate::providers());
        app.sources[1].state = codex;

        // Rows: border, padding, Claude, Codex.
        let row = &screen(&app, 8)[3];
        assert!(row.contains("Codex"), "{row}");
        assert!(row.contains("not signed in"), "{row}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn extreme_capture_times_render_without_overflow() {
        for fetched_at in [i64::MIN, i64::MIN + 1, i64::MAX] {
            let mut last = cached(3600, 0);
            last.fetched_at = fetched_at;
            let text = row_text(&Claude, Some(last), None);
            assert!(text.contains("42%"), "{fetched_at}: {text}");
        }
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn no_cache_with_auth_error_shows_not_signed_in() {
        let text = row_text(&Codex, None, Some(ErrorCode::NotSignedIn));
        assert!(text.contains("not signed in"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn no_data_hint_replaces_the_label_only_for_a_provider_that_has_one() {
        let text = row_text(&Claude, None, Some(ErrorCode::NoData));
        assert!(text.contains("start a Claude Code session"), "{text}");
        let text = row_text(&Codex, None, Some(ErrorCode::NoData));
        assert!(text.contains("no data") && !text.contains("session"), "{text}");
        let text = row_text(&Claude, None, Some(ErrorCode::Failed));
        assert!(text.contains("unavailable") && !text.contains("session"), "{text}");
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn old_data_dims_only_a_provider_with_stale_after() {
        let old = || Some(cached(3600, CLAUDE_STALE_SECS + 60));
        assert!(row_text(&Claude, old(), None).contains("ago"));
        assert!(!row_text(&Codex, old(), None).contains("ago"));
        assert!(row_text(&Codex, old(), Some(ErrorCode::Failed)).contains("ago"));
    }

    /// The rows on screen, one string per buffer line.
    fn screen(app: &App, height: u16) -> Vec<String> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height).map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect()).collect()
    }

    #[test]
    fn draws_the_frame_with_no_sources() {
        let rows = screen(&App::new(Vec::new()), 8);
        assert!(rows[0].contains("limits"), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("refresh") && r.contains("quit")), "{rows:?}");
    }

    #[test]
    fn draws_one_row_per_provider_in_order() {
        for n in [1, 4] {
            let app = App::new(fakes().into_iter().take(n).collect());
            let rows = screen(&app, 10);
            let names = ["Alpha", "Bravo", "Charlie", "Delta"];
            // Rows: border, padding, then one per source.
            for (i, name) in names.iter().enumerate() {
                assert_eq!(rows[2 + i].contains(name), i < n, "{n} sources, row {i}: {}", rows[2 + i]);
            }
            assert!(rows[8].contains("refresh") && rows[8].contains("quit"), "{}", rows[8]);
        }
    }

    #[cfg(all(feature = "claude", feature = "codex", feature = "devin"))]
    #[test]
    fn built_in_rows_keep_their_order() {
        let rows = screen(&App::new(crate::providers()), 8);
        assert!(rows[2].contains("Claude") && rows[3].contains("Codex") && rows[4].contains("Devin"), "{rows:?}");
    }
}
