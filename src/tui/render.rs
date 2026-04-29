use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Wrap},
};

use super::state::{BrokerState, LogLevel, ScpOp};

pub fn render(frame: &mut Frame, state: &BrokerState, log_scroll: u16, show_cert_dialog: bool) -> u16 {
    let area = frame.area();

    // Title bar + content
    let [title_area, content_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .areas(area);

    render_title(frame, title_area);

    // Panels (top 55%) + logs (bottom 45%)
    let [panels_area, logs_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .areas(content_area);

    // Frontends (left 50%) | backends (right 50%)
    let [frontends_area, backends_area] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(panels_area);

    // Left: DIMSE SCP (70%) + DICOMWeb HTTP (30%)
    let [scp_area, http_fe_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .areas(frontends_area);

    // Right top: DIMSE SCU | DICOMWeb backend (50/50 horizontal)
    // Right bottom: Archive
    let [backends_top, archive_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(backends_area);

    let [scu_area, dw_be_area] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(backends_top);

    render_scp_panel(frame, state, scp_area);
    render_http_frontend_panel(frame, state, http_fe_area);
    render_scu_panel(frame, state, scu_area);
    render_dw_backend_panel(frame, state, dw_be_area);
    render_archive_panel(frame, state, archive_area);
    let log_max_scroll = render_logs_panel(frame, state, logs_area, log_scroll);

    if show_cert_dialog && state.cfg.frontend_tls {
        render_cert_dialog(frame, state);
    }

    log_max_scroll
}

fn render_title(frame: &mut Frame, area: Rect) {
    let text = format!(
        " dicom-broker {}   │   q quit   c cert details   ↑↓ scroll logs",
        env!("CARGO_PKG_VERSION"),
    );
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().bg(Color::DarkGray).fg(Color::White)),
        area,
    );
}

fn render_cert_dialog(frame: &mut Frame, state: &BrokerState) {
    let popup = centered_rect(85, 70, frame.area());
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        "Press c or Esc to close",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(""));

    if let Some(info) = &state.cfg.frontend_tls_cert {
        lines.push(Line::from(format!("Certificate file: {}", info.cert_path)));
        lines.push(Line::from(format!("Private key file: {}", info.key_path)));

        if let Some(subject) = &info.subject {
            lines.push(Line::from(format!("Subject: {subject}")));
        }
        if let Some(issuer) = &info.issuer {
            lines.push(Line::from(format!("Issuer: {issuer}")));
        }
        if let Some(serial) = &info.serial {
            lines.push(Line::from(format!("Serial: {serial}")));
        }
        if let Some(not_before) = &info.not_before {
            lines.push(Line::from(format!("Not before: {not_before}")));
        }
        if let Some(not_after) = &info.not_after {
            lines.push(Line::from(format!("Not after: {not_after}")));
        }

        if info.sans.is_empty() {
            lines.push(Line::from("SAN: (none)"));
        } else {
            lines.push(Line::from("SAN:"));
            for san in &info.sans {
                lines.push(Line::from(format!("  - {san}")));
            }
        }

        if let Some(err) = &info.parse_error {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("Certificate parse warning: {err}"),
                Style::default().fg(Color::Yellow),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "TLS certificate details are unavailable.",
            Style::default().fg(Color::Yellow),
        )));
    }

    let block = Block::default()
        .title(" TLS Certificate Details ")
        .borders(Borders::ALL)
        .style(Style::default().bg(Color::Black));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let [_, vertical, _] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .areas(area);

    let [_, horizontal, _] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .areas(vertical);

    horizontal
}

// ── DIMSE SCP ─────────────────────────────────────────────────────────────────

