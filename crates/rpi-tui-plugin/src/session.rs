//! TUI session — the core event loop that reproduces `rpi-cli`'s
//! `interactive_tui::interactive_tui()` as a plugin.
//!
//! The session owns:
//! - the terminal + TUI (rpi-tui)
//! - the layout root (scrollview + dock with editor/footer)
//! - the key dispatch loop (crossterm read on a blocking thread)
//! - the render tick (spinner animation, repaint)
//! - the host callback bridge (send prompt, abort, get state)

use std::collections::HashMap;
use std::io::IsTerminal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rpi_plugin_sdk::{HostTuiCallbacks, StbStringRef};
use rpi_tui::{
    theme, AltScreenSearch, AssistantBlock, AssistantMessageComponent, AssistantMessageOptions,
    AutocompleteManager, BashExecutionComponent, Component, Container, Editor, EditorOptions,
    EditorStyle, FilePathAutocompleteProvider, Focusable, FollowMode, FooterComponent, Keybindings,
    Loader, ProcessTerminal, ScrollView, ScrollViewOptions, SearchBar, SearchableSelectList,
    SelectItem, SelectList, SlashCommand, SlashCommandAutocompleteProvider, Spacer, StackChild,
    StackEntry, Text, ThemeManager, ToolExecutionComponent, TuiAltScreen, TuiStopOptions,
    UserMessageComponent, VStack, TUI,
};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Host event bridge
// ---------------------------------------------------------------------------

/// Set when `register_agent_event_sink` succeeded. The host calls
/// [`plugin_agent_event_sink`] from its own thread for every run event, so the
/// callback only pushes into this queue; the session loop drains it.
static EVENT_SENDER: Mutex<Option<mpsc::UnboundedSender<TuiMessage>>> = Mutex::new(None);

/// Extract the assistant text blocks from a projected assistant message.
fn blocks_from_message(message: &serde_json::Value) -> Vec<AssistantBlock> {
    let mut blocks = Vec::new();
    let Some(content) = message.get("content").and_then(|c| c.as_array()) else {
        return blocks;
    };
    for part in content {
        match part.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                    blocks.push(AssistantBlock::Text(t.to_string()));
                }
            }
            Some("thinking") => {
                let t = part
                    .get("thinking")
                    .or_else(|| part.get("text"))
                    .and_then(|t| t.as_str());
                if let Some(t) = t {
                    blocks.push(AssistantBlock::Thinking(t.to_string()));
                }
            }
            _ => {}
        }
    }
    blocks
}

/// Translate one host event payload into the session's message channel.
///
/// The host sends the RPC projection of each `AgentEvent`: the same JSON shape
/// every other `AgentEvent` consumer sees, so this only has to read `content`
/// blocks out of the assistant message it carries.
fn envelope_from_host(
    tag: rpi_plugin_sdk::EventTag,
    payload: &serde_json::Value,
) -> Option<AgentEventEnvelope> {
    use rpi_plugin_sdk::EventTag;
    match tag {
        // Streaming deltas: each carries the partial assistant message so far.
        EventTag::MessageUpdate => {
            let blocks = blocks_from_message(payload.get("message")?);
            if blocks.is_empty() {
                return None;
            }
            Some(AgentEventEnvelope::AssistantUpdate { blocks })
        }
        // A message settled: its final content is authoritative.
        EventTag::MessageEnd => {
            let message = payload.get("message")?;
            if message.get("role").and_then(|r| r.as_str()) != Some("assistant") {
                return None;
            }
            let blocks = blocks_from_message(message);
            if blocks.is_empty() {
                return None;
            }
            Some(AgentEventEnvelope::AssistantEnd { blocks })
        }
        EventTag::TurnEnd | EventTag::TurnEndPayload => Some(AgentEventEnvelope::TurnSettled),
        EventTag::ToolExecutionStart => Some(AgentEventEnvelope::ToolStart {
            id: payload
                .get("toolCallId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            name: payload
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            args: payload
                .get("args")
                .map(|a| a.to_string())
                .unwrap_or_default(),
        }),
        EventTag::ToolExecutionEnd => Some(AgentEventEnvelope::ToolEnd {
            id: payload
                .get("toolCallId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            result: payload
                .get("result")
                .map(|r| r.to_string())
                .unwrap_or_default(),
            is_error: payload
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }),
        _ => None,
    }
}

/// The sink the host calls for every run event (registered through
/// `register_agent_event_sink`). Runs on a host thread, so it only queues.
pub extern "C" fn handle_agent_event(
    event: rpi_plugin_sdk::StablePluginEvent,
    _plugin_free_string: rpi_plugin_sdk::FreeStringFn,
    _user_data: *mut std::ffi::c_void,
) -> i32 {
    let tag = unsafe { rpi_plugin_sdk::events::EventView::from_raw(&event) }.tag();
    let payload = match unsafe { rpi_plugin_sdk::events::EventView::from_raw(&event) }.data_text() {
        Some(text) => {
            serde_json::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::Value::Null)
        }
        None => return 0,
    };
    let Some(envelope) = envelope_from_host(tag, &payload) else {
        return 0;
    };
    if let Ok(guard) = EVENT_SENDER.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(TuiMessage::AgentEvent(envelope));
        }
    }
    0
}

// ---------------------------------------------------------------------------
// TuiMessage — internal message channel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum TuiMessage {
    UserInput(String),
    AgentEvent(AgentEventEnvelope),
    Exit,
}

#[derive(Debug, Clone)]
pub enum AgentEventEnvelope {
    /// A turn settled (or was aborted): the run is no longer working.
    TurnSettled,
    AssistantStart {
        blocks: Vec<AssistantBlock>,
    },
    AssistantUpdate {
        blocks: Vec<AssistantBlock>,
    },
    AssistantEnd {
        blocks: Vec<AssistantBlock>,
    },
    ToolStart {
        id: String,
        name: String,
        args: String,
    },
    ToolEnd {
        id: String,
        result: String,
        is_error: bool,
    },
}

