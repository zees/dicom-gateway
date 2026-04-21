use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table},
};

use super::state::{BrokerState, LogLevel, ScpOp};

pub fn render(frame: &mut Frame, state: &BrokerState, log_scroll: u16) {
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
    render_logs_panel(frame, state, logs_area, log_scroll);
}

fn render_title(frame: &mut Frame, area: Rect) {
    let text = format!(
        " dicom-broker {}   │   q quit   ↑↓ scroll logs",
        env!("CARGO_PKG_VERSION"),
    );
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().bg(Color::DarkGray).fg(Color::White)),
        area,
    );
}

// ── DIMSE SCP ─────────────────────────────────────────────────────────────────

fn render_scp_panel(frame: &mut Frame, state: &BrokerState, area: Rect) {
    let label = state.cfg.dimse_scp.as_deref().unwrap_or("not configured");
    let block = Block::default()
        .title(format!(" DIMSE SCP frontend  {label} "))
        .borders(Borders::ALL)
        .style(border_style(state.cfg.dimse_scp.is_some()));

    let assocs = state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());

    if assocs.is_empty() {
        frame.render_widget(
            Paragraph::new("  no active associations")
                .style(Style::default().fg(Color::DarkGray))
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
    let active = state.http_active.load(Ordering::Relaxed);
    let block = Block::default()
        .title(format!(" DICOMWeb HTTP frontend  {label} "))
        .borders(Borders::ALL)
        .style(border_style(state.cfg.dicomweb_frontend.is_some()));

    let text = if state.cfg.dicomweb_frontend.is_some() {
        format!("  Active requests: {active}")
    } else {
        "  not configured".to_string()
    };

    frame.render_widget(
        Paragraph::new(text).block(block),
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

fn render_logs_panel(frame: &mut Frame, state: &BrokerState, area: Rect, scroll: u16) {
    let block = Block::default()
        .title(" Logs ")
        .borders(Borders::ALL);

    let logs = state.logs.lock().unwrap_or_else(|e| e.into_inner());

    let lines: Vec<Line> = logs.iter().map(|log| {
        let (level_str, level_color) = match log.level {
            LogLevel::Trace => ("TRACE", Color::DarkGray),
            LogLevel::Debug => ("DEBUG", Color::DarkGray),
            LogLevel::Info  => ("INFO ", Color::Green),
            LogLevel::Warn  => ("WARN ", Color::Yellow),
            LogLevel::Error => ("ERROR", Color::Red),
        };

        let time_str = fmt_system_time(log.time);

        Line::from(vec![
            Span::styled(time_str, Style::default().fg(Color::DarkGray)),
            Span::raw(" "),
            Span::styled(level_str, Style::default().fg(level_color).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            Span::raw(log.message.clone()),
        ])
    }).collect();

    let total = lines.len() as u16;
    let inner_height = area.height.saturating_sub(2);
    let max_scroll = total.saturating_sub(inner_height);
    let offset = scroll.min(max_scroll);

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((offset, 0)),
        area,
    );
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
