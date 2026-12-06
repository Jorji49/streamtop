pub mod app;
pub mod channel_picker;
pub mod compare_view;
pub mod grid_view;
pub mod layout;
pub mod multi_cdn_view;
pub mod render_cache;

pub use app::App;
pub use compare_view::CompareApp;
pub use grid_view::GridApp;
pub use multi_cdn_view::MultiCdnApp;

/// Put `text` on the system clipboard. Errors are returned as text so the
/// caller can fall back to showing the command in the log.
#[cfg(feature = "clipboard")]
pub(crate) fn copy_to_clipboard(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut cb| cb.set_text(text.to_owned()))
        .map_err(|e| e.to_string())
}

/// Built without the `clipboard` feature: always report that no clipboard
/// is available so the caller shows the command in the log instead.
#[cfg(not(feature = "clipboard"))]
pub(crate) fn copy_to_clipboard(_text: &str) -> Result<(), String> {
    Err("built without clipboard support".into())
}
