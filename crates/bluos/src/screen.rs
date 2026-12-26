//! The server-driven screens.
//!
//! The controller does not know what a music service's menus look like, and it
//! does not need to: the player describes each screen as XML and the client
//! renders it. `/ui/Configuration` lists the screens that exist, every
//! `browse` action names the next document to fetch, and browsing anything —
//! the library, TuneIn, a service released next year — is the same loop.
//!
//! ```text
//! GET /ui/Configuration          → home, sources, favourites, search, queue…
//! GET /ui/Sources                → a <screen> of rows and items
//!     item → action browse       → /ui/BrowseObjects?service=Airable&…
//! GET /ui/BrowseObjects?…        → another <screen>
//! ```
//!
//! The vocabulary is closed and small — around twenty-five elements and nine
//! action types — so this is a `match`, not a general-purpose document
//! renderer. That is what makes the whole thing tractable in a toolkit with no
//! runtime widget tree.
//!
//! Parsed by hand with a pull parser rather than by `serde`, because the
//! children are heterogeneous: a row holds any of eight different kinds of
//! item, and each of those holds actions, buttons and match rules.

use std::collections::BTreeMap;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::error::{Error, Result};
use crate::xml::{attributes, entity as resolve_entity, flag, local_name};

/// One screen, as the player describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Screen {
    /// Heading for the screen. Some documents use `navigationTitle` instead,
    /// which [`Screen::heading`] folds together.
    pub title: Option<String>,
    pub navigation_title: Option<String>,
    pub navigation_icon: Option<String>,
    pub id: Option<String>,
    /// Second line, on the documents that have one — a context menu names the
    /// track it was opened on.
    pub subtitle: Option<String>,
    /// Artwork for the thing the screen is about.
    pub image: Option<String>,
    /// Whether this arrived as a `<contextMenu>` rather than a `<screen>`.
    /// Same vocabulary either way; only the framing differs.
    pub is_context_menu: bool,
    /// Which service this screen belongs to, where it belongs to one.
    pub service: Option<String>,
    /// Redraw when the selected player changes.
    pub refresh_on_player_change: bool,
    /// Redraw when a `/Status` field takes a given value: `(key, value)`.
    /// The player is telling the client what to watch, so a client does not
    /// have to guess when a screen has gone stale.
    pub refresh_on: Vec<(String, String)>,
    /// Screen-level actions, shown by the official app in a menu.
    pub menu_actions: Vec<MenuAction>,
    /// The row of buttons a document puts under everything else. The play queue
    /// is the one that has them: Save, Edit, Clear, and — to a client that says
    /// it understands a new enough schema — Queue Builder Mode.
    pub buttons: Vec<Button>,
    /// Present only on the play queue, and the way to tell it from a browse
    /// screen. Its own struct rather than four more fields here, because paging
    /// is the queue's business and no other screen has any.
    pub queue: Option<QueuePage>,
    /// The player's own "you are in a mode" bar, served on every screen for as
    /// long as the mode lasts.
    pub mode_indicator: Option<ModeIndicator>,
    /// List/grid style switcher when the screen offers one (`<styleSelector>`).
    pub style_selector: Option<StyleSelector>,
    /// Screen expiry policy (`<expiry seconds="..." onExpiry="..."/>`).
    pub expiry: Option<Expiry>,
    /// What a screen about one thing says about it. An album's page opens with
    /// its cover, who made it, when, and what can be done with the whole of it.
    pub header: Option<Header>,
    /// Where the rest of a long list is.
    ///
    /// A library's Artists page answers thirty names of four hundred and
    /// forty-eight and hands over the request for the next thirty. Without
    /// following it there is no way to reach the four hundred and eighteen.
    pub next: Option<String>,
    /// Where each letter begins, when the player has said.
    ///
    /// A long list arrives with an `<index>` — `#`, then A to Z, then whatever
    /// else the collection contains — each naming the offset it starts at. It
    /// is what makes four hundred artists navigable without scrolling through
    /// them, and the offsets are the player's own: it knows the whole list and
    /// the client only ever holds a window on it.
    pub index: Vec<Jump>,
    /// Where this page starts and how long the whole list is, when the list
    /// says so: `<list offset="30" total="448">`.
    ///
    /// Some lists count instead of pointing. A library's Songs answers
    /// `total="2062"` and **no `<nextLink>` at all**, and expects the client to
    /// ask for the next page by number. See [`continuation`].
    ///
    /// Both describe one section, not the screen: the one [`Screen::paged`]
    /// returns. A Songs page can put its sort options above the thirty songs,
    /// and those three are no part of the count.
    pub offset: Option<u32>,
    pub total: Option<u32>,
    pub sections: Vec<Section>,
}

impl Screen {
    /// The best available heading.
    pub fn heading(&self) -> Option<&str> {
        self.title.as_deref().or(self.navigation_title.as_deref())
    }

    /// Every item on the screen, in order, ignoring which section it came
    /// from. Convenient for a flat list view.
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.sections.iter().flat_map(|s| s.items.iter())
    }

    pub fn is_empty(&self) -> bool {
        self.sections.iter().all(|s| s.items.is_empty())
    }

    /// The section `offset` and `total` count, when the player gave them.
    pub fn paged(&self) -> Option<&Section> {
        self.sections.iter().rev().find(|s| s.paged)
    }

    /// Which section the rest of a long list belongs in: the one the count
    /// describes, or — for a list that only points and says nothing of its
    /// length — the last, which is where such a list has always been kept.
    ///
    /// An index rather than a reference so a caller can both measure what
    /// comes before it and change it.
    pub fn window(&self) -> Option<usize> {
        self.sections
            .iter()
            .rposition(|s| s.paged)
            .or_else(|| self.sections.len().checked_sub(1))
    }

    /// How many of the screen's items stand at or above the window, counted
    /// flat and in screen order.
    ///
    /// Where the next page's rows will land, since a page is grafted into the
    /// window's own section: everything after that section — a shelf under a
    /// list — keeps its place behind the new rows rather than being pushed
    /// down by them. A caller measuring the screen instead lands short by
    /// whatever follows the list, and a walk skipping that many items misses
    /// the first rows that just arrived.
    ///
    /// Named rather than spelled out where it is needed because it is the one
    /// number that ties a page to the rows it brought, and the two halves —
    /// this and [`Screen::window`] — have to agree on which section that is.
    pub fn window_end(&self) -> usize {
        self.window().map_or(0, |at| {
            self.sections[..=at]
                .iter()
                .map(|section| section.items.len())
                .sum()
        })
    }

    /// Take a page's rows out of it, to be put onto the screen it continues.
    ///
    /// Only the counted section's where there is one. A page asked for by
    /// number is the whole screen again, sort options and all, and grafting
    /// every row of it would repeat those options between every page of songs.
    pub fn take_page(&mut self) -> Vec<Item> {
        match self.sections.iter().rposition(|s| s.paged) {
            Some(at) => std::mem::take(&mut self.sections[at].items),
            None => self
                .sections
                .iter_mut()
                .flat_map(|section| std::mem::take(&mut section.items))
                .collect(),
        }
    }

    /// Whether this screen has gone stale.
    ///
    /// `refreshOnStatusChange` records what a field held when the screen was
    /// built. The player is not asking to be polled — it is saying "this
    /// drawing is only valid while `sid` is still 8", so the screen wants
    /// re-fetching once that stops being true.
    pub fn is_stale(&self, status: &crate::Status) -> bool {
        // A key the status cannot answer for — one [`crate::Status::field`]
        // does not model, or one the player left out — is "cannot tell", not
        // "changed". Reading it as changed made the screen permanently stale:
        // no reply could ever satisfy the comparison, so every status tick
        // spawned another refetch of the same screen, once a second, for as
        // long as it stayed open. `is_playing` on the same field already takes
        // the cautious reading; this now matches it.
        self.refresh_on
            .iter()
            .any(|(key, value)| status.field(key).is_some_and(|actual| *actual != **value))
    }
}

/// How a group of items wants to be laid out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SectionKind {
    /// A plain vertical list.
    #[default]
    List,
    /// A shelf. `scrollable` means it runs off the side of the screen.
    Row,
    /// A picker — "Select Service" — where choosing an entry replaces the
    /// screen rather than pushing a new one.
    SelectorMenu,
    /// A sort dropdown/picker (`<sortMenu>`).
    SortMenu,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    pub kind: SectionKind,
    pub id: Option<String>,
    pub title: Option<String>,
    /// Only meaningful on a row.
    pub scrollable: bool,
    /// The player pinning this section where it is. The home screen marks its
    /// teaser row so, and a client offering to reorder the screen has to leave
    /// that one alone.
    pub no_reorder: bool,
    /// On a selector menu, whether picking replaces the current screen.
    pub replace_screen: bool,
    pub menu_actions: Vec<MenuAction>,
    pub buttons: Vec<Button>,
    /// What the section itself leads to, where it leads anywhere.
    ///
    /// A library's front page is nine of these: `<row title="Artists">` with an
    /// action and nothing inside it. The player is describing a heading that is
    /// also a way in, and the official controller draws those as plain rows
    /// with a chevron rather than as empty shelves.
    pub action: Option<Action>,
    /// Whether this is the list the screen's `offset` and `total` are about.
    ///
    /// Set on the section whose `<list>` carried them, and on only one: where
    /// two lists both say, the last is the one kept, as it is for the numbers
    /// themselves.
    pub paged: bool,
    pub items: Vec<Item>,
}

/// What kind of thing an item is. Mostly a presentation hint: they all carry
/// the same fields and behave the same way when activated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ItemKind {
    #[default]
    Item,
    /// An entry on the Sources screen.
    Source,
    /// A physical input.
    Input,
    /// A music service.
    Service,
    /// A promotional card.
    Teaser,
    /// A cover tile.
    Thumbnail,
    /// Explanatory text where a list would otherwise be empty.
    InfoPanel,
    /// A search box, not a row to click.
    Search,
    Footer,
    /// "Customise" affordance at the end of a screen.
    Customise,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {
    pub kind: ItemKind,
    pub title: Option<String>,
    /// Some documents label with `text` rather than `title`; see
    /// [`Item::label`].
    pub text: Option<String>,
    pub subtitle: Option<String>,
    pub subsubtitle: Option<String>,
    pub body: Option<String>,
    pub icon: Option<String>,
    pub image: Option<String>,
    pub duration: Option<String>,
    pub quality: Option<String>,
    pub service: Option<String>,
    /// `Album`, `Song`, `Artist`, and so on.
    pub object_type: Option<String>,
    pub selected: bool,
    /// What happens when it is activated.
    pub action: Option<Action>,
    /// Present where activating and playing are different gestures — a tile
    /// that opens an album but has a play button on it.
    pub play_action: Option<Action>,
    /// The long-press or right-click menu, fetched on demand.
    pub context_menu: Option<Action>,
    pub buttons: Vec<Button>,
    /// `(status key, value)`: this item is the one playing when `/Status` has
    /// that field set to that value. The player is telling the client how to
    /// decide, instead of the client inferring it.
    pub now_playing_match: Option<(String, String)>,
    /// Anything not modeled above, kept rather than discarded so a client can
    /// still pass it back.
    pub extra: BTreeMap<String, String>,
}

impl Item {
    /// The label to draw.
    pub fn label(&self) -> Option<&str> {
        self.title.as_deref().or(self.text.as_deref())
    }

    /// Whether activating this item does anything at all. Screens do contain
    /// inert rows — the library browse screen lists the physical inputs
    /// without actions on them.
    pub fn is_actionable(&self) -> bool {
        self.action.is_some() || self.play_action.is_some()
    }

    /// Whether the player presents this item as one of the things its library
    /// and services hold — a song, an album, an artist, a station, a playlist —
    /// rather than as an entry in one of its own menus or a thing to do.
    ///
    /// Nothing in an item's title can say which. "Shuffle" is the button at
    /// the top of an album's page and also a song somebody wrote; "Radio" is a
    /// service and also the name of a record. What can is everything the
    /// player attaches to a thing and, in every document captured here, never
    /// to a menu entry: the kind of object it names, its place on a record,
    /// how long it plays, how it is encoded, a play button beside the way in,
    /// and a menu of what can be done with it. Any one of those is the player
    /// saying the row is something rather than somewhere. An album's tracks
    /// carry their number and their format, which is what its page draws
    /// beside each of them, and a row of the play queue carries its length,
    /// its format and its menu.
    ///
    /// Not every thing carries one. An artist on a library's Artists page
    /// comes with a menu or without one, and no genre row has been captured to
    /// say what a genre carries. This answers `false` for a row with none of
    /// the marks, whatever the row is.
    ///
    /// Only an `<item>`, a cover tile or a teaser can be one. A `<source>`, an
    /// `<input>` or a `<service>` is the player naming the row as a place to
    /// browse or a way to make sound, whatever else it carries.
    ///
    /// What a row does is deliberately not part of the answer, and neither is
    /// whether it can be the one playing. An input starts playing when it is
    /// pressed and says when it is the one playing, exactly as a track does,
    /// and "Play now" in a menu plays too. None of that says what the row is.
    pub fn is_object(&self) -> bool {
        // An attribute written empty says nothing, and is read as absent.
        let says = |value: Option<&String>| value.is_some_and(|value| !value.is_empty());

        matches!(
            self.kind,
            ItemKind::Item | ItemKind::Thumbnail | ItemKind::Teaser
        ) && (says(self.object_type.as_ref())
            || says(self.extra.get("track"))
            || says(self.duration.as_ref())
            || says(self.quality.as_ref())
            || self.play_action.is_some()
            || self.context_menu.is_some())
    }

    /// Placeholder text for a search box — "Search..." — as distinct from its
    /// label, which is what [`Item::label`] returns.
    pub fn prompt(&self) -> Option<&str> {
        self.extra.get("prompt").map(String::as_str)
    }

    /// Where a search box wants the user's text: the player names the query
    /// parameter rather than fixing one.
    pub fn search_parameter(&self) -> Option<&str> {
        if self.kind != ItemKind::Search {
            return None;
        }
        self.extra.get("parameterName").map(String::as_str)
    }

    /// The path to fetch to search for `query`.
    ///
    /// Returns `None` for anything that is not a search box, or for one the
    /// player described without enough to act on.
    pub fn search_url(&self, query: &str) -> Option<String> {
        let parameter = self.search_parameter()?;
        let raw_uri = self.action.as_ref()?.uri.as_deref()?;
        let uri = raw_uri.split('#').next().unwrap_or(raw_uri);
        let separator = if uri.contains('?') { '&' } else { '?' };
        let encoded = utf8_percent_encode(query, QUERY_VALUE);
        Some(format!("{uri}{separator}{parameter}={encoded}"))
    }

    /// Whether `status` says this is the item currently playing.
    pub fn is_playing(&self, status: &crate::Status) -> bool {
        let Some((key, value)) = &self.now_playing_match else {
            return false;
        };
        status.field(key).is_some_and(|actual| *actual == **value)
    }
}

/// What an action does. The ten the player emits, plus a catch-all so an
/// unknown type is inert rather than fatal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActionKind {
    /// Fetch `uri`; the result is another screen.
    Browse,
    /// Fetch `uri`; the result is a context menu.
    ContextBrowse,
    /// Send `uri` to the player as a command. Nothing to render.
    PlayerLink,
    /// Navigate within the client. Not an HTTP path — see
    /// [`Action::deep_link_target`].
    DeepLink,
    /// Open in a browser. Usually Lenbrook's cloud control panel.
    Webpage,
    /// A player settings page, also a web page.
    Setting,
    /// Add to the queue or to a playlist.
    Add,
    /// Reorder the queue.
    Reorder,
    /// A player-link the player wants confirmed before it is sent. `title`
    /// carries the question to ask.
    Confirmation,
    /// Server-driven input form (`type="form"` with `<input>` children),
    /// submitted as GET query parameters to `uri`.
    Form,
    /// External companion app / install URL (`type="app-link"`).
    AppLink,
    #[default]
    Unknown,
}

/// One field inside an SDUI `<action type="form">`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormInput {
    pub name: String,
    pub label: Option<String>,
    pub value: Option<String>,
    /// `text`, `password`, `email`, `number`, `url`, etc.
    pub kind: Option<String>,
}

/// List/grid presentation toggle (`<styleSelector>`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StyleSelector {
    pub text: Option<String>,
    /// Typically `"list"` or `"grid"`.
    pub kind: Option<String>,
    pub action: Option<Action>,
}

/// What to do when a screen's `<expiry>` elapses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExpiryAction {
    #[default]
    Refresh,
    RefreshWhileVisible,
    Invalidate,
}

/// Screen lifetime metadata from `<expiry seconds="..." onExpiry="..."/>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Expiry {
    pub seconds: u64,
    pub on_expiry: ExpiryAction,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Action {
    pub kind: ActionKind,
    /// The path to fetch or send. Already unescaped.
    pub uri: Option<String>,
    pub href: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    /// What the player says will come back: `screen`, `contextMenu`, `queue`…
    pub result_type: Option<String>,
    pub service: Option<String>,
    /// Desktop app URI for `type="app-link"`.
    pub desktop_app: Option<String>,
    /// Fallback install URL for `type="app-link"`.
    pub desktop_install: Option<String>,
    /// Form fields carried by `type="form"`.
    pub inputs: Vec<FormInput>,
    /// Re-read the current screen once this has been sent.
    pub refresh_screen: bool,
    /// Close the current screen once this has been sent.
    pub close_screen: bool,
    /// What to tell the user once it has been sent — "Added to favourites".
    /// The player supplies the wording, so a client need not invent any.
    pub notification: Option<String>,
    pub extra: BTreeMap<String, String>,
}

