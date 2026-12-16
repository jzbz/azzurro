//! The small pieces both XML parsers need.
//!
//! [`crate::screen`] and [`crate::settings`] read different grammars from the
//! same player and in the same way — a pull parser over `quick_xml`, a stack of
//! contexts, attributes pulled out by name. Three helpers fell out of that
//! shape identically in both, and sat duplicated in the two files, which is how
//! two copies of a thing quietly stop agreeing: the next fix to entity
//! handling, or to the schema attributes filtered out below, would have had to
//! be remembered twice.

use std::collections::BTreeMap;

use quick_xml::XmlVersion;
use quick_xml::events::BytesStart;

/// An element's name without whatever namespace prefix it carried.
///
/// Nothing observed on a player actually uses one. The comment this replaced
/// said element names "arrive namespaced in these documents (`xsi:…`)", which
/// is not so: every `<screen>`, `<settings>`, `<queue>` and `<contextMenu>`
/// fetched from a Powernode on BluOS 4.16.6 has bare element names, and the
/// only `xsi:` in any of them is on two attributes that [`attributes`] throws
/// away. The split stays anyway — it costs nothing on a name with no colon in
/// it, and a parser matching `"item"` would silently stop recognizing the same
/// element the day a firmware did start writing `<ns:item>`.
pub(crate) fn local_name(full: &str) -> &str {
    // Borrowed from the reader's buffer rather than copied: every caller wants
    // a `&str` to match on and then drops it, so the owned `String` this used
    // to build was allocated and freed once per element for nothing.
    //
    // A `&str` and not bytes since quick-xml 0.42, which checks the input is
    // UTF-8 as it builds each event and hands names over already as text. The
    // case this used to guard, a name that was not UTF-8, cannot reach here:
    // every parser reads from a `&str`, which is what the response body
    // already was.
    match full.split_once(':') {
        Some((_, local)) => local,
        None => full,
    }
}

/// Every attribute on an element, by name.
///
/// Owned rather than borrowed: most of these strings end up in the parsed
/// document itself — an item's `extra` map, an action's parameters — so the
/// copy is the model, not waste.
pub(crate) fn attributes(e: &BytesStart<'_>) -> BTreeMap<String, String> {
    e.attributes()
        .flatten()
        .filter_map(|attr| {
            let key = attr.key.as_ref().to_owned();
            // Drop the schema noise the player puts on every <screen>.
            if key.starts_with("xmlns") || key.starts_with("xsi:") {
                return None;
            }
            // These documents all declare XML 1.0, and quick-xml wants to be
            // told which rules to normalize entities under. Fall back to a
            // lenient pass when a player emits an unescaped `&` or unknown HTML
            // entity in an attribute so the whole attribute is not dropped.
            let value = match attr.normalized_value(XmlVersion::Explicit1_0) {
                Ok(v) => v.into_owned(),
                Err(_) => lenient_attribute_value(attr.value.as_ref()),
            };
            Some((key, value))
        })
        .collect()
}

/// Normalize XML 1.0 attribute whitespace and resolve standard/numeric entities
/// while keeping unescaped `&` and unknown `&name;` references verbatim,
/// matching [`entity`].
fn lenient_attribute_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(after_crlf) = rest.strip_prefix("\r\n") {
            out.push(' ');
            rest = after_crlf;
            continue;
        }
        let mut chars = rest.chars();
        let Some(c) = chars.next() else {
            break;
        };
        rest = chars.as_str();
        match c {
            '\r' | '\n' | '\t' => out.push(' '),
            '&' => {
                let mut semi = None;
                for (i, ch) in rest.char_indices() {
                    if ch == ';' {
                        if i > 0 {
                            semi = Some(i);
                        }
                        break;
                    }
                    if ch.is_whitespace() || ch == '&' || ch == '<' {
                        break;
                    }
                }
                if let Some(semi) = semi {
                    out.push_str(&entity(&rest[..semi]));
                    rest = &rest[semi + 1..];
                    continue;
                }
                out.push('&');
            }
            _ => out.push(c),
        }
    }
    out
}

