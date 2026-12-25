//! The pages a player serves that are worth reading rather than opening.
//!
//! Some of what the official controller reaches for outside its own screens is
//! an interactive web page — signing into a music service asks for a password
//! and sometimes a captcha — and that belongs in a browser. The rest is a list:
//! the upgrade check answers one line of text, diagnostics is a table of facts,
//! the services page is twenty-five names each linking to its own sign-in form,
//! and the shares page is whatever is currently mounted. Those can be drawn in
//! the app instead of handing the user off to read five values or pick a name
//! from a list.
//!
//! This is scraping, and it is the only scraping in the crate. Every one of
//! these is hand-written HTML from the player's own web UI rather than an API,
//! so a firmware update could change any of them; everything here therefore
//! degrades to "nothing found" rather than to an error, and the caller can
//! still offer the page itself.

/// A track's technical details, as the label and value pairs the player prints.
///
/// `/Info?category=technical` answers an HTML table rather than a document with
/// a grammar: `<tr><td>Format:</td><td><small>FLAC 24/96</small></td></tr>`.
/// Five facts about a file, so it is worth reading rather than opening.
///
/// Note that plain `/Info` is a different thing entirely — a redirect out to
/// last.fm — and belongs in a browser.
pub fn technical_info(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for row in html.split("<tr>").skip(1) {
        let mut cells = row.split("<td").skip(1).map(|cell| {
            strip_tags(cell.split_once('>').map(|(_, text)| text).unwrap_or(cell))
                .trim_end_matches(':')
                .trim()
                .to_owned()
        });
        match (cells.next(), cells.next()) {
            // Two cells is a fact. One is the file name, which the player
            // writes across the whole width and which the row above already
            // names.
            (Some(label), Some(value)) if !label.is_empty() && !value.is_empty() => {
                out.push((label, value));
            }
            (Some(only), None) if !only.is_empty() => {
                if let Some((label, value)) = only.split_once(':') {
                    out.push((label.trim().to_owned(), value.trim().to_owned()));
                }
            }
            _ => {}
        }
    }
    out
}

/// What a configuration page says to the reader, if anything.
///
/// These pages carry a prompt above their form in `bs-header-text`, and when a
/// submit fails — wrong password, missing code — they unhide a `bs-error`
/// block with the service's own error text. Visible `bs-error` comes first so
/// a failure is not masked by the static intro text above it.
pub fn message(html: &str) -> String {
    for marker in ["class=\"bs-error\"", "class=\"bs-header-text\""] {
        if let Some(found) = visible_block(html, marker) {
            return found;
        }
    }
    String::new()
}

fn visible_block(html: &str, marker: &str) -> Option<String> {
    let mut search_from = 0;
    let mut tag_floor = 0;
    while let Some(rel) = html[search_from..].find(marker) {
        let at = search_from + rel;
        let after_marker = at + marker.len();
        let rel_end = html[after_marker..].find('>')?;
        let tag_end = after_marker + rel_end;
        search_from = tag_end + 1;

        let prefix = &html[tag_floor..at];
        let tag_start = match prefix.rfind(['<', '>']) {
            Some(idx) if prefix.as_bytes()[idx] == b'<' => tag_floor + idx,
            _ => at,
        };
        tag_floor = tag_end + 1;

        let open_tag = &html[tag_start..tag_end];
        if is_hidden_tag(open_tag) {
            continue;
        }
        let rest = &html[tag_end + 1..];
        let (body, has_close) = match rest.find("</div>") {
            Some(close) => (&rest[..close], true),
            None => (rest, false),
        };
        let text = strip_tags(body);
        if !text.is_empty() {
            return Some(text);
        }
        if !has_close {
            return None;
        }
        search_from = tag_end + 1 + body.len() + "</div>".len();
        tag_floor = search_from;
    }
    None
}

fn is_hidden_tag(open_tag: &str) -> bool {
    let has_hidden_attr = open_tag
        .split(|c: char| c.is_ascii_whitespace() || c == '<')
        .any(|token| {
            token.eq_ignore_ascii_case("hidden")
                || token
                    .as_bytes()
                    .get(..7)
                    .is_some_and(|head| head.eq_ignore_ascii_case(b"hidden="))
        });
    has_hidden_attr || crate::html::contains_display_none(open_tag)
}

/// One music service the player can be signed into.
#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    /// The player's own name for it — `AmazonAlexa`, `TuneIn`.
    pub id: String,
    /// What to call it on screen: "Amazon Music", not `Amazon`.
    pub name: String,
    /// Where signing in happens. A form with a password on it, so this is a
    /// page to open rather than one to draw.
    pub href: String,
}

