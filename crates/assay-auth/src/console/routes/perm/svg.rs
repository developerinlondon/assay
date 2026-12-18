//! An SVG avatar is accepted only if every element and attribute is on a
//! fixed list, so the file stays a picture wherever it is shown, including
//! when opened on its own. Anything not named here is refused.

use std::collections::HashSet;

use xmlparser::{ElementEnd, Token, Tokenizer};

const MAX_USES: usize = 32;

const ELEMENTS: &[&str] = &[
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
    "linearGradient",
    "radialGradient",
    "stop",
    "clipPath",
    "mask",
    "use",
    "symbol",
];

const ATTRIBUTES: &[&str] = &[
    "id",
    "xmlns",
    "version",
    "viewBox",
    "preserveAspectRatio",
    "width",
    "height",
    "x",
    "y",
    "x1",
    "y1",
    "x2",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "fx",
    "fy",
    "d",
    "points",
    "transform",
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "opacity",
    "offset",
    "stop-color",
    "stop-opacity",
    "gradientUnits",
    "gradientTransform",
    "spreadMethod",
    "clip-path",
    "clip-rule",
    "clipPathUnits",
    "mask",
    "maskUnits",
    "maskContentUnits",
    "href",
    "text-anchor",
    "dominant-baseline",
    "font-family",
    "font-size",
    "font-weight",
    "dx",
    "dy",
];

const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

/// Why the file is refused, or `Ok` when it is a plain picture.
pub fn check(text: &str) -> Result<(), &'static str> {
    const BAD: &str = "the SVG uses an element, attribute or reference that is not allowed";
    let mut stack: Vec<&str> = Vec::new();
    let mut opening: &str = "";
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut uses = 0usize;
    let mut roots = 0usize;
    for token in Tokenizer::from(text) {
        match token.map_err(|_| "the SVG is not well-formed XML")? {
            Token::Declaration { encoding, .. } => {
                if encoding.is_some_and(|e| !e.as_str().eq_ignore_ascii_case("utf-8")) {
                    return Err("the SVG must be UTF-8");
                }
            }
            Token::Comment { .. } => {}
            Token::ElementStart { prefix, local, .. } => {
                if !prefix.as_str().is_empty() || !ELEMENTS.contains(&local.as_str()) {
                    return Err(BAD);
                }
                seen.clear();
                opening = local.as_str();
                if opening == "use" {
                    uses += 1;
                    if uses > MAX_USES {
                        return Err("the SVG reuses too many shapes");
                    }
                }
                if stack.is_empty() {
                    if local.as_str() != "svg" || roots > 0 {
                        return Err(BAD);
                    }
                    roots += 1;
                }
            }
            Token::Attribute {
                prefix,
                local,
                value,
                ..
            } => {
                if !seen.insert((prefix.as_str(), local.as_str())) {
                    return Err(BAD);
                }
                attribute(prefix.as_str(), local.as_str(), value.as_str())?;
            }
            Token::ElementEnd { end, .. } => match end {
                ElementEnd::Open => stack.push(opening),
                ElementEnd::Close(prefix, local) => {
                    if !prefix.as_str().is_empty() || stack.pop() != Some(local.as_str()) {
                        return Err("the SVG is not well-formed XML");
                    }
                }
                ElementEnd::Empty => {}
            },
            Token::Text { text } => {
                if text.as_str().contains('&') && !simple_entities(text.as_str()) {
                    return Err(BAD);
                }
            }
            _ => return Err(BAD),
        }
    }
    if roots == 1 && stack.is_empty() {
        Ok(())
    } else {
        Err("the SVG is not well-formed XML")
    }
}

fn simple_entities(text: &str) -> bool {
    text.split('&').skip(1).all(|rest| {
        ["amp;", "lt;", "gt;", "quot;", "apos;"]
            .iter()
            .any(|e| rest.starts_with(e))
    })
}

fn attribute(prefix: &str, local: &str, value: &str) -> Result<(), &'static str> {
    const BAD: &str = "the SVG uses an element, attribute or reference that is not allowed";
    match (prefix, local) {
        ("xmlns", "xlink") => return if value == XLINK_NS { Ok(()) } else { Err(BAD) },
        ("xlink", "href") => return fragment(value),
        ("", "xmlns") => return if value == SVG_NS { Ok(()) } else { Err(BAD) },
        ("", name) if ATTRIBUTES.contains(&name) => {}
        _ => return Err(BAD),
    }
    if local == "href" {
        return fragment(value);
    }
    if value.contains(['&', '\\']) {
        return Err(BAD);
    }
    urls(value)
}

fn fragment(value: &str) -> Result<(), &'static str> {
    if value.starts_with('#') && !value.contains('&') {
        Ok(())
    } else {
        Err("the SVG references something outside itself")
    }
}

/// Every `url(...)` in a value must point at an id inside the file.
fn urls(value: &str) -> Result<(), &'static str> {
    let low = value.to_ascii_lowercase();
    let mut rest = low.as_str();
    while let Some(at) = rest.find("url(") {
        let inner = rest[at + 4..].trim_start().trim_start_matches(['\'', '"']);
        if !inner.starts_with('#') {
            return Err("the SVG references something outside itself");
        }
        rest = inner;
    }
    if low.contains("javascript:") || low.contains("data:") {
        return Err("the SVG references something outside itself");
    }
    Ok(())
}