impl Action {
    /// Build a GET URI for an SDUI `type="form"` action with percent-encoded
    /// query parameters appended to `self.uri`.
    pub fn build_form_uri(&self, values: &[(String, String)]) -> Option<String> {
        let raw = self.uri.as_deref().filter(|u| !u.is_empty())?;
        let base = raw.split('#').next().unwrap_or(raw);
        let mut out = base.to_owned();
        let mut sep = if out.contains('?') { '&' } else { '?' };
        for (name, value) in values {
            if name.is_empty() {
                continue;
            }
            out.push(sep);
            sep = '&';
            out.push_str(&utf8_percent_encode(name, QUERY_VALUE).to_string());
            out.push('=');
            out.push_str(&utf8_percent_encode(value, QUERY_VALUE).to_string());
        }
        Some(out)
    }
    /// A deep link's target, with the leading marker stripped.
    ///
    /// These are the official app's own routes — `/settings`, `/edit-queue`,
    /// `/music-service/LocalMusic` — and not paths on the player. A client has
    /// to decide for itself what each means.
    pub fn deep_link_target(&self) -> Option<&str> {
        if self.kind != ActionKind::DeepLink {
            return None;
        }
        self.uri.as_deref()
    }

    /// Whether following this means fetching another document to render.
    pub fn is_navigational(&self) -> bool {
        matches!(self.kind, ActionKind::Browse | ActionKind::ContextBrowse)
    }

    /// Whether following this leads to a menu of categories rather than to
    /// things to play.
    ///
    /// The player says so in the request it hands over: a browse into a
    /// service's own menu carries `type=BrowseMenu`, where a browse into its
    /// content carries the kind of object instead — `type=Artist` on a search
    /// screen's Artists row. It is worth telling apart because the picture on a
    /// menu row is the service's branding for a category, and the picture on a
    /// content row is the thing itself.
    pub fn is_browse_menu(&self) -> bool {
        self.uri
            .as_deref()
            .is_some_and(|uri| uri.contains("type=BrowseMenu"))
    }
}

/// What the `<queue>` root says about itself.
///
/// `/ui/Queue` is a window onto the queue rather than the whole of it: `offset`
/// is where this document starts and `total` is how many tracks there are
/// altogether.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueuePage {
    pub offset: u32,
    pub total: u32,
    /// The queue has been changed away from the playlist that filled it, which
    /// is the only thing that makes saving it worth offering.
    pub modified: bool,
    /// The playlist it was filled from, when it came from one.
    pub name: Option<String>,
}

/// The block at the top of a screen that is about one thing.
///
/// An album, an artist, a playlist: the player sends the artwork, the three
/// lines it wants shown, and the buttons for acting on the whole of it — "Play
/// all" and "Shuffle" on an album.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Header {
    pub image: Option<String>,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    /// The third line: "1982 • 1 Tracks".
    pub subsubtitle: Option<String>,
    pub buttons: Vec<Button>,
}

/// A bar the player puts on every screen while a mode is on.
///
/// Queue Builder Mode is the one that uses it. What matters is that the way out
/// arrives with it: the buttons here carry the action that leaves the mode, so a
/// client never has to guess the request that turns it off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModeIndicator {
    pub text: Option<String>,
    pub icon: Option<String>,
    pub buttons: Vec<Button>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Button {
    pub text: Option<String>,
    pub icon: Option<String>,
    /// The player's own recommendation of which button matters right now.
    pub highlight: bool,
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MenuAction {
    pub text: Option<String>,
    /// `settings`, `add`, and so on — a hint at which icon to use.
    pub kind: Option<String>,
    pub action: Option<Action>,
}

/// Everything that would otherwise be read as query-string structure, plus the
/// characters a URL cannot carry raw. Deliberately narrow: over-encoding a
/// search term works but makes the request unreadable when it needs debugging.
const QUERY_VALUE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'\\')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Where the parser currently is, so that a nested `<action>` can be attached
/// to whatever opened it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Screen,
    Section,
    /// A `<list>` inside a `<row>`, which groups but does not start a section.
    NestedList,
    Item,
    MenuAction,
    Button,
    Action,
    /// The alphabet down the side of a long list. Its children look exactly
    /// like content and are not.
    Index,
    /// The block at the top of a screen about one thing, which has buttons.
    Header,
    /// The mode bar, which also has buttons. A context of its own rather than
    /// `Other` so a button closing after it can be told from one closing
    /// inside it — the field stays `Some` for the rest of the document either
    /// way, and ownership has to follow what is open, not what has been seen.
    ModeIndicator,
    /// `<styleSelector>` element holding a single `<action>`.
    StyleSelector,
    /// The request for the next page of a long list, whose text is the uri.
    NextLink,
    /// Anything unrecognized, so its end tag pops the right thing.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionOwner {
    Button,
    MenuAction,
    StyleSelector,
    ItemAction,
    ItemPlayAction,
    ItemContextMenu,
    SectionAction,
    Discard,
}

/// Read a `<screen>` document.
pub fn parse(xml: &str) -> Result<Screen> {
    parse_with_limits(xml, ParseLimits::DEFAULT)
}

#[derive(Clone, Copy)]
struct ParseLimits {
    items: usize,
    sections: usize,
    buttons: usize,
    index: usize,
    menu_actions: usize,
    refresh_on: usize,
}

impl ParseLimits {
    /// Parse-time element ceilings for a single `<screen>` document.
    ///
    /// The transport caps raw XML at 4 MiB, which still fits hundreds of thousands
    /// of empty `<item/>` elements (~7 bytes each). Refusing pathological counts
    /// here bounds memory for every caller of [`parse`], not just the GUI.
    const DEFAULT: Self = Self {
        items: 50_000,
        sections: 5_000,
        buttons: 512,
        index: 5_000,
        menu_actions: 512,
        refresh_on: 256,
    };
}

fn parse_with_limits(xml: &str, limits: ParseLimits) -> Result<Screen> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut stack: Vec<Ctx> = Vec::new();
    let mut screen = Screen::default();
    let mut section: Option<Section> = None;
    let mut item: Option<Item> = None;
    let mut menu_action: Option<MenuAction> = None;
    let mut button: Option<Button> = None;
    let mut pending_action: Option<(ActionOwner, Action)> = None;
    let mut seen_screen = false;
    // How many of `screen.sections` are known to have `paged` clear.
    let mut unpaged = 0;
    let mut counts = ParseCounts::default();

    loop {
        match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                start(
                    name,
                    &e,
                    &mut stack,
                    &mut screen,
                    &mut section,
                    &mut item,
                    &mut menu_action,
                    &mut button,
                    &mut pending_action,
                    &mut seen_screen,
                    &mut unpaged,
                    &mut counts,
                    limits,
                )?;
            }
            Ok(Event::Empty(e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                start(
                    name,
                    &e,
                    &mut stack,
                    &mut screen,
                    &mut section,
                    &mut item,
                    &mut menu_action,
                    &mut button,
                    &mut pending_action,
                    &mut seen_screen,
                    &mut unpaged,
                    &mut counts,
                    limits,
                )?;
                end(
                    name,
                    &mut stack,
                    &mut screen,
                    &mut section,
                    &mut item,
                    &mut menu_action,
                    &mut button,
                    &mut pending_action,
                );
            }
            Ok(Event::End(e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                end(
                    name,
                    &mut stack,
                    &mut screen,
                    &mut section,
                    &mut item,
                    &mut menu_action,
                    &mut button,
                    &mut pending_action,
                );
            }
            // The only element whose text matters: the request for the next
            // page of a long list is written between its tags rather than as
            // an attribute.
            Ok(Event::Text(text)) if stack.last() == Some(&Ctx::NextLink) => {
                if let Some(next) = screen.next.as_mut() {
                    next.push_str(&text);
                }
            }

            // An entity arrives as an event of its own, so a continuation's
            // `&amp;` would otherwise fall out from between its parameters and
            // leave a request the player cannot read.
            Ok(Event::GeneralRef(entity)) if stack.last() == Some(&Ctx::NextLink) => {
                if let Some(next) = screen.next.as_mut() {
                    next.push_str(&resolve_entity(&entity));
                }
            }
            Ok(_) => {}
            Err(e) => return Err(Error::Screen(format!("malformed XML: {e}"))),
        }
    }

    // Trimmed once at the end rather than per fragment, for the same reason.
    if let Some(next) = screen.next.as_mut() {
        let trimmed = next.trim().to_owned();
        screen.next = (!trimmed.is_empty()).then_some(trimmed);
    }

    if !seen_screen {
        return Err(Error::Screen(
            "no <screen>, <contextMenu> or <queue> element".into(),
        ));
    }
    if !stack.is_empty() {
        return Err(Error::Screen(
            "truncated XML: unclosed element at EOF".into(),
        ));
    }

    // A document whose items sit straight under <screen> still needs somewhere
    // to keep them.
    if let Some(section) = section.take()
        && !section.items.is_empty()
    {
        if screen.sections.len() >= limits.sections {
            return Err(Error::Screen(format!(
                "screen has more than {} sections",
                limits.sections
            )));
        }
        screen.sections.push(section);
    }
    Ok(screen)
}

/// The deepest a screen may nest. The players write about six levels; this is
/// far past that, and refusing past it keeps a hostile document from making
/// the stack, which several tags search, as long as the document.
const MAX_DEPTH: usize = 64;

#[derive(Default)]
struct ParseCounts {
    items: usize,
    sections: usize,
    buttons: usize,
    menu_actions: usize,
}

const ITEM_ELEMENTS: &[(&str, ItemKind)] = &[
    ("item", ItemKind::Item),
    ("source", ItemKind::Source),
    ("input", ItemKind::Input),
    ("service", ItemKind::Service),
    ("teaser", ItemKind::Teaser),
    ("largeThumbnail", ItemKind::Thumbnail),
    ("smallThumbnail", ItemKind::Thumbnail),
    ("infoPanel", ItemKind::InfoPanel),
    ("search", ItemKind::Search),
    ("footer", ItemKind::Footer),
    ("customiseScreen", ItemKind::Customise),
];

