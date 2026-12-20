use egui::{Color32, CornerRadius, Stroke, Theme, ThemePreference, Visuals};

/// Curated high-contrast oscilloscope trace colors for dark industrial UI.
pub const TRACE_PALETTE: [[u8; 3]; 8] = [
    [0, 224, 150],   // Emerald green
    [255, 196, 61],  // Amber gold
    [56, 189, 248],  // Electric sky
    [244, 114, 182], // Neon rose
    [167, 139, 250], // Soft violet
    [251, 146, 60],  // Warm orange
    [45, 212, 191],  // Teal cyan
    [248, 113, 113], // Alert coral
];

pub fn trace_color(index: usize) -> [u8; 3] {
    TRACE_PALETTE[index % TRACE_PALETTE.len()]
}

pub fn color32_from_rgb(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

/// Applies the SwdScope industrial dark oscilloscope theme to an `egui::Context`.
pub fn apply_industrial_dark_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = Color32::from_rgb(15, 20, 27);
    visuals.panel_fill = Color32::from_rgb(18, 24, 33);
    visuals.faint_bg_color = Color32::from_rgb(24, 32, 44);
    visuals.extreme_bg_color = Color32::from_rgb(10, 14, 20);
    visuals.selection.bg_fill = Color32::from_rgb(24, 90, 140);
    visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(56, 189, 248));
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(22, 30, 41);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(40, 52, 68));
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(28, 38, 52);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 52, 72);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);
    visuals.widgets.active.bg_fill = Color32::from_rgb(46, 68, 96);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);
    // Pin the theme instead of mutating only whichever style happens to be active at
    // startup. With ThemePreference::System, the OS can switch from the fallback dark
    // style to the default light style a few frames later and silently discard our custom
    // visuals. Applying the same industrial visuals to both style slots also keeps the
    // window consistent across all eframe/winit startup timings.
    ctx.set_theme(ThemePreference::Dark);
    ctx.set_visuals_of(Theme::Dark, visuals.clone());
    ctx.set_visuals_of(Theme::Light, visuals);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_is_pinned_dark_regardless_of_system_theme_timing() {
        let ctx = egui::Context::default();
        ctx.set_theme(ThemePreference::System);
        apply_industrial_dark_theme(&ctx);
        assert_eq!(ctx.theme(), Theme::Dark);
        let expected = Color32::from_rgb(18, 24, 33);
        assert_eq!(ctx.style_of(Theme::Dark).visuals.panel_fill, expected);
        assert_eq!(ctx.style_of(Theme::Light).visuals.panel_fill, expected);
    }
}
