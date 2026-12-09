//! rpi-tui-plugin — a cdylib TUI backend that reproduces the native
//! `rpi-cli` interactive TUI 1:1, loaded as a plugin extension.
//!
//! The host (`rpi-cli`) loads this cdylib via `libloading` when the user
//! passes `--tui-backend rpi-tui-plugin`. The plugin exports three symbols:
//!
//! - `rpi_plugin_register` — registers the TUI backend with the host.
//! - `tui_start` — starts a TUI session (blocks until the user quits).
//! - `tui_destroy` — cleans up the TUI session handle.

use std::ffi::c_void;

use rpi_plugin_sdk::HostTuiCallbacks;

pub mod session;

/// Plugin entrypoint: register the TUI backend with the host.
#[no_mangle]
pub extern "C" fn rpi_plugin_register(api: &rpi_plugin_sdk::PluginApi) -> i32 {
    rpi_plugin_sdk::guard_or(-1, || {
        // A TUI backend cannot render a run it never hears about: registration
        // fails if the host has no event sink, so the native TUI runs instead of
        // a plugin screen that would stay blank.
        if rpi_plugin_sdk::register_agent_event_sink(
            api,
            session::handle_agent_event,
            std::ptr::null_mut(),
        ) != 0
        {
            return -1;
        }
        rpi_plugin_sdk::register_tui_backend(api, tui_start, tui_destroy, std::ptr::null_mut())
    })
}

/// Start a TUI session. Called by the host on a blocking thread.
///
/// The plugin is a `cdylib`: its `tokio` is a separate copy from the host's, so
/// the host's runtime context does not apply here and any `tokio` call that
/// needs a reactor (`spawn_blocking`, timers, IO) would panic with "there is no
/// reactor running". The session therefore builds and enters its own runtime for
/// the duration of the call.
#[no_mangle]
pub extern "C" fn tui_start(
    callbacks: *const HostTuiCallbacks,
    user_data: *mut c_void,
    out_handle: *mut *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        if callbacks.is_null() || out_handle.is_null() {
            return 1;
        }
        let callbacks = unsafe { &*callbacks };

        // Own runtime: the host's `Handle` is useless inside this image.
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("rpi-tui-plugin")
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!("TUI runtime init failed: {e}");
                return 1;
            }
        };
        let _guard = runtime.enter();

        let session = match session::TuiSession::new(callbacks, user_data) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("TUI session init failed: {e}");
                return 1;
            }
        };
        let code = session.run();
        unsafe { *out_handle = std::ptr::null_mut() };
        // Drain the runtime's own tasks before the terminal is handed back.
        drop(_guard);
        runtime.shutdown_timeout(std::time::Duration::from_millis(500));
        code
    })
}

/// Destroy a TUI session handle.
#[no_mangle]
pub extern "C" fn tui_destroy(_handle: *mut c_void) -> i32 {
    // The session is already run()'d and cleaned up by tui_start.
    // This is a no-op for now; in a streaming variant it would cancel
    // the session.
    0
}
