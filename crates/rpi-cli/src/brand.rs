//! 启动标志使用齿轮和 rPi 字标，按终端宽度切换布局。

pub(crate) mod render;

use rpi_tui::Component;

/// 终端窗口/标签标题里的紧凑标记。
pub const MARK: &str = "@";

/// 把标志压成一行终端窗口标题。
pub fn window_title(status: &str) -> String {
    if status.is_empty() {
        format!("{MARK} rpi")
    } else {
        format!("{MARK} rpi {status}")
    }
}

/// 启动标志。加到欢迎页 header 里。
pub struct BrandLockup;

impl BrandLockup {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BrandLockup {
    fn default() -> Self {
        Self::new()
    }
}

impl Component for BrandLockup {
    fn render(&self, width: usize) -> Vec<String> {
        render::lockup(width)
    }

    fn invalidate(&self) {
        // Nothing is cached: the frame is a static table plus the theme colour.
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_tui::ansi::{strip_ansi, visible_width};

    #[test]
    fn lockup_fits_the_welcome_header() {
        let rows = BrandLockup::new().render(80);
        assert_eq!(rows.len(), render::ROWS);
        assert_eq!(rows.len(), 8);
        assert!(rows.iter().all(|row| visible_width(row) == render::COLS));
        assert!(strip_ansi(&rows[5]).contains('█'));
    }

    #[test]
    fn title_keeps_the_logo_identity_and_status_last() {
        assert_eq!(window_title(""), "@ rpi");
        assert_eq!(window_title("⟳"), "@ rpi ⟳");
        assert_eq!(window_title("↻"), "@ rpi ↻");
        assert!(!window_title("⟳").contains('\n'));
    }
}
