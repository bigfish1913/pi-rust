//! 启动标志：转发到 `rpi_tui::brand`。
//!
//! 标志本体搬到了 `rpi-tui`，因为插件 TUI（独立 cdylib）也要画同一枚标志，
//! 而它不能依赖 `rpi-cli`。这里只保留业已存在的路径，避免改动原生 TUI 里
//! 的 `crate::brand::BrandLockup` 引用。

pub use rpi_tui::brand::{render, window_title, BrandLockup, MARK};