#[allow(clippy::too_many_arguments)]
fn start(
    name: &str,
    e: &BytesStart<'_>,
    stack: &mut Vec<Ctx>,
    screen: &mut Screen,
    section: &mut Option<Section>,
    item: &mut Option<Item>,
    menu_action: &mut Option<MenuAction>,
    button: &mut Option<Button>,
    pending_action: &mut Option<(ActionOwner, Action)>,
    seen_screen: &mut bool,
    unpaged: &mut usize,
    counts: &mut ParseCounts,
    limits: ParseLimits,
) -> Result<()> {
    // Real screens nest half a dozen deep. Without a ceiling a document can
    // open hundreds of thousands of elements the parser does not model, and
    // every row after them asks the whole stack whether a section is open.
    if stack.len() >= MAX_DEPTH {
        return Err(Error::Screen(format!(
            "screen nested more than {MAX_DEPTH} deep"
        )));
    }

    match name {
        // `contextMenu` is two different things depending on where it sits: a
        // root element when a whole document is a menu, and an action on an
        // item when a row has one to open. Only position tells them apart.
        // `queue` is the third root the player serves. Everything inside it is
        // ordinary screen furniture — items with actions, context menus and
        // now-playing matches, and a row of buttons — so it parses as a screen
        // and only its own attributes need lifting.
        "screen" | "contextMenu" | "queue" if stack.is_empty() => {
            let mut a = attributes(e);
            *seen_screen = true;
            screen.is_context_menu = name == "contextMenu";
            if name == "queue" {
                screen.queue = Some(QueuePage {
                    offset: a.remove("offset").and_then(|v| v.parse().ok()).unwrap_or(0),
                    total: a.remove("total").and_then(|v| v.parse().ok()).unwrap_or(0),
                    // The queue differs from the playlist that filled it. The
                    // player acts on this itself, putting `highlight` on the
                    // Save button rather than leaving a client to work out when
                    // saving is worth offering.
                    modified: flag(a.remove("modified")),
                    name: a.remove("name"),
                });
            }
            screen.subtitle = a.remove("subTitle");
            screen.image = a.remove("image");
            // A screen uses `screenTitle`; a context menu uses `title`.
            screen.title = a.remove("screenTitle").or_else(|| a.remove("title"));
            screen.navigation_title = a.remove("navigationTitle");
            screen.navigation_icon = a.remove("navigationIcon");
            screen.id = a.remove("id");
            screen.service = a.remove("service");
            screen.refresh_on_player_change = flag(a.remove("refreshOnPlayerChange"));
            stack.push(Ctx::Screen);
        }

        // The bar that says a mode is on. Parsed mainly so its buttons do not
        // end up in the document's own button row — they close with no item and
        // no section open, which is where the queue's Save and Clear live.
        "modeIndicator" => {
            let mut a = attributes(e);
            screen.mode_indicator = Some(ModeIndicator {
                text: a.remove("text"),
                icon: a.remove("icon"),
                buttons: Vec::new(),
            });
            stack.push(Ctx::ModeIndicator);
        }

        "styleSelector" => {
            let mut a = attributes(e);
            screen.style_selector = Some(StyleSelector {
                text: a.remove("text"),
                kind: a.remove("type"),
                action: None,
            });
            stack.push(Ctx::StyleSelector);
        }

        "expiry" => {
            /// Upper bound on `<expiry seconds>` (30 days) so a hostile or
            /// corrupted attribute cannot overflow `Instant` arithmetic.
            const MAX_EXPIRY_SECONDS: u64 = 86_400 * 30;
            let mut a = attributes(e);
            if let Some(seconds) = a
                .remove("seconds")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&s| s > 0)
            {
                let on_expiry = match a.remove("onExpiry").as_deref() {
                    Some("refreshWhileVisible") => ExpiryAction::RefreshWhileVisible,
                    Some("invalidate") => ExpiryAction::Invalidate,
                    _ => ExpiryAction::Refresh,
                };
                screen.expiry = Some(Expiry {
                    seconds: seconds.min(MAX_EXPIRY_SECONDS),
                    on_expiry,
                });
            }
            stack.push(Ctx::Other);
        }

        "refreshOnStatusChange" => {
            if screen.refresh_on.len() >= limits.refresh_on {
                return Err(Error::Screen(format!(
                    "screen has more than {} refresh triggers",
                    limits.refresh_on
                )));
            }
            let mut a = attributes(e);
            if let (Some(key), Some(value)) = (a.remove("key"), a.remove("value")) {
                screen.refresh_on.push((key, value));
            }
            stack.push(Ctx::Other);
        }

        // A jump index: `<index><item key="A" offset="6" length="22"/>…`, which
        // a library's Artists page puts at the top of four hundred names. Its
        // items carry no title and no action — they are somewhere to scroll to,
        // not something to open — so drawing them gave a screenful of blank
        // rows before the first artist.
        "index" => {
            stack.push(Ctx::Index);
        }

        "nextLink" => {
            screen.next = Some(String::new());
            stack.push(Ctx::NextLink);
        }

        "header" => {
            let mut a = attributes(e);
            screen.header = Some(Header {
                image: a.remove("image"),
                title: a.remove("title"),
                subtitle: a.remove("subTitle"),
                subsubtitle: a.remove("subSubTitle"),
                buttons: Vec::new(),
            });
            stack.push(Ctx::Header);
        }

        "row" | "selectorMenu" | "sortMenu" => {
            close_loose(stack, screen, section, counts, limits)?;
            if counts.sections >= limits.sections {
                return Err(Error::Screen(format!(
                    "screen has more than {} sections",
                    limits.sections
                )));
            }
            counts.sections += 1;
            let mut a = attributes(e);
            let kind = match name {
                "row" => SectionKind::Row,
                "sortMenu" => SectionKind::SortMenu,
                _ => SectionKind::SelectorMenu,
            };
            let replace_raw = a.remove("replaceScreen");
            let replace_screen = if name == "sortMenu" {
                replace_raw
                    .as_deref()
                    .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            } else {
                flag(replace_raw)
            };
            *section = Some(Section {
                kind,
                id: a.remove("id"),
                title: a
                    .remove("title")
                    .or_else(|| a.remove("menuTitle"))
                    .or_else(|| a.remove("text")),
                scrollable: flag(a.remove("scrollable")),
                no_reorder: flag(a.remove("noReorder")),
                replace_screen,
                ..Default::default()
            });
            stack.push(Ctx::Section);
        }

        // A <list> is a section on its own, but only when it is not already
        // inside a row that is grouping it.
        //
        // It is also a document in its own right. The continuation of a grouped
        // list — a library's Artists, four hundred names behind an alphabet —
        // answers `<list offset="30" total="448">` with no `<screen>` around
        // it, and rejecting that meant such a list could not be paged at all:
        // thirty of four hundred and forty-eight, and a cursor pointing at a
        // page nothing would read.
        "list" => {
            let mut a = attributes(e);
            if stack.is_empty() {
                *seen_screen = true;
            }
            // Kept whichever level the list is at: a grouped list is the root
            // of its own document, and a plain one sits inside a <screen>.
            let offset: Option<u32> = a.remove("offset").and_then(|v| v.parse().ok());
            let total: Option<u32> = a.remove("total").and_then(|v| v.parse().ok());
            if offset.is_some() {
                screen.offset = offset;
            }
            if total.is_some() {
                screen.total = total;
            }
            // What the stack says is open, not whether `section` is `Some`: a
            // section loose items opened is `Some` too, and a root <list>
            // after them was read as grouped inside it and lost its id.
            if in_any_section(stack) {
                stack.push(Ctx::NestedList);
            } else {
                close_loose(stack, screen, section, counts, limits)?;
                if counts.sections >= limits.sections {
                    return Err(Error::Screen(format!(
                        "screen has more than {} sections",
                        limits.sections
                    )));
                }
                counts.sections += 1;
                *section = Some(Section {
                    kind: SectionKind::List,
                    id: a.remove("id"),
                    ..Default::default()
                });
                stack.push(Ctx::Section);
            }
            // The numbers are about this list's rows and nobody else's. Counted
            // against the whole screen, a sort menu above the songs made the
            // next page start three songs late.
            if (offset.is_some() || total.is_some())
                && let Some(open) = section.as_mut()
            {
                // Only the sections filed since the last counted list: every
                // one before them was cleared then, and nothing sets the flag
                // on a section already filed. Clearing them all each time was
                // quadratic in a screen of many short lists.
                for earlier in &mut screen.sections[*unpaged..] {
                    earlier.paged = false;
                }
                *unpaged = screen.sections.len();
                open.paged = true;
            }
        }

        "menuAction" => {
            if counts.menu_actions >= limits.menu_actions {
                return Err(Error::Screen(format!(
                    "screen has more than {} menu actions",
                    limits.menu_actions
                )));
            }
            counts.menu_actions += 1;
            let mut a = attributes(e);
            *menu_action = Some(MenuAction {
                text: a.remove("text"),
                kind: a.remove("type"),
                action: None,
            });
            stack.push(Ctx::MenuAction);
        }

        "button" => {
            if counts.buttons >= limits.buttons {
                return Err(Error::Screen(format!(
                    "screen has more than {} buttons",
                    limits.buttons
                )));
            }
            counts.buttons += 1;
            let mut a = attributes(e);
            *button = Some(Button {
                text: a.remove("text"),
                icon: a.remove("icon"),
                // `backgroundColor` and `textColor` are dropped on purpose:
                // this app draws the player's furniture in its own theme, the
                // same decision `glyphs` records for the player's icons. But
                // `highlight` is not decoration — it is the player saying which
                // button is the one to press, which is how Save lights up once
                // the queue has been changed.
                highlight: flag(a.remove("highlight")),
                action: None,
            });
            stack.push(Ctx::Button);
        }

        "action" | "playAction" | "contextMenu" => {
            let built = action(name, attributes(e));
            // Whoever opened most recently owns it. Held in `pending_action`
            // until closing so nested `<input>` children on `type="form"` can
            // attach cleanly.
            let owner = match stack.last() {
                Some(Ctx::Button) => ActionOwner::Button,
                Some(Ctx::MenuAction) => ActionOwner::MenuAction,
                Some(Ctx::StyleSelector) => ActionOwner::StyleSelector,
                _ => {
                    if item.is_some() {
                        match name {
                            "playAction" => ActionOwner::ItemPlayAction,
                            "contextMenu" => ActionOwner::ItemContextMenu,
                            _ => ActionOwner::ItemAction,
                        }
                    } else if section.is_some() && in_section(stack) {
                        ActionOwner::SectionAction
                    } else {
                        ActionOwner::Discard
                    }
                }
            };
            *pending_action = Some((owner, built));
            stack.push(Ctx::Action);
        }

        "input" if stack.last() == Some(&Ctx::Action) => {
            let mut a = attributes(e);
            if let Some((_, act)) = pending_action.as_mut()
                && act.inputs.len() < 64
                && let Some(field_name) = a.remove("name").filter(|n| !n.is_empty())
            {
                act.inputs.push(FormInput {
                    name: field_name,
                    label: a.remove("label"),
                    value: a.remove("value"),
                    kind: a.remove("type"),
                });
            }
            stack.push(Ctx::Other);
        }

        "nowPlayingMatch" => {
            let mut a = attributes(e);
            if let (Some(key), Some(value)) = (a.remove("key"), a.remove("value"))
                && let Some(item) = item
            {
                item.now_playing_match = Some((key, value));
            }
            stack.push(Ctx::Other);
        }

        _ => {
            if stack.last() == Some(&Ctx::Index) {
                if screen.index.len() >= limits.index {
                    return Err(Error::Screen(format!(
                        "screen has more than {} index entries",
                        limits.index
                    )));
                }
                let mut a = attributes(e);
                // Not a row — a place in the list. Kept rather than discarded:
                // this is the alphabet a long list is navigated by, and the
                // player has already worked out where each letter starts.
                if let (Some(key), Some(offset)) = (
                    a.remove("key"),
                    a.remove("offset").and_then(|o| o.parse().ok()),
                ) {
                    screen.index.push(Jump { key, offset });
                }
                stack.push(Ctx::Other);
            } else if let Some((_, kind)) = ITEM_ELEMENTS.iter().find(|(n, _)| *n == name) {
                if counts.items >= limits.items {
                    return Err(Error::Screen(format!(
                        "screen has more than {} items",
                        limits.items
                    )));
                }
                counts.items += 1;
                let mut a = attributes(e);
                // A search box is the one item whose action lives on the
                // element itself, so it has to be lifted out before the rest of
                // the attributes are swept into `extra`.
                let own_action = (*kind == ItemKind::Search).then(|| {
                    let mut owned = BTreeMap::new();
                    for key in ["type", "URI", "href", "url", "resultType", "service"] {
                        if let Some(value) = a.remove(key) {
                            owned.insert(key.to_owned(), value);
                        }
                    }
                    action("action", owned)
                });

                *item = Some(Item {
                    kind: *kind,
                    action: own_action,
                    title: a.remove("title"),
                    subtitle: a.remove("subTitle"),
                    subsubtitle: a.remove("subSubTitle"),
                    body: a.remove("body"),
                    icon: a.remove("icon"),
                    image: a.remove("image").or_else(|| a.remove("backgroundImage")),
                    duration: a.remove("duration"),
                    quality: a.remove("quality"),
                    service: a.remove("service"),
                    object_type: a.remove("objectType"),
                    selected: flag(a.remove("selected")),
                    text: a.remove("text"),
                    extra: a,
                    ..Default::default()
                });
                stack.push(Ctx::Item);
            } else {
                stack.push(Ctx::Other);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn end(
    name: &str,
    stack: &mut Vec<Ctx>,
    screen: &mut Screen,
    section: &mut Option<Section>,
    item: &mut Option<Item>,
    menu_action: &mut Option<MenuAction>,
    button: &mut Option<Button>,
    pending_action: &mut Option<(ActionOwner, Action)>,
) {
    let ctx = stack.pop();

    match ctx {
        Some(Ctx::Action) => {
            if let Some((owner, built)) = pending_action.take() {
                match owner {
                    ActionOwner::Button => {
                        if let Some(button) = button.as_mut() {
                            button.action = Some(built);
                        }
                    }
                    ActionOwner::MenuAction => {
                        if let Some(menu_action) = menu_action.as_mut() {
                            menu_action.action = Some(built);
                        }
                    }
                    ActionOwner::StyleSelector => {
                        if let Some(style) = screen.style_selector.as_mut() {
                            style.action = Some(built);
                        }
                    }
                    ActionOwner::ItemAction => {
                        if let Some(item) = item.as_mut() {
                            item.action = Some(built);
                        }
                    }
                    ActionOwner::ItemPlayAction => {
                        if let Some(item) = item.as_mut() {
                            item.play_action = Some(built);
                        }
                    }
                    ActionOwner::ItemContextMenu => {
                        if let Some(item) = item.as_mut() {
                            item.context_menu = Some(built);
                        }
                    }
                    ActionOwner::SectionAction => {
                        if let Some(section) = section.as_mut() {
                            section.action = Some(built);
                        }
                    }
                    ActionOwner::Discard => {}
                }
            }
        }
        Some(Ctx::Item) => {
            if let Some(done) = item.take() {
                section
                    .get_or_insert_with(Section::default)
                    .items
                    .push(done);
            }
        }
        Some(Ctx::Section) => {
            if let Some(done) = section.take() {
                screen.sections.push(done);
            }
        }
        Some(Ctx::MenuAction) => {
            if let Some(done) = menu_action.take() {
                // Not `section.is_some()`: a screen whose items sit loose under
                // the root — every context menu — has a section open that no
                // tag opened and no tag will close, built to hold them by the
                // `Ctx::Item` arm above. Everything at the root after the first
                // of those items would have been swallowed by it. The stack
                // says what is really open.
                match section.as_mut().filter(|_| in_section(stack)) {
                    Some(section) => section.menu_actions.push(done),
                    None => screen.menu_actions.push(done),
                }
            }
        }
        Some(Ctx::Button) => {
            if let Some(done) = button.take() {
                // Innermost open context wins, the same rule `<action>` follows.
                // Every slot is guarded by what the stack says is open, not by
                // which field happens to be `Some`. A field stays `Some` for
                // the rest of the document once its element has been seen, so
                // a mode bar early in a queue document used to take the
                // document's own button row — and, because it is tested first,
                // a header's buttons too. Neither is rendered from there.
                match (
                    item.as_mut(),
                    // Only a section a tag actually opened; see `Ctx::MenuAction`.
                    section.as_mut().filter(|_| in_section(stack)),
                    screen
                        .mode_indicator
                        .as_mut()
                        .filter(|_| stack.last() == Some(&Ctx::ModeIndicator)),
                ) {
                    (Some(item), _, _) => item.buttons.push(done),
                    (None, Some(section), _) => section.buttons.push(done),
                    (None, None, Some(mode)) => mode.buttons.push(done),
                    // "Play all" and "Shuffle" belong to the thing the screen
                    // is about rather than to the screen.
                    (None, None, None) if stack.last() == Some(&Ctx::Header) => {
                        if let Some(header) = screen.header.as_mut() {
                            header.buttons.push(done);
                        }
                    }
                    // Nothing else open, so it belongs to the document: the
                    // play queue's button row sits directly under its root.
                    (None, None, None) => screen.buttons.push(done),
                }
            }
        }
        _ => {}
    }
    let _ = name;
}

/// Whether a `<row>`, `<list>` or `<selectorMenu>` is open around here.
///
/// Called after the closing element has been popped, so the top of the stack
/// is what encloses it.
fn in_section(stack: &[Ctx]) -> bool {
    matches!(stack.last(), Some(Ctx::Section | Ctx::NestedList))
}

/// Whether a tag opened a section anywhere around here, however deep.
fn in_any_section(stack: &[Ctx]) -> bool {
    stack
        .iter()
        .any(|ctx| matches!(ctx, Ctx::Section | Ctx::NestedList))
}

/// File away the section loose items opened, before a real one replaces it.
///
/// Items straight under the root get a section that no tag opened and none
/// will close, so nothing else ever pushes it. A `<row>` starting after them
/// used to overwrite it: a search screen that puts its box first and a shelf
/// of recent searches after it lost the box, and searching then found nowhere
/// to put the query.
fn close_loose(
    stack: &[Ctx],
    screen: &mut Screen,
    section: &mut Option<Section>,
    counts: &mut ParseCounts,
    limits: ParseLimits,
) -> Result<()> {
    if in_any_section(stack) {
        return Ok(());
    }
    if let Some(loose) = section.take()
        && !loose.items.is_empty()
    {
        if counts.sections >= limits.sections {
            return Err(Error::Screen(format!(
                "screen has more than {} sections",
                limits.sections
            )));
        }
        counts.sections += 1;
        screen.sections.push(loose);
    }
    Ok(())
}

pub(crate) fn action(element: &str, mut a: BTreeMap<String, String>) -> Action {
    let declared = a.remove("type").unwrap_or_default();
    let kind = match declared.as_str() {
        "browse" => ActionKind::Browse,
        "context-browse" => ActionKind::ContextBrowse,
        "player-link" => ActionKind::PlayerLink,
        "deep-link" => ActionKind::DeepLink,
        "webpage" => ActionKind::Webpage,
        // The screen-level menu uses `settings` where an item uses `setting`.
        "setting" | "settings" => ActionKind::Setting,
        "add" => ActionKind::Add,
        "reorder" => ActionKind::Reorder,
        // Everything a player-link is, plus the player's own instruction to ask
        // first. Clearing the queue arrives this way once a client declares a
        // new enough schema, with the question to put to the user in `title`.
        "confirmation" => ActionKind::Confirmation,
        "form" => ActionKind::Form,
        "app-link" => ActionKind::AppLink,
        // A <contextMenu> with no type is still a context browse.
        "" if element == "contextMenu" => ActionKind::ContextBrowse,
        _ => ActionKind::Unknown,
    };

    Action {
        kind,
        uri: a.remove("URI"),
        href: a.remove("href"),
        url: a.remove("url"),
        title: a.remove("title"),
        result_type: a.remove("resultType"),
        service: a.remove("service"),
        desktop_app: a.remove("desktopApp"),
        desktop_install: a.remove("desktopInstall"),
        inputs: Vec::new(),
        refresh_screen: flag(a.remove("refreshScreen")),
        close_screen: flag(a.remove("closeScreen")),
        notification: a.remove("notification"),
        extra: a,
    }
}

/// The same action, but adding to the queue instead of playing.
///
/// A track's action is a play command wrapped in the player's own
/// `/ui/prf?…&u=<command>`, and the command inside is `/Add?playnow=1&file=…`.
/// Dropping `playnow` is the whole difference between "play this now" and "put
/// this at the end" — verified on a Powernode, where `/Add?where=last&file=…`
/// grew the queue from three to four without interrupting what was playing.
///
/// Returns `None` where the action is not one that plays, so a caller can tell
/// "nothing to change" from "changed".
pub fn appending(uri: &str) -> Option<String> {
    let (path, query) = uri.split_once('?')?;

    // The wrapper carries the real command percent-encoded in `u`, and repeats
    // its parameters in `a` for the player's own bookkeeping. Both mention
    // playing; only `u` decides it.
    let mut parts: Vec<String> = Vec::new();
    let mut changed = false;
    let mut wrapped = false;

    for pair in query.split('&') {
        if !wrapped && let Some(encoded) = pair.strip_prefix("u=") {
            wrapped = true;
            if let Some(inner) = strip_playnow_from_encoded_add(encoded) {
                changed = true;
                parts.push(format!("u={inner}"));
            } else {
                parts.push(pair.to_owned());
            }
        } else {
            parts.push(pair.to_owned());
        }
    }

    // Wrapped, and the command inside does not say to play now: a station's
    // `/Play?url=…`, which has no queue to go on the end of. Its `a` can still
    // mention `playnow` — the shelf's bookkeeping — and stripping it there
    // changed nothing the player acts on, so the station replaced what was
    // playing while the app said it had been added to the end.
    if wrapped {
        return changed.then(|| format!("{path}?{}", parts.join("&")));
    }

    // A bare command, not wrapped: `/Add?playnow=1&file=…` on its own.
    if path != "/Add" {
        return None;
    }
    let mut kept: Vec<&str> = Vec::new();
    for pair in query.split('&') {
        if pair == "playnow=1" {
            changed = true;
        } else {
            kept.push(pair);
        }
    }
    if !changed {
        return None;
    }
    if kept.is_empty() {
        Some(path.to_owned())
    } else {
        Some(format!("{path}?{}", kept.join("&")))
    }
}

/// Remove `playnow=1` query parameters from a percent-encoded `/Add?...`
/// command carried in `u=`, preserving every other encoded parameter verbatim.
///
/// Matches [`starts_playing`]: the first `?` (raw or percent-encoded) divides
/// path from query, `&` inside `u=` can only appear percent-encoded as `%26`
/// because raw `&` already ended the outer query parameter, and any single
/// query pair that decodes to `playnow=1` is removed regardless of which of
/// its characters were percent-encoded.
fn strip_playnow_from_encoded_add(encoded: &str) -> Option<String> {
    let (at, sep) = ["?", "%3F", "%3f"]
        .into_iter()
        .filter_map(|s| encoded.find(s).map(|idx| (idx, s)))
        .min_by_key(|(idx, _)| *idx)?;
    let enc_path = &encoded[..at];
    let enc_query = &encoded[at + sep.len()..];
    if percent_encoding::percent_decode_str(enc_path).decode_utf8_lossy() != "/Add" {
        return None;
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped = false;
    for pair in enc_query.split("%26") {
        if percent_encoding::percent_decode_str(pair).decode_utf8_lossy() == "playnow=1" {
            dropped = true;
        } else {
            kept.push(pair);
        }
    }
    if !dropped {
        return None;
    }
    if kept.is_empty() {
        Some(enc_path.to_owned())
    } else {
        Some(format!("{enc_path}{sep}{}", kept.join("%26")))
    }
}

/// Whether pressing this action makes the player start making sound.
///
/// Not the same question as [`appending`], which asks whether an action can be
/// turned into a queue append — only a track can. A radio station plays and
/// cannot be appended, so the two answers differ and using the append test to
/// decide what to badge left every station looking unplayable.
///
/// The player writes two commands that start audio, either bare or wrapped in
/// its own `/ui/prf?…&u=<command>`:
///
/// * `/Add?playnow=1&file=…` — a track. Without `playnow` the same command
///   only grows the queue, which is what Queue Builder Mode turns it into.
/// * `/Play?url=…` — a stream. Radio stations, Radio Paradise channels, and
///   the physical inputs, which are `Capture:` URLs and do start audio.
///
/// Everything else is false, including the wrapped commands that merely change
/// something: `/DeleteFavourite`, service switches, clearing the queue.
pub fn starts_playing(uri: &str) -> bool {
    let Some((_, query)) = uri.split_once('?') else {
        return false;
    };

    // The wrapper carries the real command percent-encoded in `u`; the other
    // parameters repeat it for the player's own bookkeeping and are not it.
    match query.split('&').find_map(|pair| pair.strip_prefix("u=")) {
        Some(encoded) => {
            let inner = percent_encoding::percent_decode_str(encoded).decode_utf8_lossy();
            is_play_command(&inner)
        }
        None => is_play_command(uri),
    }
}

/// One unwrapped command, judged.
fn is_play_command(command: &str) -> bool {
    let Some((path, query)) = command.split_once('?') else {
        return false;
    };
    match path {
        "/Play" => true,
        // `playnow` is the whole difference between playing it and queueing it.
        "/Add" => query.split('&').any(|pair| pair == "playnow=1"),
        _ => false,
    }
}

/// `/ui/Configuration` — which screens this player offers.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Configuration {
    #[serde(default, rename = "item")]
    pub items: Vec<ConfigurationItem>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ConfigurationItem {
    /// `home`, `sources`, `favourites`, `search`, `queue`, `presets`…
    #[serde(rename = "@id")]
    pub id: String,
    #[serde(rename = "@URI")]
    pub uri: String,
    #[serde(rename = "@resultType")]
    pub result_type: Option<String>,
}

impl Configuration {
    pub fn uri(&self, id: &str) -> Option<&str> {
        self.items
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.uri.as_str())
    }
}

/// What an `/add-preset` deep link is asking to be saved.
///
/// The player routes preset-saving through the client rather than answering it
/// itself, but it does the gathering first: a station's context menu offers
///
/// ```text
/// /add-preset?image=https%3A%2F%2F…&name=The+Main+Mix&url=RadioParadise%3A%2F0%3A20
/// ```
///
/// so the name, the stream and the artwork are all already decided. Nothing
/// has to be asked of anybody; this is only the decoding.
///
/// The bare `/add-preset` — the `+` at the top of the Presets screen — carries
/// none of them, and is a different job: choosing something to save. `None`
/// says so.
///
/// `url` is required and `name` is not: a preset with no name is one the
/// player will show by its address, which beats refusing to save it.
pub fn preset_to_save(uri: &str) -> Option<Preset> {
    let (path, query) = uri.split_once('?')?;
    if path != "/add-preset" {
        return None;
    }

    let mut found = Preset::default();
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        // `+` is a space here: this is a query string, and the player writes
        // "The+Main+Mix".
        let value = value.replace('+', " ");
        // A value that is not UTF-8 is that one parameter's problem, not the
        // whole link's — the same call the pair without an `=` gets above.
        // Refusing everything was the wider answer, and it threw away a
        // perfectly good `url` over a mangled `image`, or over a parameter
        // this does not even read. A `url` that fails here still fails the
        // check on the way out, which is where that belongs.
        let Ok(decoded) = percent_encoding::percent_decode_str(&value).decode_utf8() else {
            continue;
        };
        if decoded.is_empty() {
            continue;
        }
        match name {
            "name" => found.name = decoded.into_owned(),
            "url" => found.url = Some(decoded.into_owned()),
            "image" => found.image = Some(decoded.into_owned()),
            "volume" => {
                found.volume = decoded
                    .parse::<i32>()
                    .ok()
                    .filter(|&v| (0..=100).contains(&v))
                    .map(|v| v as u8);
            }
            "shuffle" => {
                found.shuffle = Some(matches!(decoded.as_ref(), "1" | "true"));
            }
            _ => {}
        }
    }

    found.url.is_some().then_some(found)
}

/// The preset an `/edit-preset` deep link is about, and the slot it is in.
///
/// A preset's own context menu offers
/// `/edit-preset/1?id=1&image=&name=Azzurro+test&url=http%3A%2F%2F…`, which
/// carries the slot twice — in the path and in the query — and everything the
/// preset currently holds. The query is what is read; the path repeats it.
///
/// Editing is a rewrite: `/SetPreset` with the same `id` replaces that slot
/// and leaves the others alone. Confirmed on a Powernode running 4.16.22.
pub fn preset_to_edit(uri: &str) -> Option<(u32, Preset)> {
    let (path, _) = uri.split_once('?')?;
    if !path.starts_with("/edit-preset") {
        return None;
    }
    // Everything but the path is shaped like an add, so read it as one — with
    // the `/add-preset` path swapped in, since that is what the decoder wants.
    let query = uri.split_once('?').map(|(_, q)| q)?;
    let preset = preset_to_save(&format!("/add-preset?{query}"))?;

    let slot: u32 = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("id="))
        .and_then(|id| id.parse().ok())?;

    Some((slot, preset))
}

/// Which preset list a `/reorder-presets` deep link is about.
///
/// The Presets screen's footer offers
/// `/reorder-presets?url=%2FPresets%2Fedit%3Fprid%3D34`, so the list's
/// identity arrives wrapped in the route that would edit it. `prid` changes on
/// every edit and the player refuses one that is out of date, which is what
/// makes it worth carrying rather than guessing.
pub fn presets_to_reorder(uri: &str) -> Option<u32> {
    let (path, query) = uri.split_once('?')?;
    if path != "/reorder-presets" {
        return None;
    }
    let inner = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("url="))?;
    let inner = percent_encoding::percent_decode_str(inner)
        .decode_utf8()
        .ok()?;
    inner
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("prid="))
        .and_then(|prid| prid.parse().ok())
}

