//! Talking to one player.
//!
//! The control API is plain HTTP on port 11000, returns XML, and has no
//! authentication of any kind: anything that can reach the player can drive it.
//! That is worth knowing before this crate is pointed at a network you do not
//! control.
//!
//! The read paths here — `/Status`, `/SyncStatus`, `/Volume` and the long-poll
//! below — have been exercised against a real player. The control verbs are
//! transcribed from the official controller's own call sites and are *not*
//! covered by the tests, because a test that skips someone's track is not a
//! test anyone wants to run.

use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use crate::alarms::{Alarm, Alarms};
use crate::device::DeviceId;
use crate::dialog::Dialog;
use crate::error::{Error, Result};
use crate::queue::Queue;
use crate::screen::{Configuration, Screen};
use crate::settings::{Setting, Settings};
use crate::stations::Stations;
use crate::status::{Status, SyncStatus};

/// Ordinary requests are answered from memory, so this is generous already;
/// the long-poll below sets its own.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Longer, for the two upgrade routes.
///
/// A player asked to check for firmware goes and asks somebody else, over a
/// connection this app knows nothing about, so it is slower than anything
/// answered from memory. Sixty seconds is what the official controller allows,
/// against its own thirty-second default.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(60);

/// Zone creation and hardware pairing can coordinate reboots/handshakes across
/// multiple players, so give them a generous ceiling beyond normal commands.
const ZONE_TIMEOUT: Duration = Duration::from_secs(180);

/// How long to wait for a connection to open, separately from the reply.
///
/// Without it, opening a connection is bounded only by the request's own
/// timeout, and for the status poll that is 115 seconds. A player that has
/// dropped off the network, or a route that swallows SYNs rather than refusing
/// them, then cost almost two minutes per retry before the app could say it
/// was gone. A player on the same LAN answers a SYN in milliseconds; five
/// seconds allows for Wi-Fi waking up and nothing else. Public so the cover
/// art client can use the same figure.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest reply worth reading from a player.
///
/// The timeout above bounds how *long* a body may take to arrive, not how
/// large it may grow, and `Response::text()` buffers whatever turns up. Those
/// are different limits: a body that never ends still costs a gigabyte before
/// a ten-second timeout fires on a fast link, and the status poll — which
/// waits up to 115 seconds by design — costs proportionally more, on repeat,
/// for every player adopted.
///
/// A hundredfold headroom over anything a real player sends. Measured on an
/// Bluesound Powernode at schema 35: `/Status` 1.2 KB, `/ui/Home` 15.4 KB, the
/// library's Albums page 30.8 KB, and its Songs page — the largest document
/// observed anywhere — 39.9 KB. Long lists page rather than growing, so the
/// ceiling is a property of the document rather than of the library behind it.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// What a player answers on `/SyncStatus`, which is not always a status.
///
/// A firmware upgrade replaces the root element, so a reader that expects only
/// one shape sees a broken player at the moment it most needs watching.
#[derive(Debug, Clone)]
pub enum Sync {
    Status(Box<SyncStatus>),
    /// An upgrade is running. The player is not controllable, and it will
    /// reboot before it is.
    Upgrading(crate::upgrade::Progress),
}

/// Everything a form field may not carry raw. A share's name is a UNC path —
/// `\\192.168.1.100\media\music` — so the backslashes matter as much as the
/// ampersands.
const FORM_FIELD: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// What this client tells the player it understands.
///
/// The player serves different documents to different numbers, and it is not a
/// small difference: at 35 the Sources screen hands out plain `browse` actions
/// for the music services where an older client is given a `deep-link` it has
/// to know how to translate, Home gains a lazily-fetched shelf, and the play
/// queue offers a fourth button — Queue Builder Mode — that a client declaring
/// nothing never sees at all. Verified against a Powernode on BluOS 4.16.6 by
/// fetching every screen with and without the headers and diffing them.
///
/// The two numbers are what the official controller declares. Raising them
/// past what it sends would be claiming to understand documents nobody has
/// seen.
const SCHEMA_VERSION: &str = "35";

/// The interface half of the pair above, declared alongside it. The player
/// reads the two together and serves the richer documents only when both are
/// new enough.
const UI_SCHEMA_VERSION: &str = "7";

/// How long `/Status` is asked to hold a poll open.
///
/// The player honors this exactly: a poll with an unchanged etag returns after
/// the timeout with the same document. A hundred seconds keeps the request rate
/// near zero on an idle player while staying well inside any NAT idle timeout.
pub const DEFAULT_POLL: Duration = Duration::from_secs(100);

/// Added to the poll timeout to get the HTTP timeout, so that the player's own
/// deadline is always the one that fires first and a real network stall is
/// still distinguishable from a quiet player.
const POLL_SLACK: Duration = Duration::from_secs(15);

/// The shortest one turn of the poll may be when nothing changed.
///
/// A long poll is a request that is *supposed* to come back empty-handed after
/// a minute and a half, so asking again the moment it returns is the right
/// thing to do against a player that honors the timeout. Against one that does
/// not it is a busy loop: the fake player these tests run against answers
/// `/Status` from memory, and so does any cache sitting between the two, and
/// the poll then sends requests as fast as the loop can make them. So an
/// unchanged reply that came back early is waited out to here — measured from
/// when the request went out, so a caller that waited itself waits no longer.
///
/// Only the unchanged ones. A reply that carries a change is the player
/// answering the question that was asked, and the next poll after one has to
/// go straight back out or a burst of changes arrives a second apart — almost
/// straight back: see [`MIN_CHANGED_POLL`].
const MIN_POLL: Duration = Duration::from_secs(1);

/// The shortest one turn of the poll may be when something did change.
///
/// Short enough that a burst of real changes still arrives as it happens, and
/// long enough that a player — or anything in between — that hands back a new
/// etag on every reply costs ten requests a second rather than as many as the
/// loop can make, each of them a full redraw of the window.
const MIN_CHANGED_POLL: Duration = Duration::from_millis(100);

/// What `<repeat>` means. Note that off is 2, not 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    All = 0,
    One = 1,
    Off = 2,
}

impl Repeat {
    pub fn from_status(value: u8) -> Self {
        match value {
            0 => Self::All,
            1 => Self::One,
            _ => Self::Off,
        }
    }
}

#[derive(Clone)]
pub struct Client {
    id: DeviceId,
    base: String,
    http: reqwest::Client,
    /// The player's own UI context, carried back to it on every request.
    ///
    /// Shared across clones on purpose: one player has one context, and the
    /// app clones a client per task. A filter chosen on the browse screen has
    /// to be in force for the request that redraws it.
    context: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// In-memory UI session context returned in `x-sovi-ui-session-context`
    /// and echoed back on subsequent requests.
    session_context: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Whether `x-sovi-ui-autofill: 1` is sent on browse/play requests.
    autofill: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Optional HTTP Basic credentials when a player requires authentication.
    auth: std::sync::Arc<std::sync::Mutex<Option<(String, String)>>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("id", &self.id)
            .field("base", &self.base)
            .field("autofill", &self.autofill())
            .field("has_auth", &self.auth.lock().unwrap().is_some())
            .finish()
    }
}

const UI_CONTEXT: &str = "x-sovi-ui-context";
const UI_SESSION_CONTEXT: &str = "x-sovi-ui-session-context";
const UI_AUTOFILL: &str = "x-sovi-ui-autofill";
const SOVI_TZ: &str = "x-sovi-tz";

/// How much of that header is worth keeping.
///
/// It grows with the number of filters chosen, and it comes from the network.
/// Generous enough for far more filters than a person will set, small enough
/// that a player cannot make this app hold something silly.
const MAX_UI_CONTEXT: usize = 8 * 1024;

/// How far a redirect chain may run before it is a loop.
///
/// A custom policy replaces reqwest's own limit rather than adding to it, so
/// without this there is none at all.
const MAX_HOPS: usize = 5;

/// A `reqwest::Client` for talking to players, and only to players.
///
/// Checking the paths this crate builds is half the job. The other half is
/// that a player can move a request off itself simply by answering with a
/// 302 — no odd path required, and it works on `/Status` as readily as
/// anywhere. So the client that talks to players will not change host,
/// whoever asks.
///
/// A port change is allowed, because that is a thing real players do: on a
/// Powernode running BluOS 4.16.6, `/Settings` answers 301 to port 11001 and
/// `/redirectToCp` answers 301 to port 80, both on the player's own address.
/// Those are the only two redirects it performs at all.
///
/// Cover art does not use this client. Artwork legitimately comes from a
/// streaming service's CDN on another host entirely, and reqwest cannot vary
/// the policy per request — `Request::extensions` is private, so there is no
/// way to tag one — which is exactly why the two want separate clients.
pub fn http_client() -> reqwest::Result<reqwest::Client> {
    builder().build()
}

/// Everything [`http_client`] sets, not yet built. Apart so a test can read
/// the settings back: a built client does not print its timeouts, and a
/// builder does.
fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // Never empty: the URL being redirected away from is pushed before
            // the policy is consulted, so at the first hop this holds one.
            let from = attempt.previous().last().and_then(|url| url.host_str());
            let to = attempt.url().host_str();
            let hops = attempt.previous().len();

            // Both messages are built before anything is decided: `error` and
            // `follow` consume the attempt, and `previous()` borrows it.
            let leaving = (from != to).then(|| {
                format!(
                    "refusing a redirect off the player, to {}",
                    to.unwrap_or("nowhere")
                )
            });

            match leaving {
                // `error` and not `stop`: stopping hands the 302 back as a
                // successful response, which is not what refusing means.
                Some(why) => attempt.error(why),
                None if hops > MAX_HOPS => attempt.error("too many redirects"),
                None => attempt.follow(),
            }
        }))
}

/// What came back from submitting one of the player's own web forms.
///
/// Most forms answer with another page on the player — the same form with a
/// message when something was wrong, or the next step's form when it was
/// right. Music services that sign in through OAuth answer with a redirect off
/// the player (either directly to the service's authorization URL or wrapped
/// in BluOS's `sovi://redirect?href=…` scheme), which this client never
/// fetches and instead hands back to be opened in the desktop's browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormReply {
    /// An HTML page served by the player itself.
    Page(String),
    /// An off-player `http` or `https` URL the player redirected to.
    Redirect(String),
}

enum FormRedirect {
    OnPlayer(reqwest::Url),
    External(String),
}

/// A `reqwest::Client` that never follows redirects automatically, used by
/// [`Client::submit_form`] so off-player OAuth redirects can be returned to
/// the caller instead of being followed or rejected as transport errors.
fn no_redirect_http_client() -> reqwest::Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// Decide what a `Location` header returned by a form submission points at.
///
/// BluOS players answer OAuth sign-in submits either with a direct 303 to the
/// service's `https://` authorization page (TIDAL, TuneIn, Airable, KKBOX,
/// Neil Young Archives, Custom Channels) or with `sovi://redirect?href=<url>`
/// (YouTube Music, Bugs), which tells the controller to open `<url>` in the
/// desktop browser rather than an embedded webview.
///
/// Only `http` and `https` URLs with a host are accepted; anything else
/// (`file://`, `smb://`, `javascript:`, or a malformed `sovi://` target) is
/// rejected with [`Error::OffPlayer`].
fn resolve_form_redirect(
    current: &reqwest::Url,
    location: &str,
    device: DeviceId,
) -> Result<FormRedirect> {
    let off_player = || Error::OffPlayer {
        device,
        url: location.to_owned(),
    };

    if let Ok(parsed) = reqwest::Url::parse(location)
        && parsed.scheme().eq_ignore_ascii_case("sovi")
    {
        if parsed.host_str() != Some("redirect") {
            return Err(off_player());
        }
        let Some((_, href)) = parsed.query_pairs().find(|(k, _)| k == "href") else {
            return Err(off_player());
        };
        let target = reqwest::Url::parse(&href).map_err(|_| off_player())?;
        if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
            return Err(off_player());
        }
        return Ok(FormRedirect::External(target.into()));
    }

    let target = current.join(location).map_err(|_| off_player())?;
    if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
        return Err(off_player());
    }
    if target.host_str() == current.host_str() {
        Ok(FormRedirect::OnPlayer(target))
    } else {
        Ok(FormRedirect::External(target.into()))
    }
}

/// Which playlist an add is aimed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistTarget {
    /// One that does not exist yet.
    New(String),
    Existing {
        name: String,
        id: Option<String>,
    },
}

/// The IANA zone this machine keeps its clocks in, for the alarm routes.
///
/// This read `TZ`, `/etc/timezone` and the `/etc/localtime` symlink by hand,
/// on the reasoning that a crate would cost a regeneration of the offline
/// source list the Flatpak build reads. That was true and it was still the
/// wrong trade: none of those three exist on Windows, so it fell through to
/// `UTC` and an alarm set for seven in the morning would have gone off in the
/// small hours, with nothing on screen to say so. Windows keeps its zone in
/// the registry under a name of Microsoft's own, and turning that into an IANA
/// name needs the CLDR mapping table — which is the whole of what this crate
/// does, and it was already in the tree by way of chrono.
///
/// `UTC` only where the machine will not say. It is wrong for most of the
/// world, but the player will accept it, and one bad hour beats a refused
/// request.
fn time_zone() -> String {
    // `TZ` first, which the crate does not consult on Unix. Someone who has
    // set it means it, and honoring it is what this did before. A POSIX rule
    // like `EST5EDT,M3.2.0` names no zone the player could look up, so
    // `zone_name` refuses it and the machine is asked instead.
    if let Ok(tz) = std::env::var("TZ")
        && let Some(named) = zone_name(&tz)
    {
        return named.to_owned();
    }
    iana_time_zone::get_timezone()
        .ok()
        .as_deref()
        .and_then(zone_name)
        .unwrap_or("UTC")
        .to_owned()
}

/// The zone out of whatever form it was written in.
///
/// A path keeps only what follows `zoneinfo/`, since that is the zone's name;
/// `TZ` may carry a leading colon by convention. Anything that does not look
/// like a zone name comes back as nothing rather than being sent as one.
fn zone_name(raw: &str) -> Option<&str> {
    let raw = raw.trim().trim_start_matches(':');
    let name = match raw.split_once("zoneinfo/") {
        Some((_, zone)) => zone,
        None => raw,
    };
    // A zone is `Area/Place`, sometimes with a third part, and never empty.
    // `UTC` on its own is the exception the tz database itself makes.
    let plausible = !name.is_empty()
        && !name.starts_with('/')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'));
    (plausible && (name.contains('/') || name == "UTC")).then_some(name)
}

impl Client {
    /// A client for one player.
    ///
    /// **Panics** if the `reqwest` in the build has a TLS backend enabled with
    /// no crypto provider installed — reqwest panics rather than erroring when
    /// its `rustls-no-provider` feature is on and nothing has called
    /// `install_default`. This crate speaks plain HTTP and asks for no TLS
    /// features itself, but Cargo unifies features across a build, so anything
    /// else in the tree that wants https decides this for everyone. A binary in
    /// that position should install a provider before the first client:
    ///
    /// ```no_run
    /// let _ = rustls::crypto::ring::default_provider().install_default();
    /// ```
    ///
    /// Use [`Client::with_http`] to supply a client built to your own taste
    /// and side-step the question.
    pub fn new(id: DeviceId) -> Result<Self> {
        Ok(Self::with_http(id, http_client()?))
    }

