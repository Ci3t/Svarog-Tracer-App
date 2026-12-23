//! Tool registry: the sidebar lists tools; each tool owns its own state and
//! UI. Games, sources, cache and formatting stay shared crate-level modules.

pub mod warp;

/// One sidebar tool. The shell (`src/app.rs`) owns the tool list and the
/// active index; tools are self-contained (state + background logic + UI).
pub trait Tool {
    /// Sidebar entry text.
    fn label(&self) -> &'static str;

    /// Per-frame background work (draining reply channels). Runs for every
    /// tool every frame, even while it is not the active one, so in-flight
    /// replies are never lost.
    fn logic(&mut self, _ctx: &egui::Context) {}

    /// Auxiliary controls rendered inside the shell sidebar below the tool
    /// list (default: none).
    fn sidebar(&mut self, _ui: &mut egui::Ui) {}

    /// Main content rendered in the central panel while this tool is active.
    fn ui(&mut self, _ui: &mut egui::Ui) {}

    /// Preset the banner kind filter (`--filter`, proof screenshots only).
    fn preset_banner_filter(
        &mut self,
        _game: crate::model::Game,
        _filter: crate::tools::warp::BannerFilter,
    ) {
    }

    /// `--screenshot <game> <id>` hook (task 6): load the view for this
    /// game/id without any user interaction. Returns true if the tool took
    /// ownership of the request.
    fn on_screenshot_request(&mut self, _game: crate::model::Game, _id: &str) -> bool {
        false
    }

    /// One-shot startup hook (task rule 7): run the tool's silent startup
    /// work. Called once by the shell before the first frame; the default
    /// does nothing.
    fn on_ready(&mut self, _ctx: &egui::Context) {}

    /// Has the tool's silent startup work finished (or never started)? The
    /// `--wait-check` screenshot gate holds the capture until this is true.
    fn startup_check_done(&self) -> bool {
        true
    }

    /// True while background image fetches are in flight. The screenshot
    /// gate waits on this so proof shots show filled thumbnails.
    fn images_pending(&self) -> bool {
        false
    }
}
