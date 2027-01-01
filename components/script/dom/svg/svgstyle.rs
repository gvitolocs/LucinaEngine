/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure helpers used to bake the resolved page style into the serialised copy of
//! an inline `<svg>`. The serialised copy is rasterised in isolation, so the
//! page's stylesheets and the inherited properties of its HTML ancestors never
//! reach it unless we write them into the copy.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// A property that is baked into the serialised SVG.
pub(crate) struct BakedProperty {
    pub(crate) name: &'static str,
    /// Inherited properties are skipped on a child when its value equals the
    /// parent's, because the copy inherits it anyway.
    pub(crate) inherited: bool,
    /// Whether the property may be baked on the root `<svg>`. Non inherited
    /// properties on the root are box effects that HTML layout already applies
    /// to the replaced element, so baking them would apply them twice.
    pub(crate) on_root: bool,
}

const fn inh(name: &'static str) -> BakedProperty {
    BakedProperty {
        name,
        inherited: true,
        on_root: true,
    }
}

const fn own(name: &'static str) -> BakedProperty {
    BakedProperty {
        name,
        inherited: false,
        on_root: false,
    }
}

pub(crate) const BAKED_PROPERTIES: &[BakedProperty] = &[
    own("opacity"),
    inh("fill"),
    inh("fill-opacity"),
    inh("fill-rule"),
    inh("stroke"),
    inh("stroke-width"),
    inh("stroke-opacity"),
    inh("stroke-linecap"),
    inh("stroke-linejoin"),
    inh("stroke-miterlimit"),
    inh("stroke-dasharray"),
    inh("stroke-dashoffset"),
    inh("color"),
    inh("visibility"),
    inh("clip-rule"),
    own("clip-path"),
    own("mask"),
    own("filter"),
    inh("font-family"),
    inh("font-size"),
    inh("font-weight"),
    inh("font-style"),
    inh("letter-spacing"),
    inh("text-anchor"),
    own("dominant-baseline"),
    own("transform"),
    own("display"),
];

/// Whether `value` is the initial value of `prop` for an SVG element, in the
/// form the resolved style serialises it. Font family and size have no usable
/// initial value for the isolated image, so they are never initial.
pub(crate) fn is_initial(prop: &str, value: &str) -> bool {
    let value = value.trim();
    match prop {
        "opacity" | "fill-opacity" | "stroke-opacity" => value == "1",
        "fill" | "color" => matches!(value, "rgb(0, 0, 0)" | "black" | "canvastext"),
        "fill-rule" | "clip-rule" => value == "nonzero",
        "stroke" | "stroke-dasharray" | "clip-path" | "mask" | "filter" | "transform" => {
            value == "none"
        },
        "stroke-width" => value == "1px" || value == "1",
        "stroke-linecap" => value == "butt",
        "stroke-linejoin" => value == "miter",
        "stroke-miterlimit" => value == "4",
        "stroke-dashoffset" => value == "0px" || value == "0",
        "visibility" => value == "visible",
        "font-weight" => value == "400" || value == "normal",
        "font-style" | "letter-spacing" => value == "normal",
        "text-anchor" => value == "start",
        "dominant-baseline" => value == "auto",
        // `display` is only baked when it resolves to `none`.
        "display" => value != "none",
        _ => false,
    }
}

/// The declarations one element's resolved style contributes to the serialised copy.
///
/// `values` holds the resolved value of every [`BAKED_PROPERTIES`] entry for the element, in the
/// same order, and `parent_values` is that list for its parent (`None` for the root `<svg>`).
/// Because these are resolved values, whatever the user-agent sheets compute for an element is
/// part of them too, exactly as `getComputedStyle` reports it.
pub(crate) fn baked_declarations(
    values: &[String],
    parent_values: Option<&[String]>,
    ids: &HashSet<String>,
    has_transform_attribute: bool,
) -> Vec<(&'static str, String)> {
    let is_root = parent_values.is_none();
    let mut baked = Vec::new();
    for (index, property) in BAKED_PROPERTIES.iter().enumerate() {
        let value = values[index].trim();
        if value.is_empty() || (is_root && !property.on_root) {
            continue;
        }
        let skip = if property.inherited {
            match parent_values {
                Some(parent) => parent[index].trim() == value,
                None => is_initial(property.name, value),
            }
        } else {
            is_initial(property.name, value)
        };
        if skip {
            continue;
        }
        // The CSS `transform` would apply twice with a `transform` attribute.
        if property.name == "transform" && has_transform_attribute {
            continue;
        }
        let value = if value.contains("url(") {
            match localize_url_refs(value, ids) {
                Some(localized) => localized,
                None => continue,
            }
        } else {
            value.to_owned()
        };
        baked.push((property.name, value));
    }
    baked
}