    /// Share one `reqwest::Client` across every player.
    ///
    /// Worth doing in an app: the connection pool and the resolver are per
    /// client, and a controller holds a long-poll open to every player at once.
    ///
    /// The client given is used as it is, so build it with [`http_client`]:
    /// that is where the redirect policy lives which keeps a player from
    /// sending this client to any other host. One built without it follows
    /// reqwest's default policy instead, and the check on the paths a player
    /// names does nothing about where a redirect goes.
    pub fn with_http(id: DeviceId, http: reqwest::Client) -> Self {
        Self {
            id,
            base: id.base_url(),
            http,
            context: std::sync::Arc::new(std::sync::Mutex::new(None)),
            session_context: std::sync::Arc::new(std::sync::Mutex::new(None)),
            autofill: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            auth: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Enable or disable the `x-sovi-ui-autofill: 1` request header.
    pub fn set_autofill(&self, on: bool) {
        self.autofill
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn autofill(&self) -> bool {
        self.autofill.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Supply or clear HTTP Basic credentials for a password-protected player.
    pub fn set_credentials(&self, credentials: Option<(String, String)>) {
        *self.auth.lock().unwrap() = credentials;
    }

    /// The player's UI session context as it stands, if it has handed one over.
    pub fn ui_session_context(&self) -> Option<String> {
        self.session_context.lock().unwrap().clone()
    }

    /// The player's UI context as it stands, if it has handed one over.
    ///
    /// Exposed for tests and for anyone who wants to see what is being
    /// carried; nothing in the app reads it.
    pub fn ui_context(&self) -> Option<String> {
        self.context.lock().unwrap().clone()
    }

    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// Build a URL for `path`, refusing one that would leave this player.
    ///
    /// Every path here comes out of a document the player wrote — a screen's
    /// action URI, a setting's target, a form's `action` — and concatenating
    /// it onto a base is not the same as resolving it. `@evil.example/x`
    /// concatenated gives `http://192.168.1.155:11000@evil.example/x`, which
    /// parses with `192.168.1.155:11000` as *userinfo* and `evil.example` as the
    /// host: the request leaves for a machine of the player's choosing, from
    /// this desktop's position on the network, which is somewhere the player
    /// itself may not be able to reach. `//evil.example/x` and an outright
    /// absolute URL do the same thing by other spellings.
    ///
    /// So the check is on the host of the *resolved* URL rather than on the
    /// shape of the path. There is one rule instead of a list of hostile
    /// syntaxes to keep up with, and it holds for spellings nobody has thought
    /// of yet.
    fn resolve(&self, base: &str, path: &str) -> Result<reqwest::Url> {
        if path.trim().is_empty() {
            return Err(Error::OffPlayer {
                device: self.id,
                url: "(empty)".to_owned(),
            });
        }
        let base = reqwest::Url::parse(base).map_err(|_| Error::OffPlayer {
            device: self.id,
            url: sanitize_url(base),
        })?;
        let url = base.join(path).map_err(|_| Error::OffPlayer {
            device: self.id,
            url: sanitize_url(path),
        })?;

        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.host_str() != base.host_str()
        {
            return Err(Error::OffPlayer {
                device: self.id,
                url: sanitize_url(url.as_str()),
            });
        }
        Ok(url)
    }

    /// Turn an artwork path from a status document into something fetchable.
    ///
    /// Players give paths relative to themselves for their own artwork, but
    /// hand back absolute URLs for anything that came from a streaming
    /// service's CDN, so both have to be handled.
    pub fn image_url(&self, src: &str) -> String {
        if src.starts_with("http://") || src.starts_with("https://") {
            src.to_owned()
        } else if src.starts_with('/') {
            format!("{}{src}", self.base)
        } else {
            format!("{}/{src}", self.base)
        }
    }

    /// Where this track can be filed.
    pub async fn playlist_options(&self, uri: &str) -> Result<crate::playlists::AddToPlaylist> {
        let body = self.get_text(uri, &[], REQUEST_TIMEOUT).await?;
        crate::playlists::parse(&body)
    }

    /// Where the current play queue can be saved (`<saveQueueOptions>`).
    pub async fn save_queue_options(&self, uri: &str) -> Result<crate::playlists::AddToPlaylist> {
        let body = self.get_text(uri, &[], REQUEST_TIMEOUT).await?;
        crate::playlists::parse(&body)
    }

    /// Resolve a `sovi://` deep link via the player's `resolveSoviURL` endpoint
    /// from `/ui/Configuration`.
    pub async fn resolve_sovi_url(&self, endpoint: &str, url: &str) -> Result<Screen> {
        let body = self
            .get_text(endpoint, &[("url", url)], REQUEST_TIMEOUT)
            .await?;
        crate::screen::parse(&body)
    }

    /// Put the track on a playlist, making it first if `name` is a new one.
    ///
    /// The shape is the official controller's: the path and the parameters
    /// both come out of the document rather than being built here, because
    /// they carry the identity of the track and differ per service. `create=1`
    /// is what turns an add into a make-and-add; the player answers the same
    /// either way.
    pub async fn add_to_playlist(
        &self,
        options: &crate::playlists::AddToPlaylist,
        service: Option<&str>,
        target: &PlaylistTarget,
    ) -> Result<()> {
        let mut query: Vec<(&str, &str)> = Vec::new();
        if let Some(service) = service {
            query.push(("service", service));
        }
        for (name, value) in &options.parameters {
            query.push((name.as_str(), value.as_str()));
        }
        match target {
            PlaylistTarget::New(name) => {
                query.push(("create", "1"));
                query.push(("name", name));
            }
            // An id where the service uses one, the name where it does not.
            PlaylistTarget::Existing { name, id } => match id {
                Some(id) => query.push(("playlistid", id)),
                None => query.push(("name", name)),
            },
        }

        self.get_text(&options.url_path, &query, REQUEST_TIMEOUT)
            .await
            .map(drop)
    }

    /// Read a response body, giving up if it grows past [`MAX_BODY`].
    ///
    /// Replaces `Response::text()` on every read path. The declared length is
    /// checked first so an oversized reply costs nothing at all, but it is
    /// only a hint — a chunked response carries none and a hostile one can
    /// lie, so the running total is what actually enforces the limit.
    ///
    /// Decoded as UTF-8, which every one of these documents declares: the XML
    /// says so in its prologue and the player's web pages in a `<meta>`. A
    /// byte that is not UTF-8 is replaced rather than refused, because a
    /// mangled character in one label is a smaller failure than a screen that
    /// will not open.
    async fn body(&self, mut response: reqwest::Response) -> Result<String> {
        let oversized = || Error::Oversized {
            device: self.id,
            limit: MAX_BODY,
        };

        if response
            .content_length()
            .is_some_and(|n| n > MAX_BODY as u64)
        {
            return Err(oversized());
        }

        // reqwest hands back a body error with no URL on it, so without this
        // a web page cut off halfway read as a failure on the control port,
        // with no path to say which of several requests it was.
        let url = response.url().clone();
        let mut buffer = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|cause| Error::Http {
            device: self.id,
            cause: cause.with_url(url.clone()),
            body: String::new(),
        })? {
            if buffer.len() + chunk.len() > MAX_BODY {
                return Err(oversized());
            }
            buffer.extend_from_slice(&chunk);
        }

        Ok(String::from_utf8(buffer)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    /// Send a request, and hand back the response only if the player took it.
    ///
    /// A 4xx or 5xx is an error, as `error_for_status` makes it, but the body
    /// is read first rather than dropped with the response. The player
    /// explains itself there — the preset reorder route answers a malformed
    /// write with `must be application/json` — and an error that says only
    /// "400 Bad Request" leaves nobody able to tell which mistake it was.
    async fn send(&self, mut request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        if let Some((user, pass)) = self.auth.lock().unwrap().clone() {
            request = request.basic_auth(user, Some(pass));
        }
        let response = request.send().await.map_err(|cause| Error::Http {
            device: self.id,
            cause,
            body: String::new(),
        })?;

        let Some(cause) = response.error_for_status_ref().err() else {
            return Ok(response);
        };
        Err(Error::Http {
            device: self.id,
            cause,
            body: explanation(response).await,
        })
    }

    async fn get_text(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<String> {
        let mut request = self
            .http
            .get(self.resolve(&self.base, path)?)
            .query(query)
            .header("x-sovi-schema-version", SCHEMA_VERSION)
            .header("x-sovi-ui-schema-version", UI_SCHEMA_VERSION)
            .header(SOVI_TZ, time_zone())
            .timeout(timeout);

        if self.autofill() {
            request = request.header(UI_AUTOFILL, "1");
        }

        // Whatever the player last told us to remember. See `UI_CONTEXT`: a
        // filter is the client's to carry, not the player's to keep.
        if let Some(context) = self.ui_context() {
            request = request.header(UI_CONTEXT, context);
        }
        if let Some(session) = self.ui_session_context() {
            request = request.header(UI_SESSION_CONTEXT, session);
        }

        let response = self.send(request).await?;

        self.remember_context(&response);
        self.body(response).await
    }

    /// Keep the UI context and session context a response carried, if any.
    ///
    /// A response without the header leaves what is held alone rather than
    /// clearing it: most requests do not carry one, and treating those as
    /// "forget the filter" would undo a choice on the very next poll.
    fn remember_context(&self, response: &reqwest::Response) {
        if let Some(value) = response.headers().get(UI_CONTEXT)
            && let Ok(value) = value.to_str()
            && value.len() <= MAX_UI_CONTEXT
        {
            let mut held = self.context.lock().unwrap();
            if held.as_deref() != Some(value) {
                tracing::debug!(device = %self.id, "the player changed its ui context");
                *held = Some(value.to_owned());
            }
        }
        if let Some(value) = response.headers().get(UI_SESSION_CONTEXT)
            && let Ok(value) = value.to_str()
            && value.len() <= MAX_UI_CONTEXT
            && !value.is_empty()
        {
            let mut held = self.session_context.lock().unwrap();
            if held.as_deref() != Some(value) {
                *held = Some(value.to_owned());
            }
        }
    }

    async fn get_xml<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<T> {
        let body = self.get_text(path, query, timeout).await?;
        quick_xml::de::from_str(&body).map_err(|source| Error::Xml {
            device: self.id,
            source,
            body: snippet(&body),
        })
    }

    /// Fire a control verb and discard the acknowledgment.
    async fn command(&self, path: &str, query: &[(&str, &str)]) -> Result<()> {
        self.get_text(path, query, REQUEST_TIMEOUT).await.map(drop)
    }

    pub async fn status(&self) -> Result<Status> {
        self.get_xml("/Status", &[], REQUEST_TIMEOUT).await
    }

    pub async fn sync_status(&self) -> Result<SyncStatus> {
        self.get_xml("/SyncStatus", &[], REQUEST_TIMEOUT).await
    }

    /// The same route, allowing for the player being mid-upgrade.
    ///
    /// While a firmware upgrade runs, `/SyncStatus` answers with
    /// `<UpgradeStatusStage1>` or `<UpgradeStatusStage2>` instead of
    /// `<SyncStatus>`. [`Self::sync_status`] reads that as a malformed reply,
    /// which is the wrong answer at the one moment the player most needs
    /// watching — so anything following an upgrade asks through here.
    ///
    /// Note for the caller: do not long-poll this with an etag while an
    /// upgrade is running. The player stops answering partway through to
    /// reboot, and a held-open poll waits for a reply that is never coming.
    /// The official controller drops to a bare five-second poll for exactly
    /// this reason.
    pub async fn sync_or_upgrade(&self) -> Result<Sync> {
        let body = self.get_text("/SyncStatus", &[], REQUEST_TIMEOUT).await?;

        // A `<SyncStatus>` that will not deserialize is the same failure
        // `sync_status` reports, and reported the same way: as XML the player
        // sent, with the start of it, so the poll can tell a player that
        // answered from one that did not.
        match crate::upgrade::in_sync_status(&body)? {
            Some(progress) => Ok(Sync::Upgrading(progress)),
            None => quick_xml::de::from_str(&body)
                .map(|status| Sync::Status(Box::new(status)))
                .map_err(|source| Error::Xml {
                    device: self.id,
                    source,
                    body: snippet(&body),
                }),
        }
    }

    /// Which screens this player offers.
    ///
    /// The starting point for browsing: everything else is reached by
    /// following actions out of the screens named here.
    pub async fn ui_configuration(&self) -> Result<Configuration> {
        self.get_xml("/ui/Configuration", &[], REQUEST_TIMEOUT)
            .await
    }

    /// Fetch and parse one server-driven screen.
    ///
    /// `path` comes from `/ui/Configuration` or from a `browse` action, and
    /// already carries its own query string, so nothing is appended to it.
    pub async fn screen(&self, path: &str) -> Result<Screen> {
        let body = self.get_text(path, &[], REQUEST_TIMEOUT).await?;
        crate::screen::parse(&body)
    }

    /// Read a page of settings.
    ///
    /// `/Settings` on the control port answers 301 to the settings service,
    /// which is on a port of its own — 11001 on every player seen. Rather than
    /// hard-coding that, the redirect is followed and the address it lands on
    /// is what the returned document carries as its base, so a write goes back
    /// to wherever the read came from.
    ///
    /// `page` is an id as the player wrote it, decoded, and is encoded here: a
    /// group's id comes out of an attribute, and one with a space or an `&` in
    /// it would otherwise have split the query.
    pub async fn settings(&self, page: Option<&str>) -> Result<Settings> {
        let mut request = self
            .http
            .get(self.resolve(&self.base, "/Settings")?)
            .header("x-sovi-schema-version", SCHEMA_VERSION)
            .header("x-sovi-ui-schema-version", UI_SCHEMA_VERSION)
            .header(SOVI_TZ, time_zone())
            .timeout(REQUEST_TIMEOUT);
        if let Some(id) = page {
            request = request.query(&[("id", id)]);
        }

        let response = self.send(request).await?;

        let landed = response.url().clone();
        let base = format!("{}://{}", landed.scheme(), landed.authority());
        let body = self.body(response).await?;

        crate::settings::parse(&body, &base)
    }

    /// Change one setting.
    ///
    /// A POST of `{name: value}` to the URL the setting names — the shape the
    /// official controller's own `updateSettings` uses.
    ///
    /// The URL resolves against the **control port, not the settings port**,
    /// which is the trap here: settings are *read* from 11001 and *written* to
    /// 11000, and posting a write back to where the document came from answers
    /// 404. Confirmed against a player by writing a setting the value it
    /// already held, then a different one, and watching it change and revert.
    /// The settings document is deliberately not a parameter: it is where the
    /// page was *read* from, which is the one thing a write must not resolve
    /// against. Taking it would suggest otherwise.
    pub async fn write_setting(&self, setting: &Setting, value: &str) -> Result<()> {
        let (Some(url), Some(name)) = (setting.url.as_deref(), setting.name.as_deref()) else {
            return Err(Error::Refused(format!(
                "the setting {:?} says nothing about where to write it",
                setting.id
            )));
        };

        // Built by hand rather than with a serializer: this is the only JSON
        // this crate ever sends, and it is two strings.
        let body = format!("{{{}:{}}}", json_string(name), json_string(value));

        let request = self
            .http
            .post(self.resolve(&self.base, url)?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(REQUEST_TIMEOUT)
            .body(body);
        self.send(request).await.map(drop)
    }

    /// Ask the player whether there is firmware to install.
    ///
    /// What the player says about firmware, as the page a browser would see.
    ///
    /// Kept for the Help entry, which shows the player's own words. It is not
    /// how an upgrade is started or watched — see [`Self::upgrade_available`]
    /// and [`Self::start_upgrade`] — and the official controller does not read
    /// this page either: it loads it in a webview and lets the person click.
    /// Returns what the player says, and the action it offers if any.
    #[allow(clippy::type_complexity)]
    pub async fn upgrade_check(&self) -> Result<(Option<String>, Option<(String, String)>)> {
        let body = self
            .get_text("/upgrade?noheader=1", &[], REQUEST_TIMEOUT)
            .await?;
        Ok((
            crate::reports::upgrade_status(&body),
            crate::reports::upgrade_action(&body),
        ))
    }

    /// Whether the player has an upgrade waiting, and whether one is running.
    ///
    /// Non-destructive: the official controller polls this every fifteen
    /// seconds while it waits for a player to come up. See
    /// [`crate::upgrade`] for where the shape of this comes from.
    pub async fn upgrade_available(&self) -> Result<crate::upgrade::Availability> {
        self.upgrade_available_for(None).await
    }

    /// The same question, asked on behalf of a zone member.
    ///
    /// `member` addresses another player *through this one*, which is what
    /// `&slave=<host>&port=<port>` is for. Passing `None` asks about the
    /// player this client talks to and is exactly [`Self::upgrade_available`].
    ///
    /// **Inferred, not confirmed.** The parameter was read out of the official
    /// controller's request builder; no zone was available to run it against.
    /// What is confirmed is only that a player answers `check` about itself.
    pub async fn upgrade_available_for(
        &self,
        member: Option<crate::DeviceId>,
    ) -> Result<crate::upgrade::Availability> {
        let query = upgrade_query("check", member);
        let borrowed: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = self
            .get_text("/upgrade", &borrowed, UPGRADE_TIMEOUT)
            .await?;
        crate::upgrade::availability(&body)
    }

    /// Start a firmware upgrade on this player, and only this player.
    ///
    /// **This rewrites the firmware of somebody's speaker.** It cannot be
    /// undone, there is no route for stopping it once it has begun — the
    /// player reports an `abortable` flag and neither this crate nor the
    /// official controller has anywhere to send an abort — and a player that
    /// does not come back needs whatever recovery its manufacturer offers. A
    /// caller must have asked the person first.
    ///
    /// Refuses unless the player says an upgrade is available and none is
    /// already running. That check is the one precondition the official
    /// controller enforces before it starts one, and starting a second
    /// upgrade over a running one is the way to turn a working speaker into a
    /// brick.
    ///
    /// Scope is `this`, the player addressed and nothing else. The official
    /// controller has an `all` — master plus zone members — which it uses only
    /// for players too old to talk to and for its retry button. Nothing here
    /// offers it: upgrading a room full of speakers on one press is not a
    /// thing to do by accident, and the effect of `all` is not documented
    /// anywhere I could find.
    pub async fn start_upgrade(&self) -> Result<()> {
        self.start_upgrade_for(None).await
    }

    /// The same, for a zone member addressed through this player.
    ///
    /// Every warning on [`Self::start_upgrade`] applies, and one more: the
    /// `&slave=` form is **inferred from the official controller's request
    /// builder and has never been run against a zone**. The precondition is
    /// checked over the same route the start will use, so a member this
    /// player cannot answer for refuses here rather than being sent an
    /// upgrade nobody can watch.
    pub async fn start_upgrade_for(&self, member: Option<crate::DeviceId>) -> Result<()> {
        let ready = self.upgrade_available_for(member).await?;
        self.start_upgrade_checked(member, &ready).await
    }

    /// Start an upgrade using an [`crate::upgrade::Availability`] reading
    /// already obtained over the same `(self, member)` route, refusing unless
    /// an update is available and none is already running.
    pub async fn start_upgrade_checked(
        &self,
        member: Option<crate::DeviceId>,
        ready: &crate::upgrade::Availability,
    ) -> Result<()> {
        if ready.in_progress {
            return Err(Error::Refused(
                "an upgrade is already running on this player".to_owned(),
            ));
        }
        if !ready.available {
            return Err(Error::Refused(
                "the player says it has no upgrade to install".to_owned(),
            ));
        }

        // The reply is the same document the check answers with, and is not
        // read: by the time it arrives the player is already going, and what
        // it is doing is watched through `/SyncStatus` from here on.
        let query = upgrade_query("this", member);
        let borrowed: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.get_text("/upgrade", &borrowed, UPGRADE_TIMEOUT)
            .await?;
        Ok(())
    }

    /// A page of the player's own web UI, which is a different server.
    ///
    /// The control port serves XML on 11000; the configuration pages are a
    /// separate web UI on port 80. Some of them are reachable through
    /// `/redirectToCp` on the control port and some — the share configuration
    /// among them — answer 404 there and only exist on 80.
    /// Checked the same way as [`Self::resolve`], and for a sharper reason:
    /// one caller hands the result to the desktop's browser, so an unchecked
    /// path here would let a player choose a page for someone else's browser
    /// to open.
    pub fn web_url(&self, path: &str) -> Result<String> {
        let base = match self.id.host {
            std::net::IpAddr::V4(v4) => format!("http://{v4}"),
            std::net::IpAddr::V6(v6) => format!("http://[{v6}]"),
        };
        let url = self.resolve(&base, path)?;

        // The host check alone passes `smb://<player>/share`: the same host,
        // under a scheme the desktop hands to something that is not a browser.
        // Nothing the player's web UI serves is anything but http.
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::OffPlayer {
                device: self.id,
                url: url.to_string(),
            });
        }
        Ok(url.to_string())
    }

    async fn get_web(&self, path: &str) -> Result<String> {
        let request = self.http.get(self.web_url(path)?).timeout(REQUEST_TIMEOUT);
        let response = self.send(request).await?;

        self.body(response).await
    }

    /// Read the form off one of the player's own configuration pages.
    ///
    /// The first form on the page, which is the only one on all of these.
    /// `None` where the page has none — a firmware that changed its shape, or a
    /// page that is only a message.
    pub async fn web_form(&self, path: &str) -> Result<Option<crate::forms::Form>> {
        let body = self.get_web(path).await?;
        Ok(crate::forms::parse(&body).into_iter().next())
    }

    /// Send a form back, and return the page or off-player redirect that comes
    /// of it.
    ///
    /// Most answers are another page rather than a status: signing in wrong
    /// comes back as the same form with a message on it, and asking to add a
    /// share comes back as the next step's form. OAuth music services instead
    /// answer `303 See Other` to the service's authorization page (or to
    /// `sovi://redirect?href=…`); those are never fetched here and come back as
    /// [`FormReply::Redirect`] for the desktop's browser.
    ///
    /// `pressed` is the name of the button, which is how these pages tell one
    /// action from another: Login and Logout post the same fields and differ
    /// only in which name arrives with them.
    pub async fn submit_form(
        &self,
        form: &crate::forms::Form,
        values: &std::collections::BTreeMap<String, String>,
        pressed: &crate::forms::Submit,
    ) -> Result<FormReply> {
        if !form.post
            && form
                .fields
                .iter()
                .any(|f| f.kind == crate::forms::Kind::Password)
        {
            return Err(Error::Refused(
                "refusing to send a password in a GET query string".to_owned(),
            ));
        }
        let body = form_body(form, values, pressed);
        let url = self.web_url(&form.action)?;
        let mut current = reqwest::Url::parse(&url).map_err(|_| Error::OffPlayer {
            device: self.id,
            url: url.clone(),
        })?;
        let mut method_post = form.post;
        let mut payload = if method_post {
            Some(body)
        } else {
            if !body.is_empty() {
                let query = match current.query() {
                    Some(existing) if !existing.is_empty() => format!("{existing}&{body}"),
                    _ => body,
                };
                current.set_query(Some(&query));
            }
            None
        };

        let http = no_redirect_http_client()?;

        for hop in 0..=MAX_HOPS {
            let request = if method_post {
                http.post(current.clone())
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(payload.clone().unwrap_or_default())
            } else {
                http.get(current.clone())
            };

            let response = self.send(request.timeout(REQUEST_TIMEOUT)).await?;

            if response.status().is_redirection()
                && let Some(location) = response.headers().get(reqwest::header::LOCATION)
            {
                let location = location.to_str().map_err(|_| Error::OffPlayer {
                    device: self.id,
                    url: String::from_utf8_lossy(location.as_bytes()).into_owned(),
                })?;
                match resolve_form_redirect(&current, location, self.id)? {
                    FormRedirect::External(url) => return Ok(FormReply::Redirect(url)),
                    FormRedirect::OnPlayer(next) => {
                        if hop == MAX_HOPS {
                            return Err(Error::Refused("too many redirects".to_owned()));
                        }
                        let preserve_method = matches!(
                            response.status(),
                            reqwest::StatusCode::TEMPORARY_REDIRECT
                                | reqwest::StatusCode::PERMANENT_REDIRECT
                        );
                        if !preserve_method {
                            method_post = false;
                            payload = None;
                        }
                        current = next;
                        continue;
                    }
                }
            }

            return Ok(FormReply::Page(self.body(response).await?));
        }

        Err(Error::Refused("too many redirects".to_owned()))
    }

    /// Every music service the player offers to sign into.
    ///
    /// A list worth drawing. What each row leads to is not: signing in asks for
    /// a password and sometimes a captcha, so [`reports::Service::href`] is a
    /// page to open rather than a form to rebuild.
    pub async fn services(&self) -> Result<Vec<crate::reports::Service>> {
        let body = self
            .get_text(
                "/redirectToCp?href=%2Fservices%3Fnoheader%3D1",
                &[],
                REQUEST_TIMEOUT,
            )
            .await?;
        Ok(crate::reports::services(&body))
    }

    /// The network shares the player is indexing, and where a change to them
    /// goes.
    pub async fn shares(&self) -> Result<(Option<String>, Vec<crate::reports::Share>)> {
        let body = self.get_web("/sharecfg?noheader=1").await?;
        Ok(crate::reports::shares(&body))
    }

    /// Unmount shares, by the field names the page gave for them.
    ///
    /// A form post rather than an API call, because that is all the player
    /// offers: the checkbox's name is the UNC path and its presence is the
    /// whole of the request.
    pub async fn remove_shares(&self, action: &str, fields: &[String]) -> Result<()> {
        // Encoded by hand: reqwest is built here with default features off,
        // and turning one on for a single form post is a heavier change than
        // the two lines it saves.
        let mut body = String::from("remove=Remove+selected+shares");
        for field in fields {
            body.push('&');
            body.push_str(&percent_encoding::utf8_percent_encode(field, FORM_FIELD).to_string());
            body.push_str("=on");
        }

        let request = self
            .http
            .post(self.web_url(action)?)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .timeout(REQUEST_TIMEOUT)
            .body(body);
        self.send(request).await.map(drop)
    }

    /// One track's technical details, as label and value.
    pub async fn technical_info(&self, uri: &str) -> Result<Vec<(String, String)>> {
        let body = self.get_text(uri, &[], REQUEST_TIMEOUT).await?;
        Ok(crate::reports::technical_info(&body))
    }

    /// The player's diagnostics, as label and value.
    pub async fn diagnostics(&self) -> Result<Vec<(String, String)>> {
        let body = self
            .get_text("/redirectToCp?href=/diagnostics", &[], REQUEST_TIMEOUT)
            .await?;
        Ok(crate::reports::diagnostics(&body))
    }

    /// Run an action, and hand back the question if the player asks one.
    ///
    /// This is how a `player-link` action is carried out: the screen document
    /// gives a complete URL — `/Play?url=Capture%3Ahw%3A…` — and the client's
    /// whole job is to fetch it. Deliberately generic, because the point of the
    /// server-driven screens is that the client does not know what the player
    /// will ask for next.
    ///
    /// The body used to be dropped. It cannot be: a player-link that would
    /// discard something answers 200 with a [`Dialog`] *instead of* acting —
    /// "Playing replaces Play Queue" is the one every track press meets once
    /// the queue has anything in it — so throwing the reply away meant the
    /// press did nothing and said nothing. `Ok(None)` is the ordinary case,
    /// where the action simply happened.
    pub async fn follow(&self, path: &str) -> Result<Option<Dialog>> {
        let body = self.get_text(path, &[], REQUEST_TIMEOUT).await?;
        crate::dialog::parse(&body)
    }

    /// One level of the tree an alarm's source is chosen from.
    ///
    /// `path` is `/RadioBrowse?…` — the top comes from `service=Alarms`, and
    /// every level below is whatever [`Station::into_path`] built from the row
    /// that was followed.
    ///
    /// [`Station::into_path`]: crate::stations::Station::into_path
    pub async fn stations(&self, path: &str) -> Result<Stations> {
        let body = self.get_text(path, &[], REQUEST_TIMEOUT).await?;
        crate::stations::parse(&body)
    }

    /// Where the choosing starts.
    pub fn station_root() -> &'static str {
        "/RadioBrowse?service=Alarms"
    }

    /// Every alarm and schedule the player holds.
    ///
    /// The time zone travels with the request. The player stores an alarm as a
    /// wall-clock time and has to know whose wall — without it, one set on a
    /// laptop in another zone goes off at the wrong hour. The official
    /// controller sends it on the read as well as the write, so this does too.
    pub async fn alarms(&self) -> Result<Alarms> {
        self.alarms_request(&[("tz", time_zone().as_str())]).await
    }

    /// Save one, creating it when `alarm.id` is zero.
    ///
    /// Everything goes out on every save: this route is a replace, not a
    /// patch, and the reply is the whole list back. `enable` is always 1
    /// because the official controller has no way to save a disarmed alarm —
    /// switching one off is [`Self::arm_alarm`] afterwards.
    pub async fn save_alarm(&self, alarm: &Alarm) -> Result<Alarms> {
        let hour = format!("{:02}", alarm.hour);
        let minute = format!("{:02}", alarm.minute);
        let days = alarm.days_field();
        let volume = alarm.volume.to_string();
        let duration = alarm.duration.to_string();
        let id = alarm.id.to_string();
        let tz = time_zone();

        let mut query: Vec<(&str, &str)> = vec![
            ("hour", &hour),
            ("minute", &minute),
            ("days", &days),
            ("volume", &volume),
            ("fadein", if alarm.fade_in { "1" } else { "0" }),
            ("enable", "1"),
            ("tz", &tz),
            ("shuffle", if alarm.shuffle { "true" } else { "false" }),
            (
                "canShuffle",
                if alarm.can_shuffle { "true" } else { "false" },
            ),
            ("useBackup", if alarm.use_backup { "true" } else { "false" }),
        ];

        // Absent, not empty: a new alarm has no id yet and the player
        // allocates one. Sending `id=0` would address an alarm that is not
        // there.
        if alarm.id != 0 {
            query.push(("id", &id));
        }
        // The two are exclusive — a length for an alarm, a finishing time for
        // a schedule — and sending both asks the player two questions at once.
        match alarm.end.as_deref() {
            Some(end) => query.push(("end", end)),
            None => query.push(("duration", &duration)),
        }
        for (key, value) in [
            ("source", alarm.source.as_deref()),
            ("service", alarm.service.as_deref()),
            ("url", alarm.url.as_deref()),
            ("image", alarm.image.as_deref()),
        ] {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                query.push((key, value));
            }
        }

        self.alarms_request(&query).await
    }

    /// Remove one.
    pub async fn delete_alarm(&self, id: u32) -> Result<Alarms> {
        self.alarms_request(&[("delete", "1"), ("id", &id.to_string())])
            .await
    }

    /// Arm or disarm one without losing it.
    pub async fn arm_alarm(&self, id: u32, on: bool) -> Result<Alarms> {
        self.alarms_request(&[
            ("id", &id.to_string()),
            ("enable", if on { "1" } else { "0" }),
        ])
        .await
    }

    /// The one route behind all four. Every one of them answers with the whole
    /// list, so nothing here ever has to re-read after a change.
    async fn alarms_request(&self, query: &[(&str, &str)]) -> Result<Alarms> {
        let body = self.get_text("/Alarms", query, REQUEST_TIMEOUT).await?;
        crate::alarms::parse(&body)
    }

    /// The whole play queue.
    ///
    /// One document however long the queue is. Worth re-reading whenever
    /// [`Status::pid`] changes, which is the player saying the queue was
    /// replaced.
    pub async fn queue(&self) -> Result<Queue> {
        self.get_xml("/Playlist", &[], REQUEST_TIMEOUT).await
    }

    /// A window onto the queue, by position, both ends included.
    ///
    /// For a queue long enough that pulling all of it to redraw a screenful
    /// would be wasteful. `length` on the result is still the whole queue, not
    /// the size of the window.
    pub async fn queue_range(&self, start: u32, end: u32) -> Result<Queue> {
        self.get_xml(
            "/Playlist",
            &[("start", &start.to_string()), ("end", &end.to_string())],
            REQUEST_TIMEOUT,
        )
        .await
    }

    /// A long-poll that yields a new [`Status`] whenever this player changes.
    pub fn watch(&self) -> StatusWatch {
        StatusWatch {
            client: self.clone(),
            etag: None,
            poll: DEFAULT_POLL,
            earliest: None,
        }
    }

    pub async fn play(&self) -> Result<()> {
        self.command("/Play", &[]).await
    }

    /// Store something in the next free preset slot.
    ///
    /// `/SetPreset` takes a name, a URL and an optional image, and answers with
    /// the whole list as it now stands — so a caller that wants to redraw need
    /// not ask again. Without an `id` it appends; the player picks the slot,
    /// which is the number printed on the remote.
    ///
    /// Confirmed on a Powernode running 4.16.22: saving answered
    /// `<presets prid="1"><preset id="1" name="…" url="…"/></presets>`, and
    /// `prid` advances on every change — which is what the Presets screen asks
    /// to be refreshed on.
    ///
    /// The URL is carried, never built. It is the player's own scheme for a
    /// station it offered and an ordinary address for one typed in, and this
    /// crate has no business inventing either.
    pub async fn save_preset(&self, preset: &crate::screen::Preset) -> Result<()> {
        let Some(url) = preset.url.as_deref() else {
            return Err(Error::Refused(
                "a preset needs something to play".to_owned(),
            ));
        };
        let mut query: Vec<(&str, &str)> = vec![("url", url)];
        if !preset.name.is_empty() {
            query.push(("name", &preset.name));
        }
        if let Some(image) = preset.image.as_deref() {
            query.push(("image", image));
        }
        let vol_str;
        if let Some(vol) = preset.volume {
            vol_str = vol.min(100).to_string();
            query.push(("volume", &vol_str));
        }
        if preset.shuffle == Some(true) {
            query.push(("shuffle", "1"));
        }
        self.command("/SetPreset", &query).await
    }

    /// What is already in the preset slots.
    ///
    /// The one preset question the player does not answer by handing it over:
    /// every other route carries its own subject, so this exists to ask
    /// whether something is a preset already. Without it the same station goes
    /// into a new slot every time it is saved.
    pub async fn presets(&self) -> Result<crate::presets::Presets> {
        self.get_xml("/Presets", &[], REQUEST_TIMEOUT).await
    }

    /// Rewrite the preset in `slot`, leaving the others alone.
    ///
    /// The same route as saving, with the slot named: `/SetPreset?id=N&…`
    /// replaces what is there rather than appending. Confirmed on a Powernode
    /// running 4.16.22 — renaming slot three left one, two and four untouched.
    ///
    /// Everything is sent, not only what changed: this is a replacement, and a
    /// field left out is a field cleared.
    pub async fn edit_preset(&self, slot: u32, preset: &crate::screen::Preset) -> Result<()> {
        if slot == 0 {
            return Err(Error::Refused("preset slot must be at least 1".to_owned()));
        }
        let Some(url) = preset.url.as_deref() else {
            return Err(Error::Refused(
                "a preset needs something to play".to_owned(),
            ));
        };
        let slot = slot.to_string();
        let mut query: Vec<(&str, &str)> = vec![("id", &slot), ("url", url)];
        if !preset.name.is_empty() {
            query.push(("name", &preset.name));
        }
        if let Some(image) = preset.image.as_deref() {
            query.push(("image", image));
        }
        let vol_str;
        if let Some(vol) = preset.volume {
            vol_str = vol.min(100).to_string();
            query.push(("volume", &vol_str));
        }
        match preset.shuffle {
            Some(true) => query.push(("shuffle", "1")),
            Some(false) => query.push(("shuffle", "0")),
            None => {}
        }
        self.command("/SetPreset", &query).await
    }

    /// Delete the preset in `slot` (`GET /SetPreset?id=<slot>&delete=1`).
    pub async fn delete_preset(&self, slot: u32) -> Result<()> {
        if slot == 0 {
            return Err(Error::Refused("preset slot must be at least 1".to_owned()));
        }
        let slot = slot.to_string();
        self.command("/SetPreset", &[("id", slot.as_str()), ("delete", "1")])
            .await
    }

    /// Download a settings backup or export file served by the player
    /// (`class="download"`), capped at 32 MiB. Returns bytes and optional
    /// filename from `Content-Disposition`.
    pub async fn download_setting(&self, url: &str) -> Result<(Vec<u8>, Option<String>)> {
        const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
        let resolved = self.resolve(&self.base, url)?;
        let request = self.http.get(resolved).timeout(Duration::from_secs(60));
        let mut response = self.send(request).await?;
        if response
            .content_length()
            .is_some_and(|n| n > MAX_DOWNLOAD_BYTES as u64)
        {
            return Err(Error::Oversized {
                device: self.id,
                limit: MAX_DOWNLOAD_BYTES,
            });
        }
        let filename = response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(extract_filename);
        let landed_url = response.url().clone();
        let mut out = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|cause| Error::Http {
            device: self.id,
            cause: cause.with_url(landed_url.clone()),
            body: String::new(),
        })? {
            if out.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
                return Err(Error::Oversized {
                    device: self.id,
                    limit: MAX_DOWNLOAD_BYTES,
                });
            }
            out.extend_from_slice(&chunk);
        }
        Ok((out, filename))
    }

    /// Upload a file to a `class="upload"` setting endpoint using
    /// `multipart/form-data` with field name `file` (capped at 32 MiB).
    pub async fn upload_setting(&self, url: &str, filename: &str, bytes: &[u8]) -> Result<String> {
        const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(Error::Refused(
                "upload file exceeds 32 MiB limit".to_owned(),
            ));
        }
        let mut boundary = "----AzzurroUploadBoundary7f9a3e2c".to_owned();
        let mut suffix: u64 = 0;
        while bytes
            .windows(boundary.len())
            .any(|w| w == boundary.as_bytes())
        {
            suffix += 1;
            boundary = format!("----AzzurroUploadBoundary7f9a3e2c_{suffix}");
        }
        let base_name = filename.rsplit(['/', '\\']).next().unwrap_or("");
        let safe_name: String = base_name
            .chars()
            .filter(|c| {
                !matches!(c, '"' | ';' | '\\' | '/') && !c.is_control() && !is_bidi_control(*c)
            })
            .collect();
        let safe_name = safe_name.trim();
        let safe_name = if safe_name.is_empty() || matches!(safe_name, "." | "..") {
            "upload.bin"
        } else {
            safe_name
        };
        let mut body = Vec::with_capacity(bytes.len().saturating_add(256));
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resolved = self.resolve(&self.base, url)?;
        let request = self
            .http
            .post(resolved)
            .header(
                reqwest::header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .timeout(Duration::from_secs(60))
            .body(body);
        let response = self.send(request).await?;
        self.body(response).await
    }

    /// Add a local SMB/CIFS share via the player's port-80 `/AddShare` API.
    pub async fn add_share(
        &self,
        sharename: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<()> {
        let mut form = String::new();
        let push_pair = |buf: &mut String, k: &str, v: &str| {
            if !buf.is_empty() {
                buf.push('&');
            }
            buf.push_str(k);
            buf.push('=');
            buf.push_str(
                &percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC)
                    .to_string(),
            );
        };
        push_pair(&mut form, "sharename", sharename);
        if let Some(u) = username.filter(|s| !s.is_empty()) {
            push_pair(&mut form, "username", u);
        }
        if let Some(p) = password.filter(|s| !s.is_empty()) {
            push_pair(&mut form, "password", p);
        }
        let request = self
            .http
            .post(self.web_url("/AddShare")?)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .timeout(REQUEST_TIMEOUT)
            .body(form);
        let response = self.send(request).await?;
        let body = self.body(response).await?;
        if let Some(msg) = crate::zones::parse_error_message(&body) {
            return Err(Error::Refused(msg));
        }
        Ok(())
    }

    /// Remove a local network share via the player's port-80 `/RemoveShare` API.
    pub async fn remove_share(&self, sharename: &str) -> Result<()> {
        let body = format!(
            "sharename={}",
            percent_encoding::utf8_percent_encode(sharename, percent_encoding::NON_ALPHANUMERIC)
        );
        let request = self
            .http
            .post(self.web_url("/RemoveShare")?)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .timeout(REQUEST_TIMEOUT)
            .body(body);
        let response = self.send(request).await?;
        let reply = self.body(response).await?;
        if let Some(msg) = crate::zones::parse_error_message(&reply) {
            return Err(Error::Refused(msg));
        }
        Ok(())
    }

    /// Trigger a music library reindex (`GET /Reindex`).
    pub async fn reindex(&self) -> Result<()> {
        self.command("/Reindex", &[]).await
    }

    /// Put the presets in a new order.
    ///
    /// **Observed, and documented nowhere.** `/Presets/edit?prid=N` answers 405
    /// to a GET and `must be application/json` to a POST with no body; the
    /// shape below was read out of the type errors the player returns, which
    /// name its own internals — `preset.BulkEdit` with a `prid` and an
    /// `ordering` of `preset.Move`.
    ///
    /// **The moves must be a complete permutation.** Each is read as "put the
    /// preset in `from` into `to`", overwriting what is there, so a slot that
    /// is a destination and not a source is destroyed — silently, with an
    /// ordinary success in reply. [`crate::screen::reordering`] is what builds
    /// them; do not hand-roll a single move.
    ///
    /// `prid` identifies the preset list as it stands. It changes on every
    /// edit, and the Presets screen asks to be refreshed when it does.
    pub async fn reorder_presets(&self, prid: u32, moves: &[crate::screen::Move]) -> Result<()> {
        if moves.is_empty() {
            return Ok(());
        }

        let mut sources: Vec<u32> = moves.iter().map(|m| m.from).collect();
        let mut targets: Vec<u32> = moves.iter().map(|m| m.to).collect();
        sources.sort_unstable();
        targets.sort_unstable();
        if sources.first().is_some_and(|&s| s == 0)
            || sources.windows(2).any(|w| w[0] == w[1])
            || sources != targets
        {
            return Err(Error::Refused(
                "preset reorder moves must be a bijection of distinct positive slots".into(),
            ));
        }

        // By hand, like the settings write above, and for the same reason:
        // this is the second and last JSON this crate sends, and it is a list
        // of pairs of numbers.
        let ordering: Vec<String> = moves
            .iter()
            .map(|m| format!("{{\"from\":{},\"to\":{}}}", m.from, m.to))
            .collect();
        let body = format!("{{\"prid\":{prid},\"ordering\":[{}]}}", ordering.join(","));

        let url = format!("/Presets/edit?prid={prid}");
        let request = self
            .http
            .post(self.resolve(&self.base, &url)?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(REQUEST_TIMEOUT)
            .body(body);
        self.send(request).await.map(drop)
    }

    /// Play a stream the caller names, rather than one the player offered.
    ///
    /// `/Play?url=` is the same route a `player-link` uses, and it takes an
    /// **ordinary URL** as readily as the player's own schemes. Confirmed on a
    /// Powernode running 4.16.22 by handing it an unreachable `http://`
    /// address: it answered `<state>stream</state>`, tried to fetch it, and
    /// fell back to `stop` with the queue untouched.
    ///
    /// Answers a [`Dialog`] instead of acting when starting this would discard
    /// the play queue, exactly as [`Self::follow`] does — a caller has to put
    /// that question to somebody rather than treat it as done.
    ///
    /// This crate does not decide what a URL may be. It carries what it is
    /// given, the way it carries every other action; a client offering a text
    /// box is the thing that knows a person typed into it, and is where a
    /// policy about schemes belongs.
    pub async fn play_url(&self, url: &str) -> Result<Option<Dialog>> {
        let body = self
            .get_text("/Play", &[("url", url)], REQUEST_TIMEOUT)
            .await?;
        crate::dialog::parse(&body)
    }

    pub async fn pause(&self) -> Result<()> {
        self.command("/Pause", &[]).await
    }

    /// Play or pause, whichever the player is not doing, in one round trip.
    pub async fn toggle(&self) -> Result<()> {
        self.command("/Pause", &[("toggle", "1")]).await
    }

    pub async fn stop(&self) -> Result<()> {
        self.command("/Stop", &[]).await
    }

    pub async fn skip(&self) -> Result<()> {
        self.command("/Skip", &[]).await
    }

    /// Previous track. On most services this restarts the current track first,
    /// exactly as the hardware remote does.
    pub async fn back(&self) -> Result<()> {
        self.command("/Back", &[]).await
    }

    pub async fn seek(&self, secs: u32) -> Result<()> {
        self.command("/Play", &[("seek", &secs.to_string())]).await
    }

    /// Jump to a position in the play queue.
    pub async fn play_queue_index(&self, index: u32) -> Result<()> {
        self.command("/Play", &[("id", &index.to_string())]).await
    }

    /// Volume as the 0-100 scale the app and the hardware both show. The player
    /// also accepts `db`, which is what it stores; this is the linear taper it
    /// maps that to.
    pub async fn set_volume(&self, level: i32) -> Result<()> {
        self.command("/Volume", &[("level", &level.clamp(0, 100).to_string())])
            .await
    }

    /// Set volume with an explicit `tell_slaves` flag (`true` adjusts the whole
    /// ad-hoc group proportionally; `false` adjusts only this player).
    pub async fn set_volume_with_slaves(&self, level: i32, tell_slaves: bool) -> Result<()> {
        self.command(
            "/Volume",
            &[
                ("level", &level.clamp(0, 100).to_string()),
                ("tell_slaves", if tell_slaves { "1" } else { "0" }),
            ],
        )
        .await
    }

    pub async fn set_mute(&self, on: bool) -> Result<()> {
        self.command("/Volume", &[("mute", if on { "1" } else { "0" })])
            .await
    }

    /// Mute or unmute with an explicit `tell_slaves` flag for ad-hoc groups.
    pub async fn set_mute_with_slaves(&self, on: bool, tell_slaves: bool) -> Result<()> {
        self.command(
            "/Volume",
            &[
                ("mute", if on { "1" } else { "0" }),
                ("tell_slaves", if tell_slaves { "1" } else { "0" }),
            ],
        )
        .await
    }

    pub async fn set_shuffle(&self, on: bool) -> Result<()> {
        self.command("/Shuffle", &[("state", if on { "1" } else { "0" })])
            .await
    }

    pub async fn set_repeat(&self, mode: Repeat) -> Result<()> {
        self.command("/Repeat", &[("state", &(mode as u8).to_string())])
            .await
    }

    /// Advance the sleep timer one step.
    ///
    /// There is no way to set a particular duration: the endpoint cycles
    /// through the player's own ladder — 15, 30, 45, 60, 90 minutes and then
    /// off — which is what the hardware remote's Sleep button does too. The new
    /// value comes back in `/Status`.
    pub async fn cycle_sleep(&self) -> Result<()> {
        self.command("/Sleep", &[]).await
    }

    pub async fn clear_queue(&self) -> Result<()> {
        self.command("/Clear", &[]).await
    }

    /// Drop only the tail the player added by itself.
    ///
    /// Autofill appends tracks the player picked when the queue would otherwise
    /// have run out. This removes those and leaves what was put there on
    /// purpose.
    pub async fn clear_autofill(&self) -> Result<()> {
        self.command("/Clear", &[("nextlist", "1")]).await
    }

    /// Take the track at `from` out of the queue and put it back at `to`.
    ///
    /// The parameter names read backwards — the destination is `new` and the
    /// source is `old` — and the player gives no hint which is which, so the
    /// order was settled on hardware: with a thirteen-track queue,
    /// `Move?new=10&old=12` moved the last track up to position ten and left
    /// everything else in order.
    ///
    /// Positions are absolute queue indices, the same ones `/Play?id=` and
    /// `/Delete?id=` use, and the same one `/Status` reports as `song`.
    pub async fn move_queue_item(&self, from: u32, to: u32) -> Result<()> {
        self.command(
            "/Move",
            &[("new", &to.to_string()), ("old", &from.to_string())],
        )
        .await
    }

    /// Take one track out of the queue.
    ///
    /// Everything after it shifts down, so a caller removing several has to
    /// work from the end or re-read in between.
    pub async fn delete_queue_item(&self, index: u32) -> Result<()> {
        self.command("/Delete", &[("id", &index.to_string())]).await
    }

    /// Save the queue as a playlist under `name`.
    ///
    /// The older of the two ways the player offers. The other is a round trip
    /// through `/AddToPlaylistOptions?saveQueue=1`, which returns a document
    /// naming the services that will accept a playlist and the ones that will
    /// not; this one skips the choosing and saves to the player's own list.
    pub async fn save_queue(&self, name: &str) -> Result<()> {
        self.command("/Save", &[("name", name)]).await
    }

    /// Load one of the player's stored presets, the numbers the hardware
    /// buttons and the app's preset list both use.
    pub async fn load_preset(&self, id: u32) -> Result<()> {
        self.command("/Preset", &[("id", &id.to_string())]).await
    }

    /// Group `slave` under this player. Called on the master.
    pub async fn add_slave(&self, slave: DeviceId) -> Result<()> {
        self.command(
            "/AddSlave",
            &[
                ("slave", &slave.host.to_string()),
                ("port", &slave.port.to_string()),
            ],
        )
        .await
    }

    /// Group multiple slaves under this player in one `/AddSlave` call.
    pub async fn add_slaves(&self, slaves: &[DeviceId]) -> Result<()> {
        if slaves.is_empty() {
            return Ok(());
        }
        let hosts = slaves
            .iter()
            .map(|s| s.host.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let ports = slaves
            .iter()
            .map(|s| s.port.to_string())
            .collect::<Vec<_>>()
            .join(",");
        self.get_text(
            "/AddSlave",
            &[("slaves", &hosts), ("ports", &ports)],
            ZONE_TIMEOUT,
        )
        .await
        .map(drop)
    }

    /// Break `slave` out of this player's group. Called on the master.
    pub async fn remove_slave(&self, slave: DeviceId) -> Result<()> {
        self.command(
            "/RemoveSlave",
            &[
                ("slave", &slave.host.to_string()),
                ("port", &slave.port.to_string()),
            ],
        )
        .await
    }

    /// Remove `slave` with `force=0|1` and `schemaVersion`. When `force` is
    /// false and the player returns an `<error>` prompt (e.g. removing the
    /// master from an active group), returns `Ok(Some(message))` so the caller
    /// can ask for confirmation and retry with `force = true`.
    pub async fn remove_slave_checked(
        &self,
        slave: DeviceId,
        force: bool,
    ) -> Result<Option<String>> {
        let host = slave.host.to_string();
        let port = slave.port.to_string();
        let force_flag = if force { "1" } else { "0" };
        let body = self
            .get_text(
                "/RemoveSlave",
                &[
                    ("slave", &host),
                    ("port", &port),
                    ("force", force_flag),
                    ("schemaVersion", SCHEMA_VERSION),
                ],
                REQUEST_TIMEOUT,
            )
            .await?;
        if let Some(msg) = crate::zones::parse_error_message(&body) {
            if force {
                return Err(Error::Refused(msg));
            }
            return Ok(Some(msg));
        }
        Ok(None)
    }

    /// Break multiple slaves out of this player's group in one `/RemoveSlave` call.
    pub async fn remove_slaves(&self, slaves: &[DeviceId]) -> Result<()> {
        if slaves.is_empty() {
            return Ok(());
        }
        let hosts = slaves
            .iter()
            .map(|s| s.host.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let ports = slaves
            .iter()
            .map(|s| s.port.to_string())
            .collect::<Vec<_>>()
            .join(",");
        self.command("/RemoveSlave", &[("slaves", &hosts), ("ports", &ports)])
            .await
    }

    /// Create a persistent fixed group (stereo pair, multi-player group, or
    /// home theater surround zone) with this player as master.
    pub async fn create_fixed_group(&self, spec: &crate::zones::FixedGroupSpec) -> Result<()> {
        if spec.slave_ids().contains(&self.id) {
            return Err(Error::Refused(
                "a fixed group master cannot also be listed as a slave".to_owned(),
            ));
        }
        let pairs = spec.to_query()?;
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = self.get_text("/AddSlave", &borrowed, ZONE_TIMEOUT).await?;
        if let Some(msg) = crate::zones::parse_error_message(&body) {
            return Err(Error::Refused(msg));
        }
        Ok(())
    }

    /// Dissolve a fixed group, using the master's `zoneUngroup` path when
    /// advertised or falling back to `/RemoveSlave?slaves=…&ports=…`.
    pub async fn remove_fixed_group(
        &self,
        zone_ungroup: Option<&str>,
        slaves: &[DeviceId],
    ) -> Result<()> {
        if let Some(path) = zone_ungroup.filter(|p| !p.trim().is_empty()) {
            let body = self.get_text(path, &[], ZONE_TIMEOUT).await?;
            if let Some(msg) = crate::zones::parse_error_message(&body) {
                return Err(Error::Refused(msg));
            }
            return Ok(());
        }
        if slaves.is_empty() {
            return Err(Error::Refused(
                "no fixed-group slaves to ungroup".to_owned(),
            ));
        }
        let hosts = slaves
            .iter()
            .map(|s| s.host.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let ports = slaves
            .iter()
            .map(|s| s.port.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let body = self
            .get_text(
                "/RemoveSlave",
                &[("slaves", &hosts), ("ports", &ports)],
                ZONE_TIMEOUT,
            )
            .await?;
        if let Some(msg) = crate::zones::parse_error_message(&body) {
            return Err(Error::Refused(msg));
        }
        Ok(())
    }

    /// Pair a wireless Subwoofer+ to this player.
    pub async fn pair_subwoofer(&self, sub: DeviceId) -> Result<()> {
        let host = sub.host.to_string();
        let port = sub.port.to_string();
        let body = self
            .get_text(
                "/AddSlave",
                &[
                    ("slave", &host),
                    ("port", &port),
                    ("slaveChannelMode", "subwoofer"),
                    ("pairSlave", "1"),
                ],
                ZONE_TIMEOUT,
            )
            .await?;
        if let Some(msg) = crate::zones::parse_error_message(&body) {
            return Err(Error::Refused(msg));
        }
        Ok(())
    }

    /// List secondary speakers waiting to pair with this primary unit.
    pub async fn unpaired_slaves(&self) -> Result<Vec<crate::zones::UnpairedSlave>> {
        let body = self
            .get_text("/GetUnpairedSlaves", &[], REQUEST_TIMEOUT)
            .await?;
        crate::zones::parse_unpaired_slaves(&body)
    }

    /// Pair a secondary speaker using the `pairUrl` returned by
    /// [`Self::unpaired_slaves`].
    pub async fn pair_secondary(
        &self,
        pair_url: &str,
        master_channel: crate::zones::ChannelMode,
        slave_channel: crate::zones::ChannelMode,
    ) -> Result<Option<crate::zones::PairedZoneSlave>> {
        let body = self
            .get_text(
                pair_url,
                &[
                    ("channelMode", master_channel.as_str()),
                    ("slaveChannelMode", slave_channel.as_str()),
                ],
                ZONE_TIMEOUT,
            )
            .await?;
        crate::zones::parse_add_slave(&body)
    }

    /// Read per-channel trim from `/SlaveVolume` (directly on a pre-3.16 slave
    /// when `slave` is `None`, or proxied through a zone controller when `Some`).
    pub async fn slave_volume(&self, slave: Option<DeviceId>) -> Result<crate::zones::SlaveVolume> {
        let body = match slave {
            Some(s) => {
                let host = s.host.to_string();
                let port = s.port.to_string();
                self.get_text(
                    "/SlaveVolume",
                    &[("slave", &host), ("port", &port)],
                    REQUEST_TIMEOUT,
                )
                .await?
            }
            None => self.get_text("/SlaveVolume", &[], REQUEST_TIMEOUT).await?,
        };
        crate::zones::parse_slave_volume(&body)
    }

    /// Adjust per-channel trim in dB on `/SlaveVolume`.
    pub async fn set_slave_volume(
        &self,
        slave: Option<DeviceId>,
        db: f32,
    ) -> Result<crate::zones::SlaveVolume> {
        if !db.is_finite() {
            return Err(Error::Refused("slave volume dB must be finite".to_owned()));
        }
        let db_str = format!("{db:.1}");
        let body = match slave {
            Some(s) => {
                let host = s.host.to_string();
                let port = s.port.to_string();
                self.get_text(
                    "/SlaveVolume",
                    &[("slave", &host), ("port", &port), ("db", &db_str)],
                    REQUEST_TIMEOUT,
                )
                .await?
            }
            None => {
                self.get_text("/SlaveVolume", &[("db", &db_str)], REQUEST_TIMEOUT)
                    .await?
            }
        };
        crate::zones::parse_slave_volume(&body)
    }

    /// Start or stop a speaker identification / calibration test tone.
    pub async fn play_test_sound(
        &self,
        on: bool,
        volume: u8,
        pink_noise: bool,
        channel: Option<&str>,
    ) -> Result<()> {
        let sound = if on { "1" } else { "0" };
        let vol = volume.min(100).to_string();
        let mut query: Vec<(&str, &str)> = vec![("sound", sound), ("volume", &vol)];
        if pink_noise {
            query.push(("type", "pinknoise"));
        }
        if let Some(ch) = channel.filter(|c| !c.is_empty()) {
            query.push(("channel", ch));
        }
        self.command("/PlayTestSound", &query).await
    }

    /// Transfer active playback and queue from this player to `target`.
    pub async fn move_playback(&self, target: DeviceId) -> Result<()> {
        let host = target.host.to_string();
        let port = target.port.to_string();
        self.command("/MovePlayback", &[("id", &host), ("port", &port)])
            .await
    }

    /// Switch an external chassis input (e.g. NAD / DALI Sound Hub).
    pub async fn set_external_source(&self, id: &str) -> Result<()> {
        self.command("/ExternalSource", &[("id", id)]).await
    }

    /// Rename this player (`GET /Name?set=...`).
    pub async fn rename(&self, name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(Error::Refused("a player name cannot be empty".to_owned()));
        }
        self.command("/Name", &[("set", trimmed)]).await
    }

    /// Mark a freshly configured player as initialized.
    pub async fn set_initialized(&self) -> Result<()> {
        self.command("/SetInitialized", &[]).await
    }

    /// Read the player's quick audio preset / listening mode list from
    /// `SyncStatus::effective_audio_preset_url()`.
    pub async fn audio_preset(&self, path: &str) -> Result<crate::zones::AudioPreset> {
        let body = self.get_text(path, &[], REQUEST_TIMEOUT).await?;
        crate::zones::parse_audio_preset(&body)
    }

    /// Select an audio preset / listening mode (`POST <url>` with `{"preset":"<name>"}`).
    pub async fn set_audio_preset(&self, url: &str, name: &str) -> Result<()> {
        self.set_audio_preset_field(url, "preset", name).await
    }

    /// Select an audio preset / listening mode using the setting's declared
    /// JSON key (`AudioPreset::name`, defaulting to `"preset"`).
    pub async fn set_audio_preset_field(&self, url: &str, field: &str, value: &str) -> Result<()> {
        let key = if field.trim().is_empty() {
            "preset"
        } else {
            field.trim()
        };
        let body = format!("{{{}:{}}}", json_string(key), json_string(value));
        let request = self
            .http
            .post(self.resolve(&self.base, url)?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(REQUEST_TIMEOUT)
            .body(body);
        self.send(request).await.map(drop)
    }

    /// Read paired and discovered Bluetooth audio output devices (`/BTDevices`).
    pub async fn bluetooth_devices(
        &self,
        etag: Option<&str>,
        timeout: Option<u32>,
    ) -> Result<crate::zones::BluetoothDevices> {
        let timeout_s = timeout.map(|t| t.to_string());
        let mut query: Vec<(&str, &str)> = Vec::new();
        if let Some(ref t) = timeout_s {
            query.push(("timeout", t));
        }
        if let Some(e) = etag.map(str::trim).filter(|s| !s.is_empty()) {
            query.push(("etag", e));
        }
        let req_timeout = timeout
            .map(|t| Duration::from_secs(u64::from(t)).saturating_add(POLL_SLACK))
            .unwrap_or(REQUEST_TIMEOUT);
        let body = self.get_text("/BTDevices", &query, req_timeout).await?;
        crate::zones::parse_bluetooth_devices(&body)
    }

    /// Trigger a Bluetooth headphones scan (`/BTDevices?refresh=1`).
    pub async fn bluetooth_refresh(&self) -> Result<crate::zones::BluetoothDevices> {
        let body = self
            .get_text("/BTDevices", &[("refresh", "1")], REQUEST_TIMEOUT)
            .await?;
        crate::zones::parse_bluetooth_devices(&body)
    }

    /// Connect to a Bluetooth headphones device by `id`.
    pub async fn bluetooth_connect(&self, id: &str) -> Result<crate::zones::BluetoothDevices> {
        let body = self
            .get_text("/BTDevices", &[("connect", id)], REQUEST_TIMEOUT)
            .await?;
        crate::zones::parse_bluetooth_devices(&body)
    }

    /// Disconnect the active Bluetooth headphones device.
    pub async fn bluetooth_disconnect(&self) -> Result<crate::zones::BluetoothDevices> {
        let body = self
            .get_text("/BTDevices", &[("disconnect", "1")], REQUEST_TIMEOUT)
            .await?;
        crate::zones::parse_bluetooth_devices(&body)
    }

    /// Unpair / forget a Bluetooth headphones device by `id`.
    pub async fn bluetooth_unpair(&self, id: &str) -> Result<crate::zones::BluetoothDevices> {
        let body = self
            .get_text("/BTDevices", &[("unpair", id)], REQUEST_TIMEOUT)
            .await?;
        crate::zones::parse_bluetooth_devices(&body)
    }
}

/// Best-effort safe `filename="..."` extraction from `Content-Disposition`.
fn extract_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let Some((key, rest)) = part.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("filename") {
            continue;
        }
        let trimmed = rest.trim().trim_matches('"');
        let leaf = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
        let clean: String = leaf
            .chars()
            .filter(|c| {
                !matches!(c, '/' | '\\' | ':' | '"' | '\0')
                    && !c.is_control()
                    && !is_bidi_control(*c)
            })
            .collect();
        let clean = clean.trim();
        if !clean.is_empty() && !matches!(clean, "." | "..") && !clean.starts_with('.') {
            return Some(clean.to_owned());
        }
    }
    None
}

/// A JSON string literal, quotes and all.
fn json_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for c in raw.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl From<reqwest::Error> for Error {
    fn from(cause: reqwest::Error) -> Self {
        // Only reachable from client construction, which has no device yet.
        Error::Http {
            device: DeviceId::at(std::net::Ipv4Addr::UNSPECIFIED),
            cause,
            body: String::new(),
        }
    }
}

/// What a player said alongside a 4xx or 5xx, cut to fit an error message.
///
/// Read only as far as a message needs: this is a reply the caller has
/// already decided is a failure, so there is nothing further in it worth
/// waiting for. A body that cannot be read is no explanation, not a second
/// error.
async fn explanation(mut response: reqwest::Response) -> String {
    const ENOUGH: usize = 1024;
    let status = response.status();
    let mut buffer = Vec::new();
    while buffer.len() < ENOUGH {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = (ENOUGH - buffer.len()).min(chunk.len());
                buffer.extend_from_slice(&chunk[..take]);
            }
            _ => break,
        }
    }
    told(status, &String::from_utf8_lossy(&buffer))
}

/// The part of an error reply's body worth putting in a message.
///
/// The port-80 web server is likely to answer a missing route with a small
/// HTML page, and markup in a toast is noise, so a body that starts as a tag
/// has its tags taken off; one that does not is left alone, because a plain
/// reason may well contain a `<`. Whitespace is folded either way, since a
/// line break would split a toast.
///
/// What is left is dropped if it only says the status again — `404 Not Found
/// Not Found`, from a page's title and heading — because the message already
/// says that. Anything more, `must be application/json`, is kept.
fn told(status: reqwest::StatusCode, body: &str) -> String {
    let body = body.trim_start();
    let text = if body.starts_with('<') {
        crate::reports::strip_tags(body)
    } else {
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let mut rest = text.to_lowercase().replace(status.as_str(), "");
    if let Some(words) = status.canonical_reason() {
        rest = rest.replace(&words.to_lowercase(), "");
    }
    if !rest.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    snippet(&text)
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200E}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn strip_terminal_controls_bounded(text: &str, limit: usize) -> (String, bool) {
    let mut out = String::with_capacity(text.len().min(limit));
    let mut truncated = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let visible = match c {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: runs through the final byte in 0x40..=0x7e.
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                    continue;
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    // OSC/DCS/SOS/PM/APC: runs until BEL or ST.
                    while let Some(next) = chars.next() {
                        if next == '\x07' || next == '\u{009c}' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
                Some(next) if (' '..='~').contains(&next) => {
                    chars.next();
                    continue;
                }
                _ => continue,
            },
            '\u{009b}' => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
                continue;
            }
            '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                while let Some(next) = chars.next() {
                    if next == '\x07' || next == '\u{009c}' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
                continue;
            }
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() || is_bidi_control(c) => continue,
            c => c,
        };
        if out.is_empty() && visible.is_whitespace() {
            continue;
        }
        if out.len() + visible.len_utf8() <= limit {
            out.push(visible);
        } else if !visible.is_whitespace() {
            truncated = true;
            break;
        }
    }
    (out, truncated)
}

