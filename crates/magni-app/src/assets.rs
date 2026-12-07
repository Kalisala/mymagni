use anyhow::Result;
use gpui::{AssetSource, Image, ImageFormat, SharedString};
use std::borrow::Cow;
use std::sync::Arc;

static LOGO_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo.png"));

pub fn logo_image() -> Arc<Image> {
    Arc::new(Image::from_bytes(ImageFormat::Png, LOGO_PNG.to_vec()))
}

// Clean filled-path SVG icons (GPUI tints `svg()` fills via `.text_color(...)`).
static ICON_CLOSE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M4.293 4.293a1 1 0 011.414 0L10 8.586l4.293-4.293a1 1 0 111.414 1.414L11.414 10l4.293 4.293a1 1 0 01-1.414 1.414L10 11.414l-4.293 4.293a1 1 0 01-1.414-1.414L8.586 10 4.293 5.707a1 1 0 010-1.414z" clip-rule="evenodd"/>
</svg>"#;

static ICON_SEARCH_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M9 3.5a5.5 5.5 0 100 11 5.5 5.5 0 000-11zM2 9a7 7 0 1112.452 4.391l3.328 3.329a.75.75 0 11-1.06 1.06l-3.329-3.328A7 7 0 012 9z" clip-rule="evenodd"/>
</svg>"#;

static ICON_SPINNER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor">
  <path d="M12 2a10 10 0 1010 10h-2.5A7.5 7.5 0 1112 4.5V2z"/>
</svg>"#;

static ICON_FOLDER_PLUS_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path d="M3.75 3A1.75 1.75 0 002 4.75v10.5c0 .966.784 1.75 1.75 1.75h12.5A1.75 1.75 0 0018 15.25v-8.5A1.75 1.75 0 0016.25 5h-4.836a.25.25 0 01-.177-.073L9.823 3.513A1.75 1.75 0 008.586 3H3.75zM10 8a.75.75 0 01.75.75v1.5h1.5a.75.75 0 010 1.5h-1.5v1.5a.75.75 0 01-1.5 0v-1.5h-1.5a.75.75 0 010-1.5h1.5v-1.5A.75.75 0 0110 8z"/>
</svg>"#;

static ICON_FILTER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M2.628 1.601C5.028 1.206 7.49 1 10 1s4.973.206 7.372.601a.75.75 0 01.628.74v2.288a2.25 2.25 0 01-.659 1.59l-4.682 4.683a2.25 2.25 0 00-.659 1.59v3.037c0 .684-.31 1.33-.844 1.757l-1.937 1.55A.75.75 0 018 18.25v-5.757a2.25 2.25 0 00-.659-1.591L2.659 6.22A2.25 2.25 0 012 4.629V2.34a.75.75 0 01.628-.74z" clip-rule="evenodd"/>
</svg>"#;

static ICON_CHEVRON_DOWN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M5.22 8.22a.75.75 0 011.06 0L10 11.94l3.72-3.72a.75.75 0 111.06 1.06l-4.25 4.25a.75.75 0 01-1.06 0L5.22 9.28a.75.75 0 010-1.06z" clip-rule="evenodd"/>
</svg>"#;

static ICON_CHECK_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M16.704 4.153a.75.75 0 01.143 1.052l-8 10.5a.75.75 0 01-1.127.075l-4.5-4.5a.75.75 0 011.06-1.06l3.894 3.893 7.48-9.817a.75.75 0 011.05-.143z" clip-rule="evenodd"/>
</svg>"#;

static ICON_INFO_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-7-4a1 1 0 11-2 0 1 1 0 012 0zM9 9a.75.75 0 000 1.5h.253a.25.25 0 01.244.304l-.459 2.066A1.75 1.75 0 0010.747 15H11a.75.75 0 000-1.5h-.253a.25.25 0 01-.244-.304l.459-2.066A1.75 1.75 0 009.253 9H9z" clip-rule="evenodd"/>
</svg>"#;