// ---------------------------------------------------------------------------
// TuiState
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Idle,
    Working,
}

/// What the host reports about the running configuration, used to paint the
/// welcome header the way the native TUI does.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub active_tools: Vec<String>,
    pub cwd: Option<String>,
    pub context_window: i64,
}

pub struct TuiState {
    pub status: Mutex<RunStatus>,
    pub chat_container: Arc<Container>,
    pub footer: Arc<FooterComponent>,
    pub editor: Arc<Editor>,
    pub tui: Arc<TuiAltScreen>,
    /// The modal selector currently owning the keyboard, if any. It holds the
    /// concrete list handle because `Arc<dyn Component>` cannot receive keys.
    pub active_selector: Mutex<Option<Arc<SearchableSelectList>>>,
    pub hide_thinking: Mutex<bool>,
    pub tool_components: Mutex<HashMap<String, Arc<ToolExecutionComponent>>>,
    pub bash_components: Mutex<HashMap<String, Arc<BashExecutionComponent>>>,
    pub current_assistant: Mutex<Option<Arc<AssistantMessageComponent>>>,
    pub last_assistant_text: Mutex<String>,
    pub history: Mutex<Vec<String>>,
    pub history_index: Mutex<i32>,
    pub autocomplete: AutocompleteManager,
    pub autocomplete_container: Arc<Container>,
    pub theme_manager: Arc<ThemeManager>,
    pub show_images: Mutex<bool>,
    pub message_seq: AtomicU64,
    pub search: Arc<AltScreenSearch>,
    pub search_bar: Arc<SearchBar>,
    pub callbacks: &'static HostTuiCallbacks,
    /// The host's opaque session pointer, forwarded unchanged to every callback
    /// (the host recovers its own state from it and rejects a null).
    pub user_data: *mut std::ffi::c_void,
}

// SAFETY: `user_data` is an opaque host pointer, never dereferenced here. The
// host contract allows callbacks from any thread and the plugin state behind
// it is itself thread-safe, so sharing the value across threads is sound.
unsafe impl Send for TuiState {}
unsafe impl Sync for TuiState {}

// ---------------------------------------------------------------------------
// TuiSession
// ---------------------------------------------------------------------------

pub struct TuiSession {
    callbacks: &'static HostTuiCallbacks,
    /// The host's opaque session pointer. Every callback must receive it
    /// unchanged: the host recovers its own state from it and rejects a null.
    user_data: *mut std::ffi::c_void,
    state: Arc<TuiState>,
    tx: mpsc::UnboundedSender<TuiMessage>,
    rx: Mutex<mpsc::UnboundedReceiver<TuiMessage>>,
    running: Arc<Mutex<bool>>,
}

impl TuiSession {
    pub fn new(
        callbacks: &HostTuiCallbacks,
        user_data: *mut std::ffi::c_void,
    ) -> Result<Self, String> {
        if !std::io::stdout().is_terminal() {
            return Err("stdout is not a terminal".to_string());
        }
        Self::build(callbacks, user_data, Box::new(ProcessTerminal::new()))
    }