/// The head of a response, for an error message.
///
/// Enough to recognize the document and see which element went wrong, short
/// enough to sit on one log line. Cut on a character boundary: a player's
/// track titles are UTF-8 and slicing bytes would panic on the one document
/// anyone actually needs to read. Terminal control sequences and Unicode BiDi
/// overrides are stripped so a player body cannot forge terminal output.
pub(crate) fn snippet(body: &str) -> String {
    const LIMIT: usize = 240;
    let (clean, truncated) = strip_terminal_controls_bounded(body, LIMIT);
    let clean = clean.trim_end();
    if truncated {
        format!("{clean}…")
    } else {
        clean.to_owned()
    }
}

/// Sanitize a URL or path before surfacing it in an error message: strip any
/// userinfo, query parameters, fragments, and terminal control characters so
/// credentials or secrets never leak into logs or UI toasts.
pub(crate) fn sanitize_url(raw: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(raw) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return snippet(parsed.as_str());
    }
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let without_userinfo = match without_query.rsplit_once('@') {
        Some((_, after)) => after,
        None => without_query,
    };
    snippet(without_userinfo)
}

/// A long-poll on one player's `/Status`.
///
/// Each call to [`StatusWatch::next`] blocks until something about the player
/// changes, or until the poll timeout expires and the player answers with the
/// document unchanged. Either way the answer is current, so a caller can treat
/// every return as "here is the state now" and never needs a separate poll.
///
/// Errors are returned rather than retried. A controller should back off and
/// call `next` again: the etag is kept, so a reconnection resumes rather than
/// restarting, and [`StatusWatch::forget_etag`] forces a full read when the
/// caller wants one.
pub struct StatusWatch {
    client: Client,
    etag: Option<String>,
    poll: Duration,
    /// When the next request may go out, where the last one came back
    /// unchanged and early. See [`MIN_POLL`].
    earliest: Option<Instant>,
}