/// A letter in a long list, and where it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jump {
    /// `#`, `A`, `B`… and whatever else a collection turns up: a Powernode's
    /// artists end with 佐, 徐, 手 and 攬. Taken as the player writes it rather
    /// than assumed to be twenty-seven of anything.
    pub key: String,
    /// Its position in the whole list, not in the page in hand.
    pub offset: u32,
}

/// One slot moving to another, as `/Presets/edit` expresses reordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Move {
    pub from: u32,
    pub to: u32,
}

/// The moves that take `slots` to the order they are listed in.
///
/// **The list must be complete, and that is not a style preference.**
/// `/Presets/edit` reads each move as "put the preset in slot `from` into slot
/// `to`", overwriting whatever is there. A slot that is somebody's destination
/// but nobody's source is therefore destroyed, silently, and the reply looks
/// like an ordinary success. Sending one move of a four-preset list deleted
/// the preset it landed on — measured, on a Powernode running 4.16.22.
///
/// So this takes the whole arrangement and emits a move for every slot that
/// actually changes, which is a permutation of the occupied slots. The player
/// applies them together: reversing four presets in one request reverses them,
/// rather than walking into itself.
///
/// `slots` is the current slot number of each preset, in the order they should
/// end up. `[4, 1, 2, 3]` means "the preset now in slot 4 goes first".
pub fn reordering(slots: &[u32]) -> Vec<Move> {
    // The slots to be filled are the ones being emptied — the set is the same
    // either way round, which is what makes it a permutation and what keeps it
    // from destroying anything. Duplicate or zero slot IDs cannot form a valid
    // permutation of distinct positive preset slots.
    let mut places: Vec<u32> = slots.to_vec();
    places.sort_unstable();
    if places.first().is_some_and(|&s| s == 0) || places.windows(2).any(|w| w[0] == w[1]) {
        return Vec::new();
    }

    slots
        .iter()
        .zip(places)
        .filter(|(from, to)| **from != *to)
        .map(|(from, to)| Move { from: *from, to })
        .collect()
}

/// A preset on its way to being saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preset {
    pub name: String,
    /// The player's own scheme — `RadioParadise:/0:20` — or an ordinary URL.
    /// Carried, never built.
    pub url: Option<String>,
    pub image: Option<String>,
    /// Optional recall volume (0..=100).
    pub volume: Option<u8>,
    /// Optional shuffle toggle when recalling the preset.
    pub shuffle: Option<bool>,
}

/// The request for the next page of a list that counts rather than points.
///
/// Most long lists hand over a `<nextLink>` and a client only has to follow
/// it. A library's Songs does not: it answers `<list offset="0" total="2062">`
/// with thirty rows and no cursor at all, and expects the next page to be
/// asked for by number — the same URL with `listContinuation` set to where the
/// last page ended.
///
/// `uri` is the request that produced `screen`; the continuation is that URL
/// with `listContinuation` replaced or added.
///
/// `None` when there is nothing more to ask for, which is every case but the
/// one this exists for: a list that points rather than counts, a list that
/// gave no total, a page that reached the end, or an empty page — the last
/// mattering because a caller that re-asks on its own would otherwise never
/// stop.
///
/// This is the one place in this crate that builds a request the player did
/// not offer. It is arithmetic on two numbers the player *did* give, on a URL
/// the player itself supplied, which is the narrowest form that can work.
pub fn continuation(uri: &str, screen: &Screen) -> Option<String> {
    if screen.next.is_some() {
        return None;
    }
    let total = screen.total?;
    let offset = screen.offset.unwrap_or(0);
    // The counted list's rows only. A sort menu sharing the page is three rows
    // the player did not count, and adding them asked for page two three songs
    // late. A screen built without saying which section is counted is taken
    // as a whole, which is all it could mean.
    let held = screen
        .paged()
        .map_or_else(|| screen.items().count(), |section| section.items.len())
        as u32;
    if held == 0 {
        return None;
    }
    let reached = offset.saturating_add(held);
    if reached >= total {
        return None;
    }
    Some(with_continuation(uri, reached))
}

/// The request for the page a jump index points at.
///
/// A letter's offset is into the whole list, and the client only ever holds a
/// window on it, so jumping is a fetch rather than a scroll: one request at
/// any depth, which is what makes it work on two thousand songs as readily as
/// on four hundred artists. Measured on a Powernode at about 30ms whether the
/// offset is 0 or 420.
///
/// `uri` is the request that produced the screen the index came from.
pub fn jump_to(uri: &str, offset: u32) -> String {
    with_continuation(uri, offset)
}

/// `uri` with `listContinuation` set to `at`, replacing any it already has.
fn with_continuation(uri: &str, at: u32) -> String {
    let uri = uri.split('#').next().unwrap_or(uri);
    let (path, query) = match uri.split_once('?') {
        Some((path, query)) => (path, query),
        None => return format!("{uri}?listContinuation={at}"),
    };

    let mut parts: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let name = pair.split_once('=').map(|(n, _)| n).unwrap_or(pair);
            name != "listContinuation"
        })
        .map(str::to_owned)
        .collect();
    parts.push(format!("listContinuation={at}"));
    format!("{path}?{}", parts.join("&"))
}

#[cfg(test)]
mod starts_playing_tests {
    use super::starts_playing;

    /// Every one of these came off a Powernode on BluOS 4.16.6, verbatim.
    #[test]
    fn what_makes_a_sound_and_what_does_not() {
        // A track on the Recently Played shelf.
        assert!(starts_playing(
            "/ui/prf?u=%2FAdd%3Fplaynow%3D1%26file%3D%252Fvar%252Fmnt%252Fx.flac"
        ));
        // A track inside an album, which carries the shelf's bookkeeping too.
        assert!(starts_playing(
            "/ui/prf?a=album%3DX%26playnow%3D1&t=1&u=%2FAdd%3Fplaynow%3D1%26file%3D%252Fvar%252Fx.flac"
        ));
        // A TuneIn/Airable station: /Play, and no `playnow` anywhere. This is
        // the case the append test got wrong.
        assert!(starts_playing(
            "/ui/prf?u=%2FPlay%3Furl%3DAirable%253Aradio%253Ahttps%253A%252F%252Fx.io%252Fs%252F1%26title1%3DCBC"
        ));
        // A Radio Paradise channel.
        assert!(starts_playing(
            "/ui/prf?u=%2FPlay%3Furl%3DRadioParadise%253A%252F42%253A20%252FSerenity"
        ));
        // A physical input, unwrapped.
        assert!(starts_playing("/Play?url=Capture%3Abluez%3Abluetooth"));

        // An album and the library: these open a screen.
        assert!(!starts_playing(
            "/ui/browseContext?service=LocalMusic&type=Album"
        ));
        assert!(!starts_playing("/ui/browseMenuGroup?service=LocalMusic"));
        // A wrapped command that changes something rather than playing it.
        assert!(!starts_playing(
            "/ui/prf?cgsc=1&u=%2FDeleteFavourite%3Ffn%3Dx"
        ));
        // The same track command with `playnow` dropped, which is what Queue
        // Builder Mode sends: it grows the queue and plays nothing.
        assert!(!starts_playing("/Add?where=last&file=%2Fvar%2Fx.flac"));
        // Nothing to judge.
        assert!(!starts_playing("/Play"));
        assert!(!starts_playing(""));
    }

    /// The two questions are genuinely different, and a station is the proof.
    #[test]
    fn it_is_not_the_same_question_as_appending() {
        let station = "/ui/prf?u=%2FPlay%3Furl%3DRadioParadise%253A%252F42%253A20%252FSerenity";
        assert!(starts_playing(station));
        assert!(
            super::appending(station).is_none(),
            "a stream cannot be put at the end of a queue"
        );
    }
}

#[cfg(test)]
mod tests {

    fn counted(offset: u32, total: u32, rows: usize) -> Screen {
        let items: Vec<Item> = (0..rows)
            .map(|i| Item {
                title: Some(format!("row {i}")),
                ..Item::default()
            })
            .collect();
        Screen {
            offset: Some(offset),
            total: Some(total),
            sections: vec![Section {
                items,
                ..Section::default()
            }],
            ..Screen::default()
        }
    }

    #[test]
    fn an_edit_link_names_the_slot_and_what_is_in_it() {
        let uri = "/edit-preset/3?id=3&image=&name=Groove+Salad\
                   &url=http%3A%2F%2Fice1.somafm.com%2Fgroovesalad-128-mp3";
        let (slot, preset) = preset_to_edit(uri).expect("an edit");
        assert_eq!(slot, 3);
        assert_eq!(preset.name, "Groove Salad");
        assert_eq!(
            preset.url.as_deref(),
            Some("http://ice1.somafm.com/groovesalad-128-mp3")
        );
        // An empty image is no image, not an empty one.
        assert_eq!(preset.image, None);
    }

    #[test]
    fn an_edit_needs_a_slot_and_something_to_play() {
        assert_eq!(preset_to_edit("/edit-preset/3?name=X&url=Y"), None, "no id");
        assert_eq!(preset_to_edit("/edit-preset/3?id=3&name=X"), None, "no url");
        assert_eq!(preset_to_edit("/edit-preset"), None);
        // And an add is not an edit.
        assert_eq!(preset_to_edit("/add-preset?id=1&name=X&url=Y"), None);
    }

    #[test]
    fn a_reorder_link_names_the_list_it_edits() {
        assert_eq!(
            presets_to_reorder("/reorder-presets?url=%2FPresets%2Fedit%3Fprid%3D34"),
            Some(34)
        );
        // Not one of these.
        assert_eq!(presets_to_reorder("/reorder-presets"), None);
        assert_eq!(presets_to_reorder("/customise-screen?x=1"), None);
        assert_eq!(
            presets_to_reorder("/reorder-presets?url=%2FPresets%2Fedit"),
            None
        );
    }

    #[test]
    fn reordering_moves_every_slot_that_changes() {
        // Dragging the fourth preset to the top: measured against a Powernode,
        // 4→1 1→2 2→3 3→4 turns [D,C,B,A] into [A,D,C,B].
        assert_eq!(
            reordering(&[4, 1, 2, 3]),
            vec![
                Move { from: 4, to: 1 },
                Move { from: 1, to: 2 },
                Move { from: 2, to: 3 },
                Move { from: 3, to: 4 },
            ]
        );
    }

    #[test]
    fn every_slot_is_both_a_source_and_a_destination() {
        // The property that keeps this from deleting anything. A destination
        // nobody vacates is a preset overwritten — that is what a single
        // partial move did to a real one.
        for arrangement in [
            vec![4u32, 1, 2, 3],
            vec![1, 3, 2],
            vec![5, 4, 3, 2, 1],
            vec![2, 1],
            vec![7, 3, 9, 1],
        ] {
            let moves = reordering(&arrangement);
            let mut sources: Vec<u32> = moves.iter().map(|m| m.from).collect();
            let mut targets: Vec<u32> = moves.iter().map(|m| m.to).collect();
            sources.sort_unstable();
            targets.sort_unstable();
            assert_eq!(
                sources, targets,
                "every slot emptied must also be filled, for {arrangement:?}"
            );
        }
    }