    /// Assemble the session over an explicit terminal. Production always uses
    /// the process terminal (`new`); tests inject a recording stub so terminal
    /// restoration is observable without a tty.
    fn build(
        callbacks: &HostTuiCallbacks,
        user_data: *mut std::ffi::c_void,
        terminal: Box<dyn rpi_tui::Terminal>,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::unbounded_channel::<TuiMessage>();

        // Terminal + TUI
        let tui = Arc::new(TuiAltScreen::new(terminal, true, None));

        // Theme
        let theme_manager = Arc::new(ThemeManager::new());
        theme_manager.set(theme());

        // Containers
        let chat_container = Arc::new(Container::new());
        let autocomplete_container = Arc::new(Container::new());

        // Editor
        let keybindings = Arc::new(Keybindings::new());
        let editor = Arc::new(Editor::new(
            // The native TUI indents prompt text by one column; `Default` is 0,
            // which would shift every typed line one cell left of the native.
            EditorOptions {
                padding_x: 1,
                ..Default::default()
            },
            EditorStyle::default(),
            keybindings.clone(),
        ));

        // Footer
        let footer = Arc::new(FooterComponent::new());
        // Kept short on purpose: the footer packs the hints and the model onto
        // one line, and an over-long hint list truncates the model away.
        footer.set_hints("Enter send · Esc abort · Ctrl+L model · /help");

        // Status + loader
        let _status_container = Arc::new(Container::new());
        let _loader = Arc::new(Loader::with_text("Working…"));

        // Autocomplete
        let slash_commands = vec![
            SlashCommand {
                name: "/help".into(),
                description: "Show help".into(),
            },
            SlashCommand {
                name: "/model".into(),
                description: "Switch model".into(),
            },
            SlashCommand {
                name: "/theme".into(),
                description: "Change theme".into(),
            },
            SlashCommand {
                name: "/exit".into(),
                description: "Exit".into(),
            },
            SlashCommand {
                name: "/abort".into(),
                description: "Abort run".into(),
            },
        ];
        let mut combined = rpi_tui::CombinedAutocompleteProvider::new();
        combined.add_provider(Arc::new(SlashCommandAutocompleteProvider::new(
            slash_commands,
        )));
        combined.add_provider(Arc::new(FilePathAutocompleteProvider::with_root(
            std::env::current_dir().unwrap_or_default(),
        )));
        let autocomplete = AutocompleteManager::new();
        autocomplete.set_provider(Arc::new(combined));

        let search = Arc::new(AltScreenSearch::new());
        let search_bar = Arc::new(SearchBar::new());

        let state = Arc::new(TuiState {
            user_data,
            status: Mutex::new(RunStatus::Idle),
            chat_container: chat_container.clone(),
            footer: footer.clone(),
            editor: editor.clone(),
            tui: tui.clone(),
            active_selector: Mutex::new(None),
            hide_thinking: Mutex::new(false),
            tool_components: Mutex::new(HashMap::new()),
            bash_components: Mutex::new(HashMap::new()),
            current_assistant: Mutex::new(None),
            last_assistant_text: Mutex::new(String::new()),
            history: Mutex::new(Vec::new()),
            history_index: Mutex::new(-1),
            autocomplete,
            autocomplete_container: autocomplete_container.clone(),
            theme_manager: theme_manager.clone(),
            show_images: Mutex::new(true),
            message_seq: AtomicU64::new(0),
            search: search.clone(),
            search_bar: search_bar.clone(),
            callbacks: unsafe { &*(callbacks as *const HostTuiCallbacks) },
        });

        // Build layout root: VStack[ scrollview(basis:0 grow:1), dock(shrink:1) ]
        // dock = VStack[ status, autocomplete, editor_container(shrink:0 min:3), footer ]

        let document_container = Arc::new(Container::new());
        document_container.add_child(chat_container.clone());
        document_container.add_child(Arc::new(Spacer::new(1)));

        let scroll_view = Arc::new(ScrollView::new(
            document_container.clone(),
            ScrollViewOptions {
                follow: FollowMode::End,
                primary: true,
                ..Default::default()
            },
        ));

        let editor_container = Arc::new(Container::new());
        editor_container.add_child(editor.clone());

        let dock = Arc::new(VStack::from_children(vec![
            StackChild::Entry(StackEntry::new(_status_container.clone())),
            StackChild::Entry(StackEntry::new(autocomplete_container.clone())),
            StackChild::Entry(
                StackEntry::new(editor_container.clone())
                    .shrink(0)
                    .min_size(3),
            ),
            StackChild::Entry(StackEntry::new(search_bar.clone())),
            StackChild::Entry(StackEntry::new(footer.clone())),
        ]));

        let transcript_stack = Arc::new(rpi_tui::HStack::from_entries(vec![StackEntry::new(
            scroll_view.clone(),
        )
        .basis(0)
        .grow(1)
        .shrink(1)
        .min_size(1)]));
        let root = VStack::from_children(vec![
            StackChild::Entry(
                StackEntry::new(transcript_stack.clone())
                    .basis(0)
                    .grow(1)
                    .shrink(1)
                    .min_size(1),
            ),
            StackChild::Entry(StackEntry::new(dock).shrink(1)),
        ]);

        tui.set_layout_root(Some(Arc::new(root) as Arc<dyn Component>));
        tui.set_focus(Some(editor.clone()));
        editor.set_focused(true);

        // Hand the host our event sink so run output can reach this session.
        // Without it the TUI renders user messages but never the reply.
        if let Ok(mut guard) = EVENT_SENDER.lock() {
            *guard = Some(tx.clone());
        }

        Ok(Self {
            callbacks: unsafe { &*(callbacks as *const HostTuiCallbacks) },
            user_data,
            state,
            tx,
            rx: Mutex::new(rx),
            running: Arc::new(Mutex::new(true)),
        })
    }

    /// Run the TUI session. Blocks until the user quits. Returns exit code.
    pub fn run(&self) -> i32 {
        // Submit handler
        let state = Arc::clone(&self.state);
        let tx = self.tx.clone();
        let tui = Arc::clone(&self.state.tui);

        self.state.editor.on_submit(Arc::new(move |text: &str| {
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            if text.starts_with('/') {
                Self::dispatch_slash(text, &state, &tx);
                return;
            }
            *state.status.lock().unwrap() = RunStatus::Working;
            Self::set_footer_status(&state, RunStatus::Working);
            let _ = tx.send(TuiMessage::UserInput(text.to_string()));
            Self::add_user_message(&state, text);
            if let Some(scroll) = tui.get_primary_scroll_view() {
                scroll.scroll_to_end();
            }
            tui.request_render(false);
            Self::push_history(&state, text);
        }));

        // The transcript follows the tail: a keystroke at the dock must not
        // shift the view off the newest line (the native TUI pins the scroll
        // view to the end whenever the editor changes).
        {
            let tui_change = Arc::clone(&self.state.tui);
            self.state.editor.on_change(Arc::new(move |_text: &str| {
                if let Some(scroll) = tui_change.get_primary_scroll_view() {
                    scroll.scroll_to_end();
                }
                tui_change.request_render(false);
            }));
        }

        // Paint the welcome header and footer from the host's current state
        // before the first frame.
        Self::add_welcome_message(&self.state);
        Self::refresh_footer_state(&self.state);

        // Start render scheduler + readerless
        self.state.tui.start_render_scheduler();
        self.state.tui.start_readerless();

        // Key dispatch loop (spawn_blocking)
        let running = Arc::clone(&self.running);
        let tx_key = self.tx.clone();
        let tui_key = Arc::clone(&self.state.tui);
        let editor_key = Arc::clone(&self.state.editor);
        let state_key = Arc::clone(&self.state);

        let key_handle = tokio::task::spawn_blocking(move || {
            let mut last_sigint_time: Option<Instant> = None;
            loop {
                if !*running.lock().unwrap() {
                    break;
                }
                if crossterm::event::poll(std::time::Duration::from_millis(100)).unwrap_or(false) {
                    match crossterm::event::read() {
                        Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                            Self::handle_key(
                                &key,
                                &state_key,
                                &tx_key,
                                &tui_key,
                                &editor_key,
                                &mut last_sigint_time,
                            );
                        }
                        Ok(Event::Resize(_cols, _rows)) => {
                            tui_key.ensure_size();
                        }
                        _ => {}
                    }
                }
            }
        });