static ICON_SUN_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path d="M10 2a.75.75 0 01.75.75v1.5a.75.75 0 01-1.5 0v-1.5A.75.75 0 0110 2zM10 15a.75.75 0 01.75.75v1.5a.75.75 0 01-1.5 0v-1.5A.75.75 0 0110 15zM10 7a3 3 0 100 6 3 3 0 000-6zM15.657 5.404a.75.75 0 10-1.06-1.06l-1.061 1.06a.75.75 0 001.06 1.061l1.061-1.061zM6.464 14.596a.75.75 0 10-1.06-1.06l-1.061 1.06a.75.75 0 001.06 1.061l1.061-1.061zM18 10a.75.75 0 01-.75.75h-1.5a.75.75 0 010-1.5h1.5A.75.75 0 0118 10zM5 10a.75.75 0 01-.75.75h-1.5a.75.75 0 010-1.5h1.5A.75.75 0 015 10zM14.596 15.657a.75.75 0 001.06-1.06l-1.06-1.061a.75.75 0 10-1.061 1.06l1.061 1.061zM5.404 6.464a.75.75 0 001.06-1.06l-1.06-1.061a.75.75 0 10-1.061 1.06l1.061 1.061z"/>
</svg>"#;

static ICON_MOON_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M7.455 2.004a.75.75 0 01.26.77 7 7 0 009.958 7.967.75.75 0 011.067.853A8.5 8.5 0 116.647 1.921a.75.75 0 01.808.083z" clip-rule="evenodd"/>
</svg>"#;

static ICON_GLOBE_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20" fill="currentColor">
  <path fill-rule="evenodd" d="M18 10a8 8 0 11-16 0 8 8 0 0116 0zm-1.5 0a6.5 6.5 0 01-2.55 5.166c.15-.63.266-1.35.335-2.166h1.682a6.526 6.526 0 00.533-3zm-1.533-1.5h-1.682a14.43 14.43 0 00-.564-3.166A6.517 6.517 0 0114.967 8.5zM10 3.5c.644 0 1.44 1.375 1.773 3.5H8.227C8.56 4.875 9.356 3.5 10 3.5zM8.046 8.5h3.908c.03.49.046.99.046 1.5s-.016 1.01-.046 1.5H8.046A20.36 20.36 0 018 10c0-.51.016-1.01.046-1.5zm.181 4.5h3.546c-.333 2.125-1.129 3.5-1.773 3.5s-1.44-1.375-1.773-3.5zm-1.948 0c.069.816.185 1.536.335 2.166A6.517 6.517 0 014.033 13h2.246zM3.5 10c0-.52.062-1.024.178-1.5h2.867c-.029.49-.045.99-.045 1.5s.016 1.01.045 1.5H3.678A6.526 6.526 0 013.5 10zm3.779-4.666A14.43 14.43 0 006.715 8.5H5.033a6.517 6.517 0 012.246-3.166z" clip-rule="evenodd"/>
</svg>"#;

pub struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let bytes = match path {
            "logo.png" => Some(LOGO_PNG),
            "icons/close.svg" => Some(ICON_CLOSE_SVG),
            "icons/search.svg" => Some(ICON_SEARCH_SVG),
            "icons/spinner.svg" => Some(ICON_SPINNER_SVG),
            "icons/folder-plus.svg" => Some(ICON_FOLDER_PLUS_SVG),
            "icons/filter.svg" => Some(ICON_FILTER_SVG),
            "icons/chevron-down.svg" => Some(ICON_CHEVRON_DOWN_SVG),
            "icons/check.svg" => Some(ICON_CHECK_SVG),
            "icons/info.svg" => Some(ICON_INFO_SVG),
            "icons/sun.svg" => Some(ICON_SUN_SVG),
            "icons/moon.svg" => Some(ICON_MOON_SVG),
            "icons/globe.svg" => Some(ICON_GLOBE_SVG),
            _ => None,
        };
        Ok(bytes.map(Cow::Borrowed))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(vec![
            "logo.png".into(),
            "icons/close.svg".into(),
            "icons/search.svg".into(),
            "icons/spinner.svg".into(),
            "icons/folder-plus.svg".into(),
            "icons/filter.svg".into(),
            "icons/chevron-down.svg".into(),
            "icons/check.svg".into(),
            "icons/info.svg".into(),
            "icons/sun.svg".into(),
            "icons/moon.svg".into(),
            "icons/globe.svg".into(),
        ])
    }
}