    #[test]
    fn an_order_already_right_moves_nothing() {
        assert!(reordering(&[1, 2, 3, 4]).is_empty());
        assert!(reordering(&[]).is_empty());
        assert!(reordering(&[1]).is_empty());
    }

    #[test]
    fn a_swap_is_two_moves_and_not_one() {
        // One move here is exactly the bug: 2→1 alone overwrites the first
        // preset and leaves slot 2 empty.
        assert_eq!(
            reordering(&[2, 1]),
            vec![Move { from: 2, to: 1 }, Move { from: 1, to: 2 }]
        );
    }

    #[test]
    fn slots_need_not_be_contiguous() {
        // Deleting a preset can leave gaps, and the arrangement is over
        // whatever slots actually hold something.
        assert_eq!(
            reordering(&[9, 3]),
            vec![Move { from: 9, to: 3 }, Move { from: 3, to: 9 }]
        );
    }

    #[test]
    fn a_station_menu_hands_over_everything_a_preset_needs() {
        // Exactly as a Powernode on 4.16.22 writes it for Radio Paradise.
        let uri = "/add-preset?image=https%3A%2F%2Fimg.radioparadise.com%2F0.jpg\
                   &name=The+Main+Mix&url=RadioParadise%3A%2F0%3A20";
        let preset = preset_to_save(uri).expect("a preset");
        assert_eq!(preset.name, "The Main Mix", "+ is a space in a query");
        assert_eq!(preset.url.as_deref(), Some("RadioParadise:/0:20"));
        assert_eq!(
            preset.image.as_deref(),
            Some("https://img.radioparadise.com/0.jpg")
        );
    }

    #[test]
    fn the_bare_route_is_asking_to_choose_something() {
        // The `+` at the top of the Presets screen. A different job, and not
        // this function's.
        assert_eq!(preset_to_save("/add-preset"), None);
        assert_eq!(preset_to_save("/add-preset?"), None);
    }

    #[test]
    fn a_preset_needs_something_to_play() {
        assert_eq!(preset_to_save("/add-preset?name=Nameless"), None);
        // An empty url is no url.
        assert_eq!(preset_to_save("/add-preset?name=X&url="), None);
    }

    #[test]
    fn a_preset_with_no_name_is_still_saveable() {
        // The player shows it by its address, which beats refusing to save it.
        let preset = preset_to_save("/add-preset?url=http%3A%2F%2Fx.example%2Fs").expect("saves");
        assert!(preset.name.is_empty());
        assert_eq!(preset.url.as_deref(), Some("http://x.example/s"));
    }

    #[test]
    fn one_unreadable_parameter_does_not_lose_the_preset() {
        // %FF decodes to a byte no UTF-8 string can hold. The name is the
        // casualty; the stream still saves.
        let preset =
            preset_to_save("/add-preset?name=%FF&url=http%3A%2F%2Fx.example%2Fs").expect("saves");
        assert!(preset.name.is_empty());
        assert_eq!(preset.url.as_deref(), Some("http://x.example/s"));

        // Even on a parameter nothing here reads.
        let preset =
            preset_to_save("/add-preset?junk=%FF&url=http%3A%2F%2Fx.example%2Fs").expect("saves");
        assert_eq!(preset.url.as_deref(), Some("http://x.example/s"));

        // An unreadable url is still no url, which is what makes this a
        // save route at all.
        assert_eq!(preset_to_save("/add-preset?name=X&url=%FF"), None);
    }

    #[test]
    fn another_route_is_not_an_add_preset() {
        assert_eq!(preset_to_save("/edit-preset/1?id=1&name=X&url=Y"), None);
        assert_eq!(preset_to_save("/music-service/Tidal?url=x"), None);
    }

    #[test]
    fn a_jump_asks_for_the_page_the_letter_starts_on() {
        let uri = "/ui/browseGrouped?browseIndex=0&service=LocalMusic&type=Artist";
        assert_eq!(
            jump_to(uri, 210),
            "/ui/browseGrouped?browseIndex=0&service=LocalMusic&type=Artist&listContinuation=210"
        );
        // Jumping again replaces the last jump rather than stacking on it.
        assert_eq!(
            jump_to(&jump_to(uri, 210), 6),
            "/ui/browseGrouped?browseIndex=0&service=LocalMusic&type=Artist&listContinuation=6"
        );
        // The top of the list is an offset like any other.
        assert_eq!(
            jump_to(uri, 0),
            "/ui/browseGrouped?browseIndex=0&service=LocalMusic&type=Artist&listContinuation=0"
        );
    }

    #[test]
    fn a_list_that_counts_asks_for_the_next_page_by_number() {
        // A library's Songs: 2062 of them, thirty at a time, no cursor.
        let uri = "/ui/browseGrouped?browseIndex=2&service=LocalMusic&type=Song";
        assert_eq!(
            continuation(uri, &counted(0, 2062, 30)).as_deref(),
            Some(
                "/ui/browseGrouped?browseIndex=2&service=LocalMusic&type=Song&listContinuation=30"
            )
        );
    }

    #[test]
    fn the_number_replaces_the_one_already_there() {
        // Otherwise the second page would carry two and the player would read
        // whichever it liked.
        let uri = "/ui/browseGrouped?listContinuation=30&service=LocalMusic";
        assert_eq!(
            continuation(uri, &counted(30, 2062, 30)).as_deref(),
            Some("/ui/browseGrouped?service=LocalMusic&listContinuation=60")
        );
    }

    #[test]
    fn a_list_that_points_is_left_to_its_cursor() {
        // Artists gives a nextLink, and following that is not this function's
        // business — building a number alongside it would ask twice.
        let mut screen = counted(0, 448, 30);
        screen.next = Some("/ui/browseGrouped?listContinuation=30".to_owned());
        assert_eq!(continuation("/ui/browseGrouped", &screen), None);
    }

    #[test]
    fn the_end_of_the_list_asks_for_nothing() {
        assert_eq!(continuation("/ui/x", &counted(2040, 2062, 22)), None);
        // And past it, which a total that shrank mid-walk would produce.
        assert_eq!(continuation("/ui/x", &counted(2040, 2062, 30)), None);
    }

    #[test]
    fn a_list_with_no_total_is_not_counted() {
        // Genres sends all 175 in one <list> with no offset and no total. It
        // is not paged, and must not be asked for a page.
        let mut screen = counted(0, 0, 175);
        screen.total = None;
        screen.offset = None;
        assert_eq!(continuation("/ui/browseGenres", &screen), None);
    }

    #[test]
    fn an_empty_page_asks_for_nothing() {
        // A caller that re-asks on its own would otherwise never stop.
        assert_eq!(continuation("/ui/x", &counted(30, 2062, 0)), None);
    }

    /// The continuation of a grouped list, as a Powernode on 4.16.22 sends it.
    ///
    /// No `<screen>` anywhere: the root is the `<list>` itself. Rejecting this
    /// meant a library's Artists stopped at thirty of four hundred and
    /// forty-eight, with a cursor pointing at a page nothing would read — and
    /// the caller, having no page to graft, kept the cursor and asked again.
    #[test]
    fn a_long_list_says_where_each_letter_starts() {
        // The index a Powernode sends for 448 artists, trimmed. It is not
        // content — these entries have no title and no action — but it is what
        // makes the list navigable, so it is kept rather than dropped.
        const INDEXED: &str = r##"<screen>
  <list offset="0" total="448">
    <index revision="223">
      <item key="#" offset="0" length="6"></item>
      <item key="A" offset="6" length="22"></item>
      <item key="B" offset="28" length="35"></item>
      <item key="攬" offset="447" length="1"></item>
    </index>
    <item title="Bach"></item>
  </list>
</screen>"##;

        let screen = parse(INDEXED).expect("parses");

        assert_eq!(
            screen.index,
            vec![
                Jump {
                    key: "#".into(),
                    offset: 0
                },
                Jump {
                    key: "A".into(),
                    offset: 6
                },
                Jump {
                    key: "B".into(),
                    offset: 28
                },
                // Not twenty-seven of anything: a real collection ends with
                // whatever it ends with.
                Jump {
                    key: "攬".into(),
                    offset: 447
                },
            ]
        );

        // And still not rows.
        assert_eq!(
            screen.items().filter_map(|i| i.label()).collect::<Vec<_>>(),
            vec!["Bach"],
            "an index entry drawn as a row is a blank line"
        );
        assert_eq!(screen.total, Some(448));
    }

    #[test]
    fn a_list_with_no_index_has_none() {
        let screen =
            parse("<screen><list><item title=\"Bach\"></item></list></screen>").expect("parses");
        assert!(screen.index.is_empty());
    }

    #[test]
    fn a_grouped_lists_continuation_is_a_document_of_its_own() {
        // `r##` because the index carries key="#", which ends an `r#` string.
        const CONTINUATION: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<list offset="30" total="448">
  <index revision="223">
    <item key="#" offset="0" length="6"></item>
    <item key="B" offset="28" length="35"></item>
  </index>
  <item title="Bach">
    <action type="browse" URI="/ui/browseContext?service=LocalMusic&amp;title=Bach" resultType="screen" title="Bach" service="LocalMusic"></action>
    <contextMenu type="browse" URI="/ui/ContextMenu?artist=Bach" resultType="contextMenu"></contextMenu>
  </item>
  <item title="Bachman-Turner Overdrive">
    <action type="browse" URI="/ui/browseContext?service=LocalMusic&amp;title=Bachman-Turner+Overdrive" resultType="screen" title="Bachman-Turner Overdrive" service="LocalMusic"></action>
  </item>
  <nextLink>/ui/browseGrouped?browseIndex=0&amp;listContinuation=60&amp;service=LocalMusic</nextLink>
</list>"##;

        let screen = parse(CONTINUATION).expect("a bare <list> is a document");

        let titles: Vec<&str> = screen.items().filter_map(|i| i.label()).collect();
        assert_eq!(
            titles,
            vec!["Bach", "Bachman-Turner Overdrive"],
            "the alphabet index is somewhere to scroll to, not rows to draw"
        );

        assert_eq!(
            screen.next.as_deref(),
            Some("/ui/browseGrouped?browseIndex=0&listContinuation=60&service=LocalMusic"),
            "the cursor advances, and its entities are resolved"
        );
    }

    use super::*;
    use crate::Status;

    /// `/ui/Sources` from a real Bluesound Powernode. Exercises most of the
    /// vocabulary in one document: screen-level menu actions, two rows, a
    /// nested list, inputs, services, four of the nine action types, and the
    /// now-playing rules.
    const SOURCES: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<screen xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="screen.xsd" version="1" screenTitle="Music Sources" id="screen-sources" refreshOnPlayerChange="true">
  <refreshOnStatusChange key="sid" value="8"></refreshOnStatusChange>
  <menuAction type="add">
    <action type="webpage" URI="/redirectToCp?href=%2Fservices%3Fnoheader%3D1" title="Music Services" refreshScreen="true"></action>
  </menuAction>
  <row id="inputs" title="Inputs" scrollable="true" solidBackground="false">
    <menuAction text="Customise">
      <action type="setting" URI="/Settings?id=capture" title="Inputs" refreshScreen="true"></action>
    </menuAction>
    <input title="HDMI ARC" icon="/images/capture/ic_tv.png">
      <action type="player-link" URI="/Play?url=Capture%3Ahw%3Aimxspdif&amp;title=HDMI+ARC" haptic="true"></action>
      <nowPlayingMatch key="inputId" value="input4"></nowPlayingMatch>
    </input>
  </row>
  <row id="services" title="Music Services" solidBackground="false">
    <list>
      <service icon="/images/ui/Source/LibrarySourceIcon.png" title="Library" isLink="true">
        <action type="deep-link" URI="/music-service/LocalMusic" title="Library" service="LocalMusic"></action>
        <nowPlayingMatch key="service" value="LocalMusic"></nowPlayingMatch>
      </service>
      <service icon="/images/ui/Source/BluOSRadioSourceIcon.png" title="Radio" isLink="true">
        <action type="browse" URI="/ui/BrowseObjects?service=Airable&amp;type=BrowseMenu&amp;url=%2FRadioBrowse" resultType="screen" title="Radio" service="Airable"></action>
        <nowPlayingMatch key="service" value="Airable"></nowPlayingMatch>
      </service>
    </list>
  </row>
</screen>"##;

    /// `/ui/Favourites`, which uses the other two container shapes: a selector
    /// menu, and an info panel standing in for an empty list.
    const FAVOURITES: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<screen version="1" screenTitle="Favourites" id="screen-LocalMusic-Favourites" service="LocalMusic">
  <selectorMenu menuTitle="Select Service" replaceScreen="true">
    <item icon="/images/LibraryIcon.png?style=Default" text="Library" selected="true">
      <action type="browse" URI="/ui/Favourites?service=LocalMusic" resultType="screen" title="Favourites"></action>
    </item>
    <item icon="/Sources/images/TuneInIcon.png?style=Default" text="TuneIn">
      <action type="browse" URI="/ui/Favourites?service=TuneIn" resultType="screen" title="Favourites"></action>
    </item>
  </selectorMenu>
  <infoPanel icon="/images/ui/ic_info_favourites.png" text="You don&#39;t have any Favourites on Library" subText="You can add any content within Library as a favourite."></infoPanel>
</screen>"##;

    /// A key the status does not model used to read as "changed", which no
    /// reply could ever satisfy — so the screen refetched once a second for
    /// as long as it was open.
    /// The loop this replaced removed one occurrence at a time and shifted
    /// the tail down for each, which is quadratic in a URI the player chose.
    /// Ownership followed which field was `Some` rather than what was open,
    /// and a field stays `Some` for the rest of the document once its element
    /// has been seen. A mode bar early in a queue therefore took the queue's
    /// own button row into a field nothing renders.
    #[test]
    fn a_mode_bar_does_not_take_the_buttons_that_follow_it() {
        let queue = parse(
            r#"<queue offset="0" total="1">
                 <modeIndicator text="Queue Builder"/>
                 <button text="Save"><action type="browse" URI="/x"/></button>
               </queue>"#,
        )
        .expect("parses");

        assert_eq!(
            queue
                .buttons
                .iter()
                .filter_map(|b| b.text.as_deref())
                .collect::<Vec<_>>(),
            vec!["Save"],
            "a button after the mode bar belongs to the document"
        );
        assert!(
            queue
                .mode_indicator
                .as_ref()
                .is_some_and(|m| m.buttons.is_empty()),
            "and not to the mode bar"
        );

        // A button genuinely inside it still belongs to it.
        let inside = parse(
            r#"<queue offset="0" total="1">
                 <modeIndicator text="Queue Builder">
                   <button text="Done"><action type="browse" URI="/y"/></button>
                 </modeIndicator>
               </queue>"#,
        )
        .expect("parses");

        assert!(inside.buttons.is_empty(), "not the document's");
        assert_eq!(
            inside.mode_indicator.as_ref().map(|m| m
                .buttons
                .iter()
                .filter_map(|b| b.text.as_deref())
                .collect::<Vec<_>>()),
            Some(vec!["Done"]),
            "a button inside the mode bar is the mode bar's"
        );
    }

    #[test]
    fn playnow_comes_out_whole_and_only_playnow() {
        assert_eq!(
            appending("/Add?cmd=x&playnow=1&id=3").as_deref(),
            Some("/Add?cmd=x&id=3")
        );
        assert_eq!(
            appending("/Add?cmd=x&playnow=1").as_deref(),
            Some("/Add?cmd=x")
        );
        assert_eq!(
            appending("/ui/prf?u=%2FAdd%3Fcmd%3Dx%26playnow%3D1%26id%3D3").as_deref(),
            Some("/ui/prf?u=%2FAdd%3Fcmd%3Dx%26id%3D3")
        );

        assert_eq!(
            appending("/Add?cmd=x&id=3"),
            None,
            "nothing to drop leaves the query alone"
        );
        assert_eq!(
            appending("/Add?cmd=playnowish&id=3"),
            None,
            "and it does not match inside a longer word"
        );

        // Repeated occurrences all come out.
        assert_eq!(
            appending("/Add?a=1&playnow=1&playnow=1&b=2").as_deref(),
            Some("/Add?a=1&b=2")
        );

        // `starts_playing` decodes `%3d`, literal `?`, literal `=`, and
        // percent-encoded parameter letters as readily as `%3F`/`%3D`.
        for uri in [
            "/ui/prf?u=%2FAdd%3Fcmd%3Dx%26playnow%3d1%26id%3D3",
            "/ui/prf?u=%2FAdd%3fcmd%3Dx%26playnow%3d1",
            "/ui/prf?u=/Add?playnow=1%26id=3",
            "/ui/prf?u=%2FAdd%3F%70laynow%3D1%26id%3D3",
            "/ui/prf?u=%2FAdd%3Fplaynow=1%26file=%252Fx.flac",
        ] {
            assert!(starts_playing(uri), "expected starts_playing on {uri}");
            let rewritten = appending(uri).unwrap_or_else(|| panic!("expected rewrite for {uri}"));
            assert!(
                !starts_playing(&rewritten),
                "rewritten URI still plays: {rewritten}"
            );
        }

        // Only the first `u=` parameter governs `starts_playing`, so `appending`
        // agrees with it and does not claim a rewrite on a trailing duplicate.
        let dup_u =
            "/ui/prf?u=%2FPlay%3Furl%3Dhttp%253A%252F%252Fexample.invalid&u=%2FAdd%3Fplaynow%3D1";
        assert_eq!(appending(dup_u), None);
    }

