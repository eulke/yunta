//! Whether an image an agent drew can be on a screen.
//!
//! A browser shows a broken image for an SVG that is not whole, and the library that draws one for
//! a window opens the file an `<image>` in it names, wherever that is on the disk. So an image is
//! taken when it reads as XML from start to end and everything in it is a shape or a text of its
//! own. What this does not know is refused.
//!
//! It asks what the XML says and not its bytes: `<x:image>` is an image whatever its prefix, `&#47;`
//! is a `/`, and what a text or a comment says points nowhere.
//!
//! The daemon asks before a person reads a plan, and a window asks again: the plan it shows may
//! come from another daemon.

use roxmltree::{Document, Node};

/// The namespace of an SVG. Without it a browser reads the same text as something else.
const SVG: &str = "http://www.w3.org/2000/svg";

/// What an SVG made of shapes and texts uses.
const SHAPES: &[&str] = &[
    "svg",
    "g",
    "defs",
    "title",
    "desc",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "marker",
    "use",
    "symbol",
    "clipPath",
    "mask",
    "pattern",
    "linearGradient",
    "radialGradient",
    "stop",
];

/// Reads `svg` as an image of its own shapes and texts, where nothing runs and nothing asks for
/// anything outside.
///
/// # Errors
/// What is wrong with it, as its author has to know it.
pub fn drawn_by_itself(svg: &str) -> Result<(), String> {
    let read = Document::parse(svg);
    let image = read.map_err(|why| format!("it does not read as SVG: {why}"))?;
    if !image.root_element().has_tag_name((SVG, "svg")) {
        return Err(format!("it begins with `<svg xmlns=\"{SVG}\">`"));
    }
    image.descendants().try_for_each(|node| part(&node))
}

fn part(node: &Node<'_, '_>) -> Result<(), String> {
    if node.is_pi() {
        return Err("it has no instructions, as `<?…?>`".to_owned());
    }
    if !node.is_element() {
        return Ok(());
    }
    let name = node.tag_name();
    if name.namespace() != Some(SVG) || !SHAPES.contains(&name.name()) {
        return Err(format!(
            "`{}` is not one of the shapes and texts an image can have",
            name.name()
        ));
    }
    for attribute in node.attributes() {
        let name = attribute.name().to_ascii_lowercase();
        let value = attribute.value().to_ascii_lowercase();
        let points_out = name == "href" && !is_inside(&value);
        let asks_out = value.split("url(").skip(1).any(|link| !is_inside(link));
        if name.starts_with("on") || points_out || asks_out {
            return Err(format!(
                "`{name}` runs something or asks for something outside"
            ));
        }
    }
    Ok(())
}

/// Whether a link is to a part of the same image: `#a`, or `'#a'` in a style.
fn is_inside(link: &str) -> bool {
    let quote = |letter: char| letter.is_whitespace() || matches!(letter, '"' | '\'');
    link.trim_start_matches(quote).starts_with('#')
}
