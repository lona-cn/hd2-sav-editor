//! Only index user-provided local files. Never follow paths or URLs in imported catalogs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gpui_kit::component::button::Button;
use gpui_kit::component::dialog::{DialogAction, DialogFooter};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{
    div, img, px, App, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window,
};

pub struct Artwork(HashMap<String, PathBuf>);

impl Artwork {
    pub fn index(root: &Path) -> Self {
        let mut images = HashMap::new();
        if let Ok(files) = std::fs::read_dir(root.join("armor_images")) {
            for file in files.flatten() {
                if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                    continue;
                }
                let path = file.path();
                let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                if !matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp"
                ) {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|n| n.to_str()) {
                    images.insert(stem.to_ascii_lowercase(), path);
                }
            }
        }
        Self(images)
    }

    pub fn thumbnail(&self, key: &str, name: &str) -> Option<impl IntoElement + 'static> {
        let path = self
            .0
            .get(&key.replace(':', "-").to_ascii_lowercase())?
            .clone();
        let key = key.to_string();
        let title = name.to_string();
        Some(
            div()
                .id(SharedString::from(format!("thumb-{key}")))
                .debug_selector(move || format!("thumb-{key}"))
                .cursor_pointer()
                .size(px(64.))
                .flex_shrink_0()
                .child(picture(path.clone()))
                .on_click(move |_, window, cx| preview(title.clone(), path.clone(), window, cx)),
        )
    }
}

fn picture(path: PathBuf) -> impl IntoElement {
    img(path)
        .size_full()
        .with_fallback(|| div().text_xs().child("图片损坏").into_any_element())
}

fn preview(title: String, path: PathBuf, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(title.clone())
            .width(px(500.))
            .child(div().w_full().h(px(380.)).child(picture(path.clone())))
            .footer(
                DialogFooter::new().child(
                    DialogAction::new().child(
                        Button::new("ok")
                            .debug_selector(|| "close-preview".into())
                            .label("关闭预览"),
                    ),
                ),
            )
            .on_ok(|_, _, _| true)
    });
}