/// One network share the player is indexing.
#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    /// The checkbox's name, which is the UNC path and what the remove form
    /// wants back.
    pub field: String,
    /// The sentence the player writes for it.
    pub label: String,
}

/// Every music service the player offers to sign into.
///
/// The page is a jQuery Mobile listview of `<li id=Service><a href=…>Name<span
/// class="bs-list-logo">…`. The id is the player's name for the service and the
/// text before the logo is the human one; they differ often enough to matter
/// — `Amazon` is "Amazon Music".
pub fn services(html: &str) -> Vec<Service> {
    let mut out = Vec::new();
    for row in html.split("<li id=").skip(1) {
        let Some(id) = row.split(['>', ' ']).next().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(href) = between(row, "href=\"", "\"") else {
            continue;
        };
        // Everything between the anchor opening and the logo that follows it.
        let after = match row.find('>').map(|at| &row[at + 1..]) {
            Some(after) => after,
            None => continue,
        };
        let name = strip_tags(after.split("<span").next().unwrap_or_default());
        if name.is_empty() {
            continue;
        }
        out.push(Service {
            id: crate::html::unescape(id.trim_matches('"')),
            name,
            href: crate::html::unescape(href),
        });
    }
    out
}

/// The shares the player is indexing, and where to post a change to them.
///
/// One checkbox per share, named for its UNC path, inside a form whose action
/// is where a removal goes. The label is the player's own sentence about it.
pub fn shares(html: &str) -> (Option<String>, Vec<Share>) {
    let action = between(html, "<form id=\"configshareform\"", ">")
        .and_then(|form| between(form, "action=\"", "\""))
        .map(crate::html::unescape);

    let mut out = Vec::new();
    for field in html.split("<input name=\"").skip(1) {
        // Decoded, as the label beside it is. The player escapes the path it
        // writes into the attribute, so a share with `&` in its name arrives
        // as `&amp;`; posted back like that, the name matched no share and
        // nothing was removed.
        let Some(name) = field
            .split('"')
            .next()
            .filter(|n| !n.is_empty())
            .map(crate::html::unescape)
        else {
            continue;
        };
        // Only the checkboxes are shares; the submits carry a value instead.
        if !field
            .split('>')
            .next()
            .unwrap_or_default()
            .contains("checkbox")
        {
            continue;
        }
        let label = between(field, "<label", "</label>")
            .map(|label| strip_tags(label.split_once('>').map(|(_, t)| t).unwrap_or(label)))
            .unwrap_or_default();
        out.push(Share {
            label: if label.is_empty() {
                name.clone()
            } else {
                label
            },
            field: name,
        });
    }
    (action, out)
}

/// The result of an upgrade check, as one line.
///
/// The page is jQuery Mobile with a single `data-role="content"` block holding
/// one paragraph — "No update available." when there is nothing to do.
pub fn upgrade_status(html: &str) -> Option<String> {
    let content = html.split("data-role=\"content\"").nth(1)?;
    let text = between(content, "<p>", "</p>")?;
    let text = strip_tags(text);
    (!text.is_empty()).then_some(text)
}

/// The player's diagnostics, as the label/value pairs it prints.
///
/// Laid out as alternating `ui-block-a` (label) and `ui-block-b` (value)
/// divs — a jQuery Mobile two-column grid.
pub fn diagnostics(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = html;

    while let Some(at) = rest.find("ui-block-a\">") {
        rest = &rest[at + "ui-block-a\">".len()..];
        let Some(label_end) = rest.find("</div>") else {
            break;
        };
        let label = &rest[..label_end];
        rest = &rest[label_end + "</div>".len()..];
        let Some(after) = rest.find("ui-block-b\">") else {
            break;
        };
        rest = &rest[after + "ui-block-b\">".len()..];
        let Some(value_end) = rest.find("</div>") else {
            break;
        };
        let value = &rest[..value_end];
        rest = &rest[value_end + "</div>".len()..];

        let label = strip_tags(label);
        let value = strip_tags(value);
        if !label.is_empty() {
            // The player writes "IP Address:" with the colon; the colon is
            // presentation and belongs to whoever draws the row.
            out.push((label.trim_end_matches(':').to_owned(), value));
        }
    }
    out
}