        // Main message loop
        while *self.running.lock().unwrap() {
            // Drain available messages (non-blocking)
            let mut exit_requested = false;
            while let Ok(msg) = self.rx.lock().unwrap().try_recv() {
                match msg {
                    TuiMessage::UserInput(text) => {
                        if text.is_empty() {
                            exit_requested = true;
                        } else {
                            Self::send_prompt(self.callbacks, self.user_data, &text);
                        }
                    }
                    TuiMessage::AgentEvent(event) => {
                        Self::handle_agent_event(&event, &self.state, &self.state.tui);
                    }
                    TuiMessage::Exit => {
                        exit_requested = true;
                    }
                }
            }
            if exit_requested {
                break;
            }
            // Idle sleep
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        // Signal key loop to stop, then join its reader: the stop flag ends
        // the loop, but joining is what actually reclaims it — a detached
        // `spawn_blocking` reader would keep polling stdin after the session
        // is gone and steal keys from whatever the shell runs next.
        *self.running.lock().unwrap() = false;
        // `spawn_blocking` returns a `JoinHandle`: this thread is a
        // blocking-pool thread (not an async context), so driving the handle
        // through `Handle::block_on` joins the reader without re-entering
        // anything — waiting for the key loop to finish before the terminal
        // is restored.
        let _ = tokio::runtime::Handle::current().block_on(key_handle);

        // `start_readerless` entered raw mode and the alternate screen.
        // `stop` shuts the scheduler, leaves the alt buffer cleanly, and
        // restores cooked mode before the host regains control: without it a
        // normal `/quit` left the terminal in raw mode inside the alternate
        // screen.
        self.state.tui.stop(TuiStopOptions::default());

        0
    }

    // -----------------------------------------------------------------------
    // Key handling
    // -----------------------------------------------------------------------

