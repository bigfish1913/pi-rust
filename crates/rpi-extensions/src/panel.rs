//! Internal text component layout used by the TUI renderer.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelAnchor {
    TopLeft,
    TopCenter,
    #[default]
    TopRight,
    LeftCenter,
    Center,
    RightCenter,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelLayout {
    #[default]
    Overlay,
    Sidebar,
    Footer,
    EditorAbove,
    EditorBelow,
}

/// Built-in footer visibility requested by a docked text component.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FooterVisibility {
    #[default]
    Full,
    Context,
    Hidden,
}

impl FooterVisibility {
    fn is_full(&self) -> bool {
        *self == Self::Full
    }
}

/// Theme colors or an explicit `"#rrggbb"` color for literal text highlights;
/// terminal escapes are never accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelHighlightColor {
    Warning,
    Error,
    /// Explicit 24-bit color parsed from a strict `"#rrggbb"` string (no ANSI).
    Rgb(u8, u8, u8),
}

impl PanelHighlightColor {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "warning" => Some(Self::Warning),
            "error" => Some(Self::Error),
            _ => {
                let hex = value.strip_prefix('#')?;
                if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                Some(Self::Rgb(
                    u8::from_str_radix(&hex[0..2], 16).ok()?,
                    u8::from_str_radix(&hex[2..4], 16).ok()?,
                    u8::from_str_radix(&hex[4..6], 16).ok()?,
                ))
            }
        }
    }
}

impl<'de> Deserialize<'de> for PanelHighlightColor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "invalid highlight color `{value}`: expected \"warning\", \"error\" or \"#rrggbb\""
            ))
        })
    }
}

impl Serialize for PanelHighlightColor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = match self {
            Self::Warning => "warning".to_owned(),
            Self::Error => "error".to_owned(),
            Self::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        };
        serializer.serialize_str(&text)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct PanelHighlight {
    pub text: String,
    pub color: PanelHighlightColor,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPanel {
    pub version: u32,
    #[serde(default)]
    pub order: i32,
    #[serde(default)]
    pub layout: PanelLayout,
    #[serde(default, skip_serializing_if = "FooterVisibility::is_full")]
    pub footer_visibility: FooterVisibility,
    #[serde(default)]
    pub anchor: PanelAnchor,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    #[serde(default = "default_width")]
    pub width: usize,
    #[serde(default = "default_height")]
    pub max_height: usize,
    #[serde(default)]
    pub min_screen_width: usize,
    #[serde(default = "default_border")]
    pub border: bool,
    #[serde(default)]
    pub title: String,
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<PanelHighlight>,
}
fn default_width() -> usize {
    44
}
fn default_height() -> usize {
    16
}
fn default_border() -> bool {
    true
}
impl ExtensionPanel {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err("unsupported panel version (expected 1)".into());
        }
        if !(4..=240).contains(&self.width)
            || !(1..=80).contains(&self.max_height)
            || self.min_screen_width > 1000
            || self.offset_x.unsigned_abs() > 1000
            || self.offset_y.unsigned_abs() > 1000
        {
            return Err("panel geometry is out of range".into());
        }
        if self.lines.len() > 64
            || self.lines.iter().any(|line| line.len() > 2048)
            || self.title.len() > 256
        {
            return Err("panel content exceeds limits".into());
        }
        if self.highlights.len() > 32
            || self.highlights.iter().any(|h| {
                h.text.is_empty() || h.text.len() > 256 || h.text.chars().any(char::is_control)
            })
        {
            return Err("invalid panel highlights".into());
        }
        Ok(())
    }
    /// Content updates retain the same overlay and its stacking position.
    pub fn same_geometry(&self, other: &Self) -> bool {
        self.layout == other.layout
            && self.anchor == other.anchor
            && self.offset_x == other.offset_x
            && self.offset_y == other.offset_y
            && self.width == other.width
            && self.max_height == other.max_height
    }
}

#[cfg(test)]
mod highlight_color_tests {
    use super::PanelHighlightColor;

    #[test]
    fn hex_highlight_color_serde_roundtrip() {
        let color: PanelHighlightColor =
            serde_json::from_value(serde_json::json!("#9333EA")).unwrap();
        assert_eq!(color, PanelHighlightColor::Rgb(0x93, 0x33, 0xea));
        assert_eq!(
            serde_json::to_value(color).unwrap(),
            serde_json::json!("#9333ea")
        );
        for bad in ["#123", "#gggggg", "warning ", "rgb(1,2,3)", ""] {
            assert!(serde_json::from_value::<PanelHighlightColor>(serde_json::json!(bad)).is_err());
        }
        assert_eq!(
            serde_json::from_value::<PanelHighlightColor>(serde_json::json!("warning")).unwrap(),
            PanelHighlightColor::Warning
        );
    }

    #[test]
    fn panel_highlight_hex_survives_host_update_roundtrip() {
        // Mirrors status.rs component update: from_value::<ExtensionPanel> then
        // to_value(panel) when a subsequent text-only update re-serializes spec.
        let spec = serde_json::json!({
            "version": 1, "lines": ["model"],
            "highlights": [{"text": "model", "color": "#9333ea"}]
        });
        let panel: super::ExtensionPanel = serde_json::from_value(spec).unwrap();
        panel.validate().unwrap();
        let spec = serde_json::to_value(panel).unwrap();
        let again: super::ExtensionPanel = serde_json::from_value(spec).unwrap();
        assert_eq!(
            again.highlights[0].color,
            super::PanelHighlightColor::Rgb(0x93, 0x33, 0xea)
        );
        assert!(
            serde_json::from_value::<super::ExtensionPanel>(serde_json::json!({
                "version": 1, "lines": ["m"],
                "highlights": [{"text": "m", "color": "purple"}]
            }))
            .is_err()
        );
    }
}
