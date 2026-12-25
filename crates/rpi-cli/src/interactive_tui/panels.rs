//! Generic passive plugin panels. No plugin names or domain metrics live here.
use super::*;
use crate::args::TuiFooter;
use rpi_extensions::{
    ExtensionPanel, ExtensionStatusMailbox, FooterVisibility, PanelAnchor, PanelHighlightColor,
    PanelLayout,
};
use rpi_tui::ansi::visible_width;
use rpi_tui::tui::OverlayHandle;
use rpi_tui::{OverlayAnchor, OverlayOptions};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Panel(Mutex<ExtensionPanel>);
/// Shared chrome for the main and side-question editors.
#[derive(Clone)]
pub(super) struct EditorPanels {
    pub above: Arc<dyn Component>,
    pub below: Arc<dyn Component>,
    pub footer: Arc<dyn Component>,
    pub after_footer: Arc<dyn Component>,
}

impl EditorPanels {
    pub(super) fn new(
        mailbox: ExtensionStatusMailbox,
        footer: Arc<FooterComponent>,
        mode: TuiFooter,
    ) -> Self {
        let rows = |layout| {
            Arc::new(DockedPanels {
                mailbox: mailbox.clone(),
                layout,
            })
        };
        Self {
            above: rows(PanelLayout::EditorAbove),
            below: rows(PanelLayout::EditorBelow),
            after_footer: rows(PanelLayout::Footer),
            footer: Arc::new(BuiltinFooter {
                mailbox,
                footer,
                mode,
            }),
        }
    }
}

struct BuiltinFooter {
    mailbox: ExtensionStatusMailbox,
    footer: Arc<FooterComponent>,
    mode: TuiFooter,
}

