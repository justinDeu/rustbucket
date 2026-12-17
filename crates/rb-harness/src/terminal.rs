//! The harness in a terminal: the TUI's frames on the screen, its keys from
//! the keyboard, and verbs from other shells on the socket meanwhile.

use crate::cli::answer;
use crate::host::{Host, Options};
use crate::socket;
use anyhow::{Result, anyhow};
use crossterm::event::{Event, EventStream, KeyEventKind};
use futures_util::StreamExt;
use std::time::Duration;

/// Run a harness in this terminal until the UI quits, a `stop` comes, or
/// TERM, INT or HUP does. Each way out puts the terminal back.
pub async fn run(
    options: &Options,
    listener: tokio::net::UnixListener,
    remove: socket::RemoveAt,
) -> Result<()> {
    let _remove = remove;
    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste);
    let size = terminal.size()?;
    let result = async {
        let mut host = Host::start(&Options {
            size: (size.width, size.height),
            ..options.clone()
        })
        .await?;
        let result = drive(&mut host, &listener, &mut terminal).await;
        host.shutdown().await;
        result
    }
    .await;
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture
    );
    ratatui::restore();
    result
}

async fn drive(
    host: &mut Host,
    listener: &tokio::net::UnixListener,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut keys = EventStream::new();
    let heartbeat = Duration::from_millis(50);
    host.ui.show(terminal)?;
    let mut capture = false;
    loop {
        if host.ui.mouse_wanted() != capture {
            capture = host.ui.mouse_wanted();
            if capture {
                crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;
            } else {
                crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture)?;
            }
        }
        let tick = host.ui.next_tick(heartbeat);
        tokio::select! {
            _ = term.recv() => return Ok(()),
            _ = int.recv() => return Ok(()),
            _ = hup.recv() => return Ok(()),
            event = keys.next() => match event {
                None => return Ok(()),
                Some(event) => match event? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        if host.ui.press_event(key).await? {
                            return Ok(());
                        }
                    }
                    Event::Mouse(mouse) => host.ui.mouse_event(mouse).await?,
                    Event::Paste(text) => host.ui.paste(&text).await?,
                    Event::Resize(width, height) => host.ui.resize(width, height).await?,
                    _ => {}
                },
            },
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if answer(host, stream).await? {
                    return Ok(());
                }
            }
            event = host.ui.next_event() => match event {
                Some(event) => host.ui.deliver(event).await?,
                None => return Err(anyhow!("the daemon's link closed")),
            },
            () = tokio::time::sleep_until(tick.into()) => host.ui.tick().await?,
        }
        host.ui.show(terminal)?;
    }
}
