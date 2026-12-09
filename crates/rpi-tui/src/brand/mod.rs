//! 启动标志：`docs/images/rpi-logo.jpg` 那枚齿轮 + rpi 的终端版本。
//!
//! 标志由 [`render`] 的静态表格给出（24 列 × 12 行半块字符，用主题默认前景色），
//! 不做 3D 扫描、不做自转动画：欢迎页只需要一张确定、紧凑、和源图同构的图，
//! 首屏行数也不该被装饰吃掉。
//!
//! 放在 `rpi-tui` 里而不是 `rpi-cli`：原生 TUI 和插件 TUI 都要画这枚标志，
//! 而插件是独立 cdylib，不能依赖 `rpi-cli`（会把宿主的符号再静态链一份）。
//! 标志是纯静态数据，本来就该和渲染库放在一起。

pub mod render;

use crate::component::Component;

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
    fn render(&self, _width: usize) -> Vec<String> {
        render::lockup()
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
    use crate::ansi::{strip_ansi, visible_width};

    #[test]
    fn lockup_fits_the_welcome_header() {
        let rows = BrandLockup::new().render(80);
        assert_eq!(rows.len(), render::ROWS);
        // 首屏预算：80×24 下欢迎页只剩 17 行给转录区（见 `render` 的模块文档）。
        assert_eq!(rows.len(), 12);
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