impl Component for BuiltinFooter {
    fn render(&self, width: usize) -> Vec<String> {
        let visibility = match self.mode {
            TuiFooter::Full => FooterVisibility::Full,
            TuiFooter::Context => FooterVisibility::Context,
            TuiFooter::Hidden => FooterVisibility::Hidden,
            TuiFooter::Auto => self.mailbox.requested_footer_visibility(width),
        };
        match visibility {
            FooterVisibility::Full => self.footer.render(width),
            FooterVisibility::Context => self.footer.render_context(width),
            FooterVisibility::Hidden => vec![],
        }
    }
    fn invalidate(&self) {
        self.footer.invalidate();
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct DockedPanels {
    mailbox: ExtensionStatusMailbox,
    layout: PanelLayout,
}

impl Component for DockedPanels {
    fn render(&self, width: usize) -> Vec<String> {
        self.mailbox
            .panels_in(self.layout)
            .into_values()
            .filter(|spec| width >= spec.min_screen_width)
            .flat_map(|spec| {
                let anchor = spec.anchor;
                Panel(Mutex::new(spec))
                    .render(width)
                    .into_iter()
                    .map(move |row| align_row(row, width, anchor))
            })
            .collect()
    }
    fn invalidate(&self) {}
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
/// Native scrollback has no constrained transcript viewport. Keep sidebar
/// content adjacent to the editor instead of attaching it to historical rows.
pub(super) struct RegularPanels {
    pub mailbox: rpi_extensions::ExtensionStatusMailbox,
    pub enabled: bool,
}
impl Component for RegularPanels {
    fn render(&self, width: usize) -> Vec<String> {
        if !self.enabled {
            return vec![];
        }
        DockedPanels {
            mailbox: self.mailbox.clone(),
            layout: PanelLayout::Sidebar,
        }
        .render(width)
    }
    fn invalidate(&self) {}
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
fn clean(s: &str) -> String {
    rpi_tui::strip_ansi(s)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}
fn highlighted(text: &str, spec: &ExtensionPanel) -> String {
    let colors = current_theme().colors;
    let mut result = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next = spec
            .highlights
            .iter()
            .filter(|h| !h.text.is_empty())
            .filter_map(|h| rest.find(&h.text).map(|at| (at, h)))
            .min_by_key(|(at, _)| *at);
        let Some((at, highlight)) = next else {
            result.push_str(&colors.dim.fg(rest));
            break;
        };
        result.push_str(&colors.dim.fg(&rest[..at]));
        let color = match highlight.color {
            PanelHighlightColor::Warning => colors.warning,
            PanelHighlightColor::Error => colors.error,
            PanelHighlightColor::Rgb(r, g, b) => rpi_tui::theme::Color::Rgb(r, g, b),
        };
        result.push_str(&color.fg(&highlight.text));
        rest = &rest[at + highlight.text.len()..];
    }
    result
}
impl Component for Panel {
    fn render(&self, available_width: usize) -> Vec<String> {
        let spec = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // Visibility is checked against terminal width by Panels, while this
        // component receives only its allocated overlay/sidebar width.
        let width = available_width.min(spec.width);
        if width < 4 {
            return vec![];
        }
        let colors = current_theme().colors;
        let inner = width.saturating_sub(if spec.border { 4 } else { 0 });
        let fit = |text: &str| {
            let text = clean(text);
            rpi_tui::utils::truncate_to_width(&highlighted(&text, &spec), inner, "")
        };
        let mut content = Vec::new();
        if !spec.title.is_empty() {
            content.push(fit(&spec.title));
        }
        content.extend(spec.lines.iter().map(|row| fit(row)));
        let mut rows = Vec::new();
        if spec.border && spec.max_height >= 2 {
            rows.push(colors.dim.fg(&format!("┌{}┐", "─".repeat(width - 2))));
            for row in content.into_iter().take(spec.max_height - 2) {
                rows.push(format!(
                    "{}{}{}",
                    colors.dim.fg("│ "),
                    row,
                    colors.dim.fg(&format!(
                        "{} │",
                        " ".repeat(inner.saturating_sub(visible_width(&row)))
                    ))
                ));
            }
            rows.push(colors.dim.fg(&format!("└{}┘", "─".repeat(width - 2))));
        } else {
            rows.extend(content.into_iter().take(spec.max_height));
        }
        rows
    }
    fn invalidate(&self) {}
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
fn options(spec: &ExtensionPanel, bottom_margin: usize) -> OverlayOptions {
    let anchor = match spec.anchor {
        PanelAnchor::TopLeft => OverlayAnchor::TopLeft,
        PanelAnchor::TopCenter => OverlayAnchor::TopCenter,
        PanelAnchor::TopRight => OverlayAnchor::TopRight,
        PanelAnchor::LeftCenter => OverlayAnchor::LeftCenter,
        PanelAnchor::Center => OverlayAnchor::Center,
        PanelAnchor::RightCenter => OverlayAnchor::RightCenter,
        PanelAnchor::BottomLeft => OverlayAnchor::BottomLeft,
        PanelAnchor::BottomCenter => OverlayAnchor::BottomCenter,
        PanelAnchor::BottomRight => OverlayAnchor::BottomRight,
    };
    OverlayOptions {
        anchor,
        offset_x: spec.offset_x,
        offset_y: spec.offset_y,
        width: Some(rpi_tui::tui::SizeValue::Absolute(spec.width)),
        max_height: Some(rpi_tui::tui::SizeValue::Absolute(spec.max_height)),
        non_capturing: true,
        margin: Some(rpi_tui::tui::OverlayMargin {
            bottom: bottom_margin,
            ..Default::default()
        }),
        ..Default::default()
    }
}
fn align_row(row: String, width: usize, anchor: PanelAnchor) -> String {
    let remaining = width.saturating_sub(visible_width(&row));
    let padding = match anchor {
        PanelAnchor::TopLeft | PanelAnchor::LeftCenter | PanelAnchor::BottomLeft => 0,
        PanelAnchor::TopCenter | PanelAnchor::Center | PanelAnchor::BottomCenter => remaining / 2,
        PanelAnchor::TopRight | PanelAnchor::RightCenter | PanelAnchor::BottomRight => remaining,
    };
    if padding == 0 {
        row
    } else {
        format!("{}{row}", " ".repeat(padding))
    }
}

fn left_anchor(anchor: PanelAnchor) -> bool {
    matches!(
        anchor,
        PanelAnchor::TopLeft | PanelAnchor::LeftCenter | PanelAnchor::BottomLeft
    )
}
struct Rail {
    mailbox: rpi_extensions::ExtensionStatusMailbox,
    left: bool,
    height: AtomicUsize,
    screen_width: AtomicUsize,
}
impl Component for Rail {
    fn render(&self, width: usize) -> Vec<String> {
        if width < 6 {
            return vec![];
        }
        let screen_width = self.screen_width.load(Ordering::Relaxed);
        let mut specs = self
            .mailbox
            .panels()
            .into_values()
            .filter(|p| {
                p.layout == PanelLayout::Sidebar
                    && left_anchor(p.anchor) == self.left
                    && screen_width >= p.min_screen_width
            })
            .collect::<Vec<_>>();
        if specs.is_empty() {
            return vec![];
        }
        let anchor = specs[0].anchor;
        let offset = specs[0].offset_y;
        let height = self.height.load(Ordering::Relaxed).max(1);
        let single = specs.len() == 1;
        let mut rows = Vec::new();
        for spec in &mut specs {
            spec.min_screen_width = 0;
            if !rows.is_empty() {
                rows.push(String::new());
            }
            let panel = Panel(Mutex::new(spec.clone()));
            for row in panel.render(width - 2) {
                let padding = " ".repeat((width - 2).saturating_sub(visible_width(&row)));
                rows.push(if self.left {
                    format!("{row}{padding} │")
                } else {
                    format!("│ {row}{padding}")
                });
            }
        }
        rows.truncate(height);
        if single {
            let free = height.saturating_sub(rows.len());
            let start = match anchor {
                PanelAnchor::BottomLeft | PanelAnchor::BottomCenter | PanelAnchor::BottomRight => {
                    free
                }
                PanelAnchor::LeftCenter | PanelAnchor::Center | PanelAnchor::RightCenter => {
                    free / 2
                }
                _ => 0,
            };
            let start = (start as i64 + offset as i64).clamp(0, free as i64) as usize;
            rows.splice(0..0, std::iter::repeat_n(String::new(), start));
        }
        rows
    }
    fn invalidate(&self) {}
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
struct Dock {
    stack: Arc<rpi_tui::HStack>,
    scroll: Arc<ScrollView>,
    left: Arc<Rail>,
    right: Arc<Rail>,
    sizes: Option<(usize, usize)>,
}
#[derive(Default)]
pub(super) struct Panels {
    pub regular_mode: bool,
    entries: BTreeMap<String, (Arc<Panel>, Arc<dyn OverlayHandle>)>,
    dock: Option<Dock>,
    revision: Option<u64>,
    viewport: (usize, usize),
    screen_height: usize,
}
impl Panels {
    pub(super) fn with_sidebar(
        stack: Arc<rpi_tui::HStack>,
        scroll: Arc<ScrollView>,
        mailbox: rpi_extensions::ExtensionStatusMailbox,
    ) -> Self {
        let rail = |left| {
            Arc::new(Rail {
                mailbox: mailbox.clone(),
                left,
                height: AtomicUsize::new(1),
                screen_width: AtomicUsize::new(0),
            })
        };
        let mut panels = Self::default();
        panels.dock = Some(Dock {
            stack,
            scroll,
            left: rail(true),
            right: rail(false),
            sizes: None,
        });
        panels
    }
    pub(super) fn sync(
        &mut self,
        tui: &TuiAltScreen,
        mailbox: &rpi_extensions::ExtensionStatusMailbox,
    ) -> bool {
        let viewport = (
            tui.width(),
            self.dock
                .as_ref()
                .map(|dock| dock.scroll.viewport_height())
                .unwrap_or(0),
        );
        self.sync_viewport(tui, mailbox, viewport)
    }
    fn sync_viewport(
        &mut self,
        tui: &dyn TUI,
        mailbox: &rpi_extensions::ExtensionStatusMailbox,
        viewport: (usize, usize),
    ) -> bool {
        let revision = mailbox.revision();
        let screen_height = tui.terminal().rows();
        let viewport_changed = self.viewport != viewport || self.screen_height != screen_height;
        if self.revision == Some(revision) && !viewport_changed {
            return false;
        }
        self.revision = Some(revision);
        self.viewport = viewport;
        self.screen_height = screen_height;
        let mut specs = mailbox.panels();
        if let Some(dock) = &mut self.dock {
            let (mut left, mut right) = (0, 0);
            for spec in specs.values().filter(|spec| {
                spec.layout == PanelLayout::Sidebar && viewport.0 >= spec.min_screen_width
            }) {
                if left_anchor(spec.anchor) {
                    left = left.max(spec.width + 2);
                } else {
                    right = right.max(spec.width + 2);
                }
            }
            // Keep at least 48 columns for chat. Narrow screens use the original full-width layout.
            if self.regular_mode || viewport.0.saturating_sub(left + right) < 48 {
                left = 0;
                right = 0;
            }
            dock.left.height.store(viewport.1, Ordering::Relaxed);
            dock.right.height.store(viewport.1, Ordering::Relaxed);
            dock.left.screen_width.store(viewport.0, Ordering::Relaxed);
            dock.right.screen_width.store(viewport.0, Ordering::Relaxed);
            if dock.sizes != Some((left, right)) {
                dock.stack.clear();
                if left > 0 {
                    dock.stack.add_child_with_options(
                        dock.left.clone(),
                        rpi_tui::StackEntryOptions {
                            basis: Some(left),
                            shrink: 0,
                            ..Default::default()
                        },
                    );
                }
                dock.stack.add_child_with_options(
                    dock.scroll.clone(),
                    rpi_tui::StackEntryOptions {
                        basis: Some(0),
                        grow: 1,
                        shrink: 1,
                        min_size: 1,
                        ..Default::default()
                    },
                );
                if right > 0 {
                    dock.stack.add_child_with_options(
                        dock.right.clone(),
                        rpi_tui::StackEntryOptions {
                            basis: Some(right),
                            shrink: 0,
                            ..Default::default()
                        },
                    );
                }
                dock.sizes = Some((left, right));
            }
        }
        specs.retain(|_, spec| {
            spec.layout == PanelLayout::Overlay && viewport.0 >= spec.min_screen_width
        });
        // Passive plugin panels belong to the transcript. Leave the editor,
        // footer and active input dialogs visible even for bottom anchors.
        let bottom_margin = if self.dock.is_some() {
            screen_height.saturating_sub(viewport.1)
        } else {
            0
        };
        self.entries.retain(|key, (_, handle)| {
            if specs.contains_key(key) {
                true
            } else {
                handle.hide();
                false
            }
        });
        for (key, spec) in specs {
            if let Some((panel, handle)) = self.entries.get(&key) {
                let mut current = panel.0.lock().unwrap_or_else(|p| p.into_inner());
                if current.same_geometry(&spec) && !viewport_changed {
                    *current = spec;
                    continue;
                }
                handle.hide();
            }
            let opts = options(&spec, bottom_margin);
            let panel = Arc::new(Panel(Mutex::new(spec)));
            let handle = tui.show_overlay(panel.clone(), Some(opts));
            self.entries.insert(key, (panel, handle));
        }
        true
    }
}
impl Drop for Panels {
    fn drop(&mut self) {
        for (_, handle) in self.entries.values() {
            handle.hide();
        }
    }
}

#[cfg(test)]
mod tests {
    fn set_component(
        m: &rpi_extensions::ExtensionStatusMailbox,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let id = args["key"].as_str().unwrap();
        let p = &args["panel"];
        if p.is_null() {
            return m.component(0, serde_json::json!({"op":"remove","id":id}));
        }
        m.component(0, serde_json::json!({"op":"register","id":id}))?;
        let mut config = p.clone();
        let obj = config.as_object_mut().unwrap();
        let layout = obj
            .remove("layout")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or("overlay".into());
        obj.remove("version");
        obj.remove("lines");
        obj.remove("title");
        obj.insert(
            "slot".into(),
            serde_json::json!(match layout.as_str() {
                "footer" => "footer.after",
                "sidebar" => "sidebar.right",
                _ => "overlay",
            }),
        );
        obj.insert("op".into(), serde_json::json!("configure"));
        obj.insert("id".into(), serde_json::json!(id));
        m.component(0, config)?;
        let text = p["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        m.component(0,serde_json::json!({"op":"update","id":id,"text":text,"title":p["title"].as_str().unwrap_or("")}))
    }

    use super::*;

    #[test]
    fn editor_and_footer_rows_align_by_display_width_and_keep_order() {
        use serde_json::json;

        let mailbox = ExtensionStatusMailbox::new();
        let footer = Arc::new(FooterComponent::new());
        footer.set_session_name(Some("fixture-session"));
        footer.set_model("fixture-model");
        let dock = EditorPanels::new(mailbox.clone(), footer, TuiFooter::Full);
        for (id, slot, anchor, order, text) in [
            ("a", "editor.above", "top-left", 1, "left"),
            ("b", "editor.above", "center", 0, "状态\nready"),
            ("c", "editor.below", "bottom-right", 0, "right"),
            ("d", "footer.after", "bottom-center", 0, "legacy"),
        ] {
            mailbox
                .component(
                    1,
                    json!({"op": "register", "id": id, "slot": slot,
                "anchor": anchor, "order": order, "width": 40, "maxHeight": 2, "border": false}),
                )
                .unwrap();
            mailbox
                .component(1, json!({"op": "update", "id": id, "text": text}))
                .unwrap();
        }
        let stack = Arc::new(VStack::from_entries(vec![
            StackEntry::new(dock.above.clone()),
            StackEntry::new(Arc::new(Text::new("editor", 0, 0))),
            StackEntry::new(dock.below.clone()),
            StackEntry::new(dock.footer.clone()),
            StackEntry::new(dock.after_footer.clone()),
        ]));
        let width = 72;
        let regular = stack.render(width);
        let fullscreen = rpi_tui::layout::render_layout_frame(stack, width, regular.len()).lines;
        for rows in [regular, fullscreen] {
            let rows: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
            assert_eq!(rows.len(), 8);
            assert_eq!(rows[0].trim_end(), format!("{}状态", " ".repeat(34)));
            assert_eq!(rows[1].trim_end(), format!("{}ready", " ".repeat(33)));
            assert_eq!(rows[2].trim_end(), "left");
            assert_eq!(rows[3].trim_end(), "editor");
            assert_eq!(rows[4], format!("{}right", " ".repeat(67)));
            assert_eq!(rows[5].trim_end(), "fixture-session");
            assert!(rows[6].ends_with("fixture-model"));
            assert_eq!(rows[7].trim_end(), format!("{}legacy", " ".repeat(33)));
        }
        assert!(dock.above.render(3).is_empty());
        for panel in [dock.above, dock.below, dock.after_footer] {
            assert!(panel.render(4).iter().all(|row| visible_width(row) <= 4));
        }
    }

    #[test]
    fn footer_overrides_require_opt_in_and_follow_component_visibility() {
        use serde_json::json;

        let mailbox = ExtensionStatusMailbox::new();
        let footer = Arc::new(FooterComponent::new());
        footer.set_cwd("/work/project");
        let render = |mode, width| {
            BuiltinFooter {
                mailbox: mailbox.clone(),
                footer: footer.clone(),
                mode,
            }
            .render(width)
        };
        let full = footer.render(80);
        let context = footer.render_context(80);
        assert_eq!(full.len(), 2);
        assert_eq!(context.len(), 1);
        assert!(render(TuiFooter::Hidden, 80).is_empty());
        assert_eq!(render(TuiFooter::Context, 80), context);

        for (owner, slot, visibility, width) in [
            (1, "editor.above", "context", 0),
            (2, "editor.below", "hidden", 70),
            (3, "overlay", "hidden", 0),
        ] {
            mailbox
                .component(
                    owner,
                    json!({"op": "register", "id": "status", "slot": slot,
                "footerVisibility": visibility, "minScreenWidth": width}),
                )
                .unwrap();
        }
        assert_eq!(render(TuiFooter::Auto, 80), full);
        for owner in 1..=3 {
            mailbox
                .component(
                    owner,
                    json!({"op": "update", "id": "status", "text": "ready"}),
                )
                .unwrap();
        }
        assert_eq!(render(TuiFooter::Full, 80), full);
        assert!(render(TuiFooter::Auto, 80).is_empty());
        assert_eq!(render(TuiFooter::Auto, 60), footer.render_context(60));
        mailbox
            .component(2, json!({"op": "hide", "id": "status"}))
            .unwrap();
        assert_eq!(render(TuiFooter::Auto, 80), context);
        mailbox.remove_owner(1);
        assert_eq!(render(TuiFooter::Auto, 80), full);
    }

    #[test]
    fn text_highlights_use_theme_colors_and_clip_without_leaking_terminal_controls() {
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        mailbox
            .component(
                1,
                serde_json::json!({"op":"register","id":"sample",
            "slot":"footer.after","width":240,"maxHeight":1,"border":false}),
            )
            .unwrap();
        mailbox.component(1, serde_json::json!({"op":"update","id":"sample",
            "text":"正常 \u{1b}[2JTTFT 30.0s Err1",
            "highlights":[{"text":"TTFT 30.0s","color":"warning"},{"text":"Err1","color":"error"}]})).unwrap();
        let footer = DockedPanels {
            mailbox: mailbox.clone(),
            layout: PanelLayout::Footer,
        };
        let colors = current_theme().colors;
        let line = footer.render(80).pop().unwrap();
        assert_eq!(rpi_tui::strip_ansi(&line), "正常 TTFT 30.0s Err1");
        assert!(!line.contains("\u{1b}[2J"));
        assert!(line.contains(&colors.warning.fg("TTFT 30.0s")));
        assert!(line.contains(&colors.error.fg("Err1")));
        for width in 4..40 {
            let rows = footer.render(width);
            assert_eq!(rows.len(), 1);
            assert!(visible_width(&rows[0]) <= width);
        }
        mailbox
            .component(
                1,
                serde_json::json!({"op":"update","id":"sample","text":"Err0"}),
            )
            .unwrap();
        assert_eq!(footer.render(80), vec![colors.dim.fg("Err0")]);
    }

    #[test]
    fn hex_highlights_render_rgb_and_reject_invalid_colors() {
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        mailbox
            .component(
                1,
                serde_json::json!({"op":"register","id":"hex","slot":"footer.after",
                "width":240,"maxHeight":1,"border":false}),
            )
            .unwrap();
        mailbox
            .component(
                1,
                serde_json::json!({"op":"update","id":"hex",
                "text":"model | 5h",
                "highlights":[{"text":"model","color":"#9333ea"},
                              {"text":"5h","color":"#16A34A"}]}),
            )
            .unwrap();
        let footer = DockedPanels {
            mailbox: mailbox.clone(),
            layout: PanelLayout::Footer,
        };
        let line = footer.render(80).pop().unwrap();
        assert!(line.contains(&rpi_tui::theme::Color::Rgb(0x93, 0x33, 0xea).fg("model")));
        assert!(line.contains(&rpi_tui::theme::Color::Rgb(0x16, 0xa3, 0x4a).fg("5h")));

        for bad in ["red", "#123", "#gggggg", "#12zz00", "warning "] {
            let err = mailbox.component(
                1,
                serde_json::json!({"op":"update","id":"hex","text":"model",
                "highlights":[{"text":"model","color":bad}]}),
            );
            assert!(err.is_err(), "{bad} must be rejected");
        }
    }
    #[test]
    fn footer_monitor_follows_usage_row_and_hides_without_taking_sidebar_space() {
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        let monitor = Arc::new(DockedPanels {
            mailbox: mailbox.clone(),
            layout: PanelLayout::Footer,
        });
        assert!(monitor.render(120).is_empty());
        set_component(&mailbox,serde_json::json!({"key":"monitor","panel":{"version":1,"layout":"footer","width":240,"maxHeight":1,"border":false,"lines":["Turns 1 · Steps 87 · TPS 252 · TTFT 0.42s · Latency 2.1s · TPM 15.1k"]}})).unwrap();
        let root = VStack::from_children(vec![
            StackChild::Entry(StackEntry::new(Arc::new(Text::new(
                "↑315k ↓315k R86M CH99.7%",
                0,
                0,
            )))),
            StackChild::Entry(StackEntry::new(monitor.clone())),
        ]);
        let rows = root.render(120);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("↑315k"));
        assert!(rows[1].contains("TPS 252"));
        assert_eq!(monitor.render(40).len(), 1);
        assert!(monitor
            .render(40)
            .iter()
            .all(|row| visible_width(row) <= 40));
        set_component(&mailbox, serde_json::json!({"key":"monitor","panel":null})).unwrap();
        assert!(monitor.render(120).is_empty());
    }
    #[test]
    fn regular_mode_keeps_monitor_next_to_editor_without_reserving_chat_columns() {
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        set_component(&mailbox,serde_json::json!({"key":"monitor","panel":{"version":1,"layout":"sidebar","width":24,"maxHeight":11,"minScreenWidth":80,"border":false,"title":"RUN STATS","lines":["TTFT 0.42 s","TPS 252 tok/s","Cost USD 0.0123"]}})).unwrap();
        let fallback = Arc::new(RegularPanels {
            mailbox: mailbox.clone(),
            enabled: true,
        });
        assert_eq!(fallback.render(120).len(), 4);
        assert!(fallback.render(120)[1].contains("TTFT"));
        assert!(fallback.render(79).is_empty());
        assert!(RegularPanels {
            mailbox: mailbox.clone(),
            enabled: false
        }
        .render(120)
        .is_empty());
        let root = VStack::from_children(vec![
            StackChild::Entry(StackEntry::new(Arc::new(Text::new(
                "history\n".repeat(100),
                0,
                0,
            )))),
            StackChild::Entry(StackEntry::new(fallback)),
            StackChild::Entry(StackEntry::new(Arc::new(Text::new("INPUT", 0, 0)))),
        ]);
        let rows = root.render(120);
        assert!(rows.iter().rev().take(5).any(|row| row.contains("TTFT")));
        let tui = TuiAltScreen::new(Box::new(ProcessTerminal::new()), false, None);
        let scroll = Arc::new(ScrollView::new(
            Arc::new(Text::new("chat", 0, 0)),
            ScrollViewOptions::default(),
        ));
        let stack = Arc::new(rpi_tui::HStack::new());
        let mut panels = Panels::with_sidebar(stack.clone(), scroll, mailbox.clone());
        panels.regular_mode = true;
        panels.sync_viewport(&tui, &mailbox, (120, 0));
        assert_eq!(stack.get_children().len(), 1);
    }
    #[test]
    fn overlay_visibility_uses_terminal_width_and_reflows_with_resize() {
        let tui = TuiAltScreen::new(Box::new(ProcessTerminal::new()), false, None);
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        let mut panels = Panels::default();
        set_component(&mailbox,serde_json::json!({"key":"monitor","panel":{"version":1,"width":24,"minScreenWidth":80,"lines":["visible"]}})).unwrap();
        panels.sync_viewport(&tui, &mailbox, (120, 21));
        let panel = panels.entries["component:2147483648:0:monitor"].0.clone();
        assert!(panel.render(24).join("\n").contains("visible"));
        panels.sync_viewport(&tui, &mailbox, (64, 21));
        assert!(panels.entries.is_empty());
        panels.sync_viewport(&tui, &mailbox, (120, 21));
        assert!(panels.entries["component:2147483648:0:monitor"]
            .0
            .render(24)
            .join("\n")
            .contains("visible"));
        assert!(!Arc::ptr_eq(
            &panel,
            &panels.entries["component:2147483648:0:monitor"].0
        ));
    }
    #[test]
    fn sidebar_reserves_space_preserves_scroll_and_editor_and_restores_layout_when_hidden() {
        let tui = TuiAltScreen::new(Box::new(ProcessTerminal::new()), false, None);
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        let scroll = Arc::new(ScrollView::new(
            Arc::new(Text::new("CHAT\n".repeat(50), 0, 0)),
            ScrollViewOptions {
                primary: true,
                follow: FollowMode::End,
                scrollbar: ScrollbarMode::Hidden,
                ..Default::default()
            },
        ));
        let stack = Arc::new(rpi_tui::HStack::from_entries(vec![StackEntry::new(
            scroll.clone(),
        )
        .basis(0)
        .grow(1)]));
        let root: Arc<dyn Component> = Arc::new(VStack::from_children(vec![
            StackChild::Entry(StackEntry::new(stack.clone()).basis(0).grow(1).min_size(1)),
            StackChild::Entry(
                StackEntry::new(Arc::new(Text::new("INPUT", 0, 0)))
                    .basis(3)
                    .shrink(0),
            ),
        ]));
        let mut panels = Panels::with_sidebar(stack, scroll.clone(), mailbox.clone());
        panels.sync_viewport(&tui, &mailbox, (120, 21));
        let frame = rpi_tui::layout::render_layout_frame(root.clone(), 120, 24);
        assert_eq!(frame.root.children[0].children[0].rect.width, 120);
        set_component(&mailbox,serde_json::json!({"key":"monitor","panel":{"version":1,"layout":"sidebar","width":24,"minScreenWidth":80,"border":false,"lines":["TTFT 0.42 s","TPS 252 tok/s"]}})).unwrap();
        panels.sync_viewport(&tui, &mailbox, (120, 21));
        let frame = rpi_tui::layout::render_layout_frame(root.clone(), 120, 24);
        assert_eq!(frame.primary_scroll_view.unwrap().viewport_height(), 21);
        assert_eq!(scroll.viewport_height(), 21);
        let chat = &frame.root.children[0].children[0];
        let rail = &frame.root.children[0].children[1];
        assert_eq!(chat.rect.width, 94);
        assert_eq!(chat.rect.height, 21);
        assert_eq!(rail.rect.x, 94);
        assert_eq!(rail.rect.width, 26);
        assert_eq!(frame.root.children[1].rect.width, 120);
        assert!(frame.lines[0].contains("TTFT 0.42 s"));
        assert!(frame.lines[21].contains("INPUT"));
        assert!(!tui.has_overlay());
        panels.sync_viewport(&tui, &mailbox, (64, 21));
        let frame = rpi_tui::layout::render_layout_frame(root.clone(), 64, 24);
        assert_eq!(frame.root.children[0].children.len(), 1);
        assert_eq!(frame.root.children[0].children[0].rect.width, 64);
        set_component(&mailbox, serde_json::json!({"key":"monitor","panel":null})).unwrap();
        panels.sync_viewport(&tui, &mailbox, (120, 21));
        let frame = rpi_tui::layout::render_layout_frame(root, 120, 24);
        assert_eq!(frame.root.children[0].children[0].rect.width, 120);
    }
    #[test]
    fn multiple_panels_update_move_and_remove_without_stealing_editor_focus() {
        // Do not start the terminal: registry/focus operations need no IO.
        let tui = TuiAltScreen::new(Box::new(ProcessTerminal::new()), false, None);
        let editor: Arc<dyn Component> = Arc::new(Editor::simple());
        tui.set_focus(Some(editor.clone()));
        let mailbox = rpi_extensions::ExtensionStatusMailbox::new();
        let mut panels = Panels::default();
        set_component(&mailbox,serde_json::json!({"key":"a","panel":{"version":1,"anchor":"top-left","lines":["first"]}})).unwrap();
        set_component(&mailbox,serde_json::json!({"key":"b","panel":{"version":1,"anchor":"bottom-right","lines":["other"]}})).unwrap();
        panels.sync(&tui, &mailbox);
        assert_eq!(panels.entries.len(), 2);
        assert!(Arc::ptr_eq(&tui.get_focus().unwrap(), &editor));
        let original = panels.entries["component:2147483648:0:a"].0.clone();
        set_component(&mailbox,serde_json::json!({"key":"a","panel":{"version":1,"anchor":"top-left","lines":["updated"]}})).unwrap();
        panels.sync(&tui, &mailbox);
        assert!(Arc::ptr_eq(
            &original,
            &panels.entries["component:2147483648:0:a"].0
        ));
        assert!(original.render(80).join("\n").contains("updated"));
        set_component(&mailbox,serde_json::json!({"key":"a","panel":{"version":1,"anchor":"bottom-left","offsetX":2,"lines":["moved"]}})).unwrap();
        panels.sync(&tui, &mailbox);
        assert!(!Arc::ptr_eq(
            &original,
            &panels.entries["component:2147483648:0:a"].0
        ));
        assert_eq!(
            panels.entries["component:2147483648:0:a"]
                .0
                 .0
                .lock()
                .unwrap()
                .anchor,
            PanelAnchor::BottomLeft
        );
        set_component(&mailbox, serde_json::json!({"key":"a","panel":null})).unwrap();
        panels.sync(&tui, &mailbox);
        assert_eq!(panels.entries.len(), 1);
        assert!(tui.has_overlay());
        drop(panels);
        assert!(!tui.has_overlay());
        assert!(Arc::ptr_eq(&tui.get_focus().unwrap(), &editor));
    }
    #[test]
    fn arbitrary_plugin_content_is_sanitized_and_fits_unicode_and_height_limits() {
        let spec:ExtensionPanel=serde_json::from_value(serde_json::json!({"version":1,"width":44,"maxHeight":4,
            "title":"插件\u{1b}[31m标题\u{1b}[0m","lines":["1 轮 87 步 252 tok/s","中文宽度测试".repeat(30),"truncated"]})).unwrap();
        let panel = Panel(Mutex::new(spec));
        for width in [1, 4, 12, 30, 44, 80] {
            let rows = panel.render(width);
            assert!(rows.len() <= 4);
            assert!(rows.iter().all(|row| visible_width(row) <= width));
            assert!(!rows.join("\n").contains("truncated"));
        }
        assert!(panel.render(80).join("\n").contains("1 轮 87 步 252 tok/s"));
    }
}