impl StatusWatch {
    /// Override how long each poll is held open.
    pub fn with_poll(mut self, poll: Duration) -> Self {
        self.poll = poll;
        self
    }

    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }

    /// Drop the etag, so the next call returns immediately with current state
    /// instead of waiting for a change.
    pub fn forget_etag(&mut self) {
        self.etag = None;
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn next(&mut self) -> Result<Status> {
        // Waited out before the request rather than after the reply, so that
        // the floor is on how often this asks and never on how quickly the
        // caller hears an answer.
        if let Some(earliest) = self.earliest.take()
            && let Some(left) = earliest.checked_duration_since(Instant::now())
        {
            tokio::time::sleep(left).await;
        }

        let asked_at = Instant::now();
        let seconds = self.poll.as_secs().to_string();
        let asked_with = self.etag.clone();
        let mut query: Vec<(&str, &str)> = vec![("timeout", &seconds)];
        if let Some(etag) = &asked_with {
            query.push(("etag", etag));
        }

        let status: Status = self
            .client
            .get_xml("/Status", &query, self.poll.saturating_add(POLL_SLACK))
            .await?;
        // The same etag back is the player saying nothing has changed, which
        // is the answer a poll that came back early has no business asking
        // again straight away. See [`MIN_POLL`].
        let unchanged = asked_with.as_deref() == Some(status.etag.as_str());
        let floor = if unchanged {
            MIN_POLL
        } else {
            MIN_CHANGED_POLL
        };
        self.earliest = Some(asked_at + floor);
        self.etag = Some(status.etag.clone());
        Ok(status)
    }
}

