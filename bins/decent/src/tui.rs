//! decent TUI — the primary node-local operator surface (W3.11).
//!
//! A live terminal dashboard over the supervisor's observability channels:
//! connection state, node identity, the current job + progress, job counters,
//! an update-available indicator, and a scrolling log tail. `q`/Esc/Ctrl-C quit.
//!
//! Architecture: `run()` is the blocking entry on the main thread. The async
//! connection loop runs in a sibling tokio task (spawned by the caller) and
//! pushes `SupervisorStatus` (watch) + `LogLine` (broadcast) into the channels
//! we read here. Quitting drops/sends the oneshot shutdown so the connection
//! task exits cleanly.
//!
//! The TUI is a foreground supervisor (like `start`), not a view onto the
//! daemon: it makes its own connection. Don't run it alongside an installed
//! daemon on the same machine (two sockets, one device token) — pause/uninstall
//! the daemon first, or run the TUI on a machine that isn't daemon-managed.

use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{execute, ExecutableCommand};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph};
use ratatui::{Frame, Terminal};
use tokio::sync::{broadcast, oneshot, watch};

use supervisor_core::keepawake::KeepAwakeState;
use supervisor_core::status::{ConnectionState, JobPhase, LogLevel, LogLine, SupervisorStatus};

/// Max log lines kept in the on-screen ring buffer.
const LOG_RING: usize = 500;
/// Event-poll interval — also caps the render rate.
const TICK: Duration = Duration::from_millis(120);

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Run the TUI until the user quits (q/Esc/Ctrl-C). Restores the terminal on
/// return — including on error or panic (via the panic hook installed here).
pub fn run(
    mut status_rx: watch::Receiver<SupervisorStatus>,
    mut log_rx: broadcast::Receiver<LogLine>,
    shutdown_tx: oneshot::Sender<()>,
) -> anyhow::Result<()> {
    let mut terminal = setup_terminal()?;

    // If the TUI panics, restore the terminal so the user isn't left stuck in
    // raw mode / the alternate screen. Chains to the original hook (which
    // prints the panic) after cleanup.
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original_hook(info);
    }));

    let mut logs: VecDeque<LogLine> = VecDeque::with_capacity(LOG_RING);
    // Keep the shutdown sender; send on clean quit. If we return early via `?`,
    // dropping it signals Closed to the connection loop → it exits too.
    let mut shutdown_tx = Some(shutdown_tx);

    let result = run_loop(
        &mut terminal,
        &mut status_rx,
        &mut log_rx,
        &mut logs,
        &mut shutdown_tx,
    );

    // Always restore the terminal, even if the loop errored.
    let restore = restore_terminal(&mut terminal);
    result?;
    restore?;
    Ok(())
}

fn setup_terminal() -> io::Result<Term> {
    enable_raw_mode()?;
    io::stdout().execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(io::stdout());
    Terminal::new(backend)
}

fn restore_terminal(terminal: &mut Term) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn run_loop(
    terminal: &mut Term,
    status_rx: &mut watch::Receiver<SupervisorStatus>,
    log_rx: &mut broadcast::Receiver<LogLine>,
    logs: &mut VecDeque<LogLine>,
    shutdown_tx: &mut Option<oneshot::Sender<()>>,
) -> anyhow::Result<()> {
    loop {
        // Drain any new log lines into the ring buffer (newest at the back).
        while let Ok(line) = log_rx.try_recv() {
            push_log(logs, line);
        }

        let status = status_rx.borrow().clone();
        terminal.draw(|f| draw(f, &status, logs))?;

        // Block up to TICK for input; if none, loop redraws (progress/logs).
        if !event::poll(TICK)? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            let quit = matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL));
            if quit {
                if let Some(tx) = shutdown_tx.take() {
                    let _ = tx.send(());
                }
                return Ok(());
            }
            // `p`: pause or resume this node (the same switch as
            // `decent available off|on`; the node applies it within 2 s).
            if key.code == KeyCode::Char('p') {
                if let Ok(dir) = crate::config_dir() {
                    let _ = crate::set_locally_paused(&dir, !status.locally_paused);
                }
            }
        }
    }
}

