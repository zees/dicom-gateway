/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
use std::sync::atomic::Ordering;

use chrono::{DateTime, Local};

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

use crate::archive::SubscriptionRow;

use super::state::{GatewayState, LogLevel, TransferEntry};

#[derive(Clone, Copy, PartialEq)]
pub enum FocusPanel {
    None,
    Incoming,
    Outgoing,
}

pub struct UiState {
    pub focus: FocusPanel,
    pub incoming_sel: usize,
    pub outgoing_sel: usize,
    pub detail_entry: Option<TransferEntry>,
    /// When `Some`, the FHIR subscriptions dialog is open. Holds the
    /// currently-cached list (re-fetched on each render) plus selection state.
    pub subscriptions_dialog: Option<SubscriptionsDialogState>,
    /// Set when observing another process, so that `q` detaching rather than
    /// shutting the gateway down is unmistakable.
    pub attach: Option<AttachBanner>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            focus: FocusPanel::None,
            incoming_sel: 0,
            outgoing_sel: 0,
            detail_entry: None,
            subscriptions_dialog: None,
            attach: None,
        }
    }
}

#[derive(Clone)]
pub struct AttachBanner {
    /// Process id of the observed instance.
    pub pid: u32,
    /// `None` while connected; the failure text while retrying.
    pub disconnected: Option<String>,
}

#[derive(Clone)]
pub struct SubscriptionsDialogState {
    pub rows: Vec<SubscriptionRow>,
    pub sel: usize,
    /// Set when 'd' was pressed once; a second 'd' confirms deletion. Resets on
    /// any other key, on selection change, or after a successful delete.
    pub delete_armed: bool,
    /// Last-action status text shown in the dialog footer (e.g. "Deleted abc12345"
    /// or "Failed to load: …"). Cleared on close.
    pub status: Option<String>,
}

pub fn render(
    frame: &mut Frame,
    state: &GatewayState,
    ui: &UiState,
    log_scroll: u16,
    show_cert_dialog: bool,
) -> u16 {
    let area = frame.area();

    let [title_area, config_area, transfers_area, logs_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(5),
            Constraint::Min(8),
            Constraint::Percentage(30),
        ])
        .areas(area);

    render_title(frame, state, ui, title_area);
    render_config_strip(frame, state, config_area);
    render_transfer_panels(frame, state, ui, transfers_area);
    let log_max_scroll = render_logs_panel(frame, state, logs_area, log_scroll);

    if let Some(entry) = &ui.detail_entry {
        render_detail_dialog(frame, entry);
    } else if let Some(subs) = &ui.subscriptions_dialog {
        render_subscriptions_dialog(frame, subs);
    } else if show_cert_dialog && (state.cfg.dimse_tls || state.cfg.dicomweb_tls) {
        render_cert_dialog(frame, state);
    }

    log_max_scroll
}

fn render_title(frame: &mut Frame, state: &GatewayState, ui: &UiState, area: Rect) {
    let (text, style) = match &ui.attach {
        None => (
            format!(
                " dicom-gateway {} · {}  │  Tab focus  ↑↓ select/scroll  Enter details  s subs  c cert  Esc close  q quit",
                env!("CARGO_PKG_VERSION"),
                state.cfg.config_name,
            ),
            Style::default().bg(Color::DarkGray).fg(Color::White),
        ),
        Some(banner) => match &banner.disconnected {
            None => (
                format!(
                    " ATTACHED pid {} · {}  │  Tab focus  ↑↓ select/scroll  Enter details  s subs  c cert  q detach (service keeps running)",
                    banner.pid, state.cfg.config_name,
                ),
                Style::default().bg(Color::Blue).fg(Color::White),
            ),
            Some(reason) => (
                format!(" DISCONNECTED — retrying · {reason}  │  q detach "),
                Style::default().bg(Color::Red).fg(Color::White),
            ),
        },
    };

    frame.render_widget(Paragraph::new(text).style(style), area);
}

// ── Compact config strip ──────────────────────────────────────────────────────

