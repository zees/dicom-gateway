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
pub mod log_layer;
pub mod render;
pub mod state;

pub use state::{GatewayConfig, GatewayState, ScpAssocGuard, ScpOp};

use std::{
    io::{self, IsTerminal},
    panic,
    sync::Arc,
    time::Duration,
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::sync::watch;

use render::{FocusPanel, SubscriptionsDialogState, UiState};
use state::TransferEntry;

/// Returns `true` when stdout is an interactive terminal (as opposed to a pipe
/// or a redirected file, which is the case when running as a service).
pub fn is_tty() -> bool {
    io::stdout().is_terminal()
}

/// Spawn the TUI render loop in a dedicated OS thread.
///
/// The thread exits when `stop_rx` signals shutdown or when the user presses `q`.
/// Pressing `q` also sends a shutdown signal via `stop_tx` so the rest of the
/// application shuts down gracefully.
///
/// The caller must join the returned handle before exiting so that terminal
/// cleanup (`disable_raw_mode`, `LeaveAlternateScreen`) runs to completion.
pub fn start_tui(
    state: Arc<GatewayState>,
    mut stop_rx: watch::Receiver<bool>,
    stop_tx: Arc<watch::Sender<bool>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Err(e) = run_tui_loop(state, &mut stop_rx, &stop_tx) {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            eprintln!("TUI error: {e}");
        }
    })
}

fn run_tui_loop(
    state: Arc<GatewayState>,
    stop_rx: &mut watch::Receiver<bool>,
    stop_tx: &Arc<watch::Sender<bool>>,
) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    let original_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original_hook(info);
    }));

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut log_scroll: u16 = u16::MAX;
    let mut log_max_scroll: u16 = 0;
    let mut show_cert_dialog = false;

    let mut focus = FocusPanel::None;
    let mut incoming_sel: usize = 0;
    let mut outgoing_sel: usize = 0;
    let mut detail_entry: Option<TransferEntry> = None;
    let mut subscriptions_dialog: Option<SubscriptionsDialogState> = None;

    loop {
        if let Some(d) = subscriptions_dialog.as_mut() {
            refresh_subscriptions_dialog(&state, d);
        }

        let ui = UiState {
            focus,
            incoming_sel,
            outgoing_sel,
            detail_entry: detail_entry.clone(),
            subscriptions_dialog: subscriptions_dialog.clone(),
        };

        terminal.draw(|frame| {
            log_max_scroll = render::render(frame, &state, &ui, log_scroll, show_cert_dialog);
        })?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()? {
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }

                // Subscriptions dialog captures most keys when open.
                if subscriptions_dialog.is_some() {
                    let dialog_action = handle_subscriptions_key(
                        key.code,
                        &state,
                        subscriptions_dialog.as_mut().unwrap(),
                    );
                    match dialog_action {
                        DialogAction::Close => { subscriptions_dialog = None; }
                        DialogAction::Quit  => { stop_tx.send(true).ok(); break; }
                        DialogAction::Stay  => {}
                    }
                    continue;
                }

                match key.code {
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        stop_tx.send(true).ok();
                        break;
                    }
                    KeyCode::Char('s') | KeyCode::Char('S') if detail_entry.is_none() => {
                        // Open the subscriptions dialog. Initial fetch happens
                        // on next render via refresh_subscriptions_dialog.
                        subscriptions_dialog = Some(SubscriptionsDialogState {
                            rows: Vec::new(),
                            sel: 0,
                            delete_armed: false,
                            status: None,
                        });
                        show_cert_dialog = false;
                    }
                    KeyCode::Tab => {
                        detail_entry = None;
                        focus = match focus {
                            FocusPanel::None     => FocusPanel::Incoming,
                            FocusPanel::Incoming => FocusPanel::Outgoing,
                            FocusPanel::Outgoing => FocusPanel::None,
                        };
                    }
                    KeyCode::Enter if detail_entry.is_none() => {
                        detail_entry = match focus {
                            FocusPanel::Incoming => {
                                let q = state.incoming.lock().unwrap_or_else(|e| e.into_inner());
                                q.iter().nth(incoming_sel).cloned()
                            }
                            FocusPanel::Outgoing => {
                                let q = state.outgoing.lock().unwrap_or_else(|e| e.into_inner());
                                q.iter().nth(outgoing_sel).cloned()
                            }
                            FocusPanel::None => None,
                        };
                    }
                    KeyCode::Char('c') | KeyCode::Char('C') if state.cfg.dimse_tls || state.cfg.dicomweb_tls => {
                        show_cert_dialog = !show_cert_dialog;
                    }
                    KeyCode::Esc => {
                        if detail_entry.is_some() {
                            detail_entry = None;
                        } else if focus != FocusPanel::None {
                            focus = FocusPanel::None;
                        } else {
                            show_cert_dialog = false;
                        }
                    }
                    KeyCode::Up => {
                        if detail_entry.is_some() { /* ignore while dialog is open */ }
                        else if focus == FocusPanel::Incoming {
                            incoming_sel = incoming_sel.saturating_sub(1);
                        } else if focus == FocusPanel::Outgoing {
                            outgoing_sel = outgoing_sel.saturating_sub(1);
                        } else {
                            log_scroll = if log_scroll == u16::MAX {
                                log_max_scroll.saturating_sub(1)
                            } else {
                                log_scroll.saturating_sub(1)
                            };
                        }
                    }
                    KeyCode::Down => {
                        if detail_entry.is_some() { /* ignore while dialog is open */ }
                        else if focus == FocusPanel::Incoming {
                            let len = state.incoming.lock().unwrap_or_else(|e| e.into_inner()).len();
                            if len > 0 { incoming_sel = (incoming_sel + 1).min(len - 1); }
                        } else if focus == FocusPanel::Outgoing {
                            let len = state.outgoing.lock().unwrap_or_else(|e| e.into_inner()).len();
                            if len > 0 { outgoing_sel = (outgoing_sel + 1).min(len - 1); }
                        } else if log_scroll != u16::MAX {
                            let next = log_scroll.saturating_add(1);
                            log_scroll = if next >= log_max_scroll { u16::MAX } else { next };
                        }
                    }
                    KeyCode::PageUp if detail_entry.is_none() => {
                        log_scroll = if log_scroll == u16::MAX {
                            log_max_scroll.saturating_sub(10)
                        } else {
                            log_scroll.saturating_sub(10)
                        };
                    }
                    KeyCode::PageDown if detail_entry.is_none() && log_scroll != u16::MAX => {
                        let next = log_scroll.saturating_add(10);
                        log_scroll = if next >= log_max_scroll { u16::MAX } else { next };
                    }
                    KeyCode::End  => { log_scroll = u16::MAX; }
                    KeyCode::Home => { log_scroll = 0; }
                    _ => {}
                }
            }

        if *stop_rx.borrow() {
            break;
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}