fn draw(frame: &mut Frame, status: &SupervisorStatus, logs: &VecDeque<LogLine>) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),  // title bar
            Constraint::Length(10), // status + job row
            Constraint::Min(8),     // logs
            Constraint::Length(1),  // footer
        ])
        .split(area);

    draw_title_bar(frame, chunks[0], status);
    draw_status_and_job(frame, chunks[1], status);
    draw_logs(frame, chunks[2], logs);
    draw_footer(frame, chunks[3], status);
}

fn draw_title_bar(frame: &mut Frame, area: Rect, status: &SupervisorStatus) {
    let conn_color = connection_color(status.connection);
    let conn_label = format!("{:?}", status.connection); // Disconnected | ... | Registered
    let version = status
        .node_identity
        .as_ref()
        .map(|i| i.supervisor_version.as_str())
        .unwrap_or("decent");
    // A short marker only: the full sentence (same words as `decent status`)
    // lives in the footer, which spans the whole width — here, after the
    // dispatch URL, it was truncated on a 100-column terminal.
    let update = match &status.update_available {
        Some(_) => "  ⚠ update available".to_string(),
        None => String::new(),
    };
    let line = Line::from(vec![
        Span::styled(
            format!(" {version} "),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw("·"),
        Span::styled(format!(" {conn_label} "), Style::default().fg(conn_color)),
        Span::raw("·"),
        Span::styled(
            format!(
                " {} ",
                status.dispatch_url.as_deref().unwrap_or("no dispatch url")
            ),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(update, Style::default().fg(Color::Yellow)),
    ]);
    let block = Block::default().borders(Borders::ALL).style(
        Style::default()
            .bg(Color::Black)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_widget(Paragraph::new(line).block(block), area);
}

fn draw_status_and_job(frame: &mut Frame, area: Rect, status: &SupervisorStatus) {
    let row = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);
    draw_status_panel(frame, row[0], status);
    draw_job_panel(frame, row[1], status);
}

fn draw_status_panel(frame: &mut Frame, area: Rect, status: &SupervisorStatus) {
    let id = status.node_identity.as_ref();
    let mut lines: Vec<Line> = vec![
        kv(
            "connection",
            format!("{:?}", status.connection),
            connection_color(status.connection),
        ),
        kv(
            "real jobs",
            if status.allow_real_jobs {
                "enabled"
            } else {
                "disabled (smoke)"
            },
            if status.allow_real_jobs {
                Color::Green
            } else {
                Color::DarkGray
            },
        ),
        kv(
            "available",
            crate::availability_text(
                status.locally_paused,
                status.dashboard_paused,
                status.browser_unavailable.as_deref(),
                // Asked only while Chrome is blocked (a launchd call per redraw
                // would be waste).
                status.browser_unavailable.is_some()
                    && supervisor_core::mac_session::nobody_logged_in(),
            ),
            if status.locally_paused
                || status.dashboard_paused
                || status.browser_unavailable.is_some()
            {
                Color::Yellow
            } else {
                Color::Green
            },
        ),
        kv(
            "sleep",
            crate::sleep_line(
                supervisor_core::keepawake::available_state(),
                crate::on_battery_power_cached(),
            ),
            Color::DarkGray,
        ),
        kv(
            "chip",
            id.map(|i| i.chip.as_str()).unwrap_or("—"),
            Color::Reset,
        ),
        kv(
            "platform",
            id.map(|i| i.platform.as_str()).unwrap_or("—"),
            Color::Reset,
        ),
        kv(
            "protocol",
            id.map(|i| format!("v{}", i.protocol_version))
                .unwrap_or("—".to_string()),
            Color::Reset,
        ),
        kv(
            "completed / failed / canceled",
            format!(
                "{} / {} / {}",
                status.jobs_completed, status.jobs_failed, status.jobs_canceled
            ),
            Color::Reset,
        ),
    ];
    if let Some(e) = &status.last_error {
        lines.push(Line::from(vec![
            Span::styled("last error ", Style::default().fg(Color::DarkGray)),
            Span::styled(e.as_str(), Style::default().fg(Color::Red)),
        ]));
    }

    let block = Block::default().borders(Borders::ALL).title("Status");
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// The job panel's power row: wording from `crate::idle_sleep_label`, color
/// from the outcome (green = held, red = failed, yellow = no implementation,
/// gray = no guard alive yet).
fn idle_sleep_line(state: Option<KeepAwakeState>) -> Line<'static> {
    let color = match state {
        Some(KeepAwakeState::Held) => Color::Green,
        Some(KeepAwakeState::FailedToAcquire) => Color::Red,
        Some(KeepAwakeState::Unavailable) => Color::Yellow,
        None => Color::DarkGray,
    };
    Line::from(vec![
        Span::styled("power ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("idle-sleep: {}", crate::idle_sleep_label(state)),
            Style::default().fg(color),
        ),
    ])
}

fn draw_job_panel(frame: &mut Frame, area: Rect, status: &SupervisorStatus) {
    // SLOTS (0.1.0): a model task shows here when no render runs, and in
    // the title when both run.
    let title = match (&status.current_job, &status.current_task) {
        (Some(_), Some(task)) => format!(
            "Current job · model task {} {}%",
            task.tier,
            (task.progress.clamp(0.0, 1.0) * 100.0) as u16
        ),
        (None, Some(_)) => "Current model task".to_string(),
        _ => "Current job".to_string(),
    };
    let block = Block::default().borders(Borders::ALL).title(title);
    match status.current_job.as_ref().or(status.current_task.as_ref()) {
        None => {
            frame.render_widget(
                Paragraph::new("idle — waiting for a job")
                    .style(Style::default().fg(Color::DarkGray))
                    .block(block),
                area,
            );
        }
        Some(job) => {
            let inner = block.inner(area);
            frame.render_widget(block, area);
            let pct = (job.progress.clamp(0.0, 1.0) * 100.0) as u16;
            let phase_label = phase_text(job.phase);
            let phase_color = phase_color(job.phase);
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(3), Constraint::Min(0)])
                .split(inner);
            let info = Paragraph::new(vec![
                Line::from(vec![
                    Span::styled("job ", Style::default().fg(Color::DarkGray)),
                    Span::raw(&job.id),
                ]),
                Line::from(vec![
                    Span::styled("tier ", Style::default().fg(Color::DarkGray)),
                    Span::raw(&job.tier),
                    Span::raw("   "),
                    Span::styled("phase ", Style::default().fg(Color::DarkGray)),
                    Span::styled(phase_label, Style::default().fg(phase_color)),
                ]),
                // Packet 20 / B-5: idle-sleep indicator. Reads the guard's
                // ACTUAL outcome (keepawake.rs) — "held" only when a live
                // caffeinate child exists; otherwise it says what happened.
                idle_sleep_line(supervisor_core::keepawake::current_state()),
            ]);
            frame.render_widget(info, chunks[0]);
            let gauge = Gauge::default()
                .block(Block::default().borders(Borders::ALL).title("progress"))
                .gauge_style(gauge_style(job.phase))
                .percent(pct);
            frame.render_widget(gauge, chunks[1]);
        }
    }
}