fn render_config_strip(frame: &mut Frame, state: &GatewayState, area: Rect) {
    // Only the active (configured) components are shown; inactive ones are hidden
    // and their column space is redistributed among the remaining panes.
    type PaneFn = fn(&mut Frame, &GatewayState, Rect);
    let mut frontends: Vec<PaneFn> = Vec::new();
    if state.cfg.dimse_scp.is_some() {
        frontends.push(render_scp_compact);
    }
    if state.cfg.dicomweb_frontend.is_some() {
        frontends.push(render_dw_server_compact);
    }
    if state.cfg.fhir_frontend_path.is_some() || state.cfg.fhir_remote_endpoint.is_some() {
        frontends.push(render_fhir_compact);
    }

    let mut backends: Vec<PaneFn> = Vec::new();
    if state.cfg.dimse_scu.is_some() {
        backends.push(render_scu_compact);
    }
    if state.cfg.dicomweb_backend.is_some() {
        backends.push(render_dw_client_compact);
    }
    if state.cfg.archive.is_some() {
        backends.push(render_archive_compact);
    }

    // Split vertically: 1-row section labels + 4-row pane boxes.
    let [label_row, panes_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(4)])
        .areas(area);

    // Horizontal split into equal frontend | backend halves. The two halves sit
    // directly adjacent so the panes' own borders form the divider, matching the
    // Incoming/Outgoing panels below.
    let [fe_label_a, be_label_a] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(label_row);

    let [fe_area, be_area] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(panes_area);

    // Section labels row.
    let label_style = Style::default().fg(Color::White).add_modifier(Modifier::BOLD);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(" Frontend", label_style))),
        fe_label_a,
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(" Backend", label_style))),
        be_label_a,
    );

    render_pane_row(frame, state, fe_area, &frontends);
    render_pane_row(frame, state, be_area, &backends);
}

/// Lay out `panes` as equal-width columns across `area` and render each one.
fn render_pane_row(
    frame: &mut Frame,
    state: &GatewayState,
    area: Rect,
    panes: &[fn(&mut Frame, &GatewayState, Rect)],
) {
    if panes.is_empty() {
        return;
    }
    let constraints: Vec<Constraint> = (0..panes.len())
        .map(|_| Constraint::Ratio(1, panes.len() as u32))
        .collect();
    let areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);
    for (render_pane, pane_area) in panes.iter().zip(areas.iter()) {
        render_pane(frame, state, *pane_area);
    }
}