/// Build the query for `/upgrade`.
///
/// `scope` is `check` or `this`. A member turns the request into one asked of
/// *this* player about *that* one, which is what the official controller does
/// for a zone: `&slave=<host>&port=<port>`.
///
/// A free function so the shape can be tested without a player to send it to,
/// which matters more here than usual — the confirmed half of this route was
/// run against hardware and the `slave` half never has been.
fn upgrade_query(scope: &str, member: Option<crate::DeviceId>) -> Vec<(&'static str, String)> {
    let scope = match scope {
        "this" => "this",
        _ => "check",
    };
    let mut query = vec![("upgrade", scope.to_owned())];
    if let Some(member) = member {
        // Bare, the way every other host in this crate goes on a query: the
        // player is asked for an address it can reach, not for a URL.
        query.push(("slave", member.host.to_string()));
        query.push(("port", member.port.to_string()));
    }
    query
}

/// A filled-in form, encoded the way a browser would post it.
///
/// `values` holds what was typed or chosen, by field name. A switch's entry is
/// only whether it is on — anything but empty — because what a ticked box
/// sends is the page's business, not the editor's: its own `value`, kept on
/// the [`crate::forms::Field`]. An unticked box sends nothing at all. Posting
/// `name=` for it, as this used to, told the player it was set.
///
/// A set of radios with none checked sends nothing either, and for the same
/// reason. The editor holds no entry for it until one is picked, so it is not
/// among `values` to send; a radio or option whose own value is `""` and that
/// was checked, picked or selected still sends `name=`, as a browser does. An
/// empty entry that is none of the field's own values is not a pick at all and
/// is left out too, so a caller holding an unset group as empty posts nothing
/// for it either.
fn form_body(
    form: &crate::forms::Form,
    values: &std::collections::BTreeMap<String, String>,
    pressed: &crate::forms::Submit,
) -> String {
    let fields: std::collections::BTreeMap<&str, &crate::forms::Field> = form
        .fields
        .iter()
        .map(|field| (field.name.as_str(), field))
        .collect();

    let mut body = String::new();
    // Hidden first, then what was filled in, then the button. The player
    // reads the last of a repeated name, and nothing here repeats, but the
    // order is the page's own and worth keeping.
    let pairs = form
        .hidden
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .chain(
            values
                .iter()
                .filter_map(|(k, v)| match fields.get(k.as_str()) {
                    Some(field) if field.kind == crate::forms::Kind::Switch => {
                        (!v.is_empty()).then_some((k.as_str(), field.value.as_str()))
                    }
                    Some(field)
                        if field.kind == crate::forms::Kind::Choice
                            && v.is_empty()
                            && !field.choices.iter().any(|c| c.value.is_empty()) =>
                    {
                        None
                    }
                    _ => Some((k.as_str(), v.as_str())),
                }),
        )
        // A nameless button contributes nothing to the body; it is the only
        // thing its form does, so pressing it is the whole message.
        .chain(
            (!pressed.name.is_empty()).then_some((pressed.name.as_str(), pressed.label.as_str())),
        );

    for (key, value) in pairs {
        if !body.is_empty() {
            body.push('&');
        }
        body.push_str(&percent_encoding::utf8_percent_encode(key, FORM_FIELD).to_string());
        body.push('=');
        body.push_str(&percent_encoding::utf8_percent_encode(value, FORM_FIELD).to_string());
    }
    body
}