    /// Many repeated `playnow=1` parameters must still strip in linear time.
    #[test]
    fn many_playnow_params_come_out_in_linear_time() {
        let mut uri = String::from("/ui/prf?u=%2FAdd%3Fa%3D1");
        for _ in 0..50_000 {
            uri.push_str("%26playnow%3D1");
        }
        uri.push_str("%26b%3D2");

        let started = std::time::Instant::now();
        assert_eq!(
            appending(&uri).as_deref(),
            Some("/ui/prf?u=%2FAdd%3Fa%3D1%26b%3D2")
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_refresh_key_the_status_cannot_answer_is_not_a_reason_to_refetch() {
        let status = crate::Status {
            prid: Some(8),
            ..Default::default()
        };

        let with = |key: &str, value: &str| Screen {
            refresh_on: vec![(key.to_owned(), value.to_owned())],
            ..Screen::default()
        };

        assert!(!with("prid", "8").is_stale(&status), "the value matches");
        assert!(
            with("prid", "9").is_stale(&status),
            "a modeled key that moved is stale"
        );
        assert!(
            !with("nosuchkey", "1").is_stale(&status),
            "an unmodeled key cannot be satisfied, so it must not mean stale"
        );
        assert!(
            !with("sid", "3").is_stale(&status),
            "a modeled key the player left out is 'cannot tell', not 'changed'"
        );
    }

    #[test]
    fn reads_a_real_sources_screen() {
        let screen = parse(SOURCES).unwrap();

        assert_eq!(screen.heading(), Some("Music Sources"));
        assert_eq!(screen.id.as_deref(), Some("screen-sources"));
        assert!(screen.refresh_on_player_change);
        // The player says which status change should redraw this screen.
        assert_eq!(screen.refresh_on, vec![("sid".to_owned(), "8".to_owned())]);

        // The schema noise on <screen> is not mistaken for content.
        assert_eq!(screen.menu_actions.len(), 1);
        let menu = &screen.menu_actions[0];
        assert_eq!(menu.kind.as_deref(), Some("add"));
        assert_eq!(
            menu.action.as_ref().map(|a| a.kind),
            Some(ActionKind::Webpage)
        );

        assert_eq!(screen.sections.len(), 2);
        let inputs = &screen.sections[0];
        assert_eq!(inputs.kind, SectionKind::Row);
        assert_eq!(inputs.title.as_deref(), Some("Inputs"));
        assert!(inputs.scrollable);
        // A row's own menu action attaches to the row, not to the screen.
        assert_eq!(inputs.menu_actions.len(), 1);
        assert_eq!(inputs.menu_actions[0].text.as_deref(), Some("Customise"));
        assert_eq!(inputs.items.len(), 1);

        let arc = &inputs.items[0];
        assert_eq!(arc.kind, ItemKind::Input);
        assert_eq!(arc.label(), Some("HDMI ARC"));
        let action = arc.action.as_ref().unwrap();
        assert_eq!(action.kind, ActionKind::PlayerLink);
        // XML entities are resolved; percent-encoding is left alone, because
        // it is part of the URL rather than of the document.
        assert_eq!(
            action.uri.as_deref(),
            Some("/Play?url=Capture%3Ahw%3Aimxspdif&title=HDMI+ARC")
        );
    }

    #[test]
    fn a_nested_list_groups_without_starting_a_section() {
        let screen = parse(SOURCES).unwrap();
        // <row><list><service/></list></row> is two elements but one section.
        let services = &screen.sections[1];
        assert_eq!(services.kind, SectionKind::Row);
        assert_eq!(services.id.as_deref(), Some("services"));
        assert_eq!(services.items.len(), 2);
        assert!(services.items.iter().all(|i| i.kind == ItemKind::Service));
    }

    #[test]
    fn distinguishes_the_action_types() {
        let screen = parse(SOURCES).unwrap();
        let services = &screen.sections[1];

        // The library is a client-side route, not a path on the player.
        let library = services.items[0].action.as_ref().unwrap();
        assert_eq!(library.kind, ActionKind::DeepLink);
        assert_eq!(
            library.deep_link_target(),
            Some("/music-service/LocalMusic")
        );
        assert!(!library.is_navigational());

        // Radio is fetched, and the player says a screen comes back.
        let radio = services.items[1].action.as_ref().unwrap();
        assert_eq!(radio.kind, ActionKind::Browse);
        assert!(radio.is_navigational());
        assert_eq!(radio.result_type.as_deref(), Some("screen"));
        assert_eq!(radio.service.as_deref(), Some("Airable"));
        assert_eq!(radio.deep_link_target(), None);
    }

    #[test]
    fn the_player_decides_which_item_is_playing() {
        let screen = parse(SOURCES).unwrap();
        let arc = &screen.sections[0].items[0];
        assert_eq!(
            arc.now_playing_match,
            Some(("inputId".to_owned(), "input4".to_owned()))
        );

        let on_arc = Status {
            input_id: Some("input4".into()),
            ..Default::default()
        };
        assert!(arc.is_playing(&on_arc));

        let elsewhere = Status {
            input_id: Some("input5".into()),
            ..Default::default()
        };
        assert!(!arc.is_playing(&elsewhere));
        assert!(!arc.is_playing(&Status::default()));

        // Matching on a field this crate does not model reads as "no", not as
        // a crash.
        let unknown = Item {
            now_playing_match: Some(("somethingNew".to_owned(), "1".to_owned())),
            ..Default::default()
        };
        assert!(!unknown.is_playing(&on_arc));
    }

    #[test]
    fn reads_selector_menus_and_info_panels() {
        let screen = parse(FAVOURITES).unwrap();
        assert_eq!(screen.service.as_deref(), Some("LocalMusic"));
        assert_eq!(screen.sections.len(), 2);

        let selector = &screen.sections[0];
        assert_eq!(selector.kind, SectionKind::SelectorMenu);
        assert_eq!(selector.title.as_deref(), Some("Select Service"));
        assert!(selector.replace_screen);
        assert_eq!(selector.items.len(), 2);
        // These label with `text` rather than `title`.
        assert_eq!(selector.items[0].label(), Some("Library"));
        assert!(selector.items[0].selected);
        assert!(!selector.items[1].selected);

        // An info panel is an item with no action: it explains an empty list.
        let panel = &screen.sections[1].items[0];
        assert_eq!(panel.kind, ItemKind::InfoPanel);
        assert!(!panel.is_actionable());
        assert_eq!(
            panel.label(),
            Some("You don't have any Favourites on Library")
        );
    }

    /// Captured from a Powernode on BluOS 4.16.6 with the schema headers this
    /// crate sends. Trimmed to two of thirteen tracks; nothing else is edited.
    ///
    /// Two things here appear nowhere else: buttons directly under the root,
    /// and `type="confirmation"`. A client that declares no schema version is
    /// served three buttons and a plain `player-link` on Clear.
    const QUEUE: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<queue offset="0" total="13" id="723" modified="true">
  <refreshOnStatusChange key="pid" value="723"></refreshOnStatusChange>
  <button text="Save" backgroundColor="#363d3f" icon="/images/ui/btn_save_queue.png" highlight="true">
    <action type="browse" URI="/AddToPlaylistOptions?saveQueue=1" resultType="SaveQueueOptions" title="Save playlist"></action>
  </button>
  <button text="Edit" icon="/images/ui/btn_edit_queue.png">
    <action type="deep-link" URI="/edit-queue"></action>
  </button>
  <button text="Clear" icon="/images/ui/btn_clear_queue.png">
    <action type="confirmation" URI="/Clear" title="Clear queue?" refreshScreen="true" notification="Play Queue cleared"></action>
  </button>
  <button text="Queue builder mode" icon="/images/ui/btn_qbm.png">
    <action type="player-link" URI="/ui/action?CBQ=true" refreshScreen="true"></action>
  </button>
  <item image="/Artwork?service=LocalMusic&amp;artist=50+Cent" title="Many Men (Wish Death)" subTitle="50 Cent" subSubTitle="Get Rich or Die Tryin" quality="cd" duration="4:16">
    <action type="player-link" URI="/Play?id=0"></action>
    <contextMenu type="browse" URI="/ui/queueItemCM?id=0" resultType="contextMenu"></contextMenu>
    <nowPlayingMatch key="song" value="0"></nowPlayingMatch>
  </item>
  <item image="/Artwork?service=LocalMusic&amp;artist=50+Cent" title="In da Club" subTitle="50 Cent" subSubTitle="Get Rich or Die Tryin" quality="cd" duration="3:13">
    <action type="player-link" URI="/Play?id=1"></action>
    <contextMenu type="browse" URI="/ui/queueItemCM?id=1" resultType="contextMenu"></contextMenu>
    <nowPlayingMatch key="song" value="1"></nowPlayingMatch>
  </item>
</queue>"##;

    #[test]
    fn reads_the_play_queue() {
        let queue = parse(QUEUE).unwrap();

        let page = queue.queue.clone().expect("a queue document says so");
        assert_eq!(page.offset, 0);
        assert_eq!(page.total, 13);
        assert!(page.modified);
        assert!(!queue.is_context_menu);
        assert_eq!(queue.id.as_deref(), Some("723"));
        // The queue asks to be re-read when it is replaced, and says so with
        // the same mechanism every other screen uses.
        assert_eq!(queue.refresh_on, vec![("pid".to_owned(), "723".to_owned())]);

        // Buttons under the root belong to the document, not to a section.
        assert_eq!(queue.buttons.len(), 4);
        assert!(queue.sections.iter().all(|s| s.buttons.is_empty()));

        let save = &queue.buttons[0];
        assert_eq!(save.text.as_deref(), Some("Save"));
        assert!(save.highlight, "a changed queue lights its own Save button");

        let clear = &queue.buttons[2];
        assert_eq!(
            clear.action.as_ref().map(|a| a.kind),
            Some(ActionKind::Confirmation)
        );
        assert_eq!(
            clear.action.as_ref().and_then(|a| a.title.as_deref()),
            Some("Clear queue?")
        );

        // Only offered to a client that declares a new enough schema.
        assert_eq!(queue.buttons[3].text.as_deref(), Some("Queue builder mode"));

        // The tracks are ordinary items, so everything that draws a browse row
        // draws a queue row.
        let tracks: Vec<_> = queue.items().collect();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].label(), Some("Many Men (Wish Death)"));
        assert_eq!(tracks[0].duration.as_deref(), Some("4:16"));
        assert_eq!(tracks[0].quality.as_deref(), Some("cd"));
        assert!(tracks[0].context_menu.is_some());
        assert_eq!(
            tracks[1].now_playing_match,
            Some(("song".to_owned(), "1".to_owned()))
        );
    }

    /// A thing is known by what the player attaches to it, and any one of
    /// those marks is enough. The titles are chosen to be the player's own
    /// words, because the title is exactly what this does not go by.
    #[test]
    fn a_thing_is_known_by_what_the_player_attaches_to_it() {
        // Captured: every track in the queue has its length, its format and
        // its menu.
        let queue = parse(QUEUE).unwrap();
        assert!(queue.items().all(Item::is_object));

        let marked = parse(
            r#"<screen><list>
                 <item title="Barometer Song" track="4"><action type="player-link" URI="/Add?playnow=1&amp;file=4.flac"/></item>
                 <item title="Shuffle" duration="3:12"/>
                 <item title="Save Me" quality="cd"/>
                 <item title="Radio" objectType="Album"><action type="browse" URI="/ui/album"/></item>
                 <item title="Home"><action type="browse" URI="/ui/album"/><playAction type="player-link" URI="/Add?playnow=1&amp;album=1"/></item>
                 <item title="Clear"><contextMenu type="browse" URI="/ui/rowCM" resultType="contextMenu"/></item>
               </list>
               <row><largeThumbnail title="Info" objectType="Album"/></row></screen>"#,
        )
        .unwrap();
        assert_eq!(marked.items().count(), 7);
        for item in marked.items() {
            assert!(item.is_object(), "{:?} is a thing", item.label());
        }
    }

    /// And a menu entry or a verb carries none of those marks, whatever it
    /// does when it is pressed.
    #[test]
    fn a_menu_entry_or_a_verb_is_not_a_thing() {
        // Captured. The inputs start playing and say when they are the one
        // playing, which a track does too; that is not what makes a thing.
        let sources = parse(SOURCES_SCREEN).unwrap();
        assert!(sources.items().all(|item| !item.is_object()));
        // Captured: a context menu is verbs, "Favourite" and "Go to artist".
        let menu = parse(CONTEXT_MENU).unwrap();
        assert!(menu.items().all(|item| !item.is_object()));
        // Captured: a service picker, and the panel standing in for a list.
        let favourites = parse(FAVOURITES).unwrap();
        assert!(favourites.items().all(|item| !item.is_object()));

        let library = parse(
            r#"<screen><list>
                 <item title="Albums"><action type="browse" URI="/ui/browseGrouped?service=LocalMusic&amp;type=Album"/></item>
                 <item title="Songs" track="" objectType=""><action type="browse" URI="/ui/browseGrouped?service=LocalMusic&amp;type=Song"/></item>
               </list></screen>"#,
        )
        .unwrap();
        assert!(
            library.items().all(|item| !item.is_object()),
            "a library's own menu, and a mark written empty says nothing"
        );

        // A source is a source, whatever else it is given.
        let source = parse(
            r#"<screen><row><source title="Radio" objectType="Album" duration="3:12">
                 <contextMenu type="browse" URI="/ui/rowCM" resultType="contextMenu"/>
               </source></row></screen>"#,
        )
        .unwrap();
        assert!(source.items().all(|item| !item.is_object()));
    }

    /// A library's Artists page: an alphabet to jump by, then the names. Both
    /// are `<item>`, and only the second kind is content.
    const INDEXED: &str = r##"<screen version="1" service="LocalMusic">
  <list offset="0" total="448">
    <index revision="191">
      <item key="#" offset="0" length="6"></item>
      <item key="A" offset="6" length="22"></item>
    </index>
    <item title="10cm">
      <action type="browse" URI="/ui/browseContext?title=10cm" resultType="screen"></action>
    </item>
    <item title="21 Savage">
      <action type="browse" URI="/ui/browseContext?title=21+Savage" resultType="screen"></action>
    </item>
  </list>
</screen>"##;

    #[test]
    fn a_long_list_says_where_the_rest_is() {
        let screen = parse(
            r#"<screen version="1"><list offset="0" total="448">
                 <item title="10cm"></item>
               </list>
               <nextLink>/ui/browseGrouped?listContinuation=30&amp;type=Artist</nextLink>
             </screen>"#,
        )
        .unwrap();
        assert_eq!(
            screen.next.as_deref(),
            Some("/ui/browseGrouped?listContinuation=30&type=Artist")
        );
        // And a screen that is all there says nothing.
        let whole =
            parse(r#"<screen version="1"><list><item title="x"></item></list></screen>"#).unwrap();
        assert!(whole.next.is_none());
    }

    #[test]
    fn a_jump_index_is_not_content() {
        let screen = parse(INDEXED).unwrap();
        let titles: Vec<_> = screen.items().filter_map(|item| item.label()).collect();
        assert_eq!(
            titles,
            vec!["10cm", "21 Savage"],
            "the alphabet is somewhere to scroll to, not something to draw"
        );
    }

    #[test]
    fn refuses_documents_that_are_not_screens() {
        assert!(parse("").is_err());
        assert!(parse("<playlist length=\"3\"></playlist>").is_err());
        // Well-formed and a screen, just empty.
        let empty = parse("<screen screenTitle=\"Nothing\"></screen>").unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.heading(), Some("Nothing"));
    }

    #[test]
    fn unknown_elements_and_actions_are_inert_rather_than_fatal() {
        // A future firmware adding an element must not break browsing.
        let screen = parse(
            r#"<screen screenTitle="Later"><list>
                 <item title="Known"><action type="browse" URI="/ui/X"></action></item>
                 <hologram title="Newer"><action type="teleport" URI="/ui/Y"></action></hologram>
                 <item title="After"></item>
               </list></screen>"#,
        )
        .unwrap();

        let items: Vec<_> = screen.items().collect();
        assert_eq!(items.len(), 2, "the unknown element is skipped");
        assert_eq!(items[0].label(), Some("Known"));
        assert_eq!(items[1].label(), Some("After"));
        assert!(!items[1].is_actionable());

        let unknown_action = parse(
            r#"<screen><list><item title="X"><action type="teleport" URI="/ui/Y"></action></item></list></screen>"#,
        )
        .unwrap();
        let action = unknown_action
            .items()
            .next()
            .unwrap()
            .action
            .as_ref()
            .unwrap();
        assert_eq!(action.kind, ActionKind::Unknown);
        assert!(!action.is_navigational());
    }

