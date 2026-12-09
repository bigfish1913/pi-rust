//! Optional process-terminal extension ABI. The host negotiates a version
//! with the selected driver after successful registration.

use crate::{FreeStringFn, StbString, StbStringRef};
use std::ffi::c_void;

pub const SYMBOL: &[u8] = b"rpi_plugin_process_terminal\0";
pub const ABI_V1: u32 = 1;

/// With `ABI_V1`, the export returns a pointer to this fixed-layout table.
/// The host retains the library until the handle and in-flight calls are released.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DriverV1 {
    /// Create a passive terminal handle; return null on failure. The terminal
    /// must leave process I/O alone until the first ENTER_RAW_MODE call.
    pub create: extern "C" fn() -> *mut c_void,
    /// Release the handle exactly once, restoring raw mode if still active.
    pub destroy: extern "C" fn(handle: *mut c_void),
    /// Calls may run on different threads, including one reader concurrently
    /// with output and mode controls. Text is borrowed for the call. Return
    /// zero for success and nonzero for failure, with an optional error in
    /// `out`. The producer owns every nonempty `out` allocation.
    pub call: extern "C" fn(
        handle: *mut c_void,
        op: u32,
        text: StbStringRef,
        first: u32,
        second: u32,
        out: *mut StbString,
    ) -> i32,
    pub free_string: FreeStringFn,
}

/// Return an immutable, properly aligned table for `version`, or null when
/// unsupported. The table lives as long as the library is loaded. Each new
/// ABI version defines its own table layout using this same entry point.
pub type DriverExport = extern "C" fn(version: u32) -> *const c_void;

// INFO returns JSON [columns, rows, truecolor, mouse, kitty], with booleans
// represented as 0 or 1. WINDOW_SIZE returns JSON [columns, rows, px_w, px_h]
// or null. READ takes a timeout in milliseconds and returns a crossterm 0.27
// serde Event or null. IS_TTY and IS_RAW_MODE return JSON booleans. All other
// successful operations return an empty string.
pub const INFO: u32 = 0;
pub const WRITE: u32 = 1;
pub const WRITE_AND_FLUSH: u32 = 2;
pub const HIDE_CURSOR: u32 = 3;
pub const SHOW_CURSOR: u32 = 4;
pub const MOVE_CURSOR: u32 = 5; // first = row, second = column (zero-based)
pub const CLEAR_SCREEN: u32 = 6;
pub const SET_TITLE: u32 = 7;
pub const ENABLE_MOUSE: u32 = 8;
pub const DISABLE_MOUSE: u32 = 9;
pub const ENTER_RAW_MODE: u32 = 10;
pub const EXIT_RAW_MODE: u32 = 11;
pub const REFRESH_SIZE: u32 = 12;
pub const WINDOW_SIZE: u32 = 13;
pub const STOP: u32 = 14;
pub const IS_TTY: u32 = 15;
pub const SET_PROGRESS: u32 = 16; // first = 0 or 1
pub const FLUSH: u32 = 17;
pub const READ: u32 = 18;
pub const IS_RAW_MODE: u32 = 19;