// ── Subscriptions dialog plumbing ─────────────────────────────────────────────

enum DialogAction { Stay, Close, Quit }

/// Re-fetch the subscription list from the archive store and update selection
/// bounds. Called once per render frame while the dialog is open.
fn refresh_subscriptions_dialog(state: &GatewayState, dialog: &mut SubscriptionsDialogState) {
    let Some(store) = state.archive_store.get() else {
        dialog.rows.clear();
        dialog.sel = 0;
        dialog.status = Some(
            "Archive backend not configured — no subscription store available.".into(),
        );
        return;
    };
    match store.list_subscriptions() {
        Ok(rows) => {
            dialog.rows = rows;
            if dialog.rows.is_empty() {
                dialog.sel = 0;
            } else if dialog.sel >= dialog.rows.len() {
                dialog.sel = dialog.rows.len() - 1;
            }
        }
        Err(e) => {
            dialog.rows.clear();
            dialog.sel = 0;
            dialog.status = Some(format!("Failed to load subscriptions: {e}"));
        }
    }
}

fn handle_subscriptions_key(
    code: KeyCode,
    state: &GatewayState,
    dialog: &mut SubscriptionsDialogState,
) -> DialogAction {
    match code {
        KeyCode::Char('q') | KeyCode::Char('Q') => DialogAction::Quit,
        KeyCode::Esc
        | KeyCode::Char('s') | KeyCode::Char('S') => DialogAction::Close,
        KeyCode::Up => {
            dialog.delete_armed = false;
            dialog.sel = dialog.sel.saturating_sub(1);
            DialogAction::Stay
        }
        KeyCode::Down => {
            dialog.delete_armed = false;
            if !dialog.rows.is_empty() {
                dialog.sel = (dialog.sel + 1).min(dialog.rows.len() - 1);
            }
            DialogAction::Stay
        }
        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
            dialog.delete_armed = false;
            let idx = (c as usize) - ('1' as usize);
            if idx < dialog.rows.len() {
                dialog.sel = idx;
            }
            DialogAction::Stay
        }
        KeyCode::Char('d') | KeyCode::Char('D') => {
            if dialog.rows.is_empty() {
                dialog.status = Some("Nothing to delete.".into());
                return DialogAction::Stay;
            }
            if !dialog.delete_armed {
                dialog.delete_armed = true;
                return DialogAction::Stay;
            }
            // Second press confirms.
            let row = &dialog.rows[dialog.sel];
            let id = row.id.clone();
            let short_id = if id.len() >= 8 { id[..8].to_string() } else { id.clone() };
            match state.archive_store.get() {
                Some(store) => match store.delete_subscription(&id) {
                    Ok(true)  => dialog.status = Some(format!("Deleted subscription {short_id}")),
                    Ok(false) => dialog.status = Some(format!("Subscription {short_id} not found (already removed?)")),
                    Err(e)    => dialog.status = Some(format!("Delete failed: {e}")),
                },
                None => dialog.status = Some(
                    "Archive backend not configured — cannot delete.".into(),
                ),
            }
            dialog.delete_armed = false;
            DialogAction::Stay
        }
        _ => {
            // Any unrecognised key cancels the armed delete.
            dialog.delete_armed = false;
            DialogAction::Stay
        }
    }
}
