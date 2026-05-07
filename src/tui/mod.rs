/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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

pub use state::{BrokerConfig, BrokerState, ScpAssocGuard, ScpOp};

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

use render::{FocusPanel, UiState};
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
    state: Arc<BrokerState>,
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
    state: Arc<BrokerState>,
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

    loop {
        let ui = UiState {
            focus,
            incoming_sel,
            outgoing_sel,
            detail_entry: detail_entry.clone(),
        };

        terminal.draw(|frame| {
            log_max_scroll = render::render(frame, &state, &ui, log_scroll, show_cert_dialog);
        })?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()? {
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        stop_tx.send(true).ok();
                        break;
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
