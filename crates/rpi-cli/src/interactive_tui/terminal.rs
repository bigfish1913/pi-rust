//! Terminal operations used by the shared interactive loop.

use super::*;
use rpi_tui::Terminal;
use std::io;
use std::time::Duration;

#[cfg(unix)]
use crate::local_host::HostTerminal;

mod extension;

#[derive(Clone)]
pub(crate) enum InteractiveTerminal {
    Process,
    Extension(extension::ExtensionTerminal),
    #[cfg(unix)]
    Host(HostTerminal),
}

pub(super) enum TerminalInput {
    Event(Event),
    #[cfg(unix)]
    Editor(Result<String, String>),
}

impl InteractiveTerminal {
    pub(crate) fn extension(driver: rpi_extensions::ProcessTerminalDriver) -> Self {
        Self::Extension(extension::ExtensionTerminal::new(driver))
    }

    pub(crate) fn is_host(&self) -> bool {
        match self {
            Self::Process | Self::Extension(_) => false,
            #[cfg(unix)]
            Self::Host(_) => true,
        }
    }

    pub(super) fn output(&self) -> Box<dyn Terminal> {
        match self {
            Self::Process => Box::new(ProcessTerminal::new()),
            Self::Extension(terminal) => Box::new(terminal.clone()),
            #[cfg(unix)]
            Self::Host(terminal) => Box::new(terminal.clone()),
        }
    }

    pub(super) fn read(&self, wait: Duration) -> io::Result<Option<TerminalInput>> {
        match self {
            Self::Process => {
                if crossterm::event::poll(wait)? {
                    let event = normalize_decoded_event(crossterm::event::read()?);
                    Ok(Some(TerminalInput::Event(event)))
                } else {
                    Ok(None)
                }
            }
            Self::Extension(terminal) => Ok(terminal
                .read(wait)?
                .map(normalize_decoded_event)
                .map(TerminalInput::Event)),
            #[cfg(unix)]
            Self::Host(terminal) => Ok(terminal.read_event(wait)?.map(|event| match event {
                crate::local_host::NativeInput::Event(event) => TerminalInput::Event(event),
                crate::local_host::NativeInput::Editor(result) => TerminalInput::Editor(result),
            })),
        }
    }

    pub(super) fn is_raw_mode(&self) -> bool {
        match self {
            Self::Extension(terminal) => terminal.is_raw_mode(),
            _ => crossterm::terminal::is_raw_mode_enabled().unwrap_or(false),
        }
    }

    pub(super) fn suspend(&self, tui: &Arc<TuiAltScreen>) {
        match self {
            Self::Process | Self::Extension(_) => handle_suspend(tui),
            #[cfg(unix)]
            Self::Host(terminal) => {
                tui.suspend();
                terminal.suspend_client();
                tui.resume();
            }
        }
    }

    pub(super) fn edit(
        &self,
        _tui: &Arc<TuiAltScreen>,
        draft: String,
        tx: &mpsc::UnboundedSender<TuiMessage>,
    ) {
        match self {
            Self::Process | Self::Extension(_) => launch_external_editor(draft, tx.clone()),
            #[cfg(unix)]
            Self::Host(terminal) => {
                _tui.suspend();
                terminal.edit(draft);
            }
        }
    }

    pub(super) fn exit_active(
        &self,
        tui: &Arc<TuiAltScreen>,
        _tx: &mpsc::UnboundedSender<TuiMessage>,
    ) {
        match self {
            Self::Process | Self::Extension(_) => emergency_exit(tui),
            #[cfg(unix)]
            Self::Host(terminal) => {
                terminal.request_close(true);
                let _ = _tx.send(TuiMessage::Exit);
            }
        }
    }

    pub(super) fn request_exit(&self, tx: &mpsc::UnboundedSender<TuiMessage>) {
        #[cfg(unix)]
        if let Self::Host(terminal) = self {
            terminal.request_close(false);
        }
        let _ = tx.send(TuiMessage::Exit);
    }

    pub(super) fn is_closing(&self) -> bool {
        match self {
            Self::Process | Self::Extension(_) => false,
            #[cfg(unix)]
            Self::Host(terminal) => terminal.is_closing(),
        }
    }

    pub(super) fn is_interrupted(&self) -> bool {
        match self {
            Self::Process | Self::Extension(_) => false,
            #[cfg(unix)]
            Self::Host(terminal) => terminal.is_interrupted(),
        }
    }

    pub(super) fn idle_timeout(&self) -> Option<Duration> {
        match self {
            Self::Process | Self::Extension(_) => None,
            #[cfg(unix)]
            Self::Host(terminal) => terminal.idle_timeout(),
        }
    }

    pub(crate) fn report(&self, line: &str, error: bool) {
        match self {
            Self::Process | Self::Extension(_) if error => eprintln!("{line}"),
            Self::Process | Self::Extension(_) => println!("{line}"),
            #[cfg(unix)]
            Self::Host(terminal) => {
                terminal.write(line);
                terminal.write("\n");
                terminal.flush();
            }
        }
    }
}