fn render_scp_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let tls_label = if state.cfg.dimse_tls { " TLS" } else { "" };
    let block = Block::default()
        .title(format!(" DIMSE SCP{tls_label} "))
        .borders(Borders::ALL);

    let assoc_count = state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner()).len();
    let addr = state.cfg.dimse_scp.as_deref().unwrap_or_default();
    let lines = vec![
        Line::from(format!(" {addr}")),
        Line::from(format!(" {assoc_count} assoc")),
    ];

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_dw_server_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let tls_label = if state.cfg.dicomweb_tls { " TLS" } else { "" };
    let block = Block::default()
        .title(format!(" DICOMWeb server{tls_label} "))
        .borders(Borders::ALL);

    let active = state.http_active.load(Ordering::Relaxed);
    let addr = state.cfg.dicomweb_frontend.as_deref().unwrap_or_default();
    let dw_path = state.cfg.dicomweb_frontend_path.as_deref().unwrap_or("/dicomweb");
    let lines = vec![
        Line::from(format!(" {addr}")),
        Line::from(format!(" {dw_path} | {active} req")),
    ];

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_fhir_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let tls_label = if state.cfg.dicomweb_tls { " TLS" } else { "" };
    let block = Block::default()
        .title(format!(" FHIR R4{tls_label} "))
        .borders(Borders::ALL);

    let lines: Vec<Line> = if let Some(path) = &state.cfg.fhir_frontend_path {
        vec![
            Line::from(format!(" local {path}")),
            Line::from(Span::styled(" Patient, ImagingStudy", Style::default().fg(Color::DarkGray))),
        ]
    } else if let Some(ep) = &state.cfg.fhir_remote_endpoint {
        vec![
            Line::from(format!(" remote → {ep}")),
            Line::from(Span::styled(" Patient, ImagingStudy", Style::default().fg(Color::DarkGray))),
        ]
    } else {
        vec![Line::from(""), Line::from("")]
    };

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_scu_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let block = Block::default()
        .title(" DIMSE SCU ")
        .borders(Borders::ALL);

    let active = state.scu_active.load(Ordering::Relaxed);
    let info = state.cfg.dimse_scu.as_deref().unwrap_or_default();
    let lines = vec![
        Line::from(format!(" {info}")),
        Line::from(format!(" {active} ops")),
    ];

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_dw_client_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let block = Block::default()
        .title(" DICOMWeb client ")
        .borders(Borders::ALL);

    let active = state.dw_backend_active.load(Ordering::Relaxed);
    let url = state.cfg.dicomweb_backend.as_deref().unwrap_or_default();
    let lines = vec![
        Line::from(format!(" {url}")),
        Line::from(format!(" {active} ops")),
    ];

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_archive_compact(frame: &mut Frame, state: &GatewayState, area: Rect) {
    let jwt_label = if state.cfg.auth_enabled { " JWT" } else { "" };
    let block = Block::default()
        .title(format!(" Archive{jwt_label} "))
        .borders(Borders::ALL);

    let active = state.archive_active.load(Ordering::Relaxed);
    let dir = state.cfg.archive.as_deref().unwrap_or_default();
    let lines = vec![
        Line::from(format!(" {dir}")),
        Line::from(format!(" {active} ops")),
    ];

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

// ── Transfer panels ───────────────────────────────────────────────────────────

fn render_transfer_panels(frame: &mut Frame, state: &GatewayState, ui: &UiState, area: Rect) {
    let [incoming_area, outgoing_area] = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .areas(area);

    render_transfer_panel(
        frame, state, incoming_area,
        " Incoming ",
        ui.focus == FocusPanel::Incoming,
        ui.incoming_sel,
        true,
    );
    render_transfer_panel(
        frame, state, outgoing_area,
        " Outgoing ",
        ui.focus == FocusPanel::Outgoing,
        ui.outgoing_sel,
        false,
    );
}

fn render_transfer_panel(
    frame: &mut Frame,
    state: &GatewayState,
    area: Rect,
    title: &str,
    focused: bool,
    sel: usize,
    incoming: bool,
) {
    let border_color = if focused { Color::Cyan } else { Color::Reset };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .style(Style::default().fg(border_color));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let entries: Vec<TransferEntry> = if incoming {
        let q = state.incoming.lock().unwrap_or_else(|e| e.into_inner());
        q.iter().cloned().collect()
    } else {
        let q = state.outgoing.lock().unwrap_or_else(|e| e.into_inner());
        q.iter().cloned().collect()
    };

    if entries.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " no transfers yet",
                Style::default().fg(Color::DarkGray),
            ))),
            inner,
        );
        return;
    }

    let visible_height = inner.height as usize;
    let sel = sel.min(entries.len().saturating_sub(1));
    let scroll_offset = if sel < visible_height {
        0
    } else {
        sel - visible_height + 1
    };

    // prefix is " HH:MM:SS.mmm " => 14 columns
    let uid_width = inner.width.saturating_sub(14) as usize;

    let lines: Vec<Line> = entries
        .iter()
        .enumerate()
        .skip(scroll_offset)
        .take(visible_height)
        .map(|(i, e)| {
            let time_str = fmt_system_time(e.time);
            let uid = shorten_uid(&e.sop_instance_uid, uid_width);
            let text = format!(" {time_str} {uid}");
            let style = if focused && i == sel {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            Line::from(Span::styled(text, style))
        })
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

// ── Detail dialog ─────────────────────────────────────────────────────────────

fn render_detail_dialog(frame: &mut Frame, entry: &TransferEntry) {
    let popup = centered_rect(80, 65, frame.area());
    frame.render_widget(Clear, popup);

    let direction = if entry.incoming { "Incoming" } else { "Outgoing" };
    let (peer_aet_label, peer_addr_label) = if entry.incoming {
        ("Source AET:", "Source addr:")
    } else {
        ("Dest AET:", "Dest addr:")
    };

    let sop_name = sop_class_name(&entry.sop_class_uid);
    let time_str = fmt_system_time(entry.time);
    let peer_aet_display = if entry.peer_aet.is_empty() { "—" } else { &entry.peer_aet };

    let mut lines: Vec<Line> = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  SOP Instance:  ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(entry.sop_instance_uid.clone()),
        ]),
        Line::from(vec![
            Span::styled("  Study UID:     ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(if entry.study_instance_uid.is_empty() { "—".into() } else { entry.study_instance_uid.clone() }),
        ]),
        Line::from(vec![
            Span::styled("  Series UID:    ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(if entry.series_instance_uid.is_empty() { "—".into() } else { entry.series_instance_uid.clone() }),
        ]),
        Line::from(vec![
            Span::styled("  SOP Class:     ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(entry.sop_class_uid.clone()),
        ]),
    ];
    if !sop_name.is_empty() {
        lines.push(Line::from(format!("                   {sop_name}")));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("  Protocol:      ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(entry.protocol.label()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(format!("  {peer_aet_label:<15}"), Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(peer_aet_display.to_string()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(format!("  {peer_addr_label:<15}"), Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(entry.peer_addr.clone()),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("  Time:          ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(time_str),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  Press Esc to close",
        Style::default().fg(Color::DarkGray),
    )));

    let block = Block::default()
        .title(format!(" Instance Details ({direction}) "))
        .borders(Borders::ALL)
        .style(Style::default().bg(Color::Black));

    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
        popup,
    );
}

// ── Subscriptions dialog ──────────────────────────────────────────────────────