fn render_scp_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let label = state.cfg.dimse_scp.as_deref().unwrap_or("not configured");
    let tls = if state.cfg.frontend_tls { "on" } else { "off" };
    let block = Block::default()
        .title(format!(" DIMSE SCP frontend  {label}  | TLS {tls} "))
        .borders(Borders::ALL)
        .style(border_style(state.cfg.dimse_scp.is_some()));

    let assocs = state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());

    if assocs.is_empty() {
        let tls_line = if state.cfg.frontend_tls {
            Line::from(vec![
                Span::raw("  TLS: "),
                Span::styled("enabled", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
            ])
        } else {
            Line::from(vec![
                Span::raw("  TLS: "),
                Span::styled("disabled", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            ])
        };

        frame.render_widget(
            Paragraph::new(vec![
                tls_line,
                Line::from(Span::styled("  no active associations", Style::default().fg(Color::DarkGray))),
            ])
                .block(block),
            area,
        );
        return;
    }

    let header = Row::new(["Peer", "AET", "Op", "Duration"])
        .style(Style::default().add_modifier(Modifier::BOLD));

    let rows: Vec<Row> = assocs.iter().map(|e| {
        let dur = fmt_duration(e.started.elapsed());
        let op_style = match e.op {
            ScpOp::Idle  => Style::default().fg(Color::DarkGray),
            ScpOp::CFind => Style::default().fg(Color::Cyan),
            ScpOp::CGet  => Style::default().fg(Color::Green),
            ScpOp::CMove => Style::default().fg(Color::Yellow),
            ScpOp::CStore => Style::default().fg(Color::Blue),
            ScpOp::CEcho => Style::default().fg(Color::Magenta),
        };
        Row::new([
            Cell::from(e.peer_addr.clone()),
            Cell::from(if e.peer_aet.is_empty() { "—".to_string() } else { e.peer_aet.clone() }),
            Cell::from(e.op.label()).style(op_style),
            Cell::from(dur),
        ])
    }).collect();

    let widths = [
        Constraint::Min(22),
        Constraint::Length(12),
        Constraint::Length(7),
        Constraint::Length(8),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_widget(table, area);
}

// ── DICOMWeb HTTP frontend ────────────────────────────────────────────────────

fn render_http_frontend_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let label = state.cfg.dicomweb_frontend.as_deref().unwrap_or("not configured");
    let tls = if state.cfg.frontend_tls { "on" } else { "off" };
    let active = state.http_active.load(Ordering::Relaxed);
    let block = Block::default()
        .title(format!(" DICOMWeb HTTP frontend  {label}  | TLS {tls} "))
        .borders(Borders::ALL)
        .style(border_style(state.cfg.dicomweb_frontend.is_some()));

    let lines: Vec<Line> = if state.cfg.dicomweb_frontend.is_some() {
        let tls_state = if state.cfg.frontend_tls {
            Span::styled("enabled", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))
        } else {
            Span::styled("disabled", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        };

        vec![
            Line::from(vec![Span::raw("  TLS: "), tls_state]),
            Line::from(format!("  Active requests: {active}")),
        ]
    } else {
        vec![Line::from(Span::styled("  not configured", Style::default().fg(Color::DarkGray)))]
    };

    frame.render_widget(
        Paragraph::new(lines).block(block),
        area,
    );
}

// ── DIMSE SCU backend ─────────────────────────────────────────────────────────

fn render_scu_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let configured = state.cfg.dimse_scu.is_some();
    let block = Block::default()
        .title(" DIMSE SCU backend ")
        .borders(Borders::ALL)
        .style(border_style(configured));

    let lines: Vec<Line> = if let Some(info) = &state.cfg.dimse_scu {
        let active = state.scu_active.load(Ordering::Relaxed);
        vec![
            Line::from(format!("  {info}")),
            Line::from(format!("  Active ops: {active}")),
        ]
    } else {
        vec![Line::from(Span::styled("  not configured", Style::default().fg(Color::DarkGray)))]
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// ── DICOMWeb backend ──────────────────────────────────────────────────────────

fn render_dw_backend_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let configured = state.cfg.dicomweb_backend.is_some();
    let block = Block::default()
        .title(" DICOMWeb backend ")
        .borders(Borders::ALL)
        .style(border_style(configured));

    let lines: Vec<Line> = if let Some(url) = &state.cfg.dicomweb_backend {
        let active = state.dw_backend_active.load(Ordering::Relaxed);
        vec![
            Line::from(format!("  {url}")),
            Line::from(format!("  Active ops: {active}")),
        ]
    } else {
        vec![Line::from(Span::styled("  not configured", Style::default().fg(Color::DarkGray)))]
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// ── Archive backend ───────────────────────────────────────────────────────────

fn render_archive_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let configured = state.cfg.archive.is_some();
    let block = Block::default()
        .title(" Archive backend ")
        .borders(Borders::ALL)
        .style(border_style(configured));

    let lines: Vec<Line> = if let Some(dir) = &state.cfg.archive {
        let active = state.archive_active.load(Ordering::Relaxed);
        vec![
            Line::from(format!("  {dir}")),
            Line::from(format!("  Active ops: {active}")),
        ]
    } else {
        vec![Line::from(Span::styled("  not configured", Style::default().fg(Color::DarkGray)))]
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// ── Log panel ─────────────────────────────────────────────────────────────────

fn render_logs_panel(frame: &mut Frame, state: &BrokerState, area: Rect, scroll: u16) -> u16 {
    let block = Block::default().title(" Logs ").borders(Borders::ALL);
    let inner = block.inner(area);

    if inner.width == 0 || inner.height == 0 {
        frame.render_widget(block, area);
        return 0;
    }

    let [text_area, scrollbar_area] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .areas(inner);

    let wrap_width = text_area.width.max(1) as usize;
    let logs = state.logs.lock().unwrap_or_else(|e| e.into_inner());

    let mut visual_total: u16 = 0;
    let lines: Vec<Line> = logs
        .iter()
        .map(|log| {
            let (level_str, level_color) = match log.level {
                LogLevel::Trace => ("TRACE", Color::DarkGray),
                LogLevel::Debug => ("DEBUG", Color::DarkGray),
                LogLevel::Info => ("INFO ", Color::Green),
                LogLevel::Warn => ("WARN ", Color::Yellow),
                LogLevel::Error => ("ERROR", Color::Red),
            };

            let time_str = fmt_system_time(log.time);
            let plain_text = format!("{time_str} {level_str} {}", log.message);
            visual_total = visual_total.saturating_add(wrapped_line_count(&plain_text, wrap_width));

            Line::from(vec![
                Span::styled(time_str, Style::default().fg(Color::DarkGray)),
                Span::raw(" "),
                Span::styled(
                    level_str,
                    Style::default()
                        .fg(level_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::raw(log.message.clone()),
            ])
        })
        .collect();

    let inner_height = text_area.height;
    let max_scroll = visual_total.saturating_sub(inner_height);
    let offset = scroll.min(max_scroll);

    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((offset, 0)),
        text_area,
    );

    let mut bar_lines: Vec<Line> = Vec::with_capacity(inner_height as usize);
    if inner_height > 0 {
        let thumb_height = if visual_total <= inner_height {
            inner_height
        } else {
            ((inner_height as u32 * inner_height as u32) / visual_total as u32)
                .max(1)
                .min(inner_height as u32) as u16
        };

        let thumb_start = if max_scroll == 0 || inner_height <= thumb_height {
            0
        } else {
            ((offset as u32 * (inner_height - thumb_height) as u32) / max_scroll as u32) as u16
        };
        let thumb_end = thumb_start.saturating_add(thumb_height);

        for row in 0..inner_height {
            let is_thumb = row >= thumb_start && row < thumb_end;
            let style = if is_thumb {
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let glyph = if is_thumb { "#" } else { "|" };
            bar_lines.push(Line::from(Span::styled(glyph, style)));
        }
    }

    frame.render_widget(Paragraph::new(bar_lines), scrollbar_area);

    max_scroll
}

fn wrapped_line_count(text: &str, width: usize) -> u16 {
    if width == 0 {
        return 0;
    }
    let chars = text.chars().count();
    if chars == 0 {
        return 1;
    }
    ((chars - 1) / width + 1) as u16
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn border_style(active: bool) -> Style {
    if active {
        Style::default()
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn fmt_system_time(t: std::time::SystemTime) -> String {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => {
            let secs = d.as_secs();
            let h = (secs / 3600) % 24;
            let m = (secs / 60) % 60;
            let s = secs % 60;
            format!("{h:02}:{m:02}:{s:02}")
        }
        Err(_) => "??:??:??".to_string(),
    }
}