    fn handle_key(
        key: &KeyEvent,
        state: &Arc<TuiState>,
        tx: &mpsc::UnboundedSender<TuiMessage>,
        tui: &Arc<TuiAltScreen>,
        editor: &Arc<Editor>,
        last_sigint_time: &mut Option<Instant>,
    ) {
        // A modal selector owns the keyboard: every key goes to the list (which
        // runs its own on_select / on_cancel), and the editor never sees it.
        let selector = state.active_selector.lock().unwrap().clone();
        if let Some(selector) = selector {
            selector.handle_key(*key);
            tui.request_render(false);
            return;
        }

        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let now = Instant::now();
                match last_sigint_time {
                    Some(last)
                        if now.duration_since(*last) < std::time::Duration::from_millis(500) =>
                    {
                        // Double Ctrl+C — exit
                        let _ = tx.send(TuiMessage::Exit);
                    }
                    _ => {
                        *last_sigint_time = Some(now);
                        let status = *state.status.lock().unwrap();
                        if status == RunStatus::Working {
                            Self::send_abort(state);
                        } else {
                            editor.clear();
                        }
                    }
                }
                tui.request_render(false);
            }
            KeyCode::Esc => {
                let status = *state.status.lock().unwrap();
                if status == RunStatus::Working {
                    Self::send_abort(state);
                }
                tui.request_render(false);
            }
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Self::open_model_selector(state);
            }
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                Self::cycle_model(state);
            }
            KeyCode::Char('t')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                Self::cycle_thinking_level(state);
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let mut hide = state.hide_thinking.lock().unwrap();
                *hide = !*hide;
                tui.request_render(false);
            }
            KeyCode::Up => {
                let history = state.history.lock().unwrap();
                let mut index = state.history_index.lock().unwrap();
                if !history.is_empty() {
                    if *index < 0 {
                        *index = history.len() as i32 - 1;
                    } else if *index > 0 {
                        *index -= 1;
                    }
                    if let Some(msg) = history.get(*index as usize) {
                        editor.set_text(msg);
                    }
                }
                drop(history);
                drop(index);
                tui.request_render(false);
            }
            KeyCode::Down => {
                let mut index = state.history_index.lock().unwrap();
                if *index >= 0 {
                    *index += 1;
                    let history = state.history.lock().unwrap();
                    if let Some(msg) = history.get(*index as usize) {
                        editor.set_text(msg);
                    } else {
                        *index = -1;
                        editor.clear();
                    }
                }
                drop(index);
                tui.request_render(false);
            }
            _ => {
                if editor.is_focused() {
                    let _ = editor.handle_key(*key);
                    tui.request_render(false);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Slash command dispatch
    // -----------------------------------------------------------------------

    fn dispatch_slash(text: &str, state: &Arc<TuiState>, tx: &mpsc::UnboundedSender<TuiMessage>) {
        let chat = state.chat_container.clone();
        let tui = Arc::clone(&state.tui);
        match text {
            "/help" => {
                Self::add_note_message(&chat, "Commands: /help, /model, /theme, /exit, /abort");
            }
            "/exit" | "/quit" => {
                let _ = tx.send(TuiMessage::Exit);
            }
            "/abort" => {
                Self::send_abort(state);
            }
            "/model" => {
                Self::open_model_selector(state);
            }
            "/theme" => {
                Self::open_theme_selector(state);
            }
            _ => {
                Self::add_note_message(&chat, &format!("Unknown command: {text}"));
            }
        }
        tui.request_render(false);
    }

    fn open_model_selector(state: &Arc<TuiState>) {
        let catalog_json = Self::fetch_model_catalog(state.callbacks, state.user_data);
        let items: Vec<SelectItem> = serde_json::from_str::<Vec<serde_json::Value>>(&catalog_json)
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                let id = m
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                SelectItem {
                    value: id.clone(),
                    label: id,
                    description: None,
                    search_text: None,
                }
            })
            .collect();
        if items.is_empty() {
            Self::add_note_message(&state.chat_container, "No models available");
            state.tui.request_render(false);
            return;
        }
        let list = Arc::new(SelectList::new(items, 10));

        // Selecting switches the model on the host, then closes the modal.
        let state_select = Arc::clone(state);
        let list_select = Arc::clone(&list);
        list.on_select(Arc::new(move |item: &SelectItem| {
            let ok = match state_select.callbacks.set_model {
                Some(set_model) => {
                    set_model(StbStringRef::from_str(&item.value), state_select.user_data) == 0
                }
                None => false,
            };
            Self::close_selector(&state_select);
            if ok {
                Self::refresh_footer_state(&state_select);
            }
            if !ok {
                Self::add_note_message(
                    &state_select.chat_container,
                    &format!("Could not switch to model {}", item.value),
                );
            }
            state_select.tui.request_render(false);
            let _ = list_select;
        }));

        // Escape backs out without touching the host.
        let state_cancel = Arc::clone(state);
        list.on_cancel(Arc::new(move || {
            Self::close_selector(&state_cancel);
            state_cancel.tui.request_render(false);
        }));

        let selector = Arc::new(SearchableSelectList::new(Some("Select model"), None, list));
        // Mount the modal in the dock slot that sits right above the editor, so
        // it is visible instead of living only in `active_selector`.
        state.autocomplete_container.clear();
        state
            .autocomplete_container
            .add_child(selector.clone() as Arc<dyn Component>);
        *state.active_selector.lock().unwrap() = Some(selector);
        state.tui.request_render(false);
    }

    fn close_selector(state: &Arc<TuiState>) {
        state.autocomplete_container.clear();
        *state.active_selector.lock().unwrap() = None;
    }

    /// Cycle the host's thinking level through the supported ladder and mirror
    /// the result in the footer. Ctrl+T toggles visibility locally; Shift+Ctrl+T
    /// changes the level the provider actually applies.
    fn cycle_thinking_level(state: &Arc<TuiState>) {
        const LADDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
        let current = Self::current_thinking_level(state);
        let next = match current.as_deref() {
            Some(level) => match LADDER.iter().position(|l| *l == level) {
                Some(index) => LADDER[(index + 1) % LADDER.len()],
                None => LADDER[0],
            },
            None => LADDER[0],
        };
        let applied = match state.callbacks.set_thinking {
            Some(set) => set(StbStringRef::from_str(next), state.user_data) == 0,
            None => false,
        };
        if applied {
            Self::refresh_footer_state(state);
            Self::add_note_message(&state.chat_container, &format!("thinking: {next}"));
        } else {
            Self::add_note_message(
                &state.chat_container,
                "thinking level could not be changed on this host",
            );
        }
        state.tui.request_render(false);
    }

    /// Paint the startup welcome header: the brand lockup, the tagline, the key
    /// hint, the capability lists and a closing rule — the same order and copy
    /// the native TUI uses, so the two startup screens read the same.
    fn add_welcome_message(state: &Arc<TuiState>) {
        let caps = Self::host_capabilities(state);
        let colors = rpi_tui::theme::theme().colors;
        let chat = &state.chat_container;

        chat.add_child(Arc::new(rpi_tui::brand::BrandLockup::new()));
        chat.add_child(Arc::new(Text::new(
            colors
                .muted
                .fg("interactive TUI · library-first agent runtime"),
            1,
            0,
        )));
        chat.add_child(Arc::new(Text::new(
            colors
                .dim
                .fg("Enter send · Shift+Enter newline · Ctrl+C clear · Esc abort · /help"),
            1,
            0,
        )));
        chat.add_child(Arc::new(Text::new(
            Self::capability_line("Tools", &caps.active_tools),
            1,
            0,
        )));
        chat.add_child(Arc::new(Text::new(
            Self::capability_line("Skills", &[]),
            1,
            0,
        )));
        // Closing rule of the welcome block. The update cards (when present)
        // are appended after it, each wrapped in its own rules.
        chat.add_child(Arc::new(rpi_tui::DynamicBorder::new()));
        // Startup notices: the host reports them (a restored session whose
        // directory fell back, an available update). The native TUI shows them
        // in the transcript header, so the plugin renders the same lines.
        let notices = Self::host_notices(state);
        if !notices.is_empty() {
            for notice in &notices {
                chat.add_child(Arc::new(Text::new(colors.muted.fg(notice), 1, 0)));
            }
            chat.add_child(Arc::new(rpi_tui::DynamicBorder::new()));
        }
        // Update-check cards. The native TUI appends these after the transcript
        // header; the copy comes from the host so both screens read the same.
        for panel in Self::host_update_panels(state) {
            let title = panel
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let body = panel
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let color = match panel.get("kind").and_then(|v| v.as_str()) {
                Some("error") => colors.error,
                _ => colors.warning,
            };
            // Wrap the card in its own container, exactly as
            // `add_update_panel` does: appending four loose children lets the
            // stack hand the trailing rule a sliver of width instead of the row.
            let card = Arc::new(Container::new());
            card.add_child(Arc::new(Spacer::new(1)));
            card.add_child(Arc::new(rpi_tui::DynamicBorder::with_color(color)));
            card.add_child(Arc::new(Text::new(
                format!("{}\n{body}", color.fg(&rpi_tui::bold(title))),
                1,
                0,
            )));
            card.add_child(Arc::new(rpi_tui::DynamicBorder::with_color(color)));
            chat.add_child(card);
        }
    }

    /// The host's prefetched update-check panels.
    fn host_update_panels(state: &Arc<TuiState>) -> Vec<serde_json::Value> {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_update_notices {
            Some(f) => f(&mut out, state.user_data),
            None => return Vec::new(),
        };
        if rc != 0 || out.is_empty() {
            return Vec::new();
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        serde_json::from_str::<Vec<serde_json::Value>>(&text).unwrap_or_default()
    }

    /// The host's startup notices, or an empty list on a host without the slot.
    fn host_notices(state: &Arc<TuiState>) -> Vec<String> {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_notices {
            Some(f) => f(&mut out, state.user_data),
            None => return Vec::new(),
        };
        if rc != 0 || out.is_empty() {
            return Vec::new();
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        serde_json::from_str::<Vec<String>>(&text).unwrap_or_default()
    }

    /// `Label (n) value · value …`, accent on the count and muted on the list.
    fn capability_line(label: &str, names: &[String]) -> String {
        let colors = rpi_tui::theme::theme().colors;
        let value = if names.is_empty() {
            "none".to_string()
        } else {
            names.join(" · ")
        };
        format!(
            "{} {}",
            colors.accent.fg(&format!("{label} ({})", names.len())),
            colors.muted.fg(&value)
        )
    }

    /// The host's state snapshot, read once per caller that needs several
    /// fields (the welcome header wants tools and cwd together).
    fn host_capabilities(state: &Arc<TuiState>) -> Capabilities {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_state {
            Some(f) => f(&mut out, state.user_data),
            None => return Capabilities::default(),
        };
        if rc != 0 || out.is_empty() {
            return Capabilities::default();
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        let Ok(snapshot) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Capabilities::default();
        };
        Capabilities {
            model: snapshot
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            thinking: snapshot
                .get("thinking")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            active_tools: snapshot
                .get("activeTools")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|t| t.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            cwd: snapshot
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            context_window: snapshot
                .get("contextWindow")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
        }
    }

    /// The host's current thinking level, read from its state snapshot.
    fn current_thinking_level(state: &Arc<TuiState>) -> Option<String> {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_state {
            Some(f) => f(&mut out, state.user_data),
            None => return None,
        };
        if rc != 0 || out.is_empty() {
            return None;
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        let snapshot: serde_json::Value = serde_json::from_str(&text).ok()?;
        snapshot
            .get("thinking")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
    }

    /// Reflect the host's current model / thinking level / cwd in the footer.
    /// Without this the footer never changes, so a model switch looks like a
    /// no-op to the user even when the host applied it.
    fn refresh_footer_state(state: &Arc<TuiState>) {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_state {
            Some(f) => f(&mut out, state.user_data),
            None => return,
        };
        if rc != 0 || out.is_empty() {
            return;
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        let Ok(snapshot) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        if let Some(model) = snapshot.get("model").and_then(|m| m.as_str()) {
            if !model.is_empty() {
                state.footer.set_model(model);
            }
        }
        if let Some(thinking) = snapshot.get("thinking").and_then(|t| t.as_str()) {
            if !thinking.is_empty() {
                state.footer.set_thinking_level(Some(thinking));
            }
        }
        if let Some(cwd) = snapshot.get("cwd").and_then(|c| c.as_str()) {
            if !cwd.is_empty() {
                state.footer.set_cwd(cwd);
            }
        }
        // The native status row leads with context pressure and the window size;
        // without this the plugin footer keeps showing the hint line instead.
        if let Some(window) = snapshot.get("contextWindow").and_then(|v| v.as_i64()) {
            if window > 0 {
                state.footer.set_context_usage(Some(0.0), window);
            }
        }
    }

    fn fetch_model_catalog(
        callbacks: &HostTuiCallbacks,
        user_data: *mut std::ffi::c_void,
    ) -> String {
        // Calls host callback get_model_catalog(out_ptr, user_data)
        let mut out = rpi_plugin_sdk::StbString::empty();
        let out_ptr: *mut rpi_plugin_sdk::StbString = &mut out;
        let rc = match callbacks.get_model_catalog {
            Some(f) => f(out_ptr, user_data),
            None => return String::new(),
        };
        if rc != 0 || out.is_empty() {
            return String::new();
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(callbacks.free_string)) };
        text
    }

    // -----------------------------------------------------------------------
    // Host callbacks
    // -----------------------------------------------------------------------

    /// Open the theme picker. Applies the preset live through
    /// `apply_theme_preset`, which updates the process-wide theme every
    /// component reads, then repaints.
    fn open_theme_selector(state: &Arc<TuiState>) {
        use rpi_tui::theme::ThemePreset;
        let presets = [
            ("dark", "Dark", "Default dark palette"),
            ("light", "Light", "Light background palette"),
            ("monochrome", "Monochrome", "No color accents"),
        ];
        let items: Vec<SelectItem> = presets
            .iter()
            .map(|(value, label, description)| SelectItem {
                value: (*value).to_string(),
                label: (*label).to_string(),
                description: Some((*description).to_string()),
                search_text: None,
            })
            .collect();

        let list = Arc::new(SelectList::new(items, 10));
        let state_select = Arc::clone(state);
        list.on_select(Arc::new(move |item: &SelectItem| {
            let preset = match item.value.as_str() {
                "dark" => ThemePreset::Dark,
                "light" => ThemePreset::Light,
                "monochrome" => ThemePreset::Monochrome,
                _ => ThemePreset::Dark,
            };
            rpi_tui::theme::apply_theme_preset(preset);
            Self::close_selector(&state_select);
            state_select.tui.request_render(false);
        }));
        let state_cancel = Arc::clone(state);
        list.on_cancel(Arc::new(move || {
            Self::close_selector(&state_cancel);
            state_cancel.tui.request_render(false);
        }));

        let selector = Arc::new(SearchableSelectList::new(Some("Select theme"), None, list));
        state.autocomplete_container.clear();
        state
            .autocomplete_container
            .add_child(selector.clone() as Arc<dyn Component>);
        *state.active_selector.lock().unwrap() = Some(selector);
        state.tui.request_render(false);
    }

    /// Switch to the next model in the host catalog, wrapping at the end. The
    /// native TUI binds this to Ctrl+P; it is the quick path when the exact id
    /// is already known, complementing the Ctrl+L picker.
    fn cycle_model(state: &Arc<TuiState>) {
        let catalog: Vec<serde_json::Value> = match serde_json::from_str(
            &Self::fetch_model_catalog(state.callbacks, state.user_data),
        ) {
            Ok(items) => items,
            Err(_) => return,
        };
        let ids: Vec<String> = catalog
            .iter()
            .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        if ids.is_empty() {
            return;
        }
        let current = Self::current_model_id(state);
        let next = match current
            .as_deref()
            .and_then(|id| ids.iter().position(|x| x == id))
        {
            Some(index) => ids[(index + 1) % ids.len()].clone(),
            None => ids[0].clone(),
        };
        let applied = match state.callbacks.set_model {
            Some(set) => set(StbStringRef::from_str(&next), state.user_data) == 0,
            None => false,
        };
        if applied {
            Self::refresh_footer_state(state);
        } else {
            Self::add_note_message(
                &state.chat_container,
                &format!("Could not switch to model {next}"),
            );
        }
        state.tui.request_render(false);
    }

    /// The host's active model id, read from its state snapshot.
    fn current_model_id(state: &Arc<TuiState>) -> Option<String> {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = match state.callbacks.get_state {
            Some(f) => f(&mut out, state.user_data),
            None => return None,
        };
        if rc != 0 || out.is_empty() {
            return None;
        }
        let text = unsafe { out.to_string_lossy() };
        unsafe { out.free_with(Some(state.callbacks.free_string)) };
        let snapshot: serde_json::Value = serde_json::from_str(&text).ok()?;
        snapshot
            .get("modelId")
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
    }

    /// Mirror the run state in the footer the way the native TUI does
    /// ("Working…" / "Aborting…" / nothing when idle).
    fn set_footer_status(state: &Arc<TuiState>, status: RunStatus) {
        let word = match status {
            RunStatus::Idle => "",
            RunStatus::Working => "Working…",
        };
        state.footer.set_status(word);
    }

    /// Ask the host to stop the in-flight run. The status flips only after the
    /// host acknowledges: marking it Idle locally would make the UI claim the
    /// run ended while the agent is still working.
    fn send_abort(state: &Arc<TuiState>) {
        // Show the request immediately: it may take a moment before the host
        // settles the run and reports it back through `TurnEnd`.
        state.footer.set_status("Aborting…");
        state.tui.request_render(false);
        let aborted = match state.callbacks.abort {
            Some(abort) => abort(state.user_data) == 0,
            None => false,
        };
        if aborted {
            *state.status.lock().unwrap() = RunStatus::Idle;
            Self::set_footer_status(state, RunStatus::Idle);
        }
    }

    fn send_prompt(callbacks: &HostTuiCallbacks, user_data: *mut std::ffi::c_void, text: &str) {
        if let Some(send) = callbacks.send_prompt {
            let text_ref = StbStringRef::from_str(text);
            send(text_ref, user_data);
        }
    }

    // -----------------------------------------------------------------------
    // Transcript rendering
    // -----------------------------------------------------------------------

    fn add_user_message(state: &Arc<TuiState>, text: &str) {
        let component = Arc::new(UserMessageComponent::new(text.to_string()));
        state.chat_container.add_child(component);
        state.message_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn add_assistant_message(state: &Arc<TuiState>, text: &str) {
        let component = Arc::new(AssistantMessageComponent::new(
            AssistantMessageOptions::default(),
        ));
        component.update_blocks(&[AssistantBlock::Text(text.to_string())]);
        state.chat_container.add_child(component);
        state.message_seq.fetch_add(1, Ordering::SeqCst);
    }

    fn add_note_message(container: &Arc<Container>, text: &str) {
        let note = Arc::new(Text::new(text, 1, 0));
        container.add_child(note);
    }

    fn push_history(state: &Arc<TuiState>, text: &str) {
        let mut history = state.history.lock().unwrap();
        history.push(text.to_string());
        *state.history_index.lock().unwrap() = -1;
    }

    // -----------------------------------------------------------------------
    // Agent event handling
    // -----------------------------------------------------------------------

    fn handle_agent_event(
        event: &AgentEventEnvelope,
        state: &Arc<TuiState>,
        tui: &Arc<TuiAltScreen>,
    ) {
        match event {
            AgentEventEnvelope::TurnSettled => {
                *state.status.lock().unwrap() = RunStatus::Idle;
                Self::set_footer_status(state, RunStatus::Idle);
            }
            AgentEventEnvelope::AssistantStart { blocks } => {
                let component = Arc::new(AssistantMessageComponent::new(
                    AssistantMessageOptions::default(),
                ));
                component.update_blocks(blocks);
                *state.current_assistant.lock().unwrap() = Some(component.clone());
                state.chat_container.add_child(component);
            }
            AgentEventEnvelope::AssistantUpdate { blocks } => {
                // Deltas stream many times per turn: create the component once,
                // then rewrite its blocks in place. Adding a child per delta
                // would stack one full copy of the answer per token and push
                // the live text out of the viewport.
                let mut current = state.current_assistant.lock().unwrap();
                match current.as_ref() {
                    Some(comp) => comp.update_blocks(blocks),
                    None => {
                        let comp = Arc::new(AssistantMessageComponent::new(
                            AssistantMessageOptions::default(),
                        ));
                        comp.update_blocks(blocks);
                        state.chat_container.add_child(comp.clone());
                        *current = Some(comp);
                    }
                }
            }
            AgentEventEnvelope::AssistantEnd { blocks } => {
                let text: String = blocks
                    .iter()
                    .filter_map(|b| match b {
                        AssistantBlock::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                *state.last_assistant_text.lock().unwrap() = text.clone();
                Self::add_assistant_message(state, &text);
                *state.current_assistant.lock().unwrap() = None;
            }
            AgentEventEnvelope::ToolStart { id, name, args } => {
                let comp = Arc::new(ToolExecutionComponent::new(name, args));
                state
                    .tool_components
                    .lock()
                    .unwrap()
                    .insert(id.clone(), comp);
            }
            AgentEventEnvelope::ToolEnd { id, .. } => {
                if let Some(comp) = state.tool_components.lock().unwrap().remove(id) {
                    state.chat_container.add_child(comp);
                }
            }
        }
        // Follow the newest output: without this the streamed answer renders
        // below the viewport and the screen looks frozen.
        if let Some(scroll) = tui.get_primary_scroll_view() {
            scroll.scroll_to_end();
        }
        tui.request_render(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A terminal stub that records the lifecycle transitions the TUI makes,
    /// so a test can assert the session restores what it set up. Mirrors
    /// `ProcessTerminal`'s semantics (`stop` is what exits raw mode).
    struct RecordingTerminal {
        entered_raw: Arc<AtomicUsize>,
        exited_raw: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
    }

    impl RecordingTerminal {
        fn new(
            entered_raw: Arc<AtomicUsize>,
            exited_raw: Arc<AtomicUsize>,
            stopped: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                entered_raw,
                exited_raw,
                stopped,
            }
        }
    }

    impl rpi_tui::Terminal for RecordingTerminal {
        fn info(&self) -> rpi_tui::TerminalInfo {
            rpi_tui::TerminalInfo {
                columns: 80,
                rows: 24,
                ..Default::default()
            }
        }
        fn write(&self, _data: &str) {}
        fn hide_cursor(&self) {}
        fn show_cursor(&self) {}
        fn move_cursor(&self, _row: usize, _col: usize) {}
        fn clear_screen(&self) {}
        fn set_title(&self, _title: &str) {}
        fn enable_mouse(&self) {}
        fn disable_mouse(&self) {}
        fn enter_raw_mode(&self) {
            self.entered_raw.fetch_add(1, Ordering::SeqCst);
        }
        fn exit_raw_mode(&self) {
            self.exited_raw.fetch_add(1, Ordering::SeqCst);
        }
        fn refresh_size(&self) {}
        fn window_size(&self) -> Option<crossterm::terminal::WindowSize> {
            None
        }
        fn start(
            &self,
            _on_input: Box<dyn Fn(rpi_tui::InputEvent) + Send + Sync>,
            _on_resize: Box<dyn Fn() + Send + Sync>,
        ) {
        }
        fn stop(&self) {
            // `ProcessTerminal::stop` restores cooked mode; mirror that in
            // the recording so "terminal modes restored" is observable.
            self.stopped.fetch_add(1, Ordering::SeqCst);
            self.exited_raw.fetch_add(1, Ordering::SeqCst);
        }
        fn is_tty(&self) -> bool {
            true
        }
        fn set_progress(&self, _active: bool) {}
        fn flush(&self) {}
    }

    fn test_callbacks() -> HostTuiCallbacks {
        HostTuiCallbacks {
            free_string: rpi_plugin_sdk::callbacks::free_string,
            send_prompt: None,
            abort: None,
            set_model: None,
            set_thinking: None,
            get_state: None,
            get_model_catalog: None,
            get_history: None,
            get_cwd: None,
            get_notices: None,
            get_update_notices: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quit_joins_the_key_reader_and_restores_terminal_modes() {
        // Review P1 regression: the plugin exit path set the reader's stop
        // flag and detached the task handle — it never joined the reader nor
        // called `TuiAltScreen::stop`, so a normal `/quit` left the terminal
        // in raw mode inside the alternate screen.
        //
        // `TuiSession` carries the host's opaque `user_data` pointer and so
        // is not `Send`; the wrapper keeps the whole value moving into the
        // task as one unit (the pointer is only ever dereferenced by the
        // host's own callbacks, never from here).
        struct SendSession(TuiSession);
        unsafe impl Send for SendSession {}
        unsafe impl Sync for SendSession {}
        let entered_raw = Arc::new(AtomicUsize::new(0));
        let exited_raw = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicUsize::new(0));
        let session = TuiSession::build(
            &test_callbacks(),
            std::ptr::null_mut(),
            Box::new(RecordingTerminal::new(
                entered_raw.clone(),
                exited_raw.clone(),
                stopped.clone(),
            )),
        )
        .unwrap();

        // A normal `/quit` ends the run loop (the loop exits on the stop
        // flag it sets itself right before cleanup); the exit path behind it
        // must join the key reader and restore the terminal.
        *session.running.lock().unwrap() = false;
        let session = SendSession(session);
        let handle = tokio::task::spawn_blocking(move || {
            let session = session;
            session.0.run()
        });
        let code = handle.await.unwrap();

        assert_eq!(code, 0);
        assert!(
            entered_raw.load(Ordering::SeqCst) >= 1,
            "start_readerless must enter raw mode before the loop"
        );
        assert_eq!(
            exited_raw.load(Ordering::SeqCst),
            1,
            "/quit must leave raw mode exactly once"
        );
        assert_eq!(
            stopped.load(Ordering::SeqCst),
            1,
            "/quit must stop the terminal exactly once"
        );
    }
}