    /// `/ui/nowPlayingCM` from a real player, trimmed to three entries. A
    /// context menu is a different root element carrying the same vocabulary.
    const CONTEXT_MENU: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<contextMenu image="/Artwork?service=LocalMusic&amp;fn=%2Fmusic%2Ftrack.flac" subTitle="The Rolling Stones • Aftermath" title="Paint It, Black" version="1">
  <item icon="/images/ui/cm_favourite_add.png" text="Favourite">
    <action type="player-link" URI="/ui/prf?cgsc=1&amp;u=%2FAddFavourite%3Ffn%3D%252Fmusic%252Ftrack.flac" refreshScreen="true" notification="Added to favourites"></action>
  </item>
  <item icon="/images/ui/cm_gotoartist.png" text="Go to artist">
    <action type="context-browse" URI="/library/v1/Artists?artist=The+Rolling+Stones&amp;service=LocalMusic" resultType="Artist" title="The Rolling Stones" service="LocalMusic"></action>
  </item>
  <item icon="/images/ui/cm_info.png" text="Info">
    <action type="browse" URI="/Info?service=LocalMusic" resultType="Info" title="Info"></action>
  </item>
</contextMenu>"##;

    /// `/ui/Search`, whose `<search>` element carries its action on itself
    /// rather than in a child.
    const SEARCH: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<screen version="1" screenTitle="Search" id="screen-LocalMusic-Search" service="LocalMusic">
  <search prompt="Search..." parameterName="q" type="browse" URI="/ui/Search?forService=LocalMusic" resultType="screen" title="Search" service="LocalMusic"></search>
</screen>"##;

    #[test]
    fn a_context_menu_is_a_screen_in_different_clothes() {
        let menu = parse(CONTEXT_MENU).unwrap();

        assert!(menu.is_context_menu);
        assert_eq!(menu.heading(), Some("Paint It, Black"));
        assert_eq!(
            menu.subtitle.as_deref(),
            Some("The Rolling Stones • Aftermath")
        );
        assert!(menu.image.is_some());

        // Items sit straight under the root with no section around them, and
        // still have to land somewhere.
        let items: Vec<_> = menu.items().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].label(), Some("Favourite"));

        // The player supplies the wording for the confirmation.
        let favourite = items[0].action.as_ref().unwrap();
        assert_eq!(favourite.kind, ActionKind::PlayerLink);
        assert_eq!(
            favourite.notification.as_deref(),
            Some("Added to favourites")
        );
        assert!(favourite.refresh_screen);

        // "Go to artist" navigates, so it can go on the same trail as any
        // other browse.
        assert_eq!(
            items[1].action.as_ref().unwrap().kind,
            ActionKind::ContextBrowse
        );
        assert!(items[1].action.as_ref().unwrap().is_navigational());
    }

    #[test]
    fn a_nested_context_menu_is_an_action_not_a_root() {
        // Queue and browse rows carry <contextMenu> as the way to open their
        // menu. Reading one as a document root would throw away the screen.
        let screen = parse(
            r#"<screen screenTitle="Recently Played"><list>
                 <item title="A Song" subTitle="An Artist">
                   <action type="player-link" URI="/Play?id=1"></action>
                   <contextMenu type="browse" URI="/ui/queueItemCM?id=0" resultType="contextMenu"></contextMenu>
                 </item>
               </list></screen>"#,
        )
        .unwrap();

        assert!(!screen.is_context_menu);
        assert_eq!(screen.heading(), Some("Recently Played"));

        let item = screen.items().next().unwrap();
        assert_eq!(item.label(), Some("A Song"));
        assert_eq!(item.subtitle.as_deref(), Some("An Artist"));
        // The row's own action is untouched by the menu beside it.
        assert_eq!(item.action.as_ref().unwrap().kind, ActionKind::PlayerLink);

        let menu = item.context_menu.as_ref().expect("the row has a menu");
        assert_eq!(menu.kind, ActionKind::Browse);
        assert_eq!(menu.uri.as_deref(), Some("/ui/queueItemCM?id=0"));
    }

    #[test]
    fn a_search_box_names_its_own_query_parameter() {
        let screen = parse(SEARCH).unwrap();
        let search = screen.items().next().unwrap();

        assert_eq!(search.kind, ItemKind::Search);
        // The label and the placeholder are different strings.
        assert_eq!(search.label(), Some("Search"));
        assert_eq!(search.prompt(), Some("Search..."));
        assert_eq!(search.search_parameter(), Some("q"));
        assert_eq!(
            search.action.as_ref().map(|a| a.kind),
            Some(ActionKind::Browse)
        );

        // The URI already has a query, so the parameter is appended.
        assert_eq!(
            search.search_url("rolling stones").as_deref(),
            Some("/ui/Search?forService=LocalMusic&q=rolling%20stones")
        );
        // Anything that would be read as query structure is encoded.
        assert_eq!(
            search.search_url("rock & roll?").as_deref(),
            Some("/ui/Search?forService=LocalMusic&q=rock%20%26%20roll%3F")
        );

        // Nothing else is a search box.
        let sources = parse(SOURCES).unwrap();
        let input = &sources.sections[0].items[0];
        assert_eq!(input.search_parameter(), None);
        assert_eq!(input.search_url("anything"), None);
    }

    #[test]
    fn reads_the_configuration_index() {
        let config: Configuration = quick_xml::de::from_str(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<configuration>
  <item id="home" URI="/ui/Home"></item>
  <item id="queue" URI="/ui/Queue" resultType="queue"></item>
</configuration>"#,
        )
        .unwrap();

        assert_eq!(config.items.len(), 2);
        assert_eq!(config.uri("home"), Some("/ui/Home"));
        assert_eq!(config.uri("queue"), Some("/ui/Queue"));
        assert_eq!(config.uri("nonesuch"), None);
    }
    /// `/ui/queueItemCM?id=0` shaped like a real Bluesound Powernode response,
    /// with the address and track replaced by synthetic values. Every row
    /// labels itself with `text` and none of them carry a `title`, which is
    /// the whole point of this fixture.
    const QUEUE_ITEM_MENU: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<contextMenu image="/Artwork?service=LocalMusic&amp;artist=A+Band&amp;album=A+Record" subTitle="A Band • A Record" title="A Song" version="1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="screen.xsd">
  <item icon="/images/ui/cm_favourite_add.png" text="Favourite">
    <action type="player-link" URI="/ui/prf?cgsc=1&amp;u=%2FAddFavourite%3Ffn%3D%252Fvar%252Fmnt%252F192.0.2.100-music%252Fplaylist%252FA%2BBand%2B-%2BA%2BSong.flac%26service%3DLocalMusic" refreshScreen="true" haptic="true" notification="Added to favourites" notificationIcon="/images/ui/cm_favourite_add.png"></action>
  </item>
  <item icon="/images/ui/cm_addtoplaylist.png" text="Add to playlist…">
    <action type="browse" URI="/AddToPlaylistOptions?service=LocalMusic&amp;songid=%2Fvar%2Fmnt%2F192.0.2.100-music%2Fplaylist%2FA+Band+-+A+Song.flac" resultType="AddToPlaylistOptions" title="Add to playlist…" service="LocalMusic"></action>
  </item>
  <item icon="/images/ui/cm_info.png" text="Info">
    <action type="browse" URI="/Info?album=A+Record&amp;artist=A+Band&amp;service=LocalMusic&amp;title=A+Song" resultType="Info" title="Info" service="LocalMusic"></action>
  </item>
  <item icon="/images/ui/cm_info.png" text="Technical info">
    <action type="browse" URI="/Info?category=technical&amp;filename=%2Fvar%2Fmnt%2F192.0.2.100-music%2Fplaylist%2FA+Band+-+A+Song.flac&amp;service=LocalMusic" resultType="BriefInfo" title="Technical info" service="LocalMusic"></action>
  </item>
  <item icon="/images/ui/cm_delete.png" text="Delete from play queue">
    <action type="player-link" URI="/Delete?id=0" refreshScreen="true" haptic="true" notification="Deleted &#34;A Song&#34;"></action>
  </item>
</contextMenu>"##;

    #[test]
    fn a_queue_item_menu_labels_its_rows_with_text() {
        let menu = parse(QUEUE_ITEM_MENU).expect("parses");
        assert!(menu.is_context_menu);
        assert_eq!(menu.title.as_deref(), Some("A Song"));

        let labels: Vec<&str> = menu.items().filter_map(|item| item.label()).collect();
        assert_eq!(
            labels,
            [
                "Favourite",
                "Add to playlist…",
                "Info",
                "Technical info",
                "Delete from play queue"
            ]
        );

        // The trap this fixture exists for: `title` is empty on every one of
        // them, so anything reading it instead of `label()` sees an empty menu
        // and reports that the player offered nothing.
        assert!(menu.items().all(|item| item.title.is_none()));
        assert!(menu.items().all(|item| item.action.is_some()));
    }
    /// `/ui/Sources` from a real Bluesound Powernode. Its inputs and its music
    /// services sit in one flat list of items and are told apart only by the
    /// action each carries.
    const SOURCES_SCREEN: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<screen xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="screen.xsd" version="1" screenTitle="Music Sources" id="screen-sources" refreshOnPlayerChange="true">
  <refreshOnStatusChange key="sid" value="17"></refreshOnStatusChange>
  <menuAction type="add">
    <action type="webpage" URI="/redirectToCp?href=%2Fservices%3Fnoheader%3D1%26schemaVersion%3D35" title="Music Services" refreshScreen="true"></action>
  </menuAction>
  <row id="inputs" title="Inputs" scrollable="true" solidBackground="false">
    <menuAction text="Customise">
      <action type="setting" URI="/Settings?id=capture" title="Inputs" refreshScreen="true"></action>
    </menuAction>
    <input title="Bluetooth" icon="/images/BluetoothIcon.png">
      <action type="player-link" URI="/Play?url=Capture%3Abluez%3Abluetooth&amp;title=Bluetooth&amp;image=%2Fimages%2FBluetoothIcon.png" haptic="true"></action>
      <nowPlayingMatch key="inputId" value="input5"></nowPlayingMatch>
    </input>
    <input title="HDMI ARC" icon="/images/capture/ic_tv.png">
      <action type="player-link" URI="/Play?url=Capture%3Ahw%3Aimxspdif%2C0%2F1%2F25%2F2%3Fid%3Dinput4&amp;title=HDMI+ARC&amp;image=%2Fimages%2Fcapture%2Fic_tv.png" haptic="true"></action>
      <nowPlayingMatch key="inputId" value="input4"></nowPlayingMatch>
    </input>
  </row>
  <row id="services" title="Music Services" solidBackground="false">
    <menuAction text="Manage">
      <action type="webpage" URI="/redirectToCp?href=%2Fservices%3Fnoheader%3D1%26schemaVersion%3D35" title="Music Services" refreshScreen="true"></action>
    </menuAction>
    <list>
      <service icon="/images/ui/Source/LibrarySourceIcon.png" title="Library" isLink="true">
        <action type="browse" URI="/ui/browseMenuGroup?service=LocalMusic" resultType="screen" title="Library" service="LocalMusic"></action>
        <nowPlayingMatch key="service" value="LocalMusic"></nowPlayingMatch>
      </service>
      <service icon="/images/ui/Source/BluOSRadioSourceIcon.png" title="Radio" isLink="true">
        <action type="browse" URI="/ui/browseMenuGroup?service=Airable" resultType="screen" title="Radio" service="Airable"></action>
        <nowPlayingMatch key="service" value="Airable"></nowPlayingMatch>
      </service>
      <service icon="/images/ui/Source/RadioParadiseSourceIcon.png" title="Radio Paradise" isLink="true">
        <action type="browse" URI="/ui/browseMenuGroup?service=RadioParadise" resultType="screen" title="Radio Paradise" service="RadioParadise"></action>
        <nowPlayingMatch key="service" value="RadioParadise"></nowPlayingMatch>
      </service>
      <service icon="/images/ui/Source/TuneInSourceIcon.png" title="TuneIn" isLink="true">
        <action type="browse" URI="/ui/browseMenuGroup?service=TuneIn" resultType="screen" title="TuneIn" service="TuneIn"></action>
        <nowPlayingMatch key="service" value="TuneIn"></nowPlayingMatch>
      </service>
    </list>
  </row>