/// The action the upgrade page offers, when it has one.
///
/// Returned as the player's own href rather than an endpoint of this crate's
/// choosing. Starting a firmware upgrade is the one operation where a guessed
/// URL could leave somebody with a brick, so nothing here is invented: if the
/// page offers a link, it is followed; if it does not, there is nothing to do.
///
/// **Untested.** The player this was written against has no update to install,
/// so its page carries no link to have been read.
pub fn upgrade_action(html: &str) -> Option<(String, String)> {
    let content = html.split("data-role=\"content\"").nth(1)?;
    let anchor = content.split("<a ").nth(1)?;
    let href = crate::html::unescape(between(anchor, "href=\"", "\"")?);
    let label = between(anchor, ">", "</a>")
        .map(strip_tags)
        .unwrap_or_default();

    // A jQuery Mobile page is full of navigation chrome; only a link that says
    // what it does is worth offering as an action.
    (!href.is_empty() && !label.is_empty()).then_some((label, href))
}

fn between<'a>(haystack: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = haystack.find(open)? + open.len();
    let end = haystack[start..].find(close)? + start;
    Some(&haystack[start..end])
}

/// Text with any tags removed and whitespace collapsed. Enough for two pages
/// of plain values; not an HTML parser and not pretending to be one.
pub(crate) fn strip_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut inside = false;
    for c in raw.chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    // Decoded after the tags come off and before the whitespace is collapsed.
    // That order matters for `&nbsp;`: it decodes to U+00A0, which the collapse
    // then folds into an ordinary space — so `Sample&nbsp;rate` reads as two
    // words rather than as the entity, which is what it looked like before.
    crate::html::unescape(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/services?noheader=1` from a real player, trimmed to two of its
    /// twenty-five rows. Note that the id and the name differ — `Amazon` is
    /// "Amazon Music" — which is why both are kept.
    const SERVICES: &str = r#"<ul data-role="listview">
        <li id=AmazonAlexa><a href="/credentials?service=AmazonAlexa&noheader=1&schemaVersion=35" data-transition="slide">Amazon Alexa <span class="bs-list-logo" data-inline="true"><img src="/Sources/images/AmazonAlexaIcon.png" class="bs-list-img"></span></a></li>
        <li id=Amazon><a href="/credentials?service=Amazon&noheader=1&schemaVersion=35" data-transition="slide">Amazon Music <span class="bs-list-logo" data-inline="true"><img src="/Sources/images/AmazonMusicIcon.png" class="bs-list-img"></span></a></li>
    </ul>"#;

    /// `/sharecfg?noheader=1` from a real player with one share mounted. The
    /// checkbox's name is the UNC path, backslashes and all.
    const SHARES: &str = r#"<form id="configshareform" method="POST" action="/findremoveshares?noheader=1" data-ajax="false">
        <fieldset data-role="controlgroup" data-type="vertical">
            <legend>Current music shares:</legend>
            <input name="\\192.168.1.100\media\music" id="checkbox1" type="checkbox" />
            <label for="checkbox1">media\music on 192.168.1.100 (\\192.168.1.100\media\music)</label>
        </fieldset>
        <input type="submit" value="Remove selected shares" name="remove">
        <input type="submit" value="Add shares" name="doaddshares" data-inline="true">
    </form>"#;

    #[test]
    fn reads_the_services_a_player_offers() {
        let found = services(SERVICES);
        assert_eq!(found.len(), 2);

        assert_eq!(found[0].id, "AmazonAlexa");
        assert_eq!(found[0].name, "Amazon Alexa");
        assert_eq!(
            found[0].href,
            "/credentials?service=AmazonAlexa&noheader=1&schemaVersion=35"
        );

        // The player's name for it and the one to show are not the same word.
        assert_eq!(found[1].id, "Amazon");
        assert_eq!(found[1].name, "Amazon Music");
    }

    #[test]
    fn reads_the_shares_a_player_is_indexing() {
        let (action, found) = shares(SHARES);

        assert_eq!(action.as_deref(), Some("/findremoveshares?noheader=1"));
        assert_eq!(found.len(), 1, "the submit buttons are not shares");
        assert_eq!(found[0].field, r"\\192.168.1.100\media\music");
        assert_eq!(
            found[0].label,
            r"media\music on 192.168.1.100 (\\192.168.1.100\media\music)"
        );
    }

    /// `/Info?category=technical` for one FLAC, trimmed of its stylesheet.
    const TECHNICAL: &str = r#"<br><table><head></head>
<tr><td valign="top" colspan="2">File: <small>/var/mnt/media/Prince - 1999.flac</small></td></tr>
<tr><td valign="top">Format:</td><td valign="bottom"><small>FLAC 24/96</small></td></tr>
<tr><td valign="top">Sample&nbsp;rate:</td><td valign="bottom"><small>96000</small></td></tr>
<tr><td valign="top">Channels:</td><td valign="bottom"><small>2</small></td></tr></table>"#;

    /// The attribute is escaped by the player, and has to be read back the way
    /// the label is: the name is what the removal posts, and `%26amp%3B` in it
    /// named no share at all.
    #[test]
    fn a_share_name_is_decoded_like_its_label() {
        let page = r#"<form id="configshareform" method="POST" action="/findremoveshares?noheader=1">
            <input name="\\nas\R&amp;B &#34;live&#34;" id="checkbox1" type="checkbox" />
            <label for="checkbox1">R&amp;B on nas</label>
        </form>"#;
        let (_, found) = shares(page);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].field, r#"\\nas\R&B "live""#);
        assert_eq!(found[0].label, "R&B on nas");
    }

    #[test]
    fn reads_a_track_technical_info() {
        let facts = technical_info(TECHNICAL);
        assert_eq!(facts.len(), 4);
        assert_eq!(facts[0].0, "File");
        assert_eq!(facts[1], ("Format".to_owned(), "FLAC 24/96".to_owned()));
        assert_eq!(facts[3], ("Channels".to_owned(), "2".to_owned()));
        // The player writes this label with a non-breaking space in it. It
        // used to reach the screen as the literal text "Sample&nbsp;rate".
        assert_eq!(facts[2].0, "Sample rate");
    }

    #[test]
    fn a_page_that_changed_shape_finds_nothing_rather_than_erroring() {
        assert!(services("<html><body>Not that page any more</body></html>").is_empty());
        let (action, found) = shares("<html><body></body></html>");
        assert!(action.is_none());
        assert!(found.is_empty());
    }

    /// `/upgrade?noheader=1` from a real player, with nothing to install.
    const UPGRADE: &str = r#"<html><body>
        <div data-role="page" id="upgrade">
            <div data-theme="b" data-role="header"><h1>Check For Upgrade</h1></div>
            <div data-role="content"><p>No update available.</p></div>
            <div data-theme="b" data-role="footer"><h1>Please wait...</h1></div>
        </div></body></html>"#;

    /// `/diagnostics`, with the address and MAC replaced.
    const DIAGNOSTICS: &str = r#"<div class="diags-wrap"><div class="ui-grid-a">
        <div class="ui-block-a">IP Address:</div>
<div class="ui-block-b">192.0.2.155</div>
        <div class="ui-block-a">MAC Address:</div>
<div class="ui-block-b">aa:bb:cc:dd:ee:ff</div>
        <div class="ui-block-a">BluOS Version:</div>
<div class="ui-block-b">4.16.6</div>
        <div class="ui-block-a">Uptime:</div>
<div class="ui-block-b">2133h53m40s</div>
        <div class="ui-block-a">Total Songs:</div>
<div class="ui-block-b">2059</div>
        </div></div>"#;

    #[test]
    fn reads_the_upgrade_answer() {
        assert_eq!(
            upgrade_status(UPGRADE).as_deref(),
            Some("No update available.")
        );
        // The header also holds an <h1>; taking the first <p> after the
        // content marker is what keeps "Check For Upgrade" out of the answer.
        assert!(!upgrade_status(UPGRADE).unwrap().contains("Check For"));
    }

    #[test]
    fn reads_the_diagnostics_table() {
        let pairs = diagnostics(DIAGNOSTICS);
        assert_eq!(pairs.len(), 5);
        assert_eq!(
            pairs[0],
            ("IP Address".to_owned(), "192.0.2.155".to_owned())
        );
        assert_eq!(pairs[2], ("BluOS Version".to_owned(), "4.16.6".to_owned()));
        assert_eq!(pairs[4].1, "2059");
        // The colon is presentation, and belongs to whoever draws the row.
        assert!(pairs.iter().all(|(label, _)| !label.ends_with(':')));
    }

    #[test]
    fn a_page_that_has_changed_yields_nothing_rather_than_rubbish() {
        // Both of these are the player's own hand-written HTML, so a firmware
        // update can move them. Nothing found has to read as nothing found.
        assert_eq!(
            upgrade_status("<html><body>Something else</body></html>"),
            None
        );
        assert_eq!(upgrade_status(""), None);
        assert!(diagnostics("<html>nothing here</html>").is_empty());
        // Truncated mid-table: keep what parsed, drop the rest.
        let cut = DIAGNOSTICS.split("BluOS Version").next().unwrap();
        assert_eq!(diagnostics(cut).len(), 2);
    }

    #[test]
    fn an_upgrade_offers_the_players_own_link_or_nothing() {
        // Nothing to install: no link, so nothing to press.
        assert_eq!(upgrade_action(UPGRADE), None);

        // What a page with an update is expected to look like. The href is the
        // player's own, not one this crate made up.
        let available = r#"<div data-role="page"><div data-role="content">
            <p>Update 4.18.2 available.</p>
            <a href="/upgrade?doit=1" data-role="button">Install</a>
            </div></div>"#;
        assert_eq!(
            upgrade_action(available),
            Some(("Install".to_owned(), "/upgrade?doit=1".to_owned()))
        );
        assert_eq!(
            upgrade_status(available).as_deref(),
            Some("Update 4.18.2 available.")
        );
    }

    #[test]
    fn strips_markup_and_collapses_space() {
        assert_eq!(strip_tags("  a   <b>bold</b>  b\n"), "a bold b");
        assert_eq!(strip_tags("<span/>"), "");
    }

    #[test]
    fn repeated_unclosed_blocks_do_not_amplify_output() {
        // Without advancing past `</div>`, repeating `ui-block-a">` and
        // `ui-block-b">` before a single closing `</div>` re-scanned the same
        // suffix quadratically.
        let mut crafted = String::new();
        for _ in 0..200 {
            crafted.push_str(r#"ui-block-a">A ui-block-b">B "#);
        }
        crafted.push_str("</div></div>");

        let pairs = diagnostics(&crafted);
        let total_bytes: usize = pairs.iter().map(|(k, v)| k.len() + v.len()).sum();
        assert!(
            total_bytes <= crafted.len(),
            "output ({total_bytes} bytes) must remain bounded by input ({} bytes)",
            crafted.len()
        );
    }

    #[test]
    fn message_prefers_visible_error_and_ignores_hidden_blocks() {
        let prompt_only = r#"
            <div class="bs-header-text">Login to your Qobuz account.</div>
            <div class="bs-error" hidden>Old error</div>
        "#;
        assert_eq!(message(prompt_only), "Login to your Qobuz account.");

        let with_error = r#"
            <div class="bs-header-text">Login to your Qobuz account.</div>
            <div class="bs-error">Invalid username or password</div>
        "#;
        assert_eq!(message(with_error), "Invalid username or password");

        let hidden_before_class = r#"
            <div hidden class="bs-error">Hidden error</div>
            <div class="bs-header-text">Login to your TIDAL account.</div>
        "#;
        assert_eq!(message(hidden_before_class), "Login to your TIDAL account.");

        let hidden_by_style = r#"
            <div class="bs-error" style="DISPLAY : NONE">Styled hidden</div>
            <div class="bs-header-text">Sign in</div>
        "#;
        assert_eq!(message(hidden_by_style), "Sign in");
    }

    #[test]
    fn visible_block_stays_linear_on_repeated_unclosed_markers() {
        let unclosed = r#"<div class="bs-error" "#.repeat(10_000);
        assert_eq!(message(&unclosed), "");

        let mut single_huge_hidden_tag = String::from("<div ");
        for _ in 0..5_000 {
            single_huge_hidden_tag.push_str(r#"class="bs-error" "#);
        }
        single_huge_hidden_tag
            .push_str(r#"style="display: none">Hidden</div><div class="bs-error">Shown</div>"#);
        assert_eq!(message(&single_huge_hidden_tag), "Shown");
    }

    #[test]
    fn services_shares_and_upgrade_links_decode_html_entities() {
        let svc_html = r#"<li id="Qobuz&amp;Co"><a href="/credentials?service=Qobuz&amp;noheader=1&amp;schemaVersion=35">Qobuz <span class="bs-list-logo"></span></a></li>"#;
        let svcs = services(svc_html);
        assert_eq!(svcs.len(), 1);
        assert_eq!(svcs[0].id, "Qobuz&Co");
        assert_eq!(
            svcs[0].href,
            "/credentials?service=Qobuz&noheader=1&schemaVersion=35"
        );

        let share_html =
            r#"<form id="configshareform" action="/findremoveshares?noheader=1&amp;v=2"></form>"#;
        let (action, _) = shares(share_html);
        assert_eq!(action.as_deref(), Some("/findremoveshares?noheader=1&v=2"));

        let upg_html =
            r#"<div data-role="content"><a href="/upgrade?doit=1&amp;v=2">Install</a></div>"#;
        assert_eq!(
            upgrade_action(upg_html),
            Some(("Install".to_owned(), "/upgrade?doit=1&v=2".to_owned()))
        );
    }
}