/// A value that can be written into a `style` attribute without breaking the
/// declaration list.
fn is_safe_value(value: &str) -> bool {
    !value.is_empty() &&
        !value
            .chars()
            .any(|c| matches!(c, ';' | '{' | '}' | '<' | '\n' | '\r' | '\\'))
}

/// Merge `baked` declarations after the `existing` ones so they win. Exactly
/// one declaration per property remains, `;`-separated.
pub(crate) fn bake_style(existing: &str, baked: &[(&str, String)]) -> String {
    let mut out: Vec<(String, String)> = Vec::new();
    for decl in existing.split(';') {
        let Some((name, value)) = decl.split_once(':') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || value.is_empty() {
            continue;
        }
        push_decl(&mut out, name, value);
    }
    for (name, value) in baked {
        if !is_safe_value(value) {
            continue;
        }
        push_decl(&mut out, name, value.trim());
    }
    out.iter()
        .map(|(name, value)| format!("{name}:{value}"))
        .collect::<Vec<_>>()
        .join(";")
}

fn push_decl(out: &mut Vec<(String, String)>, name: &str, value: &str) {
    let name = name.to_ascii_lowercase();
    out.retain(|(existing, _)| *existing != name);
    out.push((name, value.to_owned()));
}

/// Rewrite the `url(...)` references of a resolved value so they point at the
/// fragment inside the serialised copy (`url(#id)`). Returns `None` when a
/// reference points at an id that is not part of the subtree, because it cannot
/// resolve in isolation.
pub(crate) fn localize_url_refs(value: &str, ids: &HashSet<String>) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("url(") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let end = after.find(')')?;
        let inner = after[..end].trim().trim_matches(|c| c == '"' || c == '\'');
        let (_, fragment) = inner.rsplit_once('#')?;
        if !ids.contains(fragment) {
            return None;
        }
        out.push_str("url(#");
        out.push_str(fragment);
        out.push(')');
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// A fingerprint of the baked declarations of a whole subtree, in preorder.
pub(crate) fn fingerprint(baked: &[Vec<(&str, String)>]) -> u64 {
    let mut hasher = DefaultHasher::new();
    baked.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baked_values_go_after_existing_and_win() {
        let merged = bake_style(
            "fill: red; opacity: 0.5",
            &[("fill", "rgb(0, 128, 0)".to_owned())],
        );
        assert_eq!(merged, "opacity:0.5;fill:rgb(0, 128, 0)");
    }

    #[test]
    fn no_duplicate_properties() {
        let merged = bake_style(
            "fill:red;fill:blue",
            &[
                ("opacity", "0".to_owned()),
                ("opacity", "0.2".to_owned()),
            ],
        );
        assert_eq!(merged, "fill:blue;opacity:0.2");
    }

    #[test]
    fn unsafe_values_are_dropped() {
        let merged = bake_style(
            "",
            &[
                ("font-family", "a; fill: red".to_owned()),
                ("color", "rgb(0, 0, 255)".to_owned()),
                ("fill", String::new()),
            ],
        );
        assert_eq!(merged, "color:rgb(0, 0, 255)");
    }

    #[test]
    fn empty_inputs_give_empty_style() {
        assert_eq!(bake_style("", &[]), "");
        assert_eq!(bake_style(" ; ;", &[]), "");
    }

    #[test]
    fn initial_values_are_skipped() {
        assert!(is_initial("opacity", "1"));
        assert!(!is_initial("opacity", "0"));
        assert!(is_initial("fill", "rgb(0, 0, 0)"));
        assert!(!is_initial("fill", "rgb(0, 128, 0)"));
        assert!(is_initial("stroke", "none"));
        assert!(is_initial("visibility", "visible"));
        assert!(!is_initial("visibility", "hidden"));
        assert!(is_initial("display", "inline"));
        assert!(!is_initial("display", "none"));
        assert!(!is_initial("font-size", "16px"));
        assert!(!is_initial("unknown", "x"));
    }

    #[test]
    fn url_refs_are_localized() {
        let ids: HashSet<String> = ["g".to_owned()].into();
        assert_eq!(
            localize_url_refs("url(\"https://a.test/p#g\") none", &ids).as_deref(),
            Some("url(#g) none")
        );
        assert_eq!(localize_url_refs("url(\"https://a.test/p#other\")", &ids), None);
        assert_eq!(localize_url_refs("rgb(1, 2, 3)", &ids).as_deref(), Some("rgb(1, 2, 3)"));
    }

    #[test]
    fn fingerprint_changes_with_style() {
        let a = vec![vec![("opacity", "0".to_owned())]];
        let b = vec![vec![("opacity", "1".to_owned())]];
        assert_eq!(fingerprint(&a), fingerprint(&a.clone()));
        assert_ne!(fingerprint(&a), fingerprint(&b));
    }

    /// `servo.css` with its `/* */` comments removed, so that the prose of a comment is never
    /// read as a rule.
    fn without_css_comments(source: &str) -> String {
        let mut out = String::with_capacity(source.len());
        let mut rest = source;
        while let Some(start) = rest.find("/*") {
            out.push_str(&rest[..start]);
            let Some(end) = rest[start + 2..].find("*/") else {
                return out;
            };
            rest = &rest[start + 2 + end + 2..];
        }
        out.push_str(rest);
        out
    }

    /// Whether a selector list hands its declarations to *every* child of an `<svg>`: a bare
    /// universal subject compound preceded by the `svg` type selector with `>` or a descendant
    /// combinator. A compound narrowed by a class, an attribute or a pseudo-element covers only
    /// some children, so it does not count.
    fn matches_every_svg_child(selector: &str) -> bool {
        selector.split(',').any(|complex| {
            let spaced = complex
                .replace('>', " > ")
                .replace('+', " + ")
                .replace('~', " ~ ");
            let tokens: Vec<&str> = spaced.split_whitespace().collect();
            if tokens.iter().any(|token| matches!(*token, "+" | "~")) {
                return false;
            }
            let is_svg = |token: &str| matches!(token, "svg" | "*|svg");
            let is_universal = |token: &str| matches!(token, "*" | "*|*" | "svg|*");
            match tokens.as_slice() {
                [ancestor, ">", subject] => is_svg(ancestor) && is_universal(subject),
                [ancestor, subject] => is_svg(ancestor) && is_universal(subject),
                _ => false,
            }
        })
    }

    /// The `display` the engine's own user-agent sheets compute for a direct child of an inline
    /// `<svg>` whose page declares nothing, or `None` when no user-agent rule covers it.
    ///
    /// `components/layout/stylesheets/servo.css` is `include_bytes!`-ed and parsed into the
    /// user-agent cascade (`components/layout/layout_impl.rs:123`, `:1987`), and the bake reads
    /// resolved values, so whatever that sheet says is in what the bake collects.
    fn user_agent_display_for_svg_children() -> Option<String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../layout/stylesheets/servo.css"
        );
        let sheet = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("cannot read {path}: {error}"));
        let rules = without_css_comments(&sheet);
        for rule in rules.split('}') {
            let Some((selector, declarations)) = rule.split_once('{') else {
                continue;
            };
            if !matches_every_svg_child(selector) {
                continue;
            }
            for declaration in declarations.split(';') {
                let Some((name, value)) = declaration.split_once(':') else {
                    continue;
                };
                if name.trim().eq_ignore_ascii_case("display") {
                    return Some(value.trim().to_owned());
                }
            }
        }
        None
    }

    /// The resolved values of a `<path>` that the page styles with `display` and nothing else.
    fn values_for_svg_child(display: &str) -> Vec<String> {
        BAKED_PROPERTIES
            .iter()
            .map(|property| {
                if property.name == "display" {
                    display.to_owned()
                } else {
                    String::new()
                }
            })
            .collect()
    }

    #[test]
    fn a_child_hidden_only_by_the_user_agent_sheet_is_not_baked_as_hidden() {
        // usvg drops an element carrying `display: none` and everything below it
        // (usvg-0.49.0/src/parser/converter.rs:356-358, :637-639), so a user-agent rule that hides
        // the children of an inline `<svg>` erases the drawing from the serialised copy: the icon
        // keeps its box, rasterises to nothing and paints no glyph.
        let display = user_agent_display_for_svg_children().unwrap_or_else(|| "inline".to_owned());
        let values = values_for_svg_child(&display);
        let baked = baked_declarations(&values, Some(&values), &HashSet::new(), false);
        assert!(
            !baked.iter().any(|(name, _)| *name == "display"),
            "the user-agent sheet computes `display: {display}` for a child of an inline `<svg>`, \
             which the bake writes into the copy and resvg then drops"
        );
    }

    #[test]
    fn a_child_the_page_hides_is_baked_as_hidden() {
        let values = values_for_svg_child("none");
        let baked = baked_declarations(&values, Some(&values), &HashSet::new(), false);
        assert_eq!(
            baked
                .iter()
                .find(|(name, _)| *name == "display")
                .map(|(_, value)| value.as_str()),
            Some("none"),
            "an author `display: none` has to reach the copy, or a page cannot hide one shape"
        );
    }
}