</screen>"##;

    #[test]
    fn an_input_is_a_player_link_that_plays_and_a_service_is_a_browse() {
        let screen = parse(SOURCES_SCREEN).expect("parses");

        let plays: Vec<&str> = screen
            .items()
            .filter(|item| {
                item.action.as_ref().is_some_and(|a| {
                    a.kind == ActionKind::PlayerLink
                        && a.uri.as_deref().is_some_and(|uri| uri.starts_with("/Play"))
                })
            })
            .filter_map(|item| item.label())
            .collect();
        assert_eq!(plays, ["Bluetooth", "HDMI ARC"]);

        // The trap: every one of those carries `action`, not `play_action`, so
        // "has no browse action" identifies none of them.
        assert!(screen.items().all(|item| item.play_action.is_none()));

        let browses: Vec<&str> = screen
            .items()
            .filter(|item| {
                item.action
                    .as_ref()
                    .is_some_and(|a| a.kind == ActionKind::Browse)
            })
            .filter_map(|item| item.label())
            .collect();
        assert_eq!(browses, ["Library", "Radio", "Radio Paradise", "TuneIn"]);
    }
    /// A favourite track's action, exactly as a Powernode writes it.
    const PLAY_ACTION: &str = "/ui/prf?a=category%3DFAVOURITES%26cursor%3Dlast%26listindex%3D0%26nextlist%3D1%26playnow%3D1%26service%3DLocalMusic%26where%3Dlast&t=1&u=%2FAdd%3Fplaynow%3D1%26file%3D%252Fvar%252Fmnt%252Fx.flac";

    #[test]
    fn playing_becomes_appending() {
        let appended = appending(PLAY_ACTION).expect("this one plays");
        // The command inside no longer says to play it now...
        assert!(!appended.contains("u=%2FAdd%3Fplaynow%3D1"));
        assert!(appended.contains("u=%2FAdd%3Ffile%3D%252Fvar%252Fmnt%252Fx.flac"));
        // ...and nothing else about it moved.
        assert!(appended.starts_with("/ui/prf?a=category%3DFAVOURITES"));
        assert!(appended.contains("&t=1&"));
        assert!(appended.contains("where%3Dlast"));
    }

    #[test]
    fn a_wrapped_station_is_not_rewritten_through_its_bookkeeping() {
        // A station on a shelf whose `a` mentions playing. The command that
        // decides is `/Play`, which cannot be put on the end of anything, so
        // stripping `playnow` out of `a` turned a replace into a replace that
        // the app then called an append.
        let station = "/ui/prf?a=category%3DRECENT%26playnow%3D1%26where%3Dlast&t=1\
                       &u=%2FPlay%3Furl%3DRadioParadise%253A%252F0%253A20";
        assert_eq!(appending(station), None);
        assert!(starts_playing(station), "it does still play");
    }

    #[test]
    fn a_bare_add_is_rewritten_too() {
        let appended = appending("/Add?playnow=1&file=%2Fx.flac").expect("plays");
        assert_eq!(appended, "/Add?file=%2Fx.flac");
    }

    #[test]
    fn an_action_that_does_not_play_is_left_alone() {
        // Browsing, favouriting, switching service: none of these play, and a
        // caller needs to know so it can run them unchanged.
        assert_eq!(appending("/ui/BrowseObjects?service=LocalMusic"), None);
        assert_eq!(appending("/ui/action?CfavouritesService=TuneIn"), None);
        assert_eq!(appending("/Clear"), None);
        assert_eq!(appending("/Play"), None);
    }

    #[test]
    fn a_file_name_that_mentions_playing_is_not_mangled() {
        // The pattern is anchored to the parameter, not to the text: a track
        // called "playnow=1.flac" must survive.
        let uri = "/Add?playnow=1&file=%2Fmusic%2Fplaynow%3D1.flac";
        assert_eq!(
            appending(uri).as_deref(),
            Some("/Add?file=%2Fmusic%2Fplaynow%3D1.flac")
        );
    }

    #[test]
    fn appending_respects_add_path_and_parameter_boundaries() {
        // A filename whose percent-encoded value contains `%26playnow%3D1`
        // (literal `&playnow=1` inside the path) must not be corrupted or
        // mistaken for a `playnow=1` query parameter.
        let encoded_name = "/Add?playnow=1&file=%2Fmusic%2Fx%26playnow%3D1.flac";
        assert_eq!(
            appending(encoded_name).as_deref(),
            Some("/Add?file=%2Fmusic%2Fx%26playnow%3D1.flac")
        );
        let not_playing = "/Add?file=%2Fmusic%2Fx%26playnow%3D1.flac";
        assert!(!starts_playing(not_playing));
        assert_eq!(appending(not_playing), None);

        // Non-/Add commands carrying `playnow=1` do not start playback and must
        // not be rewritten.
        assert_eq!(appending("/DeleteFavourite?playnow=1&id=3"), None);
    }

    #[test]
    fn truncated_screen_xml_is_rejected() {
        assert!(
            parse(r#"<screen screenTitle="Home"><list><item title="One"/>"#).is_err(),
            "truncated <screen> with unclosed elements at EOF must return an error"
        );
    }
    #[test]
    fn a_source_may_carry_its_name_only_on_its_action() {
        // Home's Most Used shelf, exactly as a Powernode writes it: the inputs
        // and the library are titled, the two radio services are not, and
        // their names live on the action instead. Anything choosing an icon
        // from the label alone sees nothing for those two.
        let xml = r##"<screen version="1" id="screen-home">
  <row id="mostUsed" title="Most Used">
    <source icon="/images/LibraryIcon.png" title="Library">
      <action type="browse" URI="/ui/browseMenuGroup?service=LocalMusic" title="Library"></action>
    </source>
    <source icon="/images/ui/Source/RadioParadiseLogo.png">
      <action type="browse" URI="/ui/browseMenuGroup?service=RadioParadise" title="Radio Paradise"></action>
    </source>
    <source icon="/images/ui/Source/TuneInLogo.png">
      <action type="browse" URI="/ui/browseMenuGroup?service=TuneIn" title="TuneIn"></action>
    </source>
  </row>
</screen>"##;
        let screen = parse(xml).expect("parses");
        let named: Vec<&str> = screen
            .items()
            .map(|item| {
                item.label().unwrap_or_else(|| {
                    item.action
                        .as_ref()
                        .and_then(|a| a.title.as_deref())
                        .unwrap_or_default()
                })
            })
            .collect();
        assert_eq!(named, ["Library", "Radio Paradise", "TuneIn"]);

        // The half that makes the fallback necessary.
        let labels: Vec<Option<&str>> = screen.items().map(|item| item.label()).collect();
        assert_eq!(labels, [Some("Library"), None, None]);
    }

    /// A context menu is items directly under its root, with no `<row>` to
    /// group them, so the parser opens a section of its own to hold them. That
    /// section has no closing tag to end it, and anything at the root that
    /// follows the items used to be read as part of it.
    #[test]
    fn what_follows_a_rows_worth_of_loose_items_still_belongs_to_the_document() {
        let doc = r#"<contextMenu title="Now playing">
            <item title="Technical info"><action type="browse" URI="/info"/></item>
            <item title="Add to playlist"><action type="browse" URI="/add"/></item>
            <menuAction title="Edit" id="edit"/>
            <button title="Clear" id="clear"/>
        </contextMenu>"#;
        let screen = parse(doc).expect("parses");

        assert_eq!(screen.sections.len(), 1, "{:?}", screen.sections);
        assert_eq!(screen.sections[0].items.len(), 2);
        assert!(
            screen.sections[0].menu_actions.is_empty(),
            "the menu action was filed under the items"
        );
        assert!(
            screen.sections[0].buttons.is_empty(),
            "the button was filed under the items"
        );
        assert_eq!(screen.menu_actions.len(), 1);
        assert_eq!(screen.buttons.len(), 1);
    }

    /// A search box first and a shelf after it. The box sits loose under the
    /// root, so the parser opened a section of its own to hold it, and the
    /// `<row>` that followed replaced that section without filing it.
    #[test]
    fn loose_items_survive_a_row_that_follows_them() {
        let doc = r#"<screen screenTitle="Search">
            <search prompt="Search..." parameterName="q" type="browse" URI="/ui/Search?forService=LocalMusic"/>
            <row title="Recent">
                <item title="van halen"><action type="browse" URI="/ui/Search?q=van+halen"/></item>
            </row>
        </screen>"#;
        let screen = parse(doc).expect("parses");

        assert_eq!(screen.sections.len(), 2, "{:?}", screen.sections);
        assert_eq!(
            screen.items().find_map(Item::search_parameter),
            Some("q"),
            "the search box was dropped, and a search had nowhere to go"
        );
        assert_eq!(screen.sections[1].title.as_deref(), Some("Recent"));
        assert_eq!(screen.sections[1].items.len(), 1);

        // A selector menu is the other tag that starts a section.
        let picker = parse(
            r#"<screen><item title="Loose"/><selectorMenu menuTitle="Sort"><item text="A"/></selectorMenu></screen>"#,
        )
        .expect("parses");
        assert_eq!(
            picker.items().filter_map(Item::label).collect::<Vec<_>>(),
            vec!["Loose", "A"]
        );
    }

    /// And a `<list>` after loose items is a list of its own, not a group
    /// inside the section they opened.
    #[test]
    fn a_list_after_loose_items_is_its_own_section() {
        let doc = r#"<screen>
            <infoPanel text="Shuffled"/>
            <list id="songs" offset="0" total="40"><item title="One"/><item title="Two"/></list>
        </screen>"#;
        let screen = parse(doc).expect("parses");

        assert_eq!(screen.sections.len(), 2, "{:?}", screen.sections);
        assert_eq!(screen.sections[0].items.len(), 1);
        let songs = &screen.sections[1];
        assert_eq!(songs.id.as_deref(), Some("songs"), "the list lost its id");
        assert_eq!(songs.kind, SectionKind::List);
        assert!(songs.paged && !screen.sections[0].paged);
        assert_eq!(
            continuation("/ui/x", &screen).as_deref(),
            Some("/ui/x?listContinuation=2"),
            "the info panel is not one of the forty"
        );
    }

    /// A Songs page with its sort options above the songs. `offset` and
    /// `total` describe the thirty songs; the three options are not in the
    /// count.
    const SORTED_SONGS_HEAD: &str = r#"<screen screenTitle="Songs">
        <selectorMenu menuTitle="Sort by">
            <item text="Name"/><item text="Artist"/><item text="Album"/>
        </selectorMenu>
        <list offset="0" total="2062">"#;

    fn sorted_songs(offset: u32, rows: u32, after: &str) -> String {
        let songs: String = (offset..offset + rows)
            .map(|n| format!(r#"<item title="song {n}"/>"#))
            .collect();
        format!("{SORTED_SONGS_HEAD}{songs}</list>{after}</screen>")
            .replace(r#"offset="0""#, &format!(r#"offset="{offset}""#))
    }

    #[test]
    fn a_sort_menu_beside_a_counted_list_is_not_counted() {
        let screen = parse(&sorted_songs(0, 30, "")).expect("parses");
        assert_eq!(screen.items().count(), 33);
        assert_eq!(
            continuation("/ui/browseGrouped?type=Song", &screen).as_deref(),
            Some("/ui/browseGrouped?type=Song&listContinuation=30"),
            "counting the sort options skips songs 30 to 32"
        );

        // The same after a jump has put a later window in the section: the
        // options are still there, and still not songs.
        let jumped = parse(&sorted_songs(600, 30, "")).expect("parses");
        assert_eq!(
            continuation("/ui/browseGrouped?type=Song", &jumped).as_deref(),
            Some("/ui/browseGrouped?type=Song&listContinuation=630")
        );
    }

    #[test]
    fn the_rest_of_a_list_goes_in_the_list_and_not_the_section_after_it() {
        let screen = parse(&sorted_songs(
            0,
            30,
            r#"<row title="More like this"><item title="An album"/></row>"#,
        ))
        .expect("parses");

        assert_eq!(screen.sections.len(), 3);
        assert_eq!(screen.window(), Some(1), "the songs, not the trailing row");
        assert_eq!(screen.paged().map(|s| s.items.len()), Some(30));

        // And where the next page's rows will land, which is the end of the
        // songs rather than the end of the screen: the shelf under them keeps
        // its place behind whatever arrives. Measuring the screen instead is
        // one row too far here and however long the shelf is in general, which
        // is exactly how far past the new rows a walk skipping by this number
        // would start.
        let whole: usize = screen.sections.iter().map(|s| s.items.len()).sum();
        assert_eq!(screen.window_end(), 33);
        assert_eq!(whole, 34, "and the shelf is no part of it");

        // A page asked for by number is the whole screen again. Only its songs
        // are the continuation.
        let mut page = parse(&sorted_songs(30, 30, "")).expect("parses");
        let rows = page.take_page();
        assert_eq!(rows.len(), 30);
        assert_eq!(rows[0].label(), Some("song 30"));

        // A list that only points names no section, so everything it brought
        // is the continuation and it lands where it always has.
        let mut pointed = parse(
            r#"<screen><list><item title="a"/></list><list><item title="b"/></list></screen>"#,
        )
        .expect("parses");
        assert_eq!(pointed.window(), Some(1));
        assert_eq!(pointed.take_page().len(), 2);
    }

    #[test]
    fn only_the_last_list_that_counts_is_the_counted_one() {
        let screen = parse(
            r#"<screen>
                 <list offset="0" total="5"><item title="a"/></list>
                 <list offset="0" total="90"><item title="b"/><item title="c"/></list>
               </screen>"#,
        )
        .expect("parses");
        assert_eq!(screen.total, Some(90));
        assert_eq!(
            screen.sections.iter().map(|s| s.paged).collect::<Vec<_>>(),
            vec![false, true]
        );

        // A counting list grouped inside a row marks the row.
        let grouped = parse(
            r#"<screen><row title="Songs"><list offset="0" total="9"><item title="a"/></list></row></screen>"#,
        )
        .expect("parses");
        assert!(grouped.sections[0].paged);

        // Three counted lists with an uncounted one between: only the last
        // counted one is, however many were filed before it.
        let many = parse(
            r#"<screen>
                 <list offset="0" total="5"><item title="a"/></list>
                 <list offset="0" total="6"><item title="b"/></list>
                 <list><item title="c"/></list>
                 <list offset="0" total="7"><item title="d"/></list>
                 <list><item title="e"/></list>
               </screen>"#,
        )
        .expect("parses");
        assert_eq!(
            many.sections.iter().map(|s| s.paged).collect::<Vec<_>>(),
            vec![false, false, false, true, false]
        );
    }

    /// Each counted list cleared the flag on every list before it, so a screen
    /// of many short counted lists cost the square of their number.
    #[test]
    fn many_counted_lists_parse_in_linear_time() {
        let mut doc = String::from("<screen>");
        for _ in 0..100_000 {
            doc.push_str(r#"<list offset="0" total="1"><item title="a"/></list>"#);
        }
        doc.push_str("</screen>");

        let started = std::time::Instant::now();
        let unlimited = ParseLimits {
            items: usize::MAX,
            sections: usize::MAX,
            buttons: usize::MAX,
            index: usize::MAX,
            menu_actions: usize::MAX,
            refresh_on: usize::MAX,
        };
        let screen = parse_with_limits(&doc, unlimited).expect("parses");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(screen.sections.iter().filter(|s| s.paged).count(), 1);
        assert!(screen.sections.last().unwrap().paged);
    }

    #[test]
    fn a_screen_exceeding_element_ceilings_is_refused() {
        let too_many_items = format!(
            "<screen><list>{}</list></screen>",
            "<item/>".repeat(ParseLimits::DEFAULT.items + 1)
        );
        assert!(parse(&too_many_items).is_err());

        let too_many_sections = format!(
            "<screen>{}</screen>",
            "<row/>".repeat(ParseLimits::DEFAULT.sections + 1)
        );
        assert!(parse(&too_many_sections).is_err());

        let too_many_buttons = format!(
            "<screen>{}</screen>",
            r#"<button text="x"/>"#.repeat(ParseLimits::DEFAULT.buttons + 1)
        );
        assert!(parse(&too_many_buttons).is_err());

        let too_many_index = format!(
            "<screen><index>{}</index></screen>",
            r#"<item key="A" offset="0"/>"#.repeat(ParseLimits::DEFAULT.index + 1)
        );
        assert!(parse(&too_many_index).is_err());
    }

    /// Real screens nest a few levels. A document that nests far past that is
    /// refused rather than parsed with a stack every row has to search.
    #[test]
    fn a_screen_nested_past_the_ceiling_is_refused() {
        let nested = |depth: usize| {
            let mut doc = String::from("<screen>");
            doc.push_str(&"<x>".repeat(depth));
            doc.push_str(r#"<row title="r"><item title="a"/></row>"#);
            doc.push_str(&"</x>".repeat(depth));
            doc.push_str("</screen>");
            doc
        };
        assert!(parse(&nested(10)).is_ok());
        assert!(parse(&nested(100_000)).is_err());
    }

    /// The same two elements inside a real `<row>` still belong to it.
    #[test]
    fn a_row_that_was_written_down_keeps_what_is_inside_it() {
        let doc = r#"<screen screenTitle="Library">
            <row title="Albums">
                <item title="One"/>
                <menuAction title="Sort" id="sort"/>
                <button title="Play all" id="play"/>
            </row>
        </screen>"#;
        let screen = parse(doc).expect("parses");

        assert_eq!(screen.sections.len(), 1);
        assert_eq!(screen.sections[0].menu_actions.len(), 1);
        assert_eq!(screen.sections[0].buttons.len(), 1);
        assert!(screen.menu_actions.is_empty());
        assert!(screen.buttons.is_empty());
    }

    #[test]
    fn reordering_rejects_duplicate_and_zero_slots() {
        assert!(reordering(&[1, 1, 2]).is_empty());
        assert!(reordering(&[0, 1, 2]).is_empty());
        assert_eq!(
            reordering(&[3, 1, 2]),
            vec![
                Move { from: 3, to: 1 },
                Move { from: 1, to: 2 },
                Move { from: 2, to: 3 },
            ]
        );
    }

    #[test]
    fn parses_form_action_app_link_style_selector_sort_menu_and_expiry() {
        let doc = r#"<screen screenTitle="Albums">
            <expiry seconds="120" onExpiry="refreshWhileVisible"/>
            <styleSelector type="grid" text="Grid view">
                <action type="browse" URI="/ui/Albums?style=grid"/>
            </styleSelector>
            <sortMenu menuTitle="Sort" text="Sort by" replaceScreen="true">
                <item title="Title" selected="true"><action type="browse" URI="/ui/Albums?sort=title"/></item>
                <item title="Year"><action type="browse" URI="/ui/Albums?sort=year"/></item>
            </sortMenu>
            <list>
                <item title="Sign in">
                    <action type="form" URI="/ui/Login?service=Foo" title="Sign in to Foo">
                        <input name="email" label="Email" value="a@b.invalid" type="email"/>
                        <input name="pass" label="Password" type="password"/>
                    </action>
                </item>
                <item title="Open Spotify">
                    <action type="app-link" desktopApp="spotify:open" desktopInstall="https://www.spotify.com/download" title="Spotify"/>
                </item>
            </list>
        </screen>"#;
        let screen = parse(doc).expect("parses");
        let exp = screen.expiry.expect("expiry");
        assert_eq!(exp.seconds, 120);
        assert_eq!(exp.on_expiry, ExpiryAction::RefreshWhileVisible);

        let style = screen.style_selector.as_ref().expect("styleSelector");
        assert_eq!(style.kind.as_deref(), Some("grid"));
        assert_eq!(style.text.as_deref(), Some("Grid view"));
        assert_eq!(
            style.action.as_ref().and_then(|a| a.uri.as_deref()),
            Some("/ui/Albums?style=grid")
        );

        assert_eq!(screen.sections[0].kind, SectionKind::SortMenu);
        assert!(screen.sections[0].replace_screen);
        assert_eq!(screen.sections[0].items.len(), 2);

        let form_act = screen.sections[1].items[0]
            .action
            .as_ref()
            .expect("form action");
        assert_eq!(form_act.kind, ActionKind::Form);
        assert_eq!(form_act.inputs.len(), 2);
        assert_eq!(form_act.inputs[0].name, "email");
        assert_eq!(form_act.inputs[1].kind.as_deref(), Some("password"));
        let built = form_act
            .build_form_uri(&[
                ("email".into(), "u@e.invalid".into()),
                ("note".into(), "a & b".into()),
            ])
            .unwrap();
        assert_eq!(
            built,
            "/ui/Login?service=Foo&email=u@e.invalid&note=a%20%26%20b"
        );

        let app_act = screen.sections[1].items[1]
            .action
            .as_ref()
            .expect("app-link action");
        assert_eq!(app_act.kind, ActionKind::AppLink);
        assert_eq!(app_act.desktop_app.as_deref(), Some("spotify:open"));
        assert_eq!(
            app_act.desktop_install.as_deref(),
            Some("https://www.spotify.com/download")
        );
    }

    #[test]
    fn expiry_is_capped_and_fragments_stripped_from_uris() {
        let xml =
            r#"<screen screenTitle="T"><expiry seconds="999999999" onExpiry="refresh"/></screen>"#;
        let screen = parse(xml).expect("parses");
        assert_eq!(screen.expiry.expect("expiry").seconds, 30 * 24 * 60 * 60);

        let mut search_item = Item {
            kind: ItemKind::Search,
            action: Some(Action {
                uri: Some("/ui/Search#top".into()),
                ..Action::default()
            }),
            ..Item::default()
        };
        search_item
            .extra
            .insert("parameterName".into(), "query".into());
        assert_eq!(
            search_item.search_url("jazz").as_deref(),
            Some("/ui/Search?query=jazz")
        );
        assert_eq!(
            jump_to("/ui/Artists?sort=az#frag", 30),
            "/ui/Artists?sort=az&listContinuation=30"
        );
        let form = Action {
            kind: ActionKind::Form,
            uri: Some("/ui/Login#sec".into()),
            ..Action::default()
        };
        assert_eq!(
            form.build_form_uri(&[("user".into(), "alice".into())])
                .as_deref(),
            Some("/ui/Login?user=alice")
        );
    }
}