/// The text an entity reference stands for.
///
/// quick-xml hands `&amp;` back as its own `GeneralRef` event rather than as
/// part of the text, so a parser collecting text has to resolve them itself.
/// The five named ones XML defines, plus numeric references — `&#38;` and
/// `&#x26;` — which were being dropped silently.
///
/// Anything else comes back as it was written. A name this does not know is
/// more likely a real ampersand the document failed to escape than an entity
/// worth deleting, and deleting it loses characters out of the middle of a
/// title with nothing to show for it.
pub(crate) fn entity(name: &str) -> String {
    match name {
        "amp" => "&".to_owned(),
        "lt" => "<".to_owned(),
        "gt" => ">".to_owned(),
        "quot" => "\"".to_owned(),
        "apos" => "'".to_owned(),
        _ => {
            let number =
                name.strip_prefix('#')
                    .and_then(|digits| match digits.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => digits.parse().ok(),
                    });
            match number.and_then(char::from_u32) {
                Some(c) => c.to_string(),
                None => format!("&{name};"),
            }
        }
    }
}

/// An attribute read as a boolean.
///
/// The player writes `"true"` in most places and `"1"` in a few, and an absent
/// attribute means false everywhere — so all three cases collapse here rather
/// than at each of the several dozen call sites.
pub(crate) fn flag(value: Option<String>) -> bool {
    matches!(value.as_deref(), Some("true" | "1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(raw: &str) -> BytesStart<'_> {
        BytesStart::from_content(raw, raw.find(' ').unwrap_or(raw.len()))
    }

    #[test]
    fn a_prefix_is_dropped_and_a_plain_name_is_kept() {
        assert_eq!(local_name("item"), "item");
        assert_eq!(local_name("ns:item"), "item");
        assert_eq!(local_name(""), "");
        // Split on the colon, not at a byte count that could land inside a
        // character.
        assert_eq!(local_name("ns:çà"), "çà");
    }

    #[test]
    fn schema_attributes_are_not_part_of_the_document() {
        let e = element(
            r#"screen xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="screen.xsd" screenTitle="Home""#,
        );
        let attrs = attributes(&e);
        assert_eq!(attrs.get("screenTitle").map(String::as_str), Some("Home"));
        assert_eq!(attrs.len(), 1, "schema noise survived: {attrs:?}");
    }

    #[test]
    fn entities_in_an_attribute_are_normalized() {
        let e = element(r#"action URI="/Play?a=1&amp;b=2""#);
        assert_eq!(
            attributes(&e).get("URI").map(String::as_str),
            Some("/Play?a=1&b=2")
        );
    }

    #[test]
    fn unescaped_ampersand_and_unknown_entity_do_not_drop_attribute() {
        let e = element(r#"item title="Rock & Roll" subTitle="A&nbsp;B &amp; &#38;""#);
        let attrs = attributes(&e);
        assert_eq!(attrs.get("title").map(String::as_str), Some("Rock & Roll"));
        assert_eq!(
            attrs.get("subTitle").map(String::as_str),
            Some("A&nbsp;B & &")
        );
    }

    #[test]
    fn lenient_attribute_value_stays_linear_with_many_unterminated_ampersands() {
        let amps = "&".repeat(100_000);
        assert_eq!(lenient_attribute_value(&amps), amps);

        let repeated = "&abc".repeat(25_000);
        assert_eq!(lenient_attribute_value(&repeated), repeated);

        let mixed = format!("{}&amp;{}&lt;", "&x".repeat(20_000), "&".repeat(20_000));
        let expected = format!("{}&{}<", "&x".repeat(20_000), "&".repeat(20_000));
        assert_eq!(lenient_attribute_value(&mixed), expected);
    }

    #[test]
    fn both_spellings_of_true_and_nothing_at_all() {
        assert!(flag(Some("true".to_owned())));
        assert!(flag(Some("1".to_owned())));
        assert!(!flag(Some("false".to_owned())));
        assert!(!flag(Some(String::new())));
        assert!(!flag(None));
    }
}
