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

/// Theme colors for literal text highlights; terminal escapes are never accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelHighlightColor {
    Warning,
    Error,
}

/// Wire colors include literal RGB as well as the legacy theme tokens.
/// Keep the two-variant theme enum exhaustive for existing terminal clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub enum ComponentColor {
    Theme(PanelHighlightColor),
    Rgb(u8, u8, u8),
}

impl TryFrom<String> for ComponentColor {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "warning" => Ok(Self::Theme(PanelHighlightColor::Warning)),
            "error" => Ok(Self::Theme(PanelHighlightColor::Error)),
            _ => {
                let invalid = "expected warning, error or #rrggbb";
                let hex = value.strip_prefix('#').ok_or(invalid)?;
                if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid);
                }
                let rgb = u32::from_str_radix(hex, 16).map_err(|_| invalid)?;
                let [_, red, green, blue] = rgb.to_be_bytes();
                Ok(Self::Rgb(red, green, blue))
            }
        }
    }
}

impl From<ComponentColor> for String {
    fn from(color: ComponentColor) -> Self {
        match color {
            ComponentColor::Theme(PanelHighlightColor::Warning) => "warning".into(),
            ComponentColor::Theme(PanelHighlightColor::Error) => "error".into(),
            ComponentColor::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        }
    }
}

// Concrete aliases preserve type inference for legacy literals with empty highlights.
/// A literal highlight using a theme color.
pub type PanelHighlight = Highlight<PanelHighlightColor>;
/// A panel for theme-only renderers.
pub type ExtensionPanel = Panel<PanelHighlightColor>;
/// A literal highlight with the full set of component wire colors.
pub type ComponentHighlight = Highlight<ComponentColor>;
/// A validated component snapshot for RPC renderers, including RGB highlights.
pub type ComponentPanel = Panel<ComponentColor>;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename = "PanelHighlight")]
pub struct Highlight<C> {
    pub text: String,
    pub color: C,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    rename = "ExtensionPanel",
    rename_all = "camelCase",
    bound(deserialize = "C: Deserialize<'de>")
)]
pub struct Panel<C> {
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
    pub highlights: Vec<Highlight<C>>,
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
impl<C> Panel<C> {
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

impl ComponentPanel {
    /// Theme-only readers retain the text of RGB spans without extra styling.
    pub(crate) fn theme_only(&self) -> ExtensionPanel {
        ExtensionPanel {
            version: self.version,
            order: self.order,
            layout: self.layout,
            footer_visibility: self.footer_visibility,
            anchor: self.anchor,
            offset_x: self.offset_x,
            offset_y: self.offset_y,
            width: self.width,
            max_height: self.max_height,
            min_screen_width: self.min_screen_width,
            border: self.border,
            title: self.title.clone(),
            lines: self.lines.clone(),
            highlights: self
                .highlights
                .iter()
                .filter_map(|h| match h.color {
                    ComponentColor::Theme(color) => Some(PanelHighlight {
                        text: h.text.clone(),
                        color,
                    }),
                    ComponentColor::Rgb(..) => None,
                })
                .collect(),
        }
    }
}
