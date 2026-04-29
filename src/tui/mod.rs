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
pub fn start_tui(
    state: Arc<BrokerState>,
    mut stop_rx: watch::Receiver<bool>,
    stop_tx: Arc<watch::Sender<bool>>,
) {
    std::thread::spawn(move || {
        if let Err(e) = run_tui_loop(state, &mut stop_rx, &stop_tx) {
            // Ensure terminal is restored even if setup partially succeeded.
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            eprintln!("TUI error: {e}");
        }
    });
}

fn run_tui_loop(
    state: Arc<BrokerState>,
    stop_rx: &mut watch::Receiver<bool>,
    stop_tx: &Arc<watch::Sender<bool>>,
) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;

    // Restore terminal if the process panics.
    let original_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original_hook(info);
    }));

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let mut log_scroll: u16 = u16::MAX; // start pinned to bottom
    let mut log_max_scroll: u16 = 0;
    let mut show_cert_dialog = false;

    loop {
        // Render
        terminal.draw(|frame| {
            log_max_scroll = render::render(frame, &state, log_scroll, show_cert_dialog);
        })?;

        // Poll for keyboard input with a short timeout so we stay responsive.
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        stop_tx.send(true).ok();
                        break;
                    }
                    KeyCode::Char('c') | KeyCode::Char('C') => {
                        if state.cfg.frontend_tls {
                            show_cert_dialog = !show_cert_dialog;
                        }
                    }
                    KeyCode::Esc => {
                        show_cert_dialog = false;
                    }
                    KeyCode::Up => {
                        log_scroll = if log_scroll == u16::MAX {
                            log_max_scroll.saturating_sub(1)
                        } else {
                            log_scroll.saturating_sub(1)
                        };
                    }
                    KeyCode::Down => {
                        if log_scroll != u16::MAX {
                            let next = log_scroll.saturating_add(1);
                            log_scroll = if next >= log_max_scroll {
                                u16::MAX
                            } else {
                                next
                            };
                        }
                    }
                    KeyCode::PageUp => {
                        log_scroll = if log_scroll == u16::MAX {
                            log_max_scroll.saturating_sub(10)
                        } else {
                            log_scroll.saturating_sub(10)
                        };
                    }
                    KeyCode::PageDown => {
                        if log_scroll != u16::MAX {
                            let next = log_scroll.saturating_add(10);
                            log_scroll = if next >= log_max_scroll {
                                u16::MAX
                            } else {
                                next
                            };
                        }
                    }
                    KeyCode::End  => { log_scroll = u16::MAX; }
                    KeyCode::Home => { log_scroll = 0; }
                    _ => {}
                }
            }
        }

        // Exit if the application is shutting down.
        if *stop_rx.borrow() {
            break;
        }
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}