#[cfg(test)]
mod tests {

    /// A ticked box sends the value the page gave it and an unticked one sends
    /// nothing, whatever the editor holds for either.
    #[test]
    fn a_form_posts_switches_the_way_a_browser_does() {
        use crate::forms::{Choice, Field, Form, Kind, Submit};

        let form = Form {
            action: "/x".to_owned(),
            post: true,
            fields: vec![
                Field {
                    name: "on".to_owned(),
                    kind: Kind::Switch,
                    value: "1".to_owned(),
                    ..Field::default()
                },
                Field {
                    name: "off".to_owned(),
                    kind: Kind::Switch,
                    value: "on".to_owned(),
                    checked: true,
                    ..Field::default()
                },
                Field {
                    name: "user".to_owned(),
                    ..Field::default()
                },
                Field {
                    name: "band".to_owned(),
                    kind: Kind::Choice,
                    choices: vec![choice("2g"), choice("5g")],
                    ..Field::default()
                },
                Field {
                    name: "carrier".to_owned(),
                    kind: Kind::Choice,
                    choices: vec![
                        Choice {
                            selected: true,
                            ..choice("")
                        },
                        choice("att"),
                    ],
                    ..Field::default()
                },
            ],
            hidden: [("service".to_owned(), "Qobuz".to_owned())].into(),
            submits: Vec::new(),
        };
        let mut values: std::collections::BTreeMap<String, String> = [
            ("on".to_owned(), "on".to_owned()),
            ("off".to_owned(), String::new()),
            ("user".to_owned(), String::new()),
            ("band".to_owned(), String::new()),
            ("carrier".to_owned(), String::new()),
        ]
        .into();
        let pressed = Submit {
            name: "login".to_owned(),
            label: "Login".to_owned(),
        };

        // `off` is absent though the page had it ticked: what goes back is
        // what the editor holds now. An empty text field still goes back empty.
        // Radios nobody checked are absent too, while a select whose chosen
        // option is the empty one says so, both as a browser does.
        assert_eq!(
            super::form_body(&form, &values, &pressed),
            "service=Qobuz&carrier=&on=1&user=&login=Login"
        );

        // Once one is picked, it goes.
        values.insert("band".to_owned(), "5g".to_owned());
        assert_eq!(
            super::form_body(&form, &values, &pressed),
            "service=Qobuz&band=5g&carrier=&on=1&user=&login=Login"
        );
    }

    /// A radio whose own value is empty is sent only once it is picked. Until
    /// then the group holds no entry, which is what a browser sends for it.
    #[test]
    fn an_empty_valued_radio_is_sent_only_once_picked() {
        use crate::forms::{Field, Form, Kind, Submit};

        let form = Form {
            action: "/x".to_owned(),
            post: true,
            fields: vec![Field {
                name: "mode".to_owned(),
                kind: Kind::Choice,
                choices: vec![choice(""), choice("x")],
                ..Field::default()
            }],
            ..Form::default()
        };
        let pressed = Submit::default();
        let mut values = std::collections::BTreeMap::new();

        assert_eq!(super::form_body(&form, &values, &pressed), "");
        values.insert("mode".to_owned(), String::new());
        assert_eq!(super::form_body(&form, &values, &pressed), "mode=");
    }

    fn choice(value: &str) -> crate::forms::Choice {
        crate::forms::Choice {
            value: value.to_owned(),
            label: value.to_owned(),
            selected: false,
        }
    }

    /// An error page's markup comes off, and a page that only restates the
    /// status is no explanation at all.
    #[test]
    fn an_error_page_is_read_for_what_it_adds() {
        let not_found = reqwest::StatusCode::NOT_FOUND;
        assert_eq!(
            told(
                not_found,
                "<html><head><title>404 Not Found</title></head>\n<body><h1>Not Found</h1></body></html>"
            ),
            ""
        );
        assert_eq!(
            told(
                not_found,
                "<!DOCTYPE html><html><body><p>no preset&#34;3&#34;</p></body></html>"
            ),
            "no preset\"3\""
        );
        // Not markup, so kept whole, `<` and all.
        assert_eq!(
            told(
                reqwest::StatusCode::BAD_REQUEST,
                "must be\n  < 10 &amp; json"
            ),
            "must be < 10 &amp; json"
        );
        assert_eq!(told(not_found, "  \n"), "");
    }

    #[test]
    fn a_zone_out_of_every_form_it_is_written_in() {
        // What the Flatpak sandbox actually holds, both of them.
        assert_eq!(zone_name("US/Eastern"), Some("US/Eastern"));
        assert_eq!(
            zone_name("../usr/share/zoneinfo/US/Eastern"),
            Some("US/Eastern")
        );
        assert_eq!(
            zone_name("/usr/share/zoneinfo/America/Argentina/Ushuaia"),
            Some("America/Argentina/Ushuaia"),
            "a three-part zone keeps all of it"
        );
        // `TZ` may be written with a leading colon.
        assert_eq!(zone_name(":Europe/Rome"), Some("Europe/Rome"));
        assert_eq!(zone_name(" Europe/Rome\n"), Some("Europe/Rome"));
        // The one zone with no area in front of it.
        assert_eq!(zone_name("UTC"), Some("UTC"));

        // Not zones. `TZ` also takes a POSIX rule like `EST5EDT,M3.2.0`, which
        // names no zone the player could look up, so it is refused rather than
        // sent.
        assert_eq!(zone_name(""), None);
        assert_eq!(zone_name("EST5EDT,M3.2.0"), None);
        assert_eq!(zone_name("Eastern"), None);
        assert_eq!(zone_name("/"), None);
    }
    use super::*;

    fn client() -> Client {
        // See the note on `Client::new`: another crate in this workspace wants
        // https for cover art, and feature unification means reqwest here
        // demands a provider too. Installing it repeatedly is harmless — the
        // second call reports that one is already in place.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::new("192.0.2.155:11000".parse().unwrap()).unwrap()
    }

    fn client_at(addr: std::net::SocketAddr) -> Client {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::new(format!("{addr}").parse().unwrap()).unwrap()
    }

    /// A listener that answers every request with `body`, then a chunked run
    /// of `flood` filler chunks. Returns the address to point a client at.
    ///
    /// Hand-rolled rather than pulled from a crate: one endpoint answering one
    /// shape of request is less code than wiring a server in, and this needs
    /// to speak a *deliberately* malformed conversation — an endless body —
    /// which a well-behaved server would not offer to produce.
    /// Read the request before answering it.
    ///
    /// Windows sends RST rather than FIN when a socket is closed with unread
    /// data still in its receive buffer, and the client then loses the reply it
    /// had already been sent — WSAECONNABORTED, code 10053, in place of the
    /// body. These servers wrote and dropped, which is invisible on Linux and
    /// failed every one of these tests on a Windows runner.
    async fn drain(socket: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        let mut byte = [0u8; 1024];
        while let Ok(read) = socket.read(&mut byte).await {
            if read == 0 {
                break;
            }
            head.extend_from_slice(&byte[..read]);
            // The whole of a GET is its head; nothing here sends a body.
            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    }

    async fn serve(body: &'static str, flood: usize) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            drain(&mut socket).await;

            let head = if flood == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_owned()
            };
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }

            // 64 KiB a chunk, never terminated. A client that buffers whatever
            // arrives keeps every one of them.
            let chunk = format!("{:x}\r\n{}\r\n", 65536, "x".repeat(65536));
            for _ in 0..flood {
                if socket.write_all(chunk.as_bytes()).await.is_err() {
                    return;
                }
            }
        });

        addr
    }

    /// A player that answers its long poll from memory is not a reason to ask
    /// it again as fast as the loopback will carry it.
    ///
    /// The fake player is exactly that server — `/Status` comes back from a
    /// map, timeout parameter and all — and so is any cache sitting between a
    /// controller and a real one.
    #[tokio::test]
    async fn an_unchanged_reply_is_not_asked_for_again_at_once() {
        let player = fake_player::Player::with_routes(vec![(
            "/Status",
            fake_player::fixtures::status_stopped().to_owned(),
        )])
        .await;
        let mut watch = client_at(player.address()).watch();

        // The first answer is a change, there having been nothing before it,
        // and the poll after one goes straight back out.
        let opened = Instant::now();
        watch.next().await.expect("the first status");
        watch.next().await.expect("and the second");
        assert!(
            opened.elapsed() < MIN_POLL,
            "a reply that carried a change is followed at once"
        );

        // That second one sent the etag the first gave it and got the same
        // document back, which is the player saying nothing has happened.
        // Before the floor, this is where the loop spun.
        let unchanged = Instant::now();
        watch.next().await.expect("and the third");
        assert!(
            unchanged.elapsed() >= MIN_POLL,
            "an unchanged reply was asked for again in {:?}",
            unchanged.elapsed()
        );
        assert_eq!(player.asked().len(), 3, "three polls and no more");
    }

    #[tokio::test]
    async fn an_ordinary_reply_is_read_whole() {
        let addr = serve("<status><volume>21</volume></status>", 0).await;
        let c = client_at(addr);
        assert_eq!(
            c.get_text("/Status", &[], REQUEST_TIMEOUT).await.unwrap(),
            "<status><volume>21</volume></status>"
        );
    }

    #[tokio::test]
    async fn a_reply_that_never_ends_is_refused_rather_than_buffered() {
        // Twice the cap in chunks, with no terminating chunk: without a limit
        // this is bounded only by the timeout and the speed of the link.
        let addr = serve("", 2 * MAX_BODY / 65536).await;
        let c = client_at(addr);

        match c.get_text("/Status", &[], REQUEST_TIMEOUT).await {
            Err(Error::Oversized { limit, .. }) => assert_eq!(limit, MAX_BODY),
            other => panic!("expected Oversized, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_declared_length_over_the_cap_is_refused_before_reading() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            drain(&mut socket).await;
            // Claims a gigabyte and sends almost none of it.
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\nxxxx",
                1024 * 1024 * 1024
            );
            let _ = socket.write_all(head.as_bytes()).await;
        });

        let c = client_at(addr);
        assert!(matches!(
            c.get_text("/Status", &[], REQUEST_TIMEOUT).await,
            Err(Error::Oversized { .. })
        ));
    }

    #[test]
    fn a_path_may_not_move_the_request_off_the_player() {
        let c = client();

        // Refused: each of these resolves to a host that is not the player.
        for path in [
            "//evil.example/x",
            "\\\\evil.example/x",
            "http://evil.example/x",
            "https://evil.example/x",
        ] {
            assert!(
                matches!(c.resolve(&c.base, path), Err(Error::OffPlayer { .. })),
                "{path:?} was allowed off the player"
            );
            assert!(
                matches!(c.web_url(path), Err(Error::OffPlayer { .. })),
                "{path:?} was allowed off the player's web UI"
            );
        }

        // Allowed, and this is the interesting half. Concatenating `@…` onto
        // the base was the original hole: `http://192.0.2.155:11000` followed
        // by `@evil.example/x` parses with the player as *userinfo* and
        // `evil.example` as the host. Resolving instead of concatenating makes
        // it what it looks like — a path segment on the player — so the host
        // check never has to see it. Both halves are load-bearing: resolution
        // handles this one, the host check handles the four above.
        for path in ["@evil.example/x", "@127.0.0.1:1/x"] {
            let url = c.resolve(&c.base, path).expect(path);
            assert_eq!(url.host_str(), Some("192.0.2.155"), "{path}");
            assert_eq!(url.path(), format!("/{path}"));
        }
    }

    /// A settings `<webview>` names its page itself, and that name reaches the
    /// desktop's opener, so it has to come out as a page on the player.
    #[test]
    fn a_web_ui_page_is_an_http_page_on_the_player() {
        let c = client();

        // The shapes it arrives in: absolute, as a Powernode writes it, and
        // relative.
        assert_eq!(
            c.web_url("http://192.0.2.155:80/sharecfg?noheader=1")
                .expect("absolute"),
            "http://192.0.2.155/sharecfg?noheader=1"
        );
        assert_eq!(
            c.web_url("/wificfg?noheader=1").expect("relative"),
            "http://192.0.2.155/wificfg?noheader=1"
        );

        // The player's own host, under a scheme that is not a web page. The
        // first is the one the host check alone let through.
        for url in [
            "smb://192.0.2.155/share",
            "ftp://192.0.2.155/x",
            "file:///etc/passwd",
        ] {
            assert!(
                matches!(c.web_url(url), Err(Error::OffPlayer { .. })),
                "{url:?} was allowed as a web page"
            );
        }
    }

    #[test]
    fn the_paths_players_actually_send_still_work() {
        let c = client();
        for path in [
            "/Status",
            "/ui/BrowseObjects?service=LocalMusic&url=%2Flibrary%2Fv1%2FSongs",
            "/Play?url=Capture%3Abluez%3Abluetooth&title=Bluetooth",
            "/Info?category=technical&filename=%2Fvar%2Fmnt%2Fx.flac",
            "/Move?new=10&old=12",
        ] {
            let url = c.resolve(&c.base, path).expect(path);
            assert_eq!(url.host_str(), Some("192.0.2.155"), "{path}");
            assert_eq!(
                url.as_str(),
                format!("{}{path}", c.base),
                "{path} was rewritten rather than resolved"
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_to_another_port_is_followed_and_another_host_is_not() {
        use tokio::io::AsyncWriteExt;

        // Stands in for the player's `/Settings`, which really does answer 301
        // to port 11001 on its own address.
        async fn redirector(to: String) -> std::net::SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let to = to.clone();
                    tokio::spawn(async move {
                        drain(&mut socket).await;
                        let head = format!(
                            "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                    });
                }
            });
            addr
        }

        let target = serve("<settings/>", 0).await;

        // Same host, different port: what a real player does.
        let hop = redirector(format!("http://127.0.0.1:{}/Settings", target.port())).await;
        let c = client_at(hop);
        assert_eq!(
            c.get_text("/Settings", &[], REQUEST_TIMEOUT).await.unwrap(),
            "<settings/>"
        );

        // Same address by another name is still a host change, and refused.
        let away = redirector(format!("http://localhost:{}/Settings", target.port())).await;
        let c = client_at(away);
        let err = c
            .get_text("/Settings", &[], REQUEST_TIMEOUT)
            .await
            .expect_err("a host change was followed");
        assert!(
            matches!(&err, Error::Http { cause, .. } if cause.is_redirect()),
            "wrong error: {err:?}"
        );
    }

    /// A 4xx with the player's reason in the body — the shape the preset
    /// reorder route answers a malformed write with.
    #[tokio::test]
    async fn a_refused_request_says_what_the_player_said() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            drain(&mut socket).await;
            let body = "must be\n  application/json";
            let head = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
        });

        let err = client_at(addr)
            .get_text("/Presets/edit", &[("prid", "3")], REQUEST_TIMEOUT)
            .await
            .expect_err("a 400 is a failure");
        // Which route answered, but not its query: a form sent as a GET puts
        // what was typed there.
        assert_eq!(
            err.to_string(),
            format!(
                "request to {addr}/Presets/edit failed: it answered 400 Bad Request: must be application/json"
            )
        );
    }

    #[tokio::test]
    async fn a_connection_that_fails_says_why() {
        // Bound and let go, so nothing is listening there.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();

        let err = client_at(addr)
            .get_text("/Status", &[], REQUEST_TIMEOUT)
            .await
            .expect_err("nothing is listening");
        let message = err.to_string();
        assert!(
            message.starts_with(&format!("request to {addr}/Status failed: ")),
            "{message}"
        );
        assert!(
            message.to_lowercase().contains("refused"),
            "the reason, not only that it failed: {message}"
        );
        // Once, in the message. A chain printer — the CLI's — would otherwise
        // say it a second time.
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn a_connection_that_never_opens_is_given_up_on_early() {
        // Nothing to observe short of a network that drops SYNs, so this
        // checks the setting is on what `http_client` builds from.
        let settings = format!("{:?}", builder());
        assert!(
            settings.contains(&format!("connect_timeout: {CONNECT_TIMEOUT:?}")),
            "{settings}"
        );
    }

    /// What giving up early reads as. A resolver that never answers stands in
    /// for a route that swallows SYNs: the same deadline covers both, and this
    /// way nothing is sent anywhere.
    #[tokio::test]
    async fn a_connection_that_times_out_says_it_never_opened() {
        struct Never;
        impl reqwest::dns::Resolve for Never {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(std::future::pending())
            }
        }

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = builder()
            .connect_timeout(Duration::from_millis(50))
            .dns_resolver(Never)
            .no_proxy()
            .build()
            .unwrap();
        let cause = http
            .get("http://player.invalid:11000/Status")
            .send()
            .await
            .expect_err("nothing answers");
        let err = Error::Http {
            device: "127.0.0.1:11000".parse().unwrap(),
            cause,
            body: String::new(),
        };
        assert_eq!(
            err.to_string(),
            "request to player.invalid:11000/Status failed: could not connect: timed out"
        );
    }

    /// A reply that stops short fails while its body is read, where reqwest
    /// keeps no URL, and the message still says which request it was.
    #[tokio::test]
    async fn a_reply_cut_off_halfway_says_which_request_it_was() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            drain(&mut socket).await;
            // A hundred bytes promised, eight sent, and the socket dropped.
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n<status>")
                .await;
        });

        let err = client_at(addr)
            .get_text("/Status", &[], REQUEST_TIMEOUT)
            .await
            .expect_err("the body stops short");
        let message = err.to_string();
        assert!(
            message.starts_with(&format!("request to {addr}/Status failed: ")),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_sync_status_that_will_not_read_is_xml_the_player_sent() {
        // The right root, missing the name and model every one carries.
        let addr = serve(r#"<SyncStatus etag="1"/>"#, 0).await;
        let err = client_at(addr)
            .sync_or_upgrade()
            .await
            .expect_err("nothing to build a status from");
        assert!(
            matches!(&err, Error::Xml { body, .. } if body.contains("SyncStatus")),
            "wrong error: {err:?}"
        );
    }

    #[test]
    fn resolves_artwork_from_both_sources() {
        let c = client();
        assert_eq!(
            c.image_url("/images/capture/ic_tvNP.png"),
            "http://192.0.2.155:11000/images/capture/ic_tvNP.png"
        );
        // Service CDNs hand back absolute URLs, which must be left alone.
        assert_eq!(
            c.image_url("https://cdn-profiles.tunein.com/Logo.png"),
            "https://cdn-profiles.tunein.com/Logo.png"
        );
        assert_eq!(
            c.image_url("images/x.png"),
            "http://192.0.2.155:11000/images/x.png"
        );
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_string("plain"), r#""plain""#);
        assert_eq!(json_string(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(json_string("back\\slash"), r#""back\\slash""#);
        assert_eq!(json_string("a\nb"), r#""a\nb""#);
        // A room name is free text and can contain anything.
        assert_eq!(json_string("Ol\u{e1} \u{1f3b5}"), "\"Ol\u{e1} \u{1f3b5}\"");
    }

    #[test]
    fn an_upgrade_asked_about_this_player_names_no_member() {
        assert_eq!(
            upgrade_query("check", None),
            vec![("upgrade", "check".to_owned())]
        );
        assert_eq!(
            upgrade_query("this", None),
            vec![("upgrade", "this".to_owned())]
        );
    }

    #[test]
    fn a_member_is_addressed_by_host_and_port() {
        let member = crate::DeviceId::new(std::net::Ipv4Addr::new(192, 168, 1, 156), 11000);
        assert_eq!(
            upgrade_query("this", Some(member)),
            vec![
                ("upgrade", "this".to_owned()),
                ("slave", "192.168.1.156".to_owned()),
                ("port", "11000".to_owned()),
            ]
        );
    }

    #[test]
    fn a_member_on_a_non_standard_port_keeps_it() {
        // The port is part of what identifies a player, so a member is not
        // assumed to be on 11000 just because most are.
        let member = crate::DeviceId::new(std::net::Ipv4Addr::new(192, 168, 1, 157), 11010);
        let query = upgrade_query("check", Some(member));
        assert_eq!(query[2], ("port", "11010".to_owned()));
    }

    #[test]
    fn an_unknown_scope_cannot_become_all() {
        // `all` upgrades a master and every member on one request. Nothing in
        // this crate offers it, and a typo must not be the way it arrives.
        assert_eq!(
            upgrade_query("all", None),
            vec![("upgrade", "check".to_owned())]
        );
        assert_eq!(
            upgrade_query("", None),
            vec![("upgrade", "check".to_owned())]
        );
    }

    #[test]
    fn repeat_off_is_two() {
        assert_eq!(Repeat::Off as u8, 2);
        assert_eq!(Repeat::from_status(0), Repeat::All);
        assert_eq!(Repeat::from_status(2), Repeat::Off);
        assert_eq!(Repeat::from_status(99), Repeat::Off);
    }

    #[tokio::test]
    async fn get_form_submission_preserves_fragment_and_skips_empty_query() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let srv_seen = seen.clone();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let srv_seen = srv_seen.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    if let Ok(n) = stream.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if let Some(line) = req.lines().next() {
                            srv_seen.lock().unwrap().push(line.to_owned());
                        }
                    }
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let client = Client::with_http(
            DeviceId::new(std::net::Ipv4Addr::LOCALHOST, addr.port()),
            http_client().unwrap(),
        );

        let form_with_fragment = crate::forms::Form {
            action: format!("http://127.0.0.1:{}/wifi#top", addr.port()),
            post: false,
            fields: vec![crate::forms::Field {
                name: "ssid".to_owned(),
                ..Default::default()
            }],
            hidden: Default::default(),
            submits: Vec::new(),
        };
        let values = std::collections::BTreeMap::from([("ssid".to_owned(), "Home".to_owned())]);
        let pressed = crate::forms::Submit {
            name: String::new(),
            label: "Save".to_owned(),
        };
        client
            .submit_form(&form_with_fragment, &values, &pressed)
            .await
            .unwrap();

        let empty_form = crate::forms::Form {
            action: format!("http://127.0.0.1:{}/wifi", addr.port()),
            post: false,
            fields: Vec::new(),
            hidden: Default::default(),
            submits: Vec::new(),
        };
        client
            .submit_form(&empty_form, &Default::default(), &pressed)
            .await
            .unwrap();

        let requests = seen.lock().unwrap().clone();
        assert_eq!(
            requests,
            vec![
                "GET /wifi?ssid=Home HTTP/1.1".to_owned(),
                "GET /wifi HTTP/1.1".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn reorder_presets_refuses_non_bijective_and_zero_moves() {
        let client = client_at(std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            11000,
        )));
        // Single overwrite move is not a bijection (slot 2 is overwritten without moving).
        let err = client
            .reorder_presets(1, &[crate::screen::Move { from: 1, to: 2 }])
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Refused(_)));

        // Duplicate source/target moves are refused.
        let err = client
            .reorder_presets(
                1,
                &[
                    crate::screen::Move { from: 1, to: 1 },
                    crate::screen::Move { from: 1, to: 1 },
                ],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Refused(_)));

        // Zero slot is refused.
        let err = client
            .reorder_presets(
                1,
                &[
                    crate::screen::Move { from: 0, to: 1 },
                    crate::screen::Move { from: 1, to: 0 },
                ],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Refused(_)));
    }

    #[tokio::test]
    async fn submit_form_returns_external_oauth_and_sovi_redirects_without_fetching() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let response = if req.contains("service=Tidal") {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: https://login.tidal.com/authorize?client_id=abc&state=xyz\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if req.contains("service=YTM") {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: sovi://redirect?href=https%3A%2F%2Faccounts.google.com%2Fo%2Foauth2%2Fauth%3Fclient_id%3D123%26redirect_uri%3Dhttps%253A%252F%252Foauth.bluos.net%252Foauth2Redirect%252FYTM&external=1\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if req.contains("service=OnPlayer") {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: /done\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if first_line.starts_with("GET /done ") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nsigned-in"
                    } else if req.contains("service=Loop") || first_line.starts_with("GET /loop ") {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: /loop\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if req.contains("service=BadSovi") {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: sovi://redirect?href=file%3A%2F%2F%2Fetc%2Fpasswd&external=1\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 303 See Other\r\n\
                         Location: smb://127.0.0.1/share\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let client = Client::with_http(
            DeviceId::new(std::net::Ipv4Addr::LOCALHOST, addr.port()),
            http_client().unwrap(),
        );
        let pressed = crate::forms::Submit {
            name: "login".to_owned(),
            label: "Login".to_owned(),
        };
        let make_form = |service: &str| crate::forms::Form {
            action: format!("http://127.0.0.1:{}/credentials", addr.port()),
            post: true,
            fields: Vec::new(),
            hidden: std::collections::BTreeMap::from([("service".to_owned(), service.to_owned())]),
            submits: vec![pressed.clone()],
        };

        assert_eq!(
            client
                .submit_form(&make_form("Tidal"), &Default::default(), &pressed)
                .await
                .unwrap(),
            FormReply::Redirect(
                "https://login.tidal.com/authorize?client_id=abc&state=xyz".to_owned()
            )
        );
        assert_eq!(
            client
                .submit_form(&make_form("YTM"), &Default::default(), &pressed)
                .await
                .unwrap(),
            FormReply::Redirect(
                "https://accounts.google.com/o/oauth2/auth?client_id=123&redirect_uri=https%3A%2F%2Foauth.bluos.net%2Foauth2Redirect%2FYTM".to_owned()
            )
        );
        assert_eq!(
            client
                .submit_form(&make_form("OnPlayer"), &Default::default(), &pressed)
                .await
                .unwrap(),
            FormReply::Page("signed-in".to_owned())
        );
        assert!(matches!(
            client
                .submit_form(&make_form("BadSovi"), &Default::default(), &pressed)
                .await,
            Err(Error::OffPlayer { .. })
        ));
        assert!(matches!(
            client
                .submit_form(&make_form("BadScheme"), &Default::default(), &pressed)
                .await,
            Err(Error::OffPlayer { .. })
        ));
        assert!(matches!(
            client
                .submit_form(&make_form("Loop"), &Default::default(), &pressed)
                .await,
            Err(Error::Refused(_))
        ));
    }

    #[test]
    fn snippet_strips_terminal_controls_and_bidi_overrides() {
        let raw =
            "  \x1b[31merror\x1b[0m: \x1b]0;title\x07bad\u{202E}value\x00\x7f\u{009b}2J\nok  ";
        assert_eq!(snippet(raw), "error: badvalue ok");

        // A body of exactly 240 visible bytes plus trailing whitespace is not
        // truncated; one non-whitespace byte past 240 triggers the ellipsis.
        let exact = format!("{}   \n\t", "a".repeat(240));
        assert_eq!(snippet(&exact), "a".repeat(240));
        let over = format!("{}  b{}", "a".repeat(239), "x".repeat(10_000));
        assert_eq!(snippet(&over), format!("{}…", "a".repeat(239)));
    }

    #[tokio::test]
    async fn submit_form_refuses_get_with_password_field() {
        let client = client_at(std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            11000,
        )));
        let form = crate::forms::Form {
            action: "/credentials".to_owned(),
            post: false,
            fields: vec![crate::forms::Field {
                name: "password".to_owned(),
                kind: crate::forms::Kind::Password,
                ..Default::default()
            }],
            hidden: Default::default(),
            submits: Vec::new(),
        };
        let pressed = crate::forms::Submit {
            name: "login".to_owned(),
            label: "Login".to_owned(),
        };
        let err = client
            .submit_form(
                &form,
                &std::collections::BTreeMap::from([("password".to_owned(), "secret".to_owned())]),
                &pressed,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Refused(_)),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn zone_and_hardware_endpoints_send_expected_queries() {
        let player = fake_player::Player::with_routes(vec![
            (
                "/AddSlave",
                r#"<addSlave><zoneSlave id="192.0.2.11" port="11000" channelMode="right" pairSlave="true"/></addSlave>"#.to_owned(),
            ),
            ("/RemoveSlave", "<removed/>".to_owned()),
            (
                "/SlaveVolume",
                r#"<slaveVolume min="-10.0" max="10.0" step="0.5">-1.5</slaveVolume>"#.to_owned(),
            ),
            ("/PlayTestSound", "<ok/>".to_owned()),
            (
                "/GetUnpairedSlaves",
                r#"<unpairedSlaves><unpairedSlave brand="Bluesound" model="P130" modelName="PULSE M" version="4.16.6" mac="AA:BB:CC:DD:EE:FF" pairUrl="/AddSlave?slave=192.0.2.11&amp;port=11000&amp;pairSlave=1"/></unpairedSlaves>"#.to_owned(),
            ),
            ("/Volume", "<volume>40</volume>".to_owned()),
            ("/MovePlayback", "<ok/>".to_owned()),
            ("/ExternalSource", "<ok/>".to_owned()),
            ("/Name", "<name>Studio</name>".to_owned()),
            ("/SetInitialized", "<ok/>".to_owned()),
            (
                "/BTDevices",
                r#"<btdevices etag="2" connecting="false"><device id="bt1" name="Headphones" paired="true" connected="true"/></btdevices>"#.to_owned(),
            ),
        ])
        .await;
        let client = client_at(player.address());
        let slave: DeviceId = "192.0.2.11:11000".parse().unwrap();

        client
            .create_fixed_group(&crate::zones::FixedGroupSpec::StereoPair {
                name: "Living Room".into(),
                master_channel: crate::zones::ChannelMode::Left,
                slave,
            })
            .await
            .unwrap();
        client.pair_subwoofer(slave).await.unwrap();
        let unpaired = client.unpaired_slaves().await.unwrap();
        assert_eq!(unpaired.len(), 1);
        let paired = client
            .pair_secondary(
                &unpaired[0].pair_url,
                crate::zones::ChannelMode::Left,
                crate::zones::ChannelMode::Right,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paired.id, slave);
        let sv = client.set_slave_volume(Some(slave), -1.5).await.unwrap();
        assert_eq!(sv.db, -1.5);
        client
            .play_test_sound(true, 20, true, Some("side_left"))
            .await
            .unwrap();
        client.set_volume_with_slaves(40, true).await.unwrap();
        client.set_mute_with_slaves(true, false).await.unwrap();
        client.move_playback(slave).await.unwrap();
        client.set_external_source("1").await.unwrap();
        client.rename("Studio").await.unwrap();
        client.set_initialized().await.unwrap();
        let bt = client.bluetooth_devices(None, None).await.unwrap();
        assert_eq!(bt.devices.len(), 1);
        client.bluetooth_connect("bt1").await.unwrap();
        client.remove_fixed_group(None, &[slave]).await.unwrap();

        let asked = player.asked();
        assert!(asked.iter().any(|u| u.starts_with("/AddSlave?")
            && u.contains("channelMode=left")
            && u.contains("slaveChannelMode=right")
            && u.contains("group=Living+Room")));
        assert!(asked.iter().any(|u| u.starts_with("/AddSlave?")
            && u.contains("slaveChannelMode=subwoofer")
            && u.contains("pairSlave=1")));
        assert!(
            asked
                .iter()
                .any(|u| u.starts_with("/SlaveVolume?") && u.contains("db=-1.5"))
        );
        assert!(asked.iter().any(|u| u.starts_with("/PlayTestSound?")
            && u.contains("type=pinknoise")
            && u.contains("channel=side_left")));
        assert!(asked.iter().any(|u| u == "/Volume?level=40&tell_slaves=1"));
        assert!(asked.iter().any(|u| u == "/Volume?mute=1&tell_slaves=0"));
        assert!(
            asked
                .iter()
                .any(|u| u == "/MovePlayback?id=192.0.2.11&port=11000")
        );
        assert!(asked.iter().any(|u| u == "/ExternalSource?id=1"));
        assert!(asked.iter().any(|u| u == "/Name?set=Studio"));
        assert!(asked.iter().any(|u| u == "/SetInitialized"));
        assert!(asked.iter().any(|u| u == "/BTDevices?connect=bt1"));
        assert!(
            asked
                .iter()
                .any(|u| u == "/RemoveSlave?slaves=192.0.2.11&ports=11000")
        );
    }

    #[tokio::test]
    async fn sovi_headers_include_session_context_tz_and_optional_autofill() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = captured.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = r#"<saveQueueOptions><urlPath>/SaveQueue</urlPath><playlists service="LocalMusic" create="1"/></saveQueueOptions>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nx-sovi-ui-session-context: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = client_at(addr);
        assert!(!client.autofill());
        client
            .save_queue_options("/SaveQueueOptions")
            .await
            .unwrap();
        client.set_autofill(true);
        assert!(client.autofill());
        client.set_credentials(Some(("admin".into(), "pass".into())));
        let opts = client
            .save_queue_options("/SaveQueueOptions")
            .await
            .unwrap();
        assert_eq!(opts.url_path, "/SaveQueue");
        server.await.unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first = reqs[0].to_ascii_lowercase();
        assert!(first.contains("x-sovi-tz:"));
        assert!(!first.contains("x-sovi-ui-session-context:"));
        assert!(!first.contains("x-sovi-ui-autofill:"));
        assert!(!first.contains("authorization:"));

        let second = reqs[1].to_ascii_lowercase();
        assert!(second.contains("x-sovi-tz:"));
        assert!(second.contains("x-sovi-ui-session-context: sess-42"));
        assert!(second.contains("x-sovi-ui-autofill: 1"));
        assert!(second.contains("authorization: basic "));
    }

    #[tokio::test]
    async fn preset_volume_delete_and_setting_transfer_endpoints() {
        let player = fake_player::Player::with_routes(vec![
            ("/SetPreset", "<presets prid=\"9\"/>".to_owned()),
            ("/backup", "playlist-backup-bytes".to_owned()),
            ("/restore", "Restored".to_owned()),
        ])
        .await;
        let client = client_at(player.address());
        let preset = crate::screen::Preset {
            name: "Morning".to_owned(),
            url: Some("RadioParadise:/0:20".to_owned()),
            image: None,
            volume: Some(35),
            shuffle: Some(true),
        };
        client.edit_preset(2, &preset).await.unwrap();
        client.delete_preset(2).await.unwrap();
        let (bytes, _) = client.download_setting("/backup").await.unwrap();
        assert_eq!(bytes, b"playlist-backup-bytes");
        let reply = client
            .upload_setting("/restore", "backup.zip", b"hello")
            .await
            .unwrap();
        assert_eq!(reply, "Restored");

        let asked = player.asked();
        assert!(asked.iter().any(|u| u.starts_with("/SetPreset?")
            && u.contains("id=2")
            && u.contains("volume=35")
            && u.contains("shuffle=1")));
        assert!(asked.iter().any(|u| u == "/SetPreset?id=2&delete=1"));
    }

    #[tokio::test]
    async fn reindex_and_unauthorized_detection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let player = fake_player::Player::with_routes(vec![("/Reindex", "<ok/>".to_owned())]).await;
        let client = client_at(player.address());
        client.reindex().await.unwrap();
        assert!(player.asked().iter().any(|u| u == "/Reindex"));

        // Verify HTTP 401 maps to Error::is_unauthorized() == true.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"BluOS\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let auth_client = client_at(addr);
        let err = auth_client.ui_configuration().await.unwrap_err();
        assert!(
            err.is_unauthorized(),
            "expected 401 unauthorized, got {err:?}"
        );
        server.await.unwrap();
    }

    #[test]
    fn client_debug_redacts_credentials_and_resolve_enforces_safety() {
        let addr: std::net::SocketAddr = "192.0.2.10:11000".parse().unwrap();
        let client = client_at(addr);
        client.set_credentials(Some(("admin_user".into(), "super_secret_pw".into())));
        let dbg = format!("{client:?}");
        assert!(dbg.contains("has_auth: true"));
        assert!(!dbg.contains("admin_user"));
        assert!(!dbg.contains("super_secret_pw"));

        assert!(client.resolve(&client.base, "").is_err());
        assert!(client.resolve(&client.base, "   ").is_err());
        assert!(
            client
                .resolve(&client.base, "ftp://192.0.2.10:11000/x")
                .is_err()
        );
        assert!(
            client
                .resolve(&client.base, "http://user:secret@192.0.2.10:11000/Status")
                .is_err()
        );
        let off = client
            .resolve(
                &client.base,
                "https://user:secret@example.invalid/path?token=xyz#frag",
            )
            .unwrap_err();
        let msg = off.to_string();
        assert!(!msg.contains("secret"));
        assert!(!msg.contains("token=xyz"));
        assert!(!msg.contains("#frag"));
        assert!(msg.contains("https://example.invalid/path"));

        // Hardened Content-Disposition filename extraction.
        assert_eq!(
            extract_filename("attachment; FILENAME=\"../../evil:name\r\n.zip\"").as_deref(),
            Some("evilname.zip")
        );
        assert_eq!(extract_filename(r#"attachment; filename="..""#), None);
        assert_eq!(extract_filename(r#"attachment; filename=".hidden""#), None);
    }

    #[tokio::test]
    async fn preset_zone_upload_and_settings_hardening_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let player = fake_player::Player::with_routes(vec![
            ("/SetPreset", "<presets prid=\"1\"/>".to_owned()),
            (
                "/AddSlave",
                "<addSlave><zoneSlave id=\"192.0.2.20\" port=\"11000\"/></addSlave>".to_owned(),
            ),
            ("/RemoveSlave", "<error>slave busy</error>".to_owned()),
        ])
        .await;
        let client = client_at(player.address());

        // Slot 0 refused for edit & delete.
        let p = crate::screen::Preset {
            name: "Test".into(),
            url: Some("TuneIn:s1".into()),
            image: None,
            volume: None,
            shuffle: Some(false),
        };
        assert!(client.edit_preset(0, &p).await.is_err());
        assert!(client.delete_preset(0).await.is_err());

        // shuffle=Some(false) sends explicit shuffle=0.
        client.edit_preset(1, &p).await.unwrap();
        assert!(
            player
                .asked()
                .iter()
                .any(|u| u.starts_with("/SetPreset?") && u.contains("shuffle=0"))
        );

        // pair_subwoofer sends `port=`, not `ports=`.
        let sub: DeviceId = "192.0.2.20:11000".parse().unwrap();
        client.pair_subwoofer(sub).await.unwrap();
        assert!(player.asked().iter().any(|u| u.contains("/AddSlave?")
            && u.contains("port=11000")
            && !u.contains("ports=")));

        // create_fixed_group rejects self as slave; remove_fixed_group rejects empty slaves.
        let self_spec = crate::zones::FixedGroupSpec::StereoPair {
            name: "Self".into(),
            master_channel: crate::zones::ChannelMode::Left,
            slave: client.id(),
        };
        assert!(client.create_fixed_group(&self_spec).await.is_err());
        assert!(client.remove_fixed_group(None, &[]).await.is_err());

        // remove_slave_checked returns Err even when force == true if player replies <error>.
        assert!(client.remove_slave_checked(sub, true).await.is_err());

        // upload_setting avoids boundary collisions and settings() sends schema/tz headers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = captured.clone();
        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = if idx == 0 {
                    "ok"
                } else {
                    r#"<settings pageId="root"/>"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        let c2 = client_at(addr);
        let payload = b"contains ----AzzurroUploadBoundary7f9a3e2c inside";
        c2.upload_setting("/restore", "../bad;name.zip", payload)
            .await
            .unwrap();
        c2.settings(Some("/Settings")).await.unwrap();
        server.await.unwrap();

        let reqs = captured.lock().unwrap();
        assert!(reqs[0].contains("boundary=----AzzurroUploadBoundary7f9a3e2c_1"));
        assert!(reqs[0].contains(r#"filename="badname.zip""#));
        let settings_hdrs = reqs[1].to_ascii_lowercase();
        assert!(settings_hdrs.contains("x-sovi-schema-version:"));
        assert!(settings_hdrs.contains("x-sovi-ui-schema-version:"));
        assert!(settings_hdrs.contains("x-sovi-tz:"));
    }
}