fn render_subscriptions_dialog(frame: &mut Frame, dialog: &SubscriptionsDialogState) {
    let popup = centered_rect(90, 70, frame.area());
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(format!(" FHIR Subscriptions ({}) ", dialog.rows.len()))
        .borders(Borders::ALL)
        .style(Style::default().bg(Color::Black));

    let mut lines: Vec<Line> = Vec::new();

    if dialog.rows.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  No subscriptions registered.",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            "  (FHIR Subscription resources are stored only when the gateway hosts /fhir.)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(""));
        let sel = dialog.sel.min(dialog.rows.len().saturating_sub(1));

        for (i, row) in dialog.rows.iter().enumerate() {
            let label_num = if i < 9 {
                format!("[{}]", i + 1)
            } else {
                "   ".to_string()
            };
            let short_id = if row.id.len() >= 8 { &row.id[..8] } else { row.id.as_str() };
            let prefix = format!(" {label_num} {short_id}  ");
            let status_text = format!("{:<9}", row.status);
            let tail = format!(
                "  {:<40}  → {}",
                truncate(&row.criteria, 40),
                truncate(&row.endpoint, 50),
            );

            let spans = if i == sel {
                vec![Span::styled(
                    format!("{prefix}{status_text}{tail}"),
                    Style::default().add_modifier(Modifier::REVERSED),
                )]
            } else {
                let status_color = match row.status.as_str() {
                    "active"    => Color::Green,
                    "requested" => Color::Yellow,
                    "error"     => Color::Red,
                    _           => Color::DarkGray,
                };
                vec![
                    Span::raw(prefix),
                    Span::styled(status_text, Style::default().fg(status_color)),
                    Span::raw(tail),
                ]
            };
            lines.push(Line::from(spans));
        }

        if let Some(row) = dialog.rows.get(sel) {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("  Selected id: ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(row.id.clone()),
            ]));
            lines.push(Line::from(vec![
                Span::styled("  Criteria:    ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(row.criteria.clone()),
            ]));
            lines.push(Line::from(vec![
                Span::styled("  Endpoint:    ", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(row.endpoint.clone()),
            ]));
            if let Some(err) = &row.error_message {
                lines.push(Line::from(vec![
                    Span::styled("  Last error:  ", Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(err.clone(), Style::default().fg(Color::Red)),
                ]));
            }
        }
    }

    lines.push(Line::from(""));
    if let Some(status) = &dialog.status {
        lines.push(Line::from(Span::styled(
            format!("  {status}"),
            Style::default().fg(Color::Cyan),
        )));
    }
    let hint = if dialog.delete_armed {
        "  Press d again to CONFIRM delete, any other key to cancel"
    } else {
        "  ↑↓ select  1-9 jump  d delete  Esc/s close"
    };
    let hint_style = if dialog.delete_armed {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    lines.push(Line::from(Span::styled(hint, hint_style)));

    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
        popup,
    );
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut = max.saturating_sub(1);
    let head: String = s.chars().take(cut).collect();
    format!("{head}…")
}

// ── Certificate dialog ────────────────────────────────────────────────────────

fn render_cert_dialog(frame: &mut Frame, state: &GatewayState) {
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
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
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

// ── Log panel ─────────────────────────────────────────────────────────────────

fn render_logs_panel(frame: &mut Frame, state: &GatewayState, area: Rect, scroll: u16) -> u16 {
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
                LogLevel::Info  => ("INFO ", Color::Green),
                LogLevel::Warn  => ("WARN ", Color::Yellow),
                LogLevel::Error => ("ERROR", Color::Red),
            };

            let time_str = fmt_system_time(log.time);
            let plain_text = format!("{time_str} {level_str} {}", log.message);
            visual_total = visual_total.saturating_add(wrapped_line_count(&plain_text, wrap_width));

            Line::from(vec![
                Span::styled(time_str, Style::default().fg(Color::DarkGray)),
                Span::raw(" "),
                Span::styled(level_str, Style::default().fg(level_color).add_modifier(Modifier::BOLD)),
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
        Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((offset, 0)),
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
            bar_lines.push(Line::from(Span::styled(if is_thumb { "#" } else { "|" }, style)));
        }
    }
    frame.render_widget(Paragraph::new(bar_lines), scrollbar_area);

    max_scroll
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn shorten_uid(uid: &str, max_width: usize) -> String {
    if uid.len() <= max_width {
        return uid.to_string();
    }
    if max_width < 8 {
        return uid[..max_width.min(uid.len())].to_string();
    }
    let avail = max_width.saturating_sub(3);
    let left = avail / 2;
    let right = avail - left;
    format!("{}...{}", &uid[..left], &uid[uid.len() - right..])
}

fn sop_class_name(uid: &str) -> String {
    use dicom_core::dictionary::UidDictionary;
    use dicom_dictionary_std::StandardSopClassDictionary;
    StandardSopClassDictionary
        .by_uid(uid)
        .map(|e| e.name.to_string())
        .unwrap_or_default()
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

fn fmt_system_time(t: std::time::SystemTime) -> String {
    DateTime::<Local>::from(t).format("%H:%M:%S%.3f").to_string()
}
