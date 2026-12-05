//! Embedded provider marks composed with the standard kit assets.
use gpui_kit::{AssetSource, Result, SharedString};
use std::borrow::Cow;

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let bytes: Option<&'static [u8]> = match path {
            "icons/providers/claude.svg" => Some(include_bytes!("../assets/icons/providers/claude.svg")),
            "icons/providers/openai.svg" => Some(include_bytes!("../assets/icons/providers/openai.svg")),
            _ => None,
        };
        match bytes {
            Some(bytes) => Ok(Some(Cow::Borrowed(bytes))),
            None => gpui_kit::assets::AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::AllAssets.list(path)?;
        paths.extend(
            ["icons/providers/claude.svg", "icons/providers/openai.svg"]
                .into_iter()
                .filter(|item| item.starts_with(path))
                .map(Into::into),
        );
        Ok(paths)
    }
}
