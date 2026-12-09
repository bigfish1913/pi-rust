use std::{
    io::{self, IsTerminal},
    sync::Arc,
    time::Duration,
};

use crossterm::{
    event::{self, Event},
    terminal::WindowSize,
};
use rpi_extensions::ProcessTerminalDriver;
use rpi_plugin_sdk::process_terminal as op;
use rpi_tui::{terminal::InputEvent, ProcessTerminal, Terminal, TerminalInfo};
use serde::de::DeserializeOwned;

/// Connects the shared native renderer and key loop to the extension's terminal.
#[derive(Clone)]
pub(crate) struct ExtensionTerminal(Arc<ProcessTerminalDriver>);

impl ExtensionTerminal {
    pub(crate) fn new(driver: ProcessTerminalDriver) -> Self {
        Self(Arc::new(driver))
    }

    pub(crate) fn open_frontend(args: &crate::args::Args) -> Result<Option<Self>, String> {
        if !args.tui_extension {
            return Ok(None);
        }
        if args.no_extensions || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("--tui requires extensions enabled and an interactive terminal".into());
        }
        if let Some(path) = &args.tui_driver {
            return rpi_extensions::load_process_terminal(path)
                .map(|driver| Some(Self::new(driver)))
                .map_err(|error| error.to_string());
        }
        if let Some(driver) = rpi_extensions::find_process_terminal(&args.extension, None)
            .map_err(|error| error.to_string())?
        {
            return Ok(Some(Self::new(driver)));
        }
        if !args.dev_local_only && !args.project_only {
            let root = crate::config::AgentHome::process()
                .root()
                .map_err(|error| error.to_string())?;
            if root.is_dir() {
                let lease = Arc::new(crate::resource_management::shared_lease(&root)?);
                let paths =
                    crate::install::active_native_artifacts_at(&root, Some("rpi-tui-extension"))?;
                if let Some(driver) = rpi_extensions::find_process_terminal(&paths, Some(lease))
                    .map_err(|error| error.to_string())?
                {
                    return Ok(Some(Self::new(driver)));
                }
            }
        }
        Err("--tui found no frontend driver in explicit extensions or the active rpi-tui-extension package; use --tui=PATH".into())
    }

    pub(crate) fn output(driver: Option<&Self>) -> Box<dyn Terminal> {
        match driver {
            Some(driver) => Box::new(driver.clone()),
            None => Box::new(ProcessTerminal::new()),
        }
    }

    pub(crate) fn read_event(driver: Option<&Self>, wait: Duration) -> io::Result<Option<Event>> {
        if let Some(driver) = driver {
            return driver.read(wait);
        }
        if event::poll(wait)? {
            event::read().map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) fn read(&self, wait: Duration) -> io::Result<Option<Event>> {
        let milliseconds = wait.as_nanos().div_ceil(1_000_000);
        self.query(op::READ, u32::try_from(milliseconds).unwrap_or(u32::MAX))
    }

    pub(super) fn is_raw_mode(&self) -> bool {
        self.query(op::IS_RAW_MODE, 0).unwrap_or(false)
    }

    fn query<T: DeserializeOwned>(&self, operation: u32, first: u32) -> io::Result<T> {
        let result = self.0.call(operation, "", first, 0)?;
        serde_json::from_str(&result).map_err(io::Error::other)
    }

    fn control(&self, operation: u32, text: &str, first: u32, second: u32) {
        if let Err(error) = self.0.call(operation, text, first, second) {
            tracing::warn!(operation, %error, "TUI extension terminal operation failed");
        }
    }
}

impl Terminal for ExtensionTerminal {
    fn info(&self) -> TerminalInfo {
        let [columns, rows, truecolor, mouse, kitty] =
            self.query(op::INFO, 0).unwrap_or([80, 24, 0, 0, 0]);
        TerminalInfo {
            columns,
            rows,
            supports_true_color: truecolor != 0,
            supports_mouse: mouse != 0,
            supports_kitty_keyboard: kitty != 0,
        }
    }

    fn write(&self, data: &str) {
        self.control(op::WRITE, data, 0, 0);
    }

    fn write_and_flush(&self, data: &str) -> io::Result<()> {
        self.0.call(op::WRITE_AND_FLUSH, data, 0, 0).map(|_| ())
    }

    fn hide_cursor(&self) {
        self.control(op::HIDE_CURSOR, "", 0, 0);
    }

    fn show_cursor(&self) {
        self.control(op::SHOW_CURSOR, "", 0, 0);
    }

    fn move_cursor(&self, row: usize, col: usize) {
        let row = u32::try_from(row).unwrap_or(u32::MAX);
        let col = u32::try_from(col).unwrap_or(u32::MAX);
        self.control(op::MOVE_CURSOR, "", row, col);
    }

    fn clear_screen(&self) {
        self.control(op::CLEAR_SCREEN, "", 0, 0);
    }

    fn set_title(&self, title: &str) {
        self.control(op::SET_TITLE, title, 0, 0);
    }

    fn enable_mouse(&self) {
        self.control(op::ENABLE_MOUSE, "", 0, 0);
    }

    fn disable_mouse(&self) {
        self.control(op::DISABLE_MOUSE, "", 0, 0);
    }

    fn enter_raw_mode(&self) {
        self.control(op::ENTER_RAW_MODE, "", 0, 0);
    }

    fn exit_raw_mode(&self) {
        self.control(op::EXIT_RAW_MODE, "", 0, 0);
    }

    fn refresh_size(&self) {
        self.control(op::REFRESH_SIZE, "", 0, 0);
    }

    fn window_size(&self) -> Option<WindowSize> {
        let [columns, rows, width, height] =
            self.query::<Option<[u16; 4]>>(op::WINDOW_SIZE, 0).ok()??;
        Some(WindowSize {
            columns,
            rows,
            width,
            height,
        })
    }

    fn start(
        &self,
        _on_input: Box<dyn Fn(InputEvent) + Send + Sync>,
        _on_resize: Box<dyn Fn() + Send + Sync>,
    ) {
        // The interactive TUI always uses start_readerless and polls read().
        self.enter_raw_mode();
    }

    fn stop(&self) {
        self.control(op::STOP, "", 0, 0);
    }

    fn is_tty(&self) -> bool {
        self.query(op::IS_TTY, 0).unwrap_or(false)
    }

    fn set_progress(&self, active: bool) {
        self.control(op::SET_PROGRESS, "", u32::from(active), 0);
    }

    fn flush(&self) {
        self.control(op::FLUSH, "", 0, 0);
    }
}