fn draw_logs(frame: &mut Frame, area: Rect, logs: &VecDeque<LogLine>) {
    let block = Block::default().borders(Borders::ALL).title("Log");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // Bottom-pinned: show only the newest lines that fit the inner height, so
    // the tail stays in view as new lines arrive.
    let height = inner.height as usize;
    let start = tail_start(logs.len(), height);
    let lines: Vec<Line> = logs
        .iter()
        .skip(start)
        .map(|l| {
            let (tag, color) = level_tag(l.level);
            Line::from(vec![
                Span::styled(
                    format!("{} ", fmt_time(l.timestamp_ms)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{tag} "), Style::default().fg(color)),
                Span::raw(&l.message),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_footer(frame: &mut Frame, area: Rect, status: &SupervisorStatus) {
    let real = if status.allow_real_jobs {
        ""
    } else {
        "   (smoke mode — not accepting jobs)"
    };
    // Same words as `decent status` (main.rs `update_line`): "up to date"
    // only when Registered, "unknown (…)" otherwise, the upgrade nudge when
    // dispatch named a newer version. Yellow only when there is something
    // to do.
    let update = crate::update_line(
        status.update_available.as_deref(),
        &format!("{:?}", status.connection),
    );
    let update_color = if status.update_available.is_some() {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    let line = Line::from(vec![
        Span::styled(
            format!(" q/Esc quit  ·  p pause/resume  ·  Ctrl-C quit{real}  ·  "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(update, Style::default().fg(update_color)),
    ]);
    frame.render_widget(Paragraph::new(line).alignment(Alignment::Left), area);
}

// ── helpers ────────────────────────────────────────────────────────────────

/// Append to the on-screen ring: at `LOG_RING` lines the OLDEST is dropped.
fn push_log(logs: &mut VecDeque<LogLine>, line: LogLine) {
    if logs.len() >= LOG_RING {
        logs.pop_front();
    }
    logs.push_back(line);
}

/// First index to draw so that the newest `height` lines fill the panel
/// bottom-up. Fewer lines than rows → start at 0.
fn tail_start(len: usize, height: usize) -> usize {
    len.saturating_sub(height)
}

fn kv(label: &str, value: impl std::fmt::Display, value_color: Color) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<28}"), Style::default().fg(Color::DarkGray)),
        Span::styled(value.to_string(), Style::default().fg(value_color)),
    ])
}

fn connection_color(state: ConnectionState) -> Color {
    match state {
        ConnectionState::Registered => Color::Green,
        ConnectionState::Connected => Color::Cyan,
        ConnectionState::Connecting => Color::Yellow,
        ConnectionState::Reconnecting => Color::Yellow,
        ConnectionState::Disconnected => Color::Red,
    }
}

fn phase_text(phase: JobPhase) -> &'static str {
    match phase {
        JobPhase::Downloading => "downloading",
        JobPhase::Rendering => "rendering",
        JobPhase::Uploading => "uploading",
        JobPhase::Done => "done",
        JobPhase::Failed => "failed",
        JobPhase::Canceled => "canceled",
    }
}

fn phase_color(phase: JobPhase) -> Color {
    match phase {
        JobPhase::Rendering | JobPhase::Downloading | JobPhase::Uploading => Color::Cyan,
        JobPhase::Done => Color::Green,
        JobPhase::Failed | JobPhase::Canceled => Color::Red,
    }
}

fn gauge_style(phase: JobPhase) -> Style {
    match phase {
        JobPhase::Rendering | JobPhase::Downloading | JobPhase::Uploading => {
            Style::default().fg(Color::Cyan)
        }
        JobPhase::Done => Style::default().fg(Color::Green),
        JobPhase::Failed | JobPhase::Canceled => Style::default().fg(Color::Red),
    }
}

fn level_tag(level: LogLevel) -> (&'static str, Color) {
    match level {
        LogLevel::Error => ("ERROR", Color::Red),
        LogLevel::Warn => ("WARN ", Color::Yellow),
        LogLevel::Info => ("INFO ", Color::Cyan),
        LogLevel::Debug => ("DEBUG", Color::DarkGray),
    }
}

/// Format epoch millis as HH:MM:SS (UTC). Local time would need chrono; UTC
/// keeps the dependency footprint at zero, and in a live tail the relative
/// order is what matters.
fn fmt_time(ms: u64) -> String {
    let secs = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use supervisor_core::status::JobStatus;

    fn line(msg: &str) -> LogLine {
        LogLine {
            timestamp_ms: 0,
            level: LogLevel::Info,
            message: msg.to_string(),
        }
    }

    #[test]
    fn push_log_caps_the_ring_at_log_ring_and_drops_the_oldest() {
        let mut logs = VecDeque::new();
        for i in 0..LOG_RING + 3 {
            push_log(&mut logs, line(&format!("line {i}")));
        }
        assert_eq!(logs.len(), LOG_RING);
        assert_eq!(logs.front().unwrap().message, "line 3");
        assert_eq!(
            logs.back().unwrap().message,
            format!("line {}", LOG_RING + 2)
        );
    }

    #[test]
    fn tail_start_pins_the_newest_lines() {
        assert_eq!(tail_start(10, 4), 6);
        assert_eq!(tail_start(3, 10), 0);
        assert_eq!(tail_start(0, 0), 0);
        assert_eq!(tail_start(7, 7), 0);
    }

    #[test]
    fn fmt_time_wraps_at_24h_utc() {
        assert_eq!(fmt_time(0), "00:00:00");
        assert_eq!(fmt_time(86_399_000), "23:59:59");
        assert_eq!(fmt_time(86_400_000), "00:00:00");
        assert_eq!(fmt_time(3_661_500), "01:01:01");
    }

    #[test]
    fn phase_text_and_level_tag_cover_every_variant() {
        // Exhaustive by construction: a new variant fails to compile here.
        for phase in [
            JobPhase::Downloading,
            JobPhase::Rendering,
            JobPhase::Uploading,
            JobPhase::Done,
            JobPhase::Failed,
            JobPhase::Canceled,
        ] {
            let text = match phase {
                JobPhase::Downloading => "downloading",
                JobPhase::Rendering => "rendering",
                JobPhase::Uploading => "uploading",
                JobPhase::Done => "done",
                JobPhase::Failed => "failed",
                JobPhase::Canceled => "canceled",
            };
            assert_eq!(phase_text(phase), text);
        }
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
        ] {
            let (tag, _) = level_tag(level);
            assert_eq!(
                tag.trim().to_lowercase(),
                format!("{level:?}").to_lowercase()
            );
        }
    }

    fn registered_idle() -> SupervisorStatus {
        SupervisorStatus {
            connection: ConnectionState::Registered,
            dispatch_url: Some("wss://decent-render-dispatch.fly.dev/ws".into()),
            allow_real_jobs: true,
            ..SupervisorStatus::default()
        }
    }

    fn screen(
        width: u16,
        height: u16,
        status: &SupervisorStatus,
        logs: &VecDeque<LogLine>,
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, status, logs)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn update_text_matches_decent_status() {
        let logs = VecDeque::new();
        let registered = screen(100, 30, &registered_idle(), &logs);
        assert!(registered.contains("up to date"), "{registered}");

        let mut disconnected = registered_idle();
        disconnected.connection = ConnectionState::Disconnected;
        let text = screen(100, 30, &disconnected, &logs);
        assert!(text.contains("unknown"), "{text}");
        assert!(!text.contains("up to date"), "{text}");

        let mut outdated = registered_idle();
        outdated.update_available = Some("0.0.10".into());
        let text = screen(100, 30, &outdated, &logs);
        assert!(text.contains("0.0.10"), "{text}");
        assert!(text.contains("decent upgrade"), "{text}");
    }

    #[test]
    fn whole_screen_renders_idle_registered_with_logs() {
        let mut logs = VecDeque::new();
        push_log(&mut logs, line("payload cached"));
        push_log(&mut logs, line("registered with dispatch"));
        let text = screen(100, 30, &registered_idle(), &logs);
        assert!(text.contains("Registered"), "{text}");
        assert!(text.contains("idle — waiting for a job"), "{text}");
        assert!(text.contains("payload cached"), "{text}");
        assert!(text.contains("registered with dispatch"), "{text}");
    }

    #[test]
    fn whole_screen_renders_a_job_mid_render() {
        let mut status = registered_idle();
        status.current_job = Some(JobStatus {
            id: "job_abc123".into(),
            tier: "community".into(),
            progress: 0.42,
            phase: JobPhase::Rendering,
        });
        let text = screen(100, 30, &status, &VecDeque::new());
        assert!(text.contains("rendering"), "{text}");
        assert!(text.contains("42%"), "{text}");
        assert!(text.contains("job_abc123"), "{text}");
    }

    #[test]
    fn a_tiny_terminal_does_not_panic() {
        let mut status = registered_idle();
        status.current_job = Some(JobStatus {
            id: "job_tiny".into(),
            tier: "company".into(),
            progress: 0.5,
            phase: JobPhase::Uploading,
        });
        let mut logs = VecDeque::new();
        for i in 0..50 {
            push_log(&mut logs, line(&format!("l{i}")));
        }
        let _ = screen(20, 8, &status, &logs);
        let _ = screen(1, 1, &status, &logs);
    }
}
