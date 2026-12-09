# rpi-tui

Plugin TUI backend for rpi — 1:1 reproduction of the native interactive TUI, loaded as a cdylib extension.

Use with `--tui-backend rpi-tui`:

```bash
rpi --tui-backend rpi-tui
```

## Overview

This extension provides a plugin TUI backend that reproduces the native `rpi-cli` interactive TUI 1:1. The plugin is loaded as a cdylib via `libloading` when the user passes `--tui-backend rpi-tui`.

## Architecture

- **FFI boundary**: The host (`rpi-cli`) calls `tui_start` on a blocking thread; the plugin returns when the TUI session ends.
- **Callbacks**: The host provides a `HostTuiCallbacks` vtable for agent interaction (send prompt, abort, get state, etc.).
- **Rendering**: No FFI per frame — the plugin owns the crossterm terminal and `rpi-tui` render loop entirely.
- **Performance**: Memory zero increment vs native (cdylib loads into the same process); rendering overhead negligible (FFI only for commands/state queries).
