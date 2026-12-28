//! Compile these examples as an external consumer of the public panel types.
use rpi_extensions::{
    ComponentColor, ComponentHighlight, ComponentPanel, ExtensionPanel, PanelHighlight,
    PanelHighlightColor,
};

#[test]
fn legacy_panel_with_empty_highlights_needs_no_type_annotation() {
    let panel = ExtensionPanel {
        version: 1,
        order: 0,
        layout: Default::default(),
        footer_visibility: Default::default(),
        anchor: Default::default(),
        offset_x: 0,
        offset_y: 0,
        width: 44,
        max_height: 16,
        min_screen_width: 0,
        border: true,
        title: String::new(),
        lines: vec!["ok".into()],
        highlights: vec![],
    };
    panel.validate().unwrap();
}

#[test]
fn rpc_panel_preserves_theme_and_rgb_colors() {
    let legacy = PanelHighlight {
        text: "low".into(),
        color: PanelHighlightColor::Warning,
    };
    let rgb = ComponentHighlight {
        text: "50%".into(),
        color: ComponentColor::Rgb(26, 178, 195),
    };
    let wire = serde_json::json!({"version":1, "lines":["50% low"], "highlights":[rgb, legacy]});
    let panel: ComponentPanel = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(panel.highlights[0], rgb);
    assert_eq!(
        panel.highlights[1].color,
        ComponentColor::Theme(legacy.color)
    );
    assert_eq!(
        serde_json::to_value(panel).unwrap()["highlights"],
        wire["highlights"]
    );
}
