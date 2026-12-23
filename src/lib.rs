//! Svarog Tracer library.
//!
//! Everything the desktop binary and the Discord notifier share lives here:
//! parsers, maths, banner discovery, caches and the UI modules. The `main`
//! binary re-exports these modules at its crate root so existing `crate::x`
//! paths keep working; `src/notify.rs` (cargo feature `notify`) uses the
//! discovery path without pulling in the UI.

pub mod app;
pub mod banners;
pub mod cache;
pub mod chart;
pub mod codes;
pub mod config;
pub mod discovery;
pub mod fetch;
pub mod footer;
pub mod format;
pub mod image_source;
pub mod model;
pub mod notifybot;
pub mod own_data;
pub mod pool;
pub mod settings;
pub mod source;
pub mod strategy;
pub mod theme;
pub mod trace;
pub mod tools;
pub mod updater;