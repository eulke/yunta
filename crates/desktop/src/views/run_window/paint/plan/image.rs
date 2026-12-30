//! An image an agent drew for the plan.
//!
//! It is made from its text and reaches nothing else. The library that draws an SVG opens the file
//! an `<image>` in it names, wherever it is on the disk, so what draws with more than its own
//! shapes and texts is told and not shown, see [`drawn_by_itself`]. The daemon refuses such a plan
//! as well, but the plan on the screen may come from another one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use gpui::{img, prelude::*, white, AnyElement, App, Context, Image, ImageFormat, ObjectFit, Role};
use yunta_domain::plan::svg::drawn_by_itself;

use super::drawings::told;
use super::marks::named;
use super::{RunWindowView, Sheet};

/// The tallest an image is: with the box under it, it fits in a laptop.
const TALLEST: f32 = 420.;

/// The images of the plans on show, and whether the library can draw each one.
#[derive(Default)]
pub(in crate::views::run_window) struct Images {
    drawn: RefCell<BTreeMap<String, bool>>,
}

impl Images {
    /// Whether `svg` is an image a person can look at.
    fn are_drawn(&self, svg: &str, cx: &App) -> bool {
        if let Some(drawn) = self.drawn.borrow().get(svg) {
            return *drawn;
        }
        // One that asks for something outside never gets to the library.
        let drawn = drawn_by_itself(svg).is_ok()
            && (cx.svg_renderer().render_single_frame(svg.as_bytes(), 1.)).is_ok();
        self.drawn.borrow_mut().insert(svg.to_string(), drawn);
        drawn
    }
}

impl RunWindowView {
    /// The image, or its words where it is none or the library cannot draw it.
    pub(super) fn image(
        &self,
        sheet: &Sheet<'_>,
        svg: &str,
        says: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = sheet.t;
        if !self.images.are_drawn(svg, cx) {
            return told(sheet, says);
        }
        let image = Image::from_bytes(ImageFormat::Svg, svg.as_bytes().to_vec());
        named(sheet.id("image"), Role::Image, says.to_string().into())
            .w_full()
            .flex()
            .justify_center()
            .p(t.scaled(10.))
            .border_1()
            .border_color(t.border_subtle())
            .rounded(t.scaled(8.))
            // What an agent draws takes its ink for granted: on paper it reads in the dark too.
            .bg(white())
            .child(
                img(Arc::new(image))
                    .max_w_full()
                    .max_h(t.scaled(TALLEST - 20.))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AssetSource, SvgRenderer};

    struct NoAssets;

    impl AssetSource for NoAssets {
        fn load(&self, _: &str) -> gpui::Result<Option<std::borrow::Cow<'static, [u8]>>> {
            Ok(None)
        }

        fn list(&self, _: &str) -> gpui::Result<Vec<gpui::SharedString>> {
            Ok(Vec::new())
        }
    }

    fn drawn(inside: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:x="http://www.w3.org/2000/svg" viewBox="0 0 8 8">{inside}</svg>"#
        )
    }

    /// Whether the library paints any ink for `svg`.
    fn paints(svg: &str) -> bool {
        let renderer = SvgRenderer::new(Arc::new(NoAssets));
        let image = renderer.render_single_frame(svg.as_bytes(), 1.).unwrap();
        let bytes = image.as_bytes(0).unwrap();
        bytes.iter().any(|byte| *byte > 0)
    }

    #[test]
    fn an_image_that_names_a_file_of_the_disk_is_told_and_not_shown() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("private.svg");
        std::fs::write(&file, drawn(r#"<rect width="8" height="8" fill="red"/>"#)).unwrap();
        let file = file.display();
        let named = [
            drawn(&format!(r#"<image href="{file}" width="8" height="8"/>"#)),
            drawn(&format!(
                r#"<image xlink:href="{file}" width="8" height="8"/>"#
            )),
            drawn(&format!(r#"<x:image href="{file}" width="8" height="8"/>"#)),
        ];
        for svg in &named {
            assert!(paints(svg), "the library opens the file: {svg}");
            assert!(drawn_by_itself(svg).is_err(), "{svg}");
        }
    }

    #[test]
    fn what_draws_with_its_own_shapes_is_drawn() {
        let inside = r##"<!-- the garden --><defs><linearGradient id="a"><stop offset="0"/></linearGradient></defs><rect width="8" height="8" fill="url(#a)"/><use href='#b'/><text>its href is long</text>"##;
        let svg = drawn(inside);
        for svg in [format!(r#"<?xml version="1.0"?>{svg}"#), svg] {
            assert_eq!(drawn_by_itself(&svg), Ok(()));
            assert!(paints(&svg), "{svg}");
        }
    }
}
