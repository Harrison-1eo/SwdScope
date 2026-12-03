use serde::{Deserialize, Serialize};

/// Identifiers for the dockable workbench panels managed by `egui_tiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkbenchPane {
    SymbolExplorer,
    Oscilloscope,
    WatchAndTuner,
    FftSpectrum,
    TerminalInspector,
}

impl WorkbenchPane {
    pub fn title(self) -> &'static str {
        match self {
            WorkbenchPane::SymbolExplorer => "ELF Symbols",
            WorkbenchPane::Oscilloscope => "Oscilloscope",
            WorkbenchPane::WatchAndTuner => "Watch & Live Tuning",
            WorkbenchPane::FftSpectrum => "FFT Spectrum",
            WorkbenchPane::TerminalInspector => "Terminal / Protocol / Trace",
        }
    }
}

/// Builds the default industrial 3-zone docking layout matching Section 5 of the design manual:
/// Left: Symbol Explorer
/// Top-Right: Oscilloscope
/// Middle-Right: Watch & Live Tuning | FFT Spectrum
/// Bottom: Terminal / Protocol / Trace Inspector
pub fn create_default_tile_tree() -> egui_tiles::Tree<WorkbenchPane> {
    let mut tiles = egui_tiles::Tiles::default();

    let sym = tiles.insert_pane(WorkbenchPane::SymbolExplorer);
    let scope = tiles.insert_pane(WorkbenchPane::Oscilloscope);
    let watch = tiles.insert_pane(WorkbenchPane::WatchAndTuner);
    let fft = tiles.insert_pane(WorkbenchPane::FftSpectrum);
    let term = tiles.insert_pane(WorkbenchPane::TerminalInspector);

    // Middle-right horizontal split: Watch & Tuner (62%) | FFT Spectrum (38%)
    let mut mid_right =
        egui_tiles::Linear::new(egui_tiles::LinearDir::Horizontal, vec![watch, fft]);
    mid_right.shares.set_share(watch, 0.62);
    mid_right.shares.set_share(fft, 0.38);
    let mid_right_id = tiles.insert_container(mid_right);

    // Right column vertical split: Oscilloscope (64%) / Watch+FFT (36%)
    let mut right_col =
        egui_tiles::Linear::new(egui_tiles::LinearDir::Vertical, vec![scope, mid_right_id]);
    right_col.shares.set_share(scope, 0.64);
    right_col.shares.set_share(mid_right_id, 0.36);
    let right_col_id = tiles.insert_container(right_col);

    // Upper main area: Symbol Explorer (23%) | Right column (77%)
    let mut upper =
        egui_tiles::Linear::new(egui_tiles::LinearDir::Horizontal, vec![sym, right_col_id]);
    upper.shares.set_share(sym, 0.23);
    upper.shares.set_share(right_col_id, 0.77);
    let upper_id = tiles.insert_container(upper);

    // Full workbench: Upper (78%) / Terminal & Protocol Inspector (22%)
    let mut root = egui_tiles::Linear::new(egui_tiles::LinearDir::Vertical, vec![upper_id, term]);
    root.shares.set_share(upper_id, 0.78);
    root.shares.set_share(term, 0.22);
    let root_id = tiles.insert_container(root);

    egui_tiles::Tree::new(egui::Id::unique("swdscope_workbench_tree"), root_id, tiles)
}
