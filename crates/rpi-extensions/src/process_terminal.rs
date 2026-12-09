use std::{ffi::c_void, io, ptr::NonNull, sync::Arc};

use rpi_plugin_sdk::{
    callbacks::OwnedString,
    process_terminal::{DriverExport, DriverV1, ABI_V1},
    StbString, StbStringRef,
};

use crate::LoadedPlugin;

/// One process terminal instance and the loaded extension that implements it.
/// The caller must select only one instance to own the process terminal.
pub struct ProcessTerminalDriver {
    _plugin: Arc<LoadedPlugin>,
    api: DriverV1,
    handle: NonNull<c_void>,
}

// SAFETY: the v1 contract requires a handle usable across threads and permits
// concurrent input/output. Drop occurs only after all shared borrows end.
unsafe impl Send for ProcessTerminalDriver {}
unsafe impl Sync for ProcessTerminalDriver {}

impl ProcessTerminalDriver {
    /// # Safety
    /// The export must implement the process-terminal contract and remain
    /// loaded by `plugin`, along with any table and callbacks it returns.
    pub(crate) unsafe fn new(plugin: Arc<LoadedPlugin>, export: DriverExport) -> io::Result<Self> {
        // SAFETY: the export supplies a live immutable DriverV1 for ABI_V1 or null.
        let api = unsafe { export(ABI_V1).cast::<DriverV1>().as_ref() }
            .copied()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "{} does not support process-terminal ABI version {ABI_V1}",
                        plugin.path.display()
                    ),
                )
            })?;
        let handle = NonNull::new((api.create)())
            .ok_or_else(|| io::Error::other("the TUI extension could not create a terminal"))?;
        Ok(Self {
            _plugin: plugin,
            api,
            handle,
        })
    }

    pub fn call(&self, op: u32, text: &str, first: u32, second: u32) -> io::Result<String> {
        let mut out = StbString::empty();
        let status = (self.api.call)(
            self.handle.as_ptr(),
            op,
            StbStringRef::from_str(text),
            first,
            second,
            &mut out,
        );
        // SAFETY: the driver supplies a live allocation and its deallocator.
        let output = unsafe { OwnedString::from_raw(out, Some(self.api.free_string)) };
        if status == 0 {
            return Ok(output.to_string_lossy());
        }
        let detail = output.as_str_lossy();
        if detail.is_empty() {
            Err(io::Error::other(format!(
                "TUI extension operation {op} failed ({status})"
            )))
        } else {
            Err(io::Error::other(detail.into_owned()))
        }
    }
}

impl Drop for ProcessTerminalDriver {
    fn drop(&mut self) {
        (self.api.destroy)(self.handle.as_ptr());
    }
}
