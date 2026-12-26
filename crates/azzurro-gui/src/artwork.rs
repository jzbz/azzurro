//! Cover art: fetch, decode, scale, cache.
//!
//! Slint has no image element that loads a URL, so all of this is the app's
//! job. That is the one real cost of the toolkit for an app like this, and it
//! is bounded — this module is the whole of it.
//!
//! Three layers, cheapest first: an in-memory cache of already-decoded pixels
//! at the size they will be drawn, a cache on disk of the bytes as fetched, and
//! finally the network. Players serve their own art over plain HTTP; anything
//! that came from a streaming service is an absolute https URL at that
//! service's CDN, which is the only reason this app links a TLS stack at all.
//!
//! Note the return type. [`slint::Image`] holds a non-atomic refcount and is
//! therefore **not `Send`**, so it cannot be built here and carried to the UI
//! thread. `SharedPixelBuffer` is `Send`, so decoded pixels travel and the
//! `Image` is made on the far side, inside the event loop.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lru::LruCache;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use tokio::sync::Semaphore;

/// Decoded art, ready for `slint::Image::from_rgba8`.
pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

/// How many decoded images to keep, of any size. [`MEMORY_BYTES`] is what
/// they may come to between them.
///
/// Rows are drawn from this and from nothing else: a list asks what is decoded
/// each time it is rebuilt, and a row whose cover has been pushed out is drawn
/// with the placeholder until somebody asks for it again — see
/// [`Artwork::drawn`] for what keeps the covers on show from being the ones
/// pushed out. So it has to hold a whole list. It held 256, and the music
/// root of one household's share is 534 covers: replayed against a fake
/// player, the folder's top rows had their covers three seconds after it
/// opened and the placeholder at forty-five, every one of them decoded and
/// then pushed out by the rows below. The same walk took every shelf tile and
/// full-size cover with them, since all three sizes shared the one count.
/// 2048 holds that folder and the queue beside it, 637 thumbnails, three times
/// over.
///
/// Three tiers are asked for and no more: `THUMB_SIZE` 80, `TILE_SIZE` 232 and
/// `COVER_SIZE` 720, and one LRU holds all of them. A fourth crept in for a
/// while — the sidebar card fetched its own 80×80 beside the queue's 72, so
/// the selected player's cover was decoded twice and held twice for a
/// difference nothing can see. The two are one tier at 80 now, which is what
/// both of them want at 2x: keeping this table true is what makes a fourth
/// tier visible if one is ever added deliberately. At four bytes a pixel, a
/// count on its own allows
///
/// | tier | one entry | 256 entries | 2048 entries |
/// |------|-----------|-------------|--------------|
/// | 80   | 25 KiB    | 6 MiB       | 50 MiB       |
/// | 232  | 210 KiB   | 53 MiB      | 420 MiB      |
/// | 720  | 2 MiB     | 506 MiB     | 4 GiB        |
///
/// which is why the count could not simply be raised: the bottom row grows
/// with it, and the bottom row is the one that never needed the room. The
/// count is left keeping many small images — station logos, icons smaller
/// than their box — from becoming any number of entries; the memory is bounded
/// by [`MEMORY_BYTES`].
pub(crate) const MEMORY_CACHE: usize = 2048;

/// And what their pixels may come to between them, whatever the sizes.
///
/// The count used to be the only bound, which priced the whole cache by its
/// largest tier: 256 covers at 720 is 506 MiB, grown fourfold when the
/// now-playing sleeve went from 360 to 720 to be sharp rather than upscaled.
/// Held to this as well, the worst case is this figure for any mix of sizes:
///
/// | tier | entries in 64 MiB                     |
/// |------|---------------------------------------|
/// | 80   | 2048, where the count binds: 50 MiB   |
/// | 232  | 311                                   |
/// | 720  | 32                                    |
///
/// So the cover tier's worst case falls from 506 MiB to 64 and the tile
/// tier's rises from 53 to 64, while the thumbnails get the room a list needs:
/// the folder and queue above are 16 MiB of it, and the app's resident size
/// rose by 17 MiB across that walk in the replay. Thirty-two full-size covers
/// is a header for each of thirty-two album pages; the now-playing sleeve is
/// handed to the window once when it arrives, not redrawn from here.
///
/// Weighed by the pixels decoded rather than by the box they were asked for:
/// a cover smaller than its box is kept at its own size — see [`decode`] — and
/// costs what it holds.
///
/// Nothing here is unbounded and no player can push past it. An image bigger
/// than all of this on its own, which only a size far past any tier could
/// make, is handed to whoever asked for it and not kept.
const MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Fetches allowed at once. Enough to fill a list quickly, few enough that
/// opening a long queue does not put thirty connections into a speaker that is
/// also trying to play music.
pub(crate) const CONCURRENT_FETCHES: usize = 4;

/// Decodes allowed at once.
///
/// [`CONCURRENT_FETCHES`] bounds connections and nothing else. A cover already
/// on disk never touches that permit — it is read and handed straight to
/// `spawn_blocking` — so the work this actually costs was bounded by how many
/// covers something asked for at once, which is a number a queue chooses and
/// not one this app does. A window of a hundred rows, all cached, was a hundred
/// simultaneous decodes, each allowed [`MAX_DECODED`] to itself.
///
/// Three, because a decode is tens of milliseconds and the list still fills
/// faster than the eye follows, and because the worst case is then three
/// decoder allocations rather than as many as the queue is long.
const CONCURRENT_DECODES: usize = 3;

/// Files kept on disk. Pruned to this on startup and every [`PRUNE_EVERY`]
/// covers after that, least recently used first; see [`prune`].
///
/// Startup alone was not enough: a session left open for a week fetches art
/// the whole time and nothing between one launch and the next ever looks at
/// the directory, so the limit held only for as long as the app had just
/// started.
///
/// It was 512, which is less than one screen of a real library with the queue
/// beside it. The music root of one household's share is 781 rows naming 534
/// covers, and the queue playing at the time named 104 more, one of them the
/// same: 637 between them. Replayed against a fake player serving those two
/// documents with covers of real sizes, one session of opening the folder,
/// the queue being read again, the folder again and the queue again fetched
/// 1378 covers to show 637. Every cover past 512 pushed out one that was about
/// to be wanted, so the second visit to the folder fetched all 534 again and
/// each read of the queue after a visit fetched its 103 again — on a speaker
/// that answers its queue only once it has stopped serving covers. It is the
/// pattern a real session logged too: a hundred files pruned six times in 37
/// seconds after a relaunch.
///
/// So the count is set where it stops being the limit that binds for covers,
/// and [`DISK_CACHE_BYTES`] does the bounding. It is still worth having for
/// files much smaller than a cover, since it is what prices the listing and
/// sort a prune makes: about 5 ms for 4096 files, measured warm.
const DISK_CACHE_FILES: usize = 4096;

/// And how much they may come to, whatever the count.
///
/// The file limit alone bounds the directory only if the files are the size a
/// cover is. Each one may be up to [`MAX_BYTES`], so [`DISK_CACHE_FILES`] of
/// them is thirty-two gigabytes — a ceiling set by what a player chose to
/// serve rather than by anything this app decided.
///
/// Real covers from a player are 40–215 KB, so this holds between about 1200
/// and 6500 of them: room for the 637 above at the largest of those sizes
/// nearly twice over. The two limits meet at 64 KB a file, and this is the
/// one that binds for anything bigger.
const DISK_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// How many covers may be written before the directory is checked again.
///
/// Often enough that it cannot run far past the limit, rarely enough that the
/// cost — one directory listing and a sort — is nothing against the hundred
/// fetches that earned it.
const PRUNE_EVERY: usize = 100;

/// Refuse anything implausible for a piece of cover art rather than decoding
/// it. Guards against a redirect to something that is not an image at all.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// Whether these bytes begin like an image this build can read.
///
/// A player answers an artwork request it cannot satisfy with `200 OK` and an
/// XML error document — observed on a Powernode, where every `/Artwork` for a
/// capture input comes back as `application/xml`. Those bytes were written
/// into the disk cache, and the read path accepts any file that is not empty,
/// so one such reply meant that cover was permanently undecodable: the cache
/// answered before the network could ever be tried again.
///
/// Only the three formats the workspace compiles are recognized; anything else
/// would be undecodable regardless.
fn looks_like_an_image(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

/// How many redirects a cover may take before it is not worth following.
///
/// The same figure the protocol client uses, and for the same reason: a chain
/// longer than this is not a CDN doing its job.
pub const MAX_HOPS: usize = 5;

/// The player addresses art may be fetched from, shared with the HTTP client.
///
/// Shared because the redirect policy needs the same answer this does, and it
/// is built with the client before there is an [`Artwork`] to ask. A player
/// answers `/Artwork` with a 301 to its own library service on another port —
/// 11004 on a Powernode — so a policy that only knew the public-address rule
/// stopped every cover the player served.
pub type Players = std::sync::Arc<Mutex<std::collections::HashSet<std::net::IpAddr>>>;

/// How many addresses may be allowed at once. See [`Artwork::remember_player`].
///
/// The same figure the registry caps itself at, and for the same reason: far
/// above any real system — the largest BluOS install is a few dozen zones — so
/// the only thing this can turn away is a flood.
const MAX_ART_HOSTS: usize = 256;

/// The longest cover URL fetched or kept.
///
/// The decoded cache is bounded by pixels, and each entry is keyed by its URL
/// in two maps, so a URL is memory the bound does not count. Real cover URLs
/// are a few hundred bytes; a player naming megabyte-long ones, one per row,
/// would otherwise hold that much again per cover kept.
const MAX_URL: usize = 4096;

/// Whether art may be fetched from `url`, given the players adopted so far.
///
/// [`permitted`] alone is the rule for somewhere this app has never spoken to;
/// this adds the players themselves, whose own addresses are exactly the
/// private space that rule refuses.
pub fn allowed_by(players: &Players, url: &reqwest::Url) -> bool {
    if url.as_str().len() > MAX_URL || !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if permitted(url) {
        return true;
    }
    match url.host_str().and_then(literal_address) {
        Some(addr) => players.lock().unwrap().contains(&addr),
        None => false,
    }
}

/// Whether a redirect from `previous` to `next` may be followed.
///
/// A public destination (`permitted(next)`) is always allowed here — DNS names
/// are still restricted to public addresses by [`Guarded`]. A redirect onto an
/// adopted player's private IP is allowed only when every prior hop in
/// `previous` already targeted that exact same literal player IP (for example,
/// a player's `/Artwork` on port 11000 redirecting to its own library service
/// on another port). A remote CDN, a different player, or a chain that bounced
/// through an external host cannot redirect onto a speaker.
pub fn redirect_allowed(players: &Players, previous: &[reqwest::Url], next: &reqwest::Url) -> bool {
    if next.as_str().len() > MAX_URL || !matches!(next.scheme(), "http" | "https") {
        return false;
    }
    if permitted(next) {
        return true;
    }
    let Some(next_addr) = next.host_str().and_then(literal_address) else {
        return false;
    };
    !previous.is_empty()
        && previous
            .iter()
            .all(|u| u.host_str().and_then(literal_address) == Some(next_addr))
        && players.lock().unwrap().contains(&next_addr)
}

/// Whether `addr` is globally routable (not loopback, unspecified, or private).
pub fn is_public_address(addr: std::net::IpAddr) -> bool {
    let addr = addr.to_canonical();
    !(addr.is_loopback() || addr.is_unspecified() || is_private(addr))
}

/// Keep only globally routable addresses from a DNS resolution result, or fail
/// if every resolved address was non-public.
fn filter_public_addrs(
    host: &str,
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
) -> std::result::Result<Vec<std::net::SocketAddr>, String> {
    let kept: Vec<std::net::SocketAddr> = addrs
        .into_iter()
        .filter(|found| is_public_address(found.ip()))
        .collect();
    if kept.is_empty() {
        return Err(format!(
            "{host} resolves only to addresses art is not fetched from"
        ));
    }
    Ok(kept)
}

/// The artwork client's resolver: the system's, restricting DNS names strictly
/// to public addresses.
///
/// [`permitted`] can only judge a host written as an address, and cover URLs
/// come from players and external CDNs. Allowing DNS names to resolve to
/// adopted player IPs would let a remote server use a wildcard DNS record to
/// probe or drive unauthenticated GET endpoints on local speakers. Adopted
/// players are always addressed by literal IP (judged by [`allowed_by`] and
/// [`redirect_allowed`]), so names never need to resolve into private space.
///
/// Only names come through here; a URL that writes an address is never
/// resolved, and is judged by [`allowed_by`].
pub struct Guarded;

impl reqwest::dns::Resolve for Guarded {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str();
            let resolved = tokio::net::lookup_host((host, 0)).await?;
            let kept = filter_public_addrs(host, resolved)?;
            Ok(Box::new(kept.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Whether art may be fetched from this URL.
///
/// A player names the address cover art is fetched from, and an adopted player
/// is only ever as trustworthy as the subnet it announced itself on. Naming
/// `http://192.168.1.1/…` or a loopback port would have this app issue that
/// request from inside the network, where the caller cannot reach — a request
/// whose body it never sees, but whose side effects still happen.
///
/// So: the player's own art is fine, a CDN's is fine, and an address in
/// private, loopback or link-local space that is *not* a player is not. The
/// host is only inspected here when it is written as an address. A name is
/// passed, and judged where it is resolved, by [`Guarded`] — which is where
/// the address it stands for is known.
pub fn permitted(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }

    let Some(host) = url.host_str() else {
        return false;
    };

    // A name, which this does not resolve. See the note above.
    let Some(addr) = literal_address(host) else {
        return true;
    };

    !(addr.is_loopback() || addr.is_unspecified() || is_private(addr))
}

/// The host as an address, if it is written as one rather than as a name.
///
/// A URL writes IPv6 in brackets — `http://[::1]/x` — and those are not part
/// of the address.
///
/// Canonical, so an IPv4 address written as IPv6 is judged as the IPv4 address
/// it is. `http://[::ffff:127.0.0.1]:631/` dials the loopback on a dual-stack
/// socket, but as an `Ipv6Addr` it is neither `::1` nor in either private
/// prefix, so every check below passed it.
fn literal_address(host: &str) -> Option<std::net::IpAddr> {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .ok()
        .map(|addr| addr.to_canonical())
}

/// Address space that is reachable from this machine but not from the internet.
///
/// 100.64.0.0/10 is carrier-grade NAT's shared space, and it is also where a
/// tailnet puts every machine on it — so an address there can be someone's
/// other computer, reached through this one. A player on a tailnet is still
/// allowed its own art, by being adopted.
fn is_private(addr: std::net::IpAddr) -> bool {
    match addr {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18)
                || a >= 240
        }
        // `is_unique_local` and `is_unicast_link_local` are still unstable, so
        // the RFC 6890 non-global prefixes are written out directly.
        std::net::IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xffc0) == 0xfec0
                || (seg[0] == 0x0064
                    && seg[1] == 0xff9b
                    && seg[2] == 0
                    && seg[3] == 0
                    && seg[4] == 0
                    && seg[5] == 0)
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        }
    }
}

/// How long one cover may take to arrive.
///
/// Without it a CDN that accepts the connection and then says nothing holds
/// one of the [`CONCURRENT_FETCHES`] permits forever, and four such covers
/// stop artwork loading altogether for the rest of the session. Generous,
/// because this is a picture over someone else's network and not something
/// the interface waits on.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// How many URLs are remembered as undecodable. See [`Artwork::undecodable`].
///
/// Small on purpose: a cover that cannot be read is a rarity, and this only
/// has to outlive the redraws of the list it is in.
const UNDECODABLE_REMEMBERED: usize = 64;

/// And for how long. See [`Artwork::undecodable`].
///
/// Not for the session. The bytes that fail are not always the bytes the
/// player will always serve: a player whose library service is still coming up
/// answers `/Artwork` with its XML error document — the same reply
/// [`looks_like_an_image`] was written for — and one of those used to cost
/// that album its cover until the app was restarted, because the entry is
/// consulted before anything else and 64 slots are not turned over in a normal
/// session. Long enough that a cover which genuinely cannot be read is not
/// re-fetched on every queue read, short enough that a service coming up is
/// waited out rather than outlived.
const UNDECODABLE_FOR: Duration = Duration::from_secs(5 * 60);

/// How many trips one call will start for a URL.
///
/// More than one because the first may find a trip already running and be
/// left with nothing when that trip's owner is cancelled; see
/// [`Artwork::bytes`]. Bounded because a URL whose owner keeps being
/// cancelled is a queue somebody is scrolling, and the cover can wait for the
/// next read of it rather than being chased here.
const TRIPS_PER_CALL: usize = 2;

/// The largest cover this will decode, per side, and the most memory it may
/// take to do it.
///
/// [`MAX_BYTES`] bounds the bytes that arrive, which says nothing about what
/// they claim: a couple of hundred bytes of header can declare enormous
/// dimensions. The `image` crate's own default is not nothing — it caps a
/// single allocation at 512 MB — but it sets no bound on width or height at
/// all, so a long thin cover can pass it while still being absurd. These are
/// tighter on both counts.
///
/// Well above any real sleeve: the largest a streaming service serves is
/// around 3000 a side, and everything here is scaled to 360 or less
/// immediately afterwards.
const MAX_SIDE: u32 = 8192;
const MAX_DECODED: u64 = 128 * 1024 * 1024;

/// A decoded image is identified by where it came from and how big it was
/// wanted, since the same cover is drawn at three sizes — a queue thumbnail, a
/// shelf tile and a full cover — and each is scaled and stored separately.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    url: String,
    size: u32,
}

/// Where the bytes a decode is about to run on came from.
///
/// A decode that fails on bytes read from disk is worth one more try: the file
/// is dropped and the network asked. The same failure on bytes just fetched
/// means the cover itself cannot be read, and asking again would only fail
/// again.
#[derive(Debug, Clone)]
enum Source {
    Disk,
    /// Freshly fetched over the network; the shared flag ensures only the
    /// first waiter that decodes these bytes writes them to the disk cache.
    Network(Arc<std::sync::atomic::AtomicBool>),
}

/// What one trip for a URL's bytes ends with: the bytes and where they came
/// from, or nothing.
///
/// Behind an `Arc` because every caller waiting on the same trip gets a copy
/// of the answer and none of them needs to own it.
type Fetched = Option<(Arc<Vec<u8>>, Source)>;

/// A trip already under way, for the callers that arrive while it runs.
///
/// `None` while it is still going, `Some` once it has ended — whether or not
/// it produced anything. A `watch` rather than a lock held across the request:
/// a waiter parks on the channel, and the one doing the work is not slowed by
/// how many of them there are.
type Running = tokio::sync::watch::Receiver<Option<Fetched>>;

/// Takes a URL off the in-flight map however its fetch ends.
///
/// A plain removal at the end is not enough. This task can be dropped
/// mid-request — the queue loader aborts its whole set when the user moves on
/// — and an entry left behind is one that every later caller joins and then
/// waits on for an answer nobody will ever send.
struct Fetching<'a> {
    inflight: &'a Mutex<HashMap<String, Running>>,
    url: &'a str,
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        self.inflight.lock().unwrap().remove(self.url);
    }
}

/// Decoded images, held to [`MEMORY_CACHE`] entries and [`MEMORY_BYTES`] of
/// pixels between them, the least recently used going first.
///
/// An unbounded LRU with both limits applied here on the way in, because the
/// crate's own bound is a count and a count alone is what priced the cache by
/// its largest tier.
///
/// Used means [`Decoded::put`] or [`Decoded::touch`]; a peek is not a use. For
/// a while nothing touched, so the order was the order covers were first
/// decoded and the oldest went first however often they were wanted: the
/// queue's thumbnails, decoded when it was read, were the first thing pushed
/// out by the thirty-odd now-playing sleeves a long evening brings.
struct Decoded {
    entries: LruCache<Key, Pixels>,
    /// Reusable lookup key so `cached`/`drawn` avoid allocating a `String`
    /// on every cover probe.
    probe: Key,
    /// What the entries' pixels come to, kept as they arrive and leave rather
    /// than added up when asked.
    bytes: usize,
}

impl Decoded {
    fn new() -> Self {
        Self {
            entries: LruCache::unbounded(),
            probe: Key {
                url: String::new(),
                size: 0,
            },
            bytes: 0,
        }
    }

    /// Keep `image`, then let go of the oldest until both limits hold again.
    ///
    /// Replacing an entry gives back what the old one weighed, so a cover
    /// decoded twice at the same size is counted once.
    fn put(&mut self, key: Key, image: Pixels) {
        // Bigger than the whole budget: kept, it would push out everything
        // else and then itself.
        if weight(&image) > MEMORY_BYTES {
            return;
        }
        self.bytes += weight(&image);
        if let Some(old) = self.entries.put(key, image) {
            self.bytes -= weight(&old);
        }
        while self.entries.len() > MEMORY_CACHE || self.bytes > MEMORY_BYTES {
            let Some((_, gone)) = self.entries.pop_lru() else {
                break;
            };
            self.bytes -= weight(&gone);
        }
    }

    fn peek_str(&mut self, url: &str, size: u32) -> Option<&Pixels> {
        self.probe.url.clear();
        self.probe.url.push_str(url);
        self.probe.size = size;
        self.entries.peek(&self.probe)
    }

    /// The entry at `(url, size)`, moved to the back of the line for eviction.
    fn touch_str(&mut self, url: &str, size: u32) -> Option<&Pixels> {
        self.probe.url.clear();
        self.probe.url.push_str(url);
        self.probe.size = size;
        self.entries.get(&self.probe)
    }

    fn touch(&mut self, key: &Key) -> Option<&Pixels> {
        self.entries.get(key)
    }

    fn contains(&self, key: &Key) -> bool {
        self.entries.contains(key)
    }
}

/// What one decoded image costs to keep.
fn weight(image: &Pixels) -> usize {
    image.as_bytes().len()
}

/// Where a decoded cover lands: the two caches it fills and the count that
/// announces it.
///
/// Together behind one `Arc` rather than three fields on [`Artwork`], because
/// the writing is done by the blocking closure that decodes and not by the
/// future that awaited it. The two are not the same lifetime: a walk stood
/// down for a re-read drops up to six `get` futures where they stand, and a
/// blocking task has no cancellation point, so those decodes run on and keep
/// all three [`CONCURRENT_DECODES`] permits either way. Written from inside,
/// the work they finish is in the cache when the walk that replaced them
/// looks — which is the same cover, since it is walking the same list — and
/// what the abort cost is the future rather than the decode. Written by the
/// caller, it went on the floor: the new walk queued behind three decodes
/// whose output had been dropped and then read the same bytes off the disk
/// and decoded them a second time, on exactly the player whose covers are
/// large enough for the permit limit to matter.
struct Landing {
    /// Decoded images, by where they came from and the size they were scaled
    /// to. See [`Key`] and [`Decoded`].
    memory: Mutex<Decoded>,
    /// One color per image, computed once when it is decoded. Keyed by URL
    /// alone: the same cover gives the same color at any size.
    tints: Mutex<LruCache<String, [u8; 3]>>,
    /// Decoded images that have landed in `memory` since the process started.
    ///
    /// A number that only goes up, so anything drawing from the cache can ask
    /// "has anything at all decoded since I last looked?" for the price of one
    /// atomic load. The queue's memo needs that as a gate: what it used to hash
    /// was [`Artwork::cached`] per row, which is the memory lock taken once a
    /// track and answers a narrower question at five hundred times the cost.
    ///
    /// It is only a gate, because it counts every decode in the process — a
    /// browse thumbnail, another player's sidebar card — and a queue watching
    /// it alone is a queue rebuilt several times a second for covers that are
    /// not its own. What arrived is asked separately, of the URLs the asker
    /// actually named, in [`Artwork::any_decoded`].
    arrivals: std::sync::atomic::AtomicU64,
}

impl Landing {
    fn new() -> Self {
        Self {
            memory: Mutex::new(Decoded::new()),
            tints: Mutex::new(LruCache::new(
                NonZeroUsize::new(MEMORY_CACHE).expect("MEMORY_CACHE is not zero"),
            )),
            arrivals: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Take in a decoded cover, and the color drawn from it.
    ///
    /// The count goes up last, after the entry is in, so a memo that sees the
    /// new number and rebuilds finds the picture the number is announcing.
    fn keep(&self, url: &str, size: u32, image: &Pixels) {
        if let Some(tint) = dominant(image) {
            self.tints.lock().unwrap().put(url.to_owned(), tint);
        }
        self.memory.lock().unwrap().put(
            Key {
                url: url.to_owned(),
                size,
            },
            image.clone(),
        );
        self.arrivals
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

/// A read a player's covers are waiting on. See [`Artwork::make_way`].
pub struct MadeWay<'a> {
    art: &'a Artwork,
    host: std::net::IpAddr,
}

impl Drop for MadeWay<'_> {
    fn drop(&mut self) {
        let clear = {
            let mut making = self.art.making_way.lock().unwrap();
            match making.get_mut(&self.host) {
                Some(1) => making.remove(&self.host).is_some(),
                Some(reads) => {
                    *reads -= 1;
                    false
                }
                None => false,
            }
        };
        if clear {
            self.art.way_clear.notify_waiters();
        }
    }
}

pub struct Artwork {
    http: reqwest::Client,
    /// What a decode leaves behind, shared with the decode itself. See
    /// [`Landing`].
    decoded: Arc<Landing>,
    /// URLs whose bytes would not decode, so they are not asked for again.
    ///
    /// The one re-fetch in [`Self::get`] bounds itself within a single call
    /// and leaves the disk exactly as it found it — the fresh copy passes the
    /// magic-byte check and is written back over the file that was just
    /// dropped. So the next call read, deleted, fetched and rewrote the same
    /// undecodable cover, and `load_thumbnails` runs on every queue read: one
    /// such cover was a request to the player and two decodes per track
    /// change, for ever. Remembering the failure is what makes the re-fetch
    /// the one extra attempt it was meant to be.
    ///
    /// Keyed by URL alone, like `tints`: whether bytes decode is a property of
    /// the bytes, not of the size they were wanted at — the size is only the
    /// box the decoded image is scaled into afterwards.
    ///
    /// The value is when the entry stops counting; see [`UNDECODABLE_FOR`] for
    /// why one reply is not allowed to settle a URL for the whole run.
    undecodable: Mutex<LruCache<String, Instant>>,
    /// `None` when there is nowhere to write, which is not fatal: the memory
    /// cache and the network still work.
    disk: Option<PathBuf>,
    /// Covers written since the process started. Every [`PRUNE_EVERY`] of them
    /// buys a look at the directory; see [`DISK_CACHE_FILES`].
    written: std::sync::atomic::AtomicUsize,
    /// Guard so at most one background `prune` runs at a time.
    pruning: Arc<std::sync::atomic::AtomicBool>,
    /// How many rows have asked [`Self::cached`] what is decoded.
    ///
    /// The other side of [`Landing::arrivals`]: every one of those is a turn
    /// of the memory lock, taken while whoever is drawing holds one of its own.
    /// The queue's memo is written so that this grows by the length of the
    /// window when the window has changed and by nothing when it has not, and
    /// a test watches the number to say so.
    peeks: std::sync::atomic::AtomicU64,
    /// How many URLs [`Self::any_decoded`] has been handed.
    ///
    /// The memo that stopped taking a turn of the lock per row takes one walk
    /// of the outstanding set instead, and that walk is the cost it added. A
    /// test measuring only [`Self::peeks`] would be weighing what was removed
    /// without weighing what replaced it, and the replacement is the number
    /// that grows with a queue nothing decodes for: a player whose covers
    /// cannot be had leaves the queue short of every one of them for as long
    /// as it is open, and the walk is the length of the window each time.
    /// Counted by the length offered rather than by how far the walk got,
    /// because the bound is what is being watched.
    probes: std::sync::atomic::AtomicU64,
    limit: Semaphore,
    /// And the same for decoding; see [`CONCURRENT_DECODES`].
    ///
    /// Shared rather than owned by the struct so a permit can outlive the
    /// future that took it: the decode runs on the blocking pool and a
    /// blocking task cannot be cancelled, so a permit released when its caller
    /// is aborted is a permit released while the work it bounds is still
    /// running. See where it is taken.
    decoding: Arc<Semaphore>,
    /// URLs being read or fetched right now, so the same cover wanted at two
    /// sizes costs one trip rather than two.
    ///
    /// The queue asks for a 72px thumbnail and the sleeve for a 720px cover of
    /// the same track at the same instant, and each size is a separate entry in
    /// the memory cache — so both missed, both opened a connection, both read
    /// the same bytes and both wrote the same file. The sizes still decode
    /// separately, which is what they are for; only the bytes are shared.
    inflight: Mutex<HashMap<String, Running>>,
    /// Players with a queue read out to them right now, and how many. A cover
    /// from one of them waits until there are none; see [`Self::make_way`].
    making_way: Mutex<HashMap<std::net::IpAddr, usize>>,
    /// Rung when a player's last such read lands, for the covers waiting on it.
    way_clear: tokio::sync::Notify,
    /// The addresses of players this app has adopted.
    ///
    /// A player serves its own cover art from its own address, which is on the
    /// user's subnet and so is exactly the private space [`permitted`] refuses
    /// by default. Recording the players separates "this speaker's own art"
    /// from "some other machine on the LAN a player pointed us at", which is
    /// the whole distinction that check exists to make.
    players: Players,
}

impl Artwork {
    pub fn new(http: reqwest::Client, players: Players) -> Self {
        let disk = dirs::cache_dir().map(|d| d.join("azzurro").join("artwork"));

        // `new` is called once, before the window opens, so this one is
        // deliberately synchronous: there is nothing yet to block.
        if let Some(dir) = &disk {
            if let Err(e) = std::fs::create_dir_all(dir) {
                tracing::debug!("no artwork cache on disk: {e}");
            } else {
                prune(dir);
            }
        }

        Self {
            http,
            written: std::sync::atomic::AtomicUsize::new(0),
            pruning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            peeks: std::sync::atomic::AtomicU64::new(0),
            probes: std::sync::atomic::AtomicU64::new(0),
            players,
            decoded: Arc::new(Landing::new()),
            undecodable: Mutex::new(LruCache::new(
                NonZeroUsize::new(UNDECODABLE_REMEMBERED)
                    .expect("UNDECODABLE_REMEMBERED is not zero"),
            )),
            disk: disk.filter(|d| d.is_dir()),
            limit: Semaphore::new(CONCURRENT_FETCHES),
            decoding: Arc::new(Semaphore::new(CONCURRENT_DECODES)),
            inflight: Mutex::new(HashMap::new()),
            making_way: Mutex::new(HashMap::new()),
            way_clear: tokio::sync::Notify::new(),
        }
    }

    /// One that keeps nothing on disk, for a test.
    ///
    /// `new` creates and prunes the user's own cache directory, which a test
    /// has no business touching.
    #[cfg(test)]
    pub fn in_memory(http: reqwest::Client, players: Players) -> Self {
        Self {
            http,
            written: std::sync::atomic::AtomicUsize::new(0),
            pruning: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            peeks: std::sync::atomic::AtomicU64::new(0),
            probes: std::sync::atomic::AtomicU64::new(0),
            players,
            decoded: Arc::new(Landing::new()),
            undecodable: Mutex::new(LruCache::new(
                NonZeroUsize::new(UNDECODABLE_REMEMBERED)
                    .expect("UNDECODABLE_REMEMBERED is not zero"),
            )),
            disk: None,
            limit: Semaphore::new(CONCURRENT_FETCHES),
            decoding: Arc::new(Semaphore::new(CONCURRENT_DECODES)),
            inflight: Mutex::new(HashMap::new()),
            making_way: Mutex::new(HashMap::new()),
            way_clear: tokio::sync::Notify::new(),
        }
    }

    /// What is already decoded, without touching the disk or the network — and
    /// without counting as a use.
    ///
    /// For rows built but not on show: the rows of a browse list outside the
    /// view, and the queue's rows past its window. It fills in the covers it
    /// has and leaves the rest blank, and a later republish picks up whatever
    /// arrived in the meantime.
    ///
    /// A peek, so that a list does not outrank what is actually on show. Cost
    /// is not the reason: with this build's `lru`, promoting all 781 rows of a
    /// share's music root measured 25 µs a publish against 24 µs for the peek.
    /// Order is. A browse publish comes every 400 ms while covers walk in, and
    /// the queue is touched once a track. A 2000-row paged list beside a
    /// 500-row queue is past [`MEMORY_CACHE`]: in a replay of this cache's
    /// eviction rule with the whole list touched at each publish, the queue
    /// kept 48 of its 500 covers, and the fifteen rows actually on screen —
    /// touched first, so oldest — were all gone ten sleeves later. Touching
    /// only what is on show kept every one of both. That is done through
    /// [`Self::drawn`] and [`Self::keep_drawn`].
    pub fn cached(&self, url: &str, size: u32) -> Option<Pixels> {
        self.peeks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.decoded
            .memory
            .lock()
            .unwrap()
            .peek_str(url, size)
            .cloned()
    }

    /// What is already decoded, for a cover on show or wanted: it counts as a
    /// use, and goes to the back of the line for eviction.
    ///
    /// Drawing was a peek from 491afc5 on, when the cache held 256 entries and
    /// the queue window alone was 500: touching the window at every redraw
    /// turned the whole cache over and the order meant nothing. Neither holds
    /// now. The cache holds [`MEMORY_CACHE`] and [`MEMORY_BYTES`], and what
    /// comes through here is held to what fits: the queue's rows nearest the
    /// cursor, 500 thumbnails or 12.2 MiB at most, the queue menu's cover, the
    /// sleeve, and every cover [`Self::get`] already has. Touching a set that
    /// fits evicts nothing, however often it is done. The peek had a price of
    /// its own: the queue's thumbnails were decoded when it was read and never
    /// touched again, and in a replay of this cache's eviction rule the first
    /// of them was gone thirty-two now-playing sleeves later. Touched at every
    /// track, all of them were still there two hundred sleeves later.
    pub fn drawn(&self, url: &str, size: u32) -> Option<Pixels> {
        self.peeks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.decoded
            .memory
            .lock()
            .unwrap()
            .touch_str(url, size)
            .cloned()
    }

    /// Count each of `covers` as drawn, in one turn of the lock, and say how
    /// many of them are not held.
    ///
    /// For what a browse screen has in view: see [`Self::cached`] for why that
    /// and not the whole list. Handed farthest first, so the rows on screen
    /// are the last touched and the last let go of. One key, refilled, as in
    /// [`Self::any_decoded`]: 45 rows measured 0.8 µs with this build's `lru`.
    pub fn keep_drawn<'a>(&self, covers: impl IntoIterator<Item = (&'a str, u32)>) -> usize {
        let mut key = Key {
            url: String::new(),
            size: 0,
        };
        let mut memory = self.decoded.memory.lock().unwrap();
        let mut short = 0;
        for (url, size) in covers {
            key.url.clear();
            key.url.push_str(url);
            key.size = size;
            if memory.touch(&key).is_none() {
                short += 1;
            }
        }
        short
    }

    /// Take the covers no longer held out of `covers`, and hand them back, in
    /// one turn of the lock. A look and not a use, like [`Self::any_decoded`].
    pub fn let_go(
        &self,
        covers: &mut std::collections::HashSet<(String, u32)>,
    ) -> Vec<(String, u32)> {
        let mut key = Key {
            url: String::new(),
            size: 0,
        };
        let memory = self.decoded.memory.lock().unwrap();
        covers
            .extract_if(|(url, size)| {
                key.url.clear();
                key.url.push_str(url);
                key.size = *size;
                !memory.contains(&key)
            })
            .collect()
    }

    /// Whether any of `urls` is decoded at `size`, in one turn of the lock.
    ///
    /// The question [`Self::arrivals`] cannot answer: that counter says
    /// something decoded, this says whether it was one of the covers the
    /// caller is waiting on. Asked only once a rebuild is otherwise in
    /// prospect, so the walk is over the URLs a list still lacks rather than
    /// over the whole of it.
    ///
    /// Not counted in [`Self::peeks`], which measures what the rows cost:
    /// this is one turn of the lock for the whole list and clones nothing. It
    /// has a count of its own in [`Self::probes`] rather than none, so that
    /// what this added is weighed on the same scale as what it took away.
    /// A look and not a use: a memo asking what landed is not anybody drawing
    /// or wanting a cover, so it leaves the eviction order alone.
    pub fn any_decoded(&self, urls: &[String], size: u32) -> bool {
        self.probes
            .fetch_add(urls.len() as u64, std::sync::atomic::Ordering::Relaxed);
        // One key, refilled, rather than one allocated per URL: a queue that
        // is still waiting asks this every time anything anywhere decodes.
        let mut key = Key {
            url: String::new(),
            size,
        };
        let memory = self.decoded.memory.lock().unwrap();
        urls.iter().any(|url| {
            key.url.clear();
            key.url.push_str(url);
            memory.contains(&key)
        })
    }

    /// Put a decoded image in as though one had been fetched and decoded.
    ///
    /// For a test of a memo that watches the cache, or of what the cache lets
    /// go of, without a fetch: quicker than a picture served from the fake
    /// player, and placed exactly. The pixels are a single blank one, because
    /// what is under test is which URLs moved and not what they look like.
    #[cfg(test)]
    pub fn note_arrival(&self, url: &str, size: u32) {
        self.note_arrival_of(url, size, 1);
    }

    /// The same, `side` pixels square: what weighs on [`MEMORY_BYTES`] the
    /// way a real cover at that size does, for a test of the byte budget
    /// rather than the count. A 720 sleeve is 720.
    #[cfg(test)]
    pub fn note_arrival_of(&self, url: &str, size: u32, side: u32) {
        // The two fields rather than [`Landing::keep`]: a blank image has no
        // dominant color worth remembering, and the tint is not what this
        // stages.
        self.decoded.memory.lock().unwrap().put(
            Key {
                url: url.to_owned(),
                size,
            },
            Pixels::new(side, side),
        );
        // After the entry is in, exactly as in `get`: a memo that sees the new
        // number goes looking for the picture it is announcing.
        self.decoded
            .arrivals
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// How many times that has been asked. See [`Self::peeks`].
    ///
    /// Only a test reads it, the same as [`Self::in_memory`]: the count is
    /// kept either way, because an atomic add beside a mutex is not worth a
    /// `cfg` of its own.
    #[cfg(test)]
    pub fn peeks(&self) -> u64 {
        self.peeks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// And how many URLs the narrower question has walked. See
    /// [`Self::probes`].
    #[cfg(test)]
    pub fn probes(&self) -> u64 {
        self.probes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// How many decoded images have landed since the process started.
    ///
    /// For a memo that draws from the cache: the number standing still is a
    /// one-load proof that a list of rows built out of [`Self::cached`] would
    /// come out byte for byte the same, so it is the gate in front of the
    /// narrower question. The number moving proves nothing on its own — see
    /// [`Self::arrivals`] and [`Self::any_decoded`].
    pub fn arrivals(&self) -> u64 {
        self.decoded
            .arrivals
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Clear all decoded artwork, tints, undecodable markers, and wait for
    /// on-disk cache deletion to complete before returning so subsequent
    /// artwork walks refetch fresh copies from the players/CDNs.
    pub async fn clear_all_async(&self) {
        self.clear_memory_and_bump();
        if let Some(dir) = self.disk.clone() {
            let _ = tokio::task::spawn_blocking(move || remove_cached_files(&dir)).await;
        }
        self.decoded
            .arrivals
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    fn clear_memory_and_bump(&self) {
        {
            let mut mem = self.decoded.memory.lock().unwrap();
            mem.entries.clear();
            mem.bytes = 0;
        }
        self.decoded.tints.lock().unwrap().clear();
        self.undecodable.lock().unwrap().clear();
        self.decoded
            .arrivals
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

fn remove_cached_files(dir: &std::path::Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Artwork {
    /// Note that this player's own address serves art that is allowed.
    ///
    /// Called as players are adopted, and bounded here rather than by the
    /// caller. The registry's own cap used to be given as the bound, which
    /// stopped being true the moment a player was allowed to move: retiring
    /// the address a player has left is what makes room for the one it is
    /// announcing from, so an announcement replaying one node id from a fresh
    /// address each time kept the registry at its old size while adding an
    /// entry here every time. LSDP is an unauthenticated broadcast, which
    /// makes that a set grown by whoever is on the segment — and every address
    /// in it is permanently exempt from [`permitted`]'s refusal to dial
    /// private space, the one check that stops a player aiming this app's
    /// fetches at the LAN. `Backend::moved_here` drops the address it
    /// retires; this is the ceiling for whatever no retirement covers.
    ///
    /// Full is refused rather than evicted. An eviction would quietly take the
    /// art away from a player the user is looking at, where a refusal only
    /// declines the address that arrived last — and a household past this many
    /// players is a flood rather than a house.
    pub fn remember_player(&self, host: std::net::IpAddr) {
        // Canonical for the same reason [`literal_address`] is: the two are
        // compared, and a player discovered as `::ffff:192.168.1.155` is the
        // player whose art is at `192.168.1.155`.
        let host = host.to_canonical();
        let mut players = self.players.lock().unwrap();
        if players.len() >= MAX_ART_HOSTS && !players.contains(&host) {
            tracing::warn!(
                %host,
                "not allowing art from another address: already allowing {MAX_ART_HOSTS}"
            );
            return;
        }
        players.insert(host);
    }

    /// And forget it, once nothing is tracked at that address any more.
    ///
    /// The other half of the bound above: an address a player has left is not
    /// a player's own address, and leaving it in the set kept it fetchable for
    /// the rest of the run. Called only where the registry says no entry
    /// remains there, since one device can present two zones on one host.
    pub fn forget_player(&self, host: std::net::IpAddr) {
        self.players.lock().unwrap().remove(&host.to_canonical());
    }

    /// Ask nothing more of `host` for covers until what this returns is
    /// dropped.
    ///
    /// A player puts off reading out its queue for as long as it is serving
    /// covers. Measured on a Powernode with 134 tracks queued: `/Playlist` for
    /// the whole window took 0.28s on its own and 4.1s with four covers at a
    /// time going on beside it — answered only once the last of sixty-odd
    /// covers had been, not once the four in flight when it was asked had.
    /// With no new covers asked for while it was out, the same read took
    /// 0.4–0.9s, with forty to fifty still waiting their turn. The queue is
    /// held back behind every cover a list walk has left to fetch, which on a
    /// library folder is hundreds; that wait was tracks added to the queue
    /// taking several seconds to appear in it.
    ///
    /// Covers already asked for are left to finish. They are what the read is
    /// waiting out, and there are at most [`CONCURRENT_FETCHES`] of them.
    pub fn make_way(&self, host: std::net::IpAddr) -> MadeWay<'_> {
        let host = host.to_canonical();
        *self.making_way.lock().unwrap().entry(host).or_default() += 1;
        MadeWay { art: self, host }
    }

    /// Whether the player `url` points at currently has a read out.
    fn is_making_way(&self, url: &str) -> bool {
        let Some(host) = reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().and_then(literal_address))
        else {
            return false;
        };
        self.making_way.lock().unwrap().contains_key(&host)
    }

    /// Wait while the player `url` is on has a read out. See
    /// [`Self::make_way`].
    async fn give_way(&self, url: &str) {
        let Some(host) = reqwest::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().and_then(literal_address))
        else {
            return;
        };
        loop {
            // Listening before looking, so a read that lands between the two
            // still wakes this.
            let mut cleared = std::pin::pin!(self.way_clear.notified());
            cleared.as_mut().enable();
            if !self.making_way.lock().unwrap().contains_key(&host) {
                return;
            }
            cleared.await;
        }
    }

    /// The cover for `url` as the desktop should be told of it, if at all.
    ///
    /// MPRIS hands `mpris:artUrl` to the shell, which fetches it itself — with
    /// none of the DNS or redirect checks this module makes. So only a cover
    /// already decoded and cached on disk is exported, as a `file://` URI; an
    /// uncached HTTP(S) URL is never handed off to the shell.
    ///
    /// Only from inside the tokio runtime: the disk is read on its blocking
    /// pool. The D-Bus methods run on zbus's own executor thread, where there
    /// is no runtime, so they read what the last publish resolved.
    ///
    /// Compiled on Linux and under test only. MPRIS is the one thing that hands
    /// a URL to a desktop and it is Linux-only, so elsewhere this is a method
    /// nobody calls — which CI, running clippy with `-D warnings`, refuses. The
    /// policy it applies is worth checking on every platform, so the tests keep
    /// it.
    #[cfg(any(target_os = "linux", test))]
    pub async fn for_desktop(&self, url: &str) -> Option<String> {
        let dir = self.disk.as_ref()?;
        let path = dir.join(file_name(url));
        let found = tokio::task::spawn_blocking(move || {
            // The first bytes, not just the name: a reply written before
            // the image check existed is still an XML error document, and
            // pointing the shell at that would hand the shell rubbish.
            use std::io::Read;
            let mut head = [0u8; 12];
            let read = std::fs::File::open(&path)
                .and_then(|mut f| f.read(&mut head))
                .ok()?;
            looks_like_an_image(&head[..read]).then_some(path)
        })
        .await
        .ok()
        .flatten();
        found
            .and_then(|path| reqwest::Url::from_file_path(path).ok())
            .map(|url| url.to_string())
    }

    /// Whether `url` is allowed to be fetched by this module, returned as
    /// `Some(url)` for tests checking the player-adoption allow-list.
    #[cfg(test)]
    pub fn offered(&self, url: &str) -> Option<String> {
        self.may_fetch(url).then(|| url.to_owned())
    }

    /// Whether art may be fetched from here, given the players adopted so far.
    fn may_fetch(&self, url: &str) -> bool {
        if url.len() > MAX_URL {
            return false;
        }
        match reqwest::Url::parse(url) {
            Ok(url) => allowed_by(&self.players, &url),
            Err(_) => false,
        }
    }

    /// The color to tint a panel with behind this artwork, if it has been
    /// decoded. See [`dominant`].
    pub fn tint(&self, url: &str) -> Option<[u8; 3]> {
        self.decoded.tints.lock().unwrap().get(url).copied()
    }

    /// Decoded art at `size`, fetching and decoding if it is not already held.
    ///
    /// `size` bounds both dimensions; the aspect ratio is kept, so art that is
    /// not square comes back smaller in one axis rather than distorted.
    pub async fn get(&self, url: &str, size: u32) -> Option<Pixels> {
        if url.is_empty() || url.len() > MAX_URL {
            return None;
        }
        // Wanted is used: a queue read asking for a cover it already has is
        // the queue saying it still wants it. This went through the peek in
        // [`Self::cached`] for a while, and nothing in the cache was ever used.
        if let Some(hit) = self.drawn(url, size) {
            return Some(hit);
        }
        // Asked once and answered for a while. `get` is not the rare call it
        // reads like — a queue read calls it for every distinct cover, and a
        // browse page for every row — so a cover this build cannot read has to
        // stop costing anything after the one attempt below. `get` rather than
        // `peek`, unlike [`Self::cached`]: this is a cover somebody still
        // wants drawn, so it should stay remembered for as long as it is
        // being asked for.
        //
        // For a while and not for good: the entry is the memory of one reply,
        // and a reply can be a player having a bad minute rather than a cover
        // that is not a picture. See [`UNDECODABLE_FOR`].
        if self
            .undecodable
            .lock()
            .unwrap()
            .get(url)
            .is_some_and(|until| *until > Instant::now())
        {
            return None;
        }

        // At most one second attempt, and only for bytes that came off the
        // disk. A file that begins like an image and then will not decode —
        // truncated by a crash before the write became a rename, or a format
        // this build was not compiled for — passed the magic-byte check and
        // failed the decode silently, every time, for as long as the file
        // survived pruning. That cover was blank until then. Dropping it and
        // asking the network once costs one request and ends it.
        let mut refetched = false;
        let decoded = loop {
            let (bytes, from) = self.bytes(url).await?;
            let is_disk = matches!(from, Source::Disk);
            let network_claim = match &from {
                Source::Network(claimed) => Some((Arc::clone(&bytes), Arc::clone(claimed))),
                Source::Disk => None,
            };

            // Decoding a large JPEG is tens of milliseconds and would otherwise
            // occupy an async worker doing nothing else. The permit is held
            // across it, unlike the fetch permit: see [`CONCURRENT_DECODES`].
            //
            // Owned, and moved into the closure rather than kept in a local
            // here, so that it is dropped when the decode returns and not when
            // this future does. The two are not the same moment: a walk being
            // aborted drops this future at the await below, and the blocking
            // task carries on because a blocking task has no cancellation
            // point. Held in a local, the permit went back at the abort and
            // the walk that replaced this one took a fresh one straight away,
            // so the covers actually being decoded at once were three plus
            // however many orphans were still going — which is no bound at
            // all, and worst on exactly the player whose covers are large
            // enough for the limit to matter.
            //
            // What it decodes is kept from in there too, for the same reason
            // the permit is: the work outlives the future that asked for it,
            // and a result handed back through the join alone is a result the
            // aborted caller drops on the floor. See [`Landing`].
            let permit = Arc::clone(&self.decoding).acquire_owned().await.ok()?;
            // Another caller for the same `(url, size)` may have finished
            // decoding while we waited for a permit.
            if let Some(hit) = self.drawn(url, size) {
                drop(permit);
                break hit;
            }
            let landing = Arc::clone(&self.decoded);
            let keeping = url.to_owned();
            let out = tokio::task::spawn_blocking(move || {
                let decoded = decode(&bytes, size);
                if let Some(image) = &decoded {
                    landing.keep(&keeping, size, image);
                }
                drop(permit);
                decoded
            })
            .await
            .ok()
            .flatten();

            match out {
                Some(decoded) => {
                    if let Some((raw, claimed)) = network_claim
                        && !claimed.swap(true, std::sync::atomic::Ordering::AcqRel)
                    {
                        self.cache_on_disk(url, raw).await;
                    }
                    break decoded;
                }
                None if is_disk && !refetched => {
                    refetched = true;
                    self.discard(url).await;
                }
                // Nothing more to try: these are the bytes the player serves
                // and they are not a picture. Written down rather than only
                // dropped, because dropping the file is undone by the fetch
                // that follows it — see [`Self::undecodable`].
                None => {
                    self.undecodable
                        .lock()
                        .unwrap()
                        .put(url.to_owned(), Instant::now() + UNDECODABLE_FOR);
                    return None;
                }
            }
        };

        // Already in the cache and already counted: the decode did both
        // before it gave this back.
        Some(decoded)
    }

    /// Forget the cached file for `url`, so the next call fetches it again.
    async fn discard(&self, url: &str) {
        let Some(dir) = &self.disk else { return };
        let path = dir.join(file_name(url));
        tracing::debug!(url, "dropping a cached cover that would not decode");
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(path)).await;
    }

    /// The bytes as fetched, from disk if they are there — and shared, so one
    /// URL wanted at two sizes costs one trip rather than two.
    async fn bytes(&self, url: &str) -> Fetched {
        // Twice at most, because a trip can end without an answer: the task
        // that owned it was dropped. That is routine rather than exotic — the
        // queue loader aborts its whole set the moment a newer one takes the
        // generation — and the caller that had joined it is not a caller who
        // learned there is no art. Read as a miss, one aborted loader blanked
        // the sleeve and the sidebar card until the next track. So a waiter
        // left with nothing goes round and tries to become the one doing the
        // work; see [`TRIPS_PER_CALL`].
        for _ in 0..TRIPS_PER_CALL {
            // Either join the trip already running for this URL or become it,
            // decided under one lock so that two callers arriving together
            // cannot both decide they are the one doing the work.
            let turn = {
                let mut inflight = self.inflight.lock().unwrap();
                match inflight.get(url) {
                    Some(running) => Err(running.clone()),
                    None => {
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        inflight.insert(url.to_owned(), rx);
                        Ok(tx)
                    }
                }
            };

            let answer = match turn {
                Ok(answer) => answer,
                Err(mut running) => {
                    // `None` is "still going", and a sender dropped while it
                    // still says so is a trip that was cancelled. The guard
                    // below has already taken the URL off the map by then, so
                    // going round makes this caller the new owner rather than
                    // a second waiter on a trip nobody is running.
                    while running.borrow().is_none() {
                        if running.changed().await.is_err() {
                            break;
                        }
                    }
                    let ended = running.borrow().clone();
                    match ended {
                        Some(out) => return out,
                        None => continue,
                    }
                }
            };

            // Off the map however this ends, cancellation included.
            let _slot = Fetching {
                inflight: &self.inflight,
                url,
            };

            let out = self.read_or_fetch(url).await;
            let _ = answer.send(Some(out.clone()));
            return out;
        }
        None
    }

    /// One trip for a URL's bytes: the disk first, then the network.
    async fn read_or_fetch(&self, url: &str) -> Fetched {
        let path = self.disk.as_ref().map(|dir| dir.join(file_name(url)));

        // Off the async workers. Reading a cover is a millisecond on a local
        // disk and rather more when the cache directory turns out to live on a
        // network mount, which is exactly the case that would otherwise stall a
        // runtime thread.
        if let Some(cache) = path.clone() {
            let reading = cache.clone();
            let cached = tokio::task::spawn_blocking(move || {
                let bytes = std::fs::read(&reading).ok()?;
                // A cover read back is a cover still wanted. See [`prune`].
                touch(&reading);
                Some(bytes)
            })
            .await
            .ok()
            .flatten();
            match cached.filter(|b| !b.is_empty()) {
                Some(bytes) if looks_like_an_image(&bytes) => {
                    return Some((Arc::new(bytes), Source::Disk));
                }
                // Written before the check above existed, or truncated by a
                // crash mid-write. Dropped rather than returned, so the fetch
                // below gets its turn instead of the cache answering wrongly
                // forever.
                Some(_) => {
                    tracing::debug!("dropping a cached cover that is not an image");
                    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(cache)).await;
                }
                None => {}
            }
        }

        // The player chose this address, so it is checked before it is dialed
        // rather than trusted because a player said it. Redirects are checked
        // per hop by the policy on the client itself.
        if !self.may_fetch(url) {
            tracing::debug!(
                url,
                "artwork refused: not the player's own host, and not public"
            );
            return None;
        }

        // Wait out `give_way` without holding a global `limit` permit so one
        // player's queue read cannot starve covers for other players or CDNs.
        // Re-check after acquiring the permit so a cover queued on `limit` when
        // a read begins drops its permit and parks again rather than bypassing
        // `make_way`.
        let _permit = loop {
            self.give_way(url).await;
            let permit = self.limit.acquire().await.ok()?;
            if !self.is_making_way(url) {
                break permit;
            }
            drop(permit);
        };

        let mut response = match self.http.get(url).timeout(FETCH_TIMEOUT).send().await {
            Ok(response) => response.error_for_status().ok()?,
            Err(e) => {
                tracing::debug!(url, "artwork fetch failed: {e}");
                return None;
            }
        };

        // Trust the declared length where there is one, so an implausible
        // cover costs nothing to refuse.
        if response
            .content_length()
            .is_some_and(|n| n > MAX_BYTES as u64)
        {
            tracing::debug!(url, "artwork is implausibly large; skipping");
            return None;
        }

        // Then read it a chunk at a time, checking as it goes. A chunked
        // response declares no length at all, so this is the check that
        // actually holds: asking for the whole body first and measuring it
        // afterwards means the oversized body is already in memory, which is
        // the thing being guarded against.
        let initial_cap = response.content_length().map_or(0, |n| {
            usize::try_from(n).unwrap_or(usize::MAX).min(256 * 1024)
        });
        let mut bytes: Vec<u8> = Vec::with_capacity(initial_cap);
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if chunk.len() > MAX_BYTES - bytes.len() {
                        tracing::debug!(url, "artwork kept growing past the limit; dropping it");
                        return None;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(url, "artwork fetch stopped short: {e}");
                    return None;
                }
            }
        }
        if !looks_like_an_image(&bytes) {
            tracing::debug!(url, "reply does not look like an image");
        }
        Some((
            Arc::new(bytes),
            Source::Network(Arc::new(std::sync::atomic::AtomicBool::new(false))),
        ))
    }

    /// Persist decoded cover bytes to the disk cache.
    ///
    /// Called only after `decode()` succeeds so corrupt, unsupported, or
    /// crash-inducing payloads cannot be persisted onto disk and replayed on
    /// every future startup.
    async fn cache_on_disk(&self, url: &str, bytes: Arc<Vec<u8>>) {
        let Some(dir) = &self.disk else { return };
        let path = dir.join(file_name(url));
        // Every so often, check the directory has not run away. Counted
        // here rather than timed, because writing is what fills it.
        let due = self
            .written
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let sweep = due
            .is_multiple_of(PRUNE_EVERY)
            .then(|| self.disk.clone())
            .flatten();

        let written = tokio::task::spawn_blocking(move || {
            // Written beside the target and renamed onto it. A rename
            // within one filesystem is atomic, so a reader sees either
            // the old file or the whole new one — where writing in
            // place could leave a truncated file that every later read
            // accepts, since the read only checks the file is not
            // empty. `panic = "abort"` makes dying mid-write an
            // ordinary event rather than an exotic one.
            let temp = temp_name(&path);
            std::fs::write(&temp, &*bytes)
                .and_then(|()| std::fs::rename(&temp, &path))
                .inspect_err(|_| {
                    let _ = std::fs::remove_file(&temp);
                })
        })
        .await;
        if let Ok(Err(e)) = written {
            tracing::debug!("could not cache artwork: {e}");
        }
        if let Some(dir) = sweep
            && !self.pruning.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let pruning = Arc::clone(&self.pruning);
            tokio::task::spawn_blocking(move || {
                struct Reset(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                let _reset = Reset(pruning);
                prune(&dir);
            });
        }
    }
}

/// A name nothing else is writing, beside the file it will become.
///
/// The target is named for the URL alone, so two writes of one cover — the
/// queue's thumbnail and the sleeve's, or this app running twice — were
/// writing the same `.part`: each truncated what the other had put there, and
/// each then renamed whatever was in it onto the cover. Both write the same
/// bytes, so the result was usually right and occasionally a short file that
/// every later read accepted as an image. A counter makes the collision
/// impossible rather than unlikely within one process, and the process id and
/// [`crate::instance::token`] keep a second instance out of this one's way.
/// The id would not manage that alone in a Flatpak: every copy there is
/// process 2, both counters start at zero, and the cache directory is the
/// one they share, so two windows fetching the same cover would be back to
/// writing one `.part`.
///
/// Pruning sweeps up anything a crash leaves behind, the way it does the
/// covers themselves.
fn temp_name(path: &std::path::Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_extension(format!(
        "{}-{:x}-{n}.part",
        std::process::id(),
        crate::instance::token()
    ))
}

/// Decode and scale to fit a `size` box.
fn decode(bytes: &[u8], size: u32) -> Option<Pixels> {
    // Told what it may spend before it is given anything to read.
    // `load_from_memory`, which this replaced, decodes under the crate's
    // default limits — a 512 MB allocation ceiling and no dimension bound
    // whatever. That was survivable while a panic in here cost one cover: the
    // decode runs in `spawn_blocking` and a failed join was discarded. The
    // release profile now aborts on panic, so this path has to fail by
    // returning rather than by dying, and it should fail sooner than 512 MB.
    let mut limits = image::Limits::no_limits();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODED);

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .inspect_err(|e| tracing::debug!("unrecognizable artwork: {e}"))
        .ok()?;
    if reader.format() == Some(image::ImageFormat::WebP) {
        let webp = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))
            .inspect_err(|e| tracing::debug!("unreadable webp artwork: {e}"))
            .ok()?;
        if webp.has_animation() {
            tracing::debug!("skipping animated webp artwork");
            return None;
        }
    }
    reader.limits(limits);

    let image = reader
        .decode()
        .inspect_err(|e| tracing::debug!("undecodable artwork: {e}"))
        .ok()?;

    // `thumbnail` rather than `resize`: a good deal faster, and the difference
    // is invisible at the sizes anything here is drawn at. It scales *up* as
    // readily as down, though, and enlarging a small cover to fill the box
    // would cost memory and buy nothing — Slint scales it for display anyway.
    let scaled = if image.width() > size || image.height() > size {
        image.thumbnail(size, size)
    } else {
        image
    }
    .to_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(
        scaled.as_raw(),
        scaled.width(),
        scaled.height(),
    ))
}

/// The cover again, as a wash of color rather than a picture.
///
/// Slint has no blur filter, so the blur has to arrive already in the pixels.
///
/// The temptation is to shrink the cover to almost nothing and let the GPU
/// stretch it back, since bilinear upscaling is itself a kind of blur. It is
/// the wrong kind. Magnifying twenty-odd pixels across a whole window makes
/// the interpolation visible as facets and contour rings — the picture is
/// gone, but so is the smoothness that was the point.
///
/// So the blur is done properly, at a size where a real Gaussian is still
/// cheap: a few hundred microseconds on a 144px square, once per track. What
/// gets stretched afterwards is already smooth, and stretching something
/// smooth stays smooth.
pub fn frosted(pixels: &Pixels) -> Option<Pixels> {
    /// Enough pixels that upscaling has something to interpolate between.
    const SMALL: u32 = 144;
    /// A radius large relative to `SMALL`, which is what makes it a wash
    /// rather than a soft-focus photograph.
    const SIGMA: f32 = 20.0;

    let source = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
        pixels.width(),
        pixels.height(),
        pixels.as_bytes(),
    )?;
    // `resize` with a proper filter rather than `thumbnail`: nearest-ish
    // downsampling aliases the sleeve's hard edges into the small image, and
    // the blur then spreads the aliasing around instead of removing it.
    let small =
        image::imageops::resize(&source, SMALL, SMALL, image::imageops::FilterType::Triangle);
    let blurred = image::imageops::blur(&small, SIGMA);

    Some(SharedPixelBuffer::clone_from_slice(
        blurred.as_raw(),
        blurred.width(),
        blurred.height(),
    ))
}

/// One color standing for a whole cover, for tinting the panel behind it.
///
/// Not the average, which on almost any sleeve is a muddy brown: grays, the
/// near-black and the near-white are all thrown away first, so what is left is
/// whatever the cover is actually *colored*. A sleeve that really is
/// monochrome yields nothing, and the caller draws no tint rather than a
/// dirty one.
///
/// The result is then pulled up to a consistent brightness, because the point
/// is a wash of the right hue and not a faithful reproduction — a dark cover
/// should not produce a tint indistinguishable from the background.
fn dominant(pixels: &Pixels) -> Option<[u8; 3]> {
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);

    for px in pixels.as_slice() {
        let (pr, pg, pb) = (px.r as u32, px.g as u32, px.b as u32);
        let high = pr.max(pg).max(pb);
        let low = pr.min(pg).min(pb);

        // Too dark or too bright to have a usable hue, or too close to gray
        // to have one at all.
        if high < 40 || low > 232 || high - low < 28 {
            continue;
        }
        r += pr as u64;
        g += pg as u64;
        b += pb as u64;
        n += 1;
    }

    // A handful of stray colored pixels on a black-and-white sleeve is noise,
    // not a color.
    if n < 64 {
        return None;
    }

    let (r, g, b) = ((r / n) as f32, (g / n) as f32, (b / n) as f32);
    let peak = r.max(g).max(b).max(1.0);
    let lift = 190.0 / peak;

    Some([
        (r * lift).min(255.0) as u8,
        (g * lift).min(255.0) as u8,
        (b * lift).min(255.0) as u8,
    ])
}

/// A stable file name for a URL.
///
/// Hashed rather than escaped because these URLs carry query strings with
/// artist and album names in them, and some of them are longer than a file name
/// is allowed to be.
fn file_name(url: &str) -> String {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Mark a cached cover as used just now, so [`prune`] drops it last.
///
/// The modification time, because it is the one time every platform keeps and
/// lets this set: access times are not kept at all on a volume mounted
/// `noatime`, and at most once a day under Linux's default `relatime`. Opened
/// for writing and not written, which is what Windows asks before a time may
/// be changed; without `create`, so a cover pruned since it was read stays
/// gone.
///
/// Best effort. A cover that cannot be marked is pruned by when it was
/// written, which is what every cover was before.
fn touch(path: &std::path::Path) {
    let _ = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
}

/// Keep the cache directory from growing without end.
///
/// Drops files past either limit, least recently used first. A file's
/// modification time is set when the cover is written and again whenever it
/// is read back — see [`touch`] — so the order is the order covers were last
/// wanted rather than the order they were first fetched.
///
/// Which is the difference for a queue. Its covers are fetched once and read
/// back from here at every launch after, while most of what a session browses
/// is written once and not looked at again — so by write time, once the
/// directory had filled, the queue's covers were the oldest files in it and
/// the first ones dropped. Replayed as five launches on one cache, each
/// opening a different folder of 534 covers and then a sixth launch, the byte
/// budget filled on the fourth: by write time the next two launches fetched
/// the queue's 104 covers again between them, and by last use neither fetched
/// any.
///
/// What this does not change is a single list longer than the cache. A cover
/// the memory cache answers for is not read from here and so is not marked,
/// and a walk past either limit pushes out everything older than itself, used
/// or not: with the old count of 512, the replay described at
/// [`DISK_CACHE_FILES`] fetched 2013 covers over two sessions in this order
/// against 2015 in the old one. Room for that is what the limits are for.
fn prune(dir: &PathBuf) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();

    let total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if files.len() <= DISK_CACHE_FILES && total <= DISK_CACHE_BYTES {
        return;
    }

    // Oldest first, dropping until both limits are met. The byte total is what
    // stops a run of maximum-size responses filling the disk inside a count
    // that looks generous for real covers.
    files.sort_unstable_by_key(|(modified, _, _)| *modified);

    let mut count = files.len();
    let mut bytes = total;
    let mut dropped = 0usize;
    for (_, len, path) in &files {
        if count <= DISK_CACHE_FILES && bytes <= DISK_CACHE_BYTES {
            break;
        }
        let _ = std::fs::remove_file(path);
        count -= 1;
        bytes = bytes.saturating_sub(*len);
        dropped += 1;
    }

    if dropped > 0 {
        tracing::debug!("pruning {dropped} cached artwork files");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is judged by what it resolves to. `localhost` resolves to the
    /// loopback on every machine, with no network, which makes it the stand-in
    /// for any name a player or remote CDN could point into this machine or the
    /// LAN. Names are never exempted for adopted players: players are addressed
    /// by literal IP, never DNS.
    #[tokio::test]
    async fn a_name_that_resolves_into_private_space_is_not_dialled() {
        use reqwest::dns::Resolve;
        let name = |host: &str| host.parse::<reqwest::dns::Name>().unwrap();

        let err = Guarded
            .resolve(name("localhost"))
            .await
            .err()
            .expect("the loopback, reached by name, must be refused");
        assert!(
            err.to_string()
                .contains("resolves only to addresses art is not fetched from"),
            "unexpected resolver error: {err}"
        );
    }

    #[test]
    fn filter_public_addrs_drops_private_and_keeps_public() {
        let sa = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();

        let err = filter_public_addrs("internal.test", [sa("127.0.0.1:0"), sa("192.168.1.5:0")])
            .unwrap_err();
        assert!(err.contains("resolves only to addresses art is not fetched from"));

        let kept = filter_public_addrs(
            "mixed.test",
            [sa("127.0.0.1:0"), sa("151.101.1.1:0"), sa("10.0.0.1:0")],
        )
        .expect("public address survives");
        assert_eq!(kept, vec![sa("151.101.1.1:0")]);
    }

    #[test]
    fn public_address_rejects_private_and_loopback() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(is_public_address(ip("151.101.1.1")), "a CDN");
        assert!(!is_public_address(ip("127.0.0.1")));
        assert!(!is_public_address(ip("::ffff:127.0.0.1")), "mapped");
        assert!(!is_public_address(ip("192.168.1.1")));
        assert!(!is_public_address(ip("192.168.1.155")));
    }

    #[test]
    fn redirects_to_player_ips_require_same_literal_player_origin() {
        let players = Players::default();
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        players
            .lock()
            .unwrap()
            .extend([ip("192.168.1.155"), ip("192.168.1.156")]);
        let url = |s: &str| reqwest::Url::parse(s).unwrap();

        // A remote CDN cannot redirect onto an adopted speaker.
        assert!(!redirect_allowed(
            &players,
            &[url("https://cdn.example/cover.jpg")],
            &url("http://192.168.1.155:11000/Volume?level=100"),
        ));
        // One adopted speaker cannot redirect onto another adopted speaker.
        assert!(!redirect_allowed(
            &players,
            &[url("http://192.168.1.156:11000/Artwork?service=Local")],
            &url("http://192.168.1.155:11000/Volume?level=100"),
        ));
        // A speaker redirecting to its own library port is still allowed.
        assert!(redirect_allowed(
            &players,
            &[url("http://192.168.1.155:11000/Artwork?service=Local")],
            &url("http://192.168.1.155:11080/library/cover.jpg"),
        ));
        // A speaker redirecting to an external CDN that then bounces back onto
        // that same speaker must be rejected: every prior hop must stay on the
        // speaker's own literal IP.
        assert!(!redirect_allowed(
            &players,
            &[
                url("http://192.168.1.155:11000/Artwork?service=Local"),
                url("https://cdn.example/bounce.jpg"),
            ],
            &url("http://192.168.1.155:11000/Volume?level=100"),
        ));
        // Public CDN-to-CDN redirects remain allowed.
        assert!(redirect_allowed(
            &players,
            &[url("https://cdn.example/a.jpg")],
            &url("https://images.example/b.jpg"),
        ));
    }

    #[test]
    fn allowed_by_rejects_non_http_schemes_even_for_adopted_player_ips() {
        let players = Players::default();
        players
            .lock()
            .unwrap()
            .insert("192.168.1.155".parse().unwrap());
        let url = |s: &str| reqwest::Url::parse(s).unwrap();

        assert!(allowed_by(&players, &url("http://192.168.1.155:11000/Art")));
        assert!(allowed_by(&players, &url("https://192.168.1.155/Art")));
        assert!(!allowed_by(&players, &url("ftp://192.168.1.155/Art")));
        assert!(!allowed_by(&players, &url("smb://192.168.1.155/share")));
        assert!(!allowed_by(
            &players,
            &url("file://192.168.1.155/etc/passwd")
        ));
    }

    #[test]
    fn non_global_rfc6890_ranges_are_rejected_as_public_addresses() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for addr in [
            "0.0.0.1",
            "0.255.255.255",
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "240.0.0.1",
            "64:ff9b::192.168.1.1",
            "64:ff9b:1::1",
            "100::1",
            "2001:db8::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(
                !is_public_address(ip(addr)),
                "{addr} must not be treated as a public address"
            );
        }
        assert!(is_public_address(ip("2606:4700:4700::1111")));
        assert!(is_public_address(ip("1.1.1.1")));
    }

    /// The decoded cache is bounded by pixels and keyed by URL, so a URL past
    /// the ceiling is neither fetched nor offered.
    #[test]
    fn an_overlong_url_is_not_fetched() {
        let players = Players::default();
        let long = format!("https://cdn.example/{}", "a".repeat(MAX_URL));
        assert!(!allowed_by(&players, &reqwest::Url::parse(&long).unwrap()));
        let art = Artwork::in_memory(reqwest::Client::new(), players);
        assert!(!art.may_fetch(&long));
        assert!(art.may_fetch("https://cdn.example/cover.jpg"));
    }

    /// A valid 24-bit BMP header declaring `w` by `h`, with almost no pixel
    /// data behind it — the shape a header bomb takes.
    /// A real PNG of the given size, encoded.
    ///
    /// PNG rather than the BMP this used to build: the workspace compiles the
    /// `image` crate with `default-features = false` and only jpeg, png and
    /// webp, so a BMP was refused for being a format nobody here can read.
    /// The assertion below passed for that reason and would have passed with
    /// no dimension limit at all.
    fn png_of(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::RgbaImage::new(w, h)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encodes");
        out
    }

    #[test]
    fn a_cover_wider_than_any_cover_is_refused_on_its_dimensions() {
        // 9000 by 100 is the shape that tells this apart from the crate's
        // default limits: it is far under the 512 MB those allow, so without
        // a width bound the decoder starts reading it. Deliberately not a
        // square — a square large enough to breach 512 MB would be refused
        // either way and would prove nothing about this change.
        const { assert!(MAX_SIDE < 9000, "the test no longer exceeds the limit") };

        // The control comes first, and is the point of it: it proves this
        // build can decode the format at all, so the refusal below is the
        // dimension limit doing its job rather than an unreadable format.
        assert!(
            decode(&png_of(100, 100), 360).is_some(),
            "the control must decode, or the refusal below proves nothing"
        );
        assert!(
            decode(&png_of(9000, 100), 360).is_none(),
            "a cover 9000 wide was accepted"
        );
    }

    #[test]
    fn rubbish_that_is_not_an_image_at_all_is_still_none() {
        assert!(decode(b"", 360).is_none());
        assert!(decode(b"not a picture", 360).is_none());
    }

    #[test]
    fn an_ordinary_cover_still_decodes_under_the_limits() {
        let mut png = Vec::new();
        let mut source = image::RgbaImage::new(600, 600);
        source
            .pixels_mut()
            .for_each(|p| *p = image::Rgba([9, 8, 7, 255]));
        image::DynamicImage::ImageRgba8(source)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let out = decode(&png, 360).expect("a real cover was refused");
        assert_eq!(out.width(), 360, "not scaled to the size asked for");
    }

    /// A player names the address art is fetched from, so "the player said so"
    /// is not on its own a reason to dial somewhere.
    #[test]
    fn art_may_come_from_a_cdn_but_not_from_inside_the_network() {
        let allow = |u: &str| permitted(&reqwest::Url::parse(u).expect(u));

        // A CDN, which is the whole reason this client exists.
        assert!(allow("https://cdn.example.com/cover.jpg"));
        assert!(allow("http://93.184.216.34/cover.jpg"));

        // Somewhere only this machine can reach.
        assert!(!allow("http://127.0.0.1:8080/probe"));
        assert!(!allow("http://[::1]/probe"), "IPv6 loopback is bracketed");
        assert!(!allow("http://192.168.1.1/cgi-bin/reboot"));
        assert!(!allow("http://192.168.1.155:11000/Artwork"));
        assert!(!allow("http://169.254.169.254/latest/meta-data/"));
        assert!(!allow("http://[fe80::1]/probe"), "IPv6 link-local");
        assert!(!allow("http://[fd00::1]/probe"), "IPv6 unique-local");
        assert!(!allow("http://0.0.0.0/probe"));

        // Not a fetchable scheme at all.
        assert!(!allow("file:///etc/passwd"));
    }

    /// An IPv4 address can be written as IPv6, and it dials the same place.
    /// As an `Ipv6Addr` it is not `::1` and in neither private prefix, so
    /// before canonicalizing, every one of these was a CDN as far as the check
    /// could tell.
    #[test]
    fn an_ipv4_address_written_as_ipv6_is_judged_as_ipv4() {
        let allow = |u: &str| permitted(&reqwest::Url::parse(u).expect(u));

        assert!(!allow("http://[::ffff:127.0.0.1]:631/"), "mapped loopback");
        assert!(!allow("http://[::ffff:192.168.1.1]/"), "mapped private");
        assert!(
            !allow("http://[::ffff:169.254.169.254]/"),
            "mapped link-local"
        );
        assert!(!allow("http://[::ffff:0.0.0.0]/"), "mapped unspecified");

        // A public address is public however it is spelled.
        assert!(allow("http://[::ffff:93.184.216.34]/cover.jpg"));
    }

    /// Shared address space, where a tailnet numbers every machine on it.
    #[test]
    fn the_shared_address_space_is_not_the_internet() {
        let allow = |u: &str| permitted(&reqwest::Url::parse(u).expect(u));

        assert!(!allow("http://100.64.0.1/"), "the bottom of 100.64/10");
        assert!(!allow("http://100.101.102.103:8080/"), "a tailnet address");
        assert!(!allow("http://100.127.255.254/"), "the top of 100.64/10");
        assert!(!allow("http://[::ffff:100.100.100.100]/"), "and mapped");

        // Just either side of it is ordinary public space.
        assert!(allow("http://100.63.255.255/"));
        assert!(allow("http://100.128.0.1/"));
    }

    /// Adoption is still what allows a player's own art, wherever the player
    /// is and however its address was written when it was found.
    #[test]
    fn a_player_in_shared_space_or_found_over_ipv6_keeps_its_own_art() {
        crate::install_tls_provider();
        let art = Artwork::in_memory(reqwest::Client::new(), Players::default());

        art.remember_player("100.101.102.103".parse().expect("an address"));
        assert!(art.may_fetch("http://100.101.102.103:11004/library/v1/Artwork"));
        assert!(!art.may_fetch("http://100.101.102.104/"), "only that one");

        art.remember_player("::ffff:192.168.1.155".parse().expect("an address"));
        assert!(
            art.may_fetch("http://192.168.1.155:11000/Artwork"),
            "found as mapped IPv6, fetched as IPv4"
        );
        assert!(art.may_fetch("http://[::ffff:192.168.1.155]:11000/Artwork"));
    }

    /// The desktop shell fetches `mpris:artUrl` itself, with none of this
    /// module's checks, so what it is given has to be safe to hand over.
    #[tokio::test]
    async fn the_desktop_gets_the_cover_on_disk_or_a_url_this_would_fetch() {
        crate::install_tls_provider();
        let dir = std::env::temp_dir().join(format!("azzurro-desktop-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp dir");

        let art = Artwork {
            disk: Some(dir.clone()),
            ..Artwork::in_memory(reqwest::Client::new(), Players::default())
        };
        let own = "http://192.168.1.155:11000/Artwork?service=LocalMusic&album=A";

        // Not cached, not adopted: this app would not fetch it, so neither is
        // the shell told of it.
        assert_eq!(art.for_desktop(own).await, None);
        assert_eq!(
            art.for_desktop("http://[::ffff:127.0.0.1]:631/").await,
            None
        );
        assert_eq!(art.for_desktop("file:///etc/passwd").await, None);

        // Uncached URLs (CDN or adopted player) are never exported over D-Bus:
        // the desktop shell fetches URLs without Azzurro's DNS/redirect guards.
        let cdn = "https://cdn.example.com/cover.jpg";
        assert_eq!(art.for_desktop(cdn).await, None);

        art.remember_player("192.168.1.155".parse().expect("an address"));
        assert_eq!(art.for_desktop(own).await, None);

        // A reply that is not an image is not a cover, even on disk.
        std::fs::write(dir.join(file_name(own)), b"<error/>").expect("writes");
        assert_eq!(art.for_desktop(own).await, None);

        // Once a valid image is cached on disk, export its file:// URI.
        std::fs::write(dir.join(file_name(own)), png_of(4, 4)).expect("writes");
        let exported = art.for_desktop(own).await.expect("cached");
        assert!(exported.starts_with("file:///"), "{exported}");
        assert!(exported.ends_with(&file_name(own)), "{exported}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The player's own art is served from its own address, which is in the
    /// space the check above refuses — so adoption is what allows it.
    #[test]
    fn a_players_own_address_is_allowed_once_it_is_adopted() {
        // `run_app` does this for the real binary; a test builds a client
        // without going through it. Idempotent, so several tests may call it.
        crate::install_tls_provider();

        let art = Artwork::new(reqwest::Client::new(), Players::default());
        let own = "http://192.168.1.155:11000/Artwork?service=LocalMusic";

        assert!(
            !art.may_fetch(own),
            "before adoption it is just another address on the subnet"
        );

        art.remember_player("192.168.1.155".parse().expect("an address"));

        assert!(art.may_fetch(own), "its own art is the point of the app");
        assert!(
            !art.may_fetch("http://192.168.1.156:11000/Artwork"),
            "adopting one player does not open the rest of the subnet"
        );
        assert!(
            art.may_fetch("https://cdn.example.com/cover.jpg"),
            "and a CDN still works"
        );

        // The case that matters most, and the one this got wrong first: a
        // Powernode answers /Artwork on 11000 with a 301 to its own library
        // service on 11004. The redirect is judged by the same rule as the
        // first request, so a rule that knew only the public-address test
        // stopped every cover the player served.
        assert!(
            art.may_fetch("http://192.168.1.155:11004/library/v1/Artwork?album=x"),
            "a player's other ports are the same player"
        );
    }

    /// The file count alone bounds the directory only if the files are the
    /// size a cover is. Each may be up to MAX_BYTES, so the count that looks
    /// generous for real covers allows thirty-two gigabytes of whatever a
    /// player chose to serve.
    #[test]
    fn the_cache_is_bounded_by_bytes_as_well_as_by_count() {
        let dir = std::env::temp_dir().join(format!("azzurro-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp dir");

        // Well inside the file count, well past the byte budget.
        let each = vec![0u8; 4 * 1024 * 1024];
        let wanted = (DISK_CACHE_BYTES / each.len() as u64) as usize + 8;
        for n in 0..wanted {
            std::fs::write(dir.join(format!("{n:016x}")), &each).expect("writes");
        }

        let total = |d: &PathBuf| -> u64 {
            std::fs::read_dir(d)
                .expect("reads")
                .flatten()
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .sum()
        };
        let count = |d: &PathBuf| std::fs::read_dir(d).expect("reads").count();

        assert!(
            count(&dir) < DISK_CACHE_FILES,
            "the count is not what is over"
        );
        assert!(total(&dir) > DISK_CACHE_BYTES, "but the bytes are");

        prune(&dir);

        assert!(
            total(&dir) <= DISK_CACHE_BYTES,
            "prune left {} bytes, over the {DISK_CACHE_BYTES} budget",
            total(&dir)
        );
        assert!(count(&dir) > 0, "and it did not empty the directory");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The cache has to hold what one screen of a real library and the queue
    /// beside it name, or each visit to one pushes out the other. Measured: a
    /// share's music root of 781 rows naming 534 covers and a queue naming 104,
    /// one of them the same. Against a count of 512 the second visit to the
    /// folder fetched all 534 again, and each read of the queue after a visit
    /// fetched its 103 again.
    ///
    /// At the largest size a cover from that player came in, so the byte
    /// budget is held to it as well as the count.
    #[test]
    fn a_library_folder_and_the_queue_beside_it_fit_in_the_cache() {
        const WORKING_SET: usize = 534 + 104 - 1;
        const LARGEST_COVER: u64 = 215 * 1024;

        let dir = scratch("art-working-set");
        for n in 0..WORKING_SET {
            // Sized rather than written: the length is all a prune reads, and
            // 134 MB of zeros would be written for nothing.
            std::fs::File::create(dir.join(format!("{n:016x}")))
                .and_then(|file| file.set_len(LARGEST_COVER))
                .expect("writes");
        }

        prune(&dir);

        let kept = std::fs::read_dir(&dir).expect("reads").count();
        assert_eq!(
            kept,
            WORKING_SET,
            "{} covers the next screen wants were dropped",
            WORKING_SET - kept
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pruning goes by when a cover was last wanted, not when it was first
    /// fetched. A queue's covers are fetched once, at launch, and read back
    /// from disk on every read of the queue after a longer list has turned the
    /// memory cache over — so by write time they were the oldest files in the
    /// directory and the first ones dropped, and the next read of the queue
    /// fetched them all again.
    #[tokio::test]
    async fn a_cover_read_back_is_kept_over_one_that_was_only_written() {
        let dir = scratch("art-last-used");
        let art = art_in(&dir);
        let server = serving(vec![png_of(32, 32)], Duration::ZERO).await;
        let queued = format!("http://{}/Artwork?album=Queued", server.addr);
        let browsed = format!("http://{}/Artwork?album=Browsed", server.addr);

        // The queue's cover written two hours ago, at launch, and a browse
        // page's an hour ago — big enough that the two are over the byte
        // budget together, so one of them has to go.
        let hours_ago =
            |hours: u64| std::time::SystemTime::now() - Duration::from_secs(hours * 3600);
        let queued_file = dir.join(file_name(&queued));
        std::fs::write(&queued_file, png_of(32, 32)).expect("writes");
        std::fs::File::options()
            .write(true)
            .open(&queued_file)
            .and_then(|file| file.set_modified(hours_ago(2)))
            .expect("dates");
        let browsed_file = dir.join(file_name(&browsed));
        let file = std::fs::File::create(&browsed_file).expect("writes");
        file.set_len(DISK_CACHE_BYTES).expect("sizes");
        file.set_modified(hours_ago(1)).expect("dates");
        drop(file);

        // The queue is read again, and its cover comes off the disk.
        assert!(
            art.get(&queued, 72).await.is_some(),
            "the cached cover did not decode"
        );
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "fetched rather than read back, so this says nothing about the disk"
        );

        prune(&dir);

        assert!(
            queued_file.exists(),
            "the cover just drawn was dropped for one nobody has looked at since"
        );
        assert!(
            !browsed_file.exists(),
            "and the budget was met by dropping the other"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A prune can take a cover between its being read and its being marked,
    /// and marking it must not put an empty file back in its place: the read
    /// path refuses an empty file, but only after a turn of the disk.
    #[test]
    fn marking_a_pruned_cover_used_does_not_bring_it_back() {
        let dir = scratch("art-touch-gone");
        let gone = dir.join("00112233445566aa");

        touch(&gone);

        assert!(!gone.exists(), "a file was made where none was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An [`Artwork`] for a test of the memory cache alone.
    fn decoding_only() -> Artwork {
        crate::install_tls_provider();
        Artwork::in_memory(reqwest::Client::new(), Players::default())
    }

    /// Rows are drawn from the memory cache and nothing else, so it has to
    /// hold a whole list. Measured: a share's music root names 534 covers and
    /// the queue beside it 104, one of them the same. Against 256 entries the
    /// folder's top rows went to the placeholder once its walk had passed
    /// them, and the album header and shelf tile the walk started from went
    /// with them.
    #[test]
    fn a_walk_down_a_folder_keeps_the_rows_it_passed_and_the_page_it_left() {
        const WORKING_SET: usize = 534 + 104 - 1;
        let art = decoding_only();

        // What was on screen before the folder: an album page's header and a
        // shelf on Home.
        let header = "http://192.168.1.155:11000/Artwork?album=Header";
        let tile = "http://192.168.1.155:11000/Artwork?album=Tile";
        art.decoded.keep(header, 720, &Pixels::new(720, 720));
        art.decoded.keep(tile, 232, &Pixels::new(232, 232));

        let row = |n: usize| format!("http://192.168.1.155:11000/Artwork?album={n}");
        for n in 0..WORKING_SET {
            art.decoded.keep(&row(n), 80, &Pixels::new(80, 80));
        }

        let lost = (0..WORKING_SET)
            .filter(|&n| art.cached(&row(n), 80).is_none())
            .count();
        assert_eq!(
            lost, 0,
            "{lost} rows the walk had decoded are drawn with the placeholder"
        );
        assert!(
            art.cached(header, 720).is_some(),
            "a folder of thumbnails pushed out an album header"
        );
        assert!(
            art.cached(tile, 232).is_some(),
            "a folder of thumbnails pushed out a shelf tile"
        );
    }

    /// The count alone priced the cache by its largest tier: 256 covers at 720
    /// is 506 MiB, and raising the count for the thumbnails' sake would have
    /// raised that with it. Held to a budget in bytes, a cache full of covers
    /// is the budget and no more.
    #[test]
    fn a_cache_full_of_covers_comes_to_the_budget_and_no_more() {
        const COVER: usize = 720 * 720 * 4;
        const {
            assert!(
                MEMORY_BYTES <= 256 * COVER,
                "the cover tier's worst case is above what it was"
            )
        };

        let art = decoding_only();
        let cover = |n: usize| format!("http://192.168.1.155:11000/Artwork?album={n}");
        // Into the cache itself rather than through `keep`, whose tint is a
        // pass over every pixel and not what is being weighed here.
        let put = |n: usize| {
            art.decoded.memory.lock().unwrap().put(
                Key {
                    url: cover(n),
                    size: 720,
                },
                Pixels::new(720, 720),
            )
        };
        let asked = MEMORY_BYTES / COVER + 8;
        for n in 0..asked {
            put(n);
        }
        // And one decoded twice, which is one entry and is counted once.
        put(asked - 1);

        let memory = art.decoded.memory.lock().unwrap();
        let held: usize = memory.entries.iter().map(|(_, image)| weight(image)).sum();
        assert_eq!(memory.bytes, held, "the running total has drifted");
        assert!(
            held <= MEMORY_BYTES,
            "{held} bytes of covers held against a budget of {MEMORY_BYTES}"
        );
        assert_eq!(
            memory.entries.len(),
            MEMORY_BYTES / COVER,
            "the budget should be full of covers, not short of it"
        );
        drop(memory);
        assert!(
            art.cached(&cover(asked - 1), 720).is_some(),
            "and the newest is the one kept"
        );
        assert!(
            art.cached(&cover(0), 720).is_none(),
            "the oldest went first"
        );
    }

    /// An image larger than the whole budget is handed back and not kept —
    /// kept, it would push out everything else in the cache and then itself.
    #[test]
    fn an_image_too_big_to_keep_costs_the_rest_nothing() {
        let art = decoding_only();
        let row = "http://192.168.1.155:11000/Artwork?album=Row";
        art.decoded.keep(row, 80, &Pixels::new(80, 80));

        // Square, and one pixel a side past the budget. Put straight in, for
        // the reason given above.
        let side = ((MEMORY_BYTES / 4) as f64).sqrt() as u32 + 1;
        let huge = "http://192.168.1.155:11000/Artwork?album=Huge";
        art.decoded.memory.lock().unwrap().put(
            Key {
                url: huge.to_owned(),
                size: side,
            },
            Pixels::new(side, side),
        );

        assert!(art.cached(huge, side).is_none(), "it was kept");
        assert!(
            art.cached(row, 80).is_some(),
            "and it cost a row its cover on the way through"
        );
    }

    /// A cover server on the loopback, so the paths below can be walked with
    /// no network at all.
    ///
    /// Loopback is the one address this module refuses out of hand, so every
    /// test using it adopts a player there first — which is also the rule
    /// being exercised. Nothing here speaks to anything off this machine.
    struct Server {
        addr: std::net::SocketAddr,
        /// How many requests have arrived, which is the whole point of several
        /// of the tests below.
        served: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// Serve `replies` in turn, the last one repeating, after waiting `delay`
    /// each time.
    ///
    /// The delay is how a test makes two callers overlap: without it the first
    /// fetch can finish before the second is even polled, and a test for
    /// sharing one fetch would pass whether or not anything was shared.
    ///
    /// `Connection: close`, so each request is its own accept and the count is
    /// a count of requests rather than of connections.
    async fn serving(replies: Vec<Vec<u8>>, delay: Duration) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("an address");
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&served);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let replies = replies.clone();
                let count = Arc::clone(&count);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};

                    // Read the request head before answering. Windows sends RST
                    // rather than FIN when a socket is closed with unread data
                    // still in it, and the client then loses the reply it had
                    // already been sent.
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while let Ok(read) = socket.read(&mut buf).await {
                        if read == 0 {
                            break;
                        }
                        head.extend_from_slice(&buf[..read]);
                        // The whole of a GET is its head; nothing here sends a
                        // body.
                        if head.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(delay).await;

                    let body = &replies[n.min(replies.len() - 1)];
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    let _ = socket.write_all(&out).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        Server { addr, served }
    }

    /// An [`Artwork`] caching into `dir`, with a player adopted on the
    /// loopback so the server above counts as one.
    fn art_in(dir: &std::path::Path) -> Artwork {
        crate::install_tls_provider();
        let art = Artwork {
            disk: Some(dir.to_path_buf()),
            ..Artwork::in_memory(reqwest::Client::new(), Players::default())
        };
        art.remember_player("127.0.0.1".parse().expect("an address"));
        art
    }

    /// A directory of this test's own, emptied first.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("azzurro-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp dir");
        dir
    }

    /// A player answers its queue only once it has stopped serving covers, so
    /// none is asked of it while a read of the queue is out — and a press
    /// reads the queue twice at once, the menu's read and the status's, so it
    /// is the last of them landing that lets the covers go.
    #[tokio::test]
    async fn a_cover_waits_out_every_read_of_its_players_queue() {
        let dir = scratch("art-make-way");
        let art = Arc::new(art_in(&dir));
        let server = serving(vec![png_of(32, 32)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Waiting", server.addr);

        let menu = art.make_way(server.addr.ip());
        let status = art.make_way(server.addr.ip());
        let mine = Arc::clone(&art);
        let wanted = url.clone();
        let task = tokio::spawn(async move { mine.get(&wanted, 72).await.is_some() });

        // Long enough for an unimpeded fetch to have arrived several times
        // over: the server answers at once.
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(menu);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a cover was asked of a player whose queue was still being read"
        );

        drop(status);
        let fetched = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the cover was still held back after the last read landed")
            .expect("joins");
        assert!(fetched, "and fetched once it had");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only that player's. A read out to one speaker has nothing to do with the
    /// art of another, or of a station's cover on somebody's CDN.
    #[tokio::test]
    async fn a_read_holds_back_only_its_own_players_covers() {
        let dir = scratch("art-make-way-other");
        let art = art_in(&dir);
        let server = serving(vec![png_of(32, 32)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Elsewhere", server.addr);

        let _elsewhere = art.make_way("192.0.2.10".parse().expect("an address"));
        let fetched = tokio::time::timeout(Duration::from_secs(5), art.get(&url, 72))
            .await
            .expect("held back by a read out to another player");
        assert!(fetched.is_some(), "the cover did not decode");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A full cache, with `first` decoded before everything else in it.
    fn full_behind(first: &[&str]) -> Artwork {
        crate::install_tls_provider();
        let art = Artwork::in_memory(reqwest::Client::new(), Players::default());
        for url in first {
            art.note_arrival(url, THUMB);
        }
        for n in first.len()..MEMORY_CACHE {
            art.note_arrival(&format!("http://192.0.2.1/Artwork?n={n}"), THUMB);
        }
        art
    }

    const THUMB: u32 = 80;

    fn held(art: &Artwork, url: &str) -> bool {
        art.any_decoded(&[url.to_owned()], THUMB)
    }

    /// Wanting a cover the cache holds is a use of it. A queue read asks for
    /// every cover it names, and the ones already decoded were answered
    /// through a peek, so nothing was ever moved up: the oldest went first
    /// however often it had just been asked for.
    #[tokio::test]
    async fn wanting_a_cover_it_holds_counts_as_a_use() {
        let wanted = "http://192.0.2.1/Artwork?album=Wanted";
        let art = full_behind(&[wanted]);

        assert!(
            art.get(wanted, THUMB).await.is_some(),
            "a cover it holds was not handed back"
        );
        art.note_arrival("http://192.0.2.1/Artwork?album=Next", THUMB);

        assert!(
            held(&art, wanted),
            "the cover just asked for was let go first"
        );
        assert!(
            !held(&art, "http://192.0.2.1/Artwork?n=1"),
            "and something nobody asked for was kept in its place"
        );
    }

    /// Drawing a cover that is on show is a use of it, and building a row
    /// that is not on show is not. See [`Artwork::cached`] for why the two
    /// differ.
    #[test]
    fn a_cover_drawn_is_kept_and_one_only_built_is_not() {
        let drawn = "http://192.0.2.1/Artwork?album=Drawn";
        let built = "http://192.0.2.1/Artwork?album=Built";
        let art = full_behind(&[drawn, built]);

        assert!(art.drawn(drawn, THUMB).is_some());
        assert!(art.cached(built, THUMB).is_some());
        art.note_arrival("http://192.0.2.1/Artwork?album=Next", THUMB);

        assert!(
            held(&art, drawn),
            "a cover on show was let go of before one decoded after it"
        );
        assert!(
            !held(&art, built),
            "a row only built counted as drawn, so a long list outranks the screen"
        );
    }

    /// What a browse screen has in view goes last, and the count of what it is
    /// short of is the count of what the cache does not hold.
    #[test]
    fn what_is_kept_drawn_is_let_go_of_last() {
        let rows: Vec<String> = (0..20)
            .map(|n| format!("http://192.0.2.1/Artwork?row={n}"))
            .collect();
        let first: Vec<&str> = rows.iter().map(String::as_str).collect();
        let art = full_behind(&first);

        let missing = "http://192.0.2.1/Artwork?row=gone";
        let short = art.keep_drawn(
            rows[..10]
                .iter()
                .map(|url| (url.as_str(), THUMB))
                .chain([(missing, THUMB)]),
        );
        assert_eq!(short, 1, "the one cover it does not hold");

        for n in 0..10 {
            art.note_arrival(&format!("http://192.0.2.1/Artwork?pushed={n}"), THUMB);
        }
        assert!(
            rows[..10].iter().all(|url| held(&art, url)),
            "the rows in view were let go of"
        );
        assert!(
            rows[10..].iter().all(|url| !held(&art, url)),
            "and the rows out of view were kept instead"
        );
    }

    /// The covers handed back are exactly the ones the cache dropped, and the
    /// ones it still holds stay where they were.
    #[test]
    fn let_go_hands_back_exactly_what_the_cache_dropped() {
        let urls: Vec<String> = (0..10)
            .map(|n| format!("http://192.0.2.1/Artwork?brought={n}"))
            .collect();
        let first: Vec<&str> = urls.iter().map(String::as_str).collect();
        let art = full_behind(&first);
        let mut brought: std::collections::HashSet<(String, u32)> =
            urls.iter().map(|url| (url.clone(), THUMB)).collect();

        for n in 0..4 {
            art.note_arrival(&format!("http://192.0.2.1/Artwork?pushed={n}"), THUMB);
        }
        let mut gone = art.let_go(&mut brought);
        gone.sort();

        let mut expected: Vec<(String, u32)> =
            urls[..4].iter().map(|url| (url.clone(), THUMB)).collect();
        expected.sort();
        assert_eq!(gone, expected);
        assert_eq!(brought.len(), 6);
        assert!(
            urls[4..]
                .iter()
                .all(|url| brought.contains(&(url.clone(), THUMB)))
        );
    }

    /// The queue wants a 72px thumbnail and the sleeve a 720px cover of the
    /// same track at the same moment. Each size is its own entry in the memory
    /// cache, so both missed — and before the fetches were shared, both opened
    /// a connection and read the same bytes.
    #[tokio::test]
    async fn one_cover_wanted_at_two_sizes_is_fetched_once() {
        let dir = scratch("art-shared");
        let art = art_in(&dir);
        let server = serving(vec![png_of(64, 64)], Duration::from_millis(200)).await;
        let url = format!("http://{}/Artwork?album=Shared", server.addr);

        let (thumb, cover) = tokio::join!(art.get(&url, 72), art.get(&url, 720));
        assert!(thumb.is_some(), "the thumbnail did not decode");
        assert!(cover.is_some(), "the cover did not decode");
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one cover at two sizes should be one request"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bytes that begin like a PNG and are not one: what a write cut short by
    /// a crash leaves behind, and what a format this build cannot read looks
    /// like. The magic-byte check passes them, so before this the decode
    /// failed silently on every call and that cover stayed blank until pruning
    /// reached the file.
    fn a_broken_png() -> Vec<u8> {
        [&[0x89u8, b'P', b'N', b'G'][..], &[0u8; 64][..]].concat()
    }

    #[tokio::test]
    async fn a_cached_cover_that_will_not_decode_is_dropped_and_fetched_again() {
        let dir = scratch("art-undecodable");
        let art = art_in(&dir);
        let server = serving(vec![png_of(32, 32)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Broken", server.addr);

        std::fs::write(dir.join(file_name(&url)), a_broken_png()).expect("writes");

        assert!(
            art.get(&url, 72).await.is_some(),
            "the file was kept and the network never asked"
        );
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one bad file is worth exactly one more request"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And once, not once per call: a cover that is undecodable wherever it
    /// comes from must not turn into a request every time it is drawn.
    #[tokio::test]
    async fn a_cover_that_is_undecodable_everywhere_is_asked_for_once() {
        let dir = scratch("art-undecodable-twice");
        let art = art_in(&dir);
        let server = serving(vec![a_broken_png()], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Hopeless", server.addr);

        std::fs::write(dir.join(file_name(&url)), a_broken_png()).expect("writes");

        // Three calls, because one is the case that is bounded by
        // construction: the re-fetch is a local flag, so a single `get` could
        // never have asked twice. What the queue actually does is call this
        // again on the next read — and the re-fetch had written the same
        // undecodable bytes back over the file it had just dropped, so every
        // later call read, deleted, fetched and rewrote them again.
        for _ in 0..3 {
            assert!(art.get(&url, 72).await.is_none(), "it cannot be decoded");
        }
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the refetch is one attempt, not one per call"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animated_webp_is_rejected_before_decoding() {
        // Control: encode a genuine 4x4 static WebP and prove this build
        // decodes static WebP cleanly.
        let mut static_webp = Vec::new();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 40, 60, 255]))
            .write_to(
                &mut std::io::Cursor::new(&mut static_webp),
                image::ImageFormat::WebP,
            )
            .expect("encodes static WebP");
        assert!(
            decode(&static_webp, 72).is_some(),
            "static WebP control must decode so the rejection below proves the animation guard"
        );

        // Extract the encoded VP8L/VP8 bitstream chunk from the static WebP so
        // the animated container below carries a real, decodable frame.
        let mut pos = 12usize;
        let mut frame_chunk: Option<&[u8]> = None;
        while pos + 8 <= static_webp.len() {
            let fourcc = &static_webp[pos..pos + 4];
            let len =
                u32::from_le_bytes(static_webp[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let end = pos + 8 + len;
            let padded = end + (len & 1);
            if fourcc == b"VP8L" || fourcc == b"VP8 " {
                frame_chunk = Some(&static_webp[pos..padded.min(static_webp.len())]);
                break;
            }
            pos = padded;
        }
        let frame_chunk = frame_chunk.expect("static WebP contains a VP8L or VP8 chunk");

        let mut payload = Vec::new();
        payload.extend_from_slice(b"WEBP");
        // VP8X chunk (10 bytes): flags=0x12 (animation | alpha), w-1=3, h-1=3
        payload.extend_from_slice(b"VP8X");
        payload.extend_from_slice(&10u32.to_le_bytes());
        payload.extend_from_slice(&[0x12, 0, 0, 0, 3, 0, 0, 3, 0, 0]);
        // ANIM chunk (6 bytes): bg color + loop count
        payload.extend_from_slice(b"ANIM");
        payload.extend_from_slice(&6u32.to_le_bytes());
        payload.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        // ANMF chunk: 16-byte frame header + real bitstream chunk
        let mut anmf = Vec::with_capacity(16 + frame_chunk.len());
        anmf.extend_from_slice(&[
            0, 0, 0, // frame x / 2
            0, 0, 0, // frame y / 2
            3, 0, 0, // frame width - 1
            3, 0, 0, // frame height - 1
            100, 0, 0, // duration ms
            0, // blending/disposal flags
        ]);
        anmf.extend_from_slice(frame_chunk);
        payload.extend_from_slice(b"ANMF");
        payload.extend_from_slice(&(anmf.len() as u32).to_le_bytes());
        payload.extend_from_slice(&anmf);
        if anmf.len() % 2 == 1 {
            payload.push(0);
        }

        let mut animated_webp = Vec::new();
        animated_webp.extend_from_slice(b"RIFF");
        animated_webp.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        animated_webp.extend_from_slice(&payload);

        // Confirm the animated WebP is genuinely decodable by `image` when not
        // blocked by our `has_animation()` check.
        let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&animated_webp))
            .expect("valid animated WebP container");
        assert!(decoder.has_animation());
        assert!(
            image::ImageReader::new(std::io::Cursor::new(&animated_webp))
                .with_guessed_format()
                .expect("format guessed")
                .decode()
                .is_ok(),
            "animated WebP fixture must be genuinely decodable so decode() rejection is non-vacuous"
        );

        assert!(
            decode(&animated_webp, 72).is_none(),
            "animated WebP must be rejected before frame decoding"
        );
    }

    #[tokio::test]
    async fn undecodable_network_reply_is_not_written_to_disk_cache() {
        let dir = scratch("art-no-cache-undecodable");
        let art = art_in(&dir);
        let server = serving(vec![a_broken_png()], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Corrupt", server.addr);

        assert!(art.get(&url, 72).await.is_none());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !dir.join(file_name(&url)).exists(),
            "undecodable bytes must not be persisted to the disk cache"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And not for ever. The reply that fails is not always the reply the
    /// player will always give: one answered while its library service is
    /// still coming up is the XML error document `looks_like_an_image` was
    /// written for, and remembering that for the session cost the album its
    /// cover until the app was restarted — the entry is consulted before
    /// anything else, and 64 slots are not turned over in a normal session.
    #[tokio::test]
    async fn a_cover_that_failed_once_is_tried_again_later() {
        let dir = scratch("art-undecodable-expires");
        let art = art_in(&dir);
        // Rubbish first, a real picture afterwards: the player has finished
        // starting up.
        let server = serving(vec![a_broken_png(), png_of(32, 32)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Recovering", server.addr);

        assert!(
            art.get(&url, 72).await.is_none(),
            "the first reply is not a picture"
        );
        assert!(
            art.get(&url, 72).await.is_none(),
            "and is not asked for again while it is still remembered"
        );
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the refetch is one attempt, not one per call"
        );

        // Time passing, without waiting five minutes for it. The value is the
        // instant the entry stops counting, so this is the entry as it will
        // be then.
        art.undecodable
            .lock()
            .unwrap()
            .put(url.clone(), Instant::now());

        assert!(
            art.get(&url, 72).await.is_some(),
            "once the failure has expired the cover is asked for again"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The allow-list is what exempts a player's own address from the rule
    /// against fetching from private space, so it has to be bounded by
    /// something the network cannot move. It used to be bounded by the
    /// registry's adoption cap — which stopped being a bound the moment a
    /// player was allowed to move, since retiring the address it left is what
    /// makes room for the one it announced from.
    #[test]
    fn the_allowed_addresses_are_bounded_and_given_back() {
        // As every other test here that builds a client: the provider is
        // process-global and `reqwest::Client::new` panics without one, so a
        // test that leaves it to a neighbour passes or fails on the order the
        // harness happens to run them in.
        crate::install_tls_provider();
        let art = Artwork::in_memory(reqwest::Client::new(), Players::default());

        let address = |n: usize| {
            std::net::IpAddr::from(std::net::Ipv4Addr::new(
                10,
                (n >> 8) as u8,
                (n & 0xff) as u8,
                1,
            ))
        };
        for n in 0..MAX_ART_HOSTS + 10 {
            art.remember_player(address(n));
        }
        assert_eq!(
            art.players.lock().unwrap().len(),
            MAX_ART_HOSTS,
            "a flood of announcements must not grow the set without end"
        );
        let over = reqwest::Url::parse(&format!("http://{}/Artwork", address(MAX_ART_HOSTS)))
            .expect("a URL");
        assert!(
            !allowed_by(&art.players, &over),
            "and the ones past the cap are not allowed either"
        );

        // And an address given back is refused again, which is what makes room
        // for a player that has genuinely moved.
        art.forget_player(address(0));
        let first = reqwest::Url::parse(&format!("http://{}/Artwork", address(0))).expect("a URL");
        assert!(!allowed_by(&art.players, &first));
        art.remember_player(address(MAX_ART_HOSTS));
        assert!(allowed_by(&art.players, &over));
    }

    /// A trip is shared, so cancelling the task that happens to own it must
    /// not answer everyone else waiting on it with "there is no art".
    ///
    /// Cancellation here is ordinary: `load_thumbnails` aborts its whole set
    /// as soon as a newer loader takes the generation, and the aborted task
    /// may be the one the sleeve and the sidebar card joined. Read as a miss,
    /// that blanked both of them for the rest of the track — neither is asked
    /// for again until the cover URL changes.
    #[tokio::test]
    async fn a_cancelled_fetch_is_not_a_miss_for_the_callers_that_joined_it() {
        let dir = scratch("art-cancelled");
        let art = Arc::new(art_in(&dir));
        let server = serving(vec![png_of(64, 64)], Duration::from_millis(300)).await;
        let url = format!("http://{}/Artwork?album=Aborted", server.addr);

        // First in, so this one owns the trip.
        let owner = tokio::spawn({
            let art = Arc::clone(&art);
            let url = url.clone();
            async move { art.get(&url, 72).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The sleeve wants the same cover at another size and joins the trip
        // already running.
        let joined = tokio::spawn({
            let art = Arc::clone(&art);
            let url = url.clone();
            async move { art.get(&url, 720).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Then the user scrolls, and the loader that owned the trip is gone.
        owner.abort();

        assert!(
            joined.await.expect("joins").is_some(),
            "a cover the user can see went missing because another caller was cancelled"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fetch limit bounds connections and nothing else, so a cover already
    /// on disk used to reach `spawn_blocking` with no permit of any kind — and
    /// a queue window of a hundred cached rows was a hundred decoders running
    /// at once, each allowed `MAX_DECODED` to itself.
    #[tokio::test]
    async fn a_decode_waits_for_a_permit_of_its_own() {
        let dir = scratch("art-decode-permit");
        let art = Arc::new(art_in(&dir));
        let server = serving(vec![png_of(32, 32)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Gated", server.addr);

        // Every decode permit, held by this test.
        let held = art
            .decoding
            .acquire_many(CONCURRENT_DECODES as u32)
            .await
            .expect("the semaphore is never closed");

        let mine = Arc::clone(&art);
        let wanted = url.clone();
        let task = tokio::spawn(async move { mine.get(&wanted, 72).await.is_some() });

        // Long enough that the fetch has certainly landed: what is left is the
        // decode, which has nothing to run on.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !task.is_finished(),
            "a cover decoded although every permit was held"
        );

        drop(held);
        assert!(task.await.expect("joins"), "and decodes once one frees");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A permit handed back while the work it bounds is still running is not a
    /// bound at all.
    ///
    /// A blocking task has no cancellation point, so aborting the caller ends
    /// the future and not the decode. Held in a local across the await, the
    /// permit went back at the abort and the walk that replaced this one took
    /// a fresh one at once — and a walk being replaced is routine rather than
    /// exotic: `start_walk` aborts up to six of these on every queue page and
    /// every browse page. Against a player serving covers near [`MAX_SIDE`],
    /// each orphan is another [`MAX_DECODED`] allocation with nothing above it
    /// but the size of tokio's blocking pool.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_aborted_decode_keeps_its_permit_until_it_has_finished() {
        let dir = scratch("art-abort-permit");
        let art = Arc::new(art_in(&dir));
        // Big enough that the decode is certainly still going a moment after
        // the abort lands, which is the whole thing being measured. The fetch
        // is not delayed: what has to be reached is the decode.
        let server = serving(vec![png_of(3072, 3072)], Duration::ZERO).await;

        // One cover per permit, none of them the same, so every permit is
        // inside a `spawn_blocking` when the aborts arrive.
        let decoding: Vec<_> = (0..CONCURRENT_DECODES)
            .map(|n| {
                let art = Arc::clone(&art);
                let url = format!("http://{}/Artwork?album={n}", server.addr);
                tokio::spawn(async move { art.get(&url, 72).await })
            })
            .collect();

        let deadline = Instant::now() + Duration::from_secs(20);
        while art.decoding.available_permits() > 0 {
            assert!(Instant::now() < deadline, "the decodes never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The walk these belong to is replaced.
        let before = art.arrivals();
        for walk in &decoding {
            walk.abort();
        }

        // Watched rather than timed. A fixed sleep and one look afterwards
        // decided this on the clock: the covers are an all-zero 3072 square,
        // which compresses to almost nothing and decodes into a 37 MB pixel
        // write, and a fast machine can land one inside the sleep — a permit
        // back for the right reason, read as the bug.
        //
        // What holds at every moment instead is the pairing. The blocking
        // closure keeps its image before it drops its permit, so a permit that
        // is free is a decode that has already arrived, and no more of them
        // can be free than there are arrivals. Released at the abort, all
        // three are free against nothing kept, and the first look says so.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            // Permits first: an arrival between the two reads may only make
            // the count this is compared against larger, never smaller.
            let free = art.decoding.available_permits();
            let landed = (art.arrivals() - before) as usize;
            assert!(
                free <= landed,
                "{free} permits went back against {landed} covers decoded, so \
                 the next walk's three run alongside these three"
            );
            if landed == CONCURRENT_DECODES {
                break;
            }
            assert!(Instant::now() < deadline, "the decodes never finished");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        for walk in decoding {
            let _ = walk.await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And what it decoded is kept, rather than dropped with the caller.
    ///
    /// The decode runs on after the abort either way — that is what the test
    /// above is about — so the only question is whether its three permits'
    /// worth of work is worth anything afterwards. Written by the caller, it
    /// was not: the future was gone, the `Pixels` went on the floor, and the
    /// walk that replaced this one queued behind decodes of covers it was
    /// itself about to ask for, then read the same bytes off the disk and
    /// decoded them a second time. Written by the decode, the replacement
    /// finds the cover already there. See [`Landing`].
    #[tokio::test(flavor = "multi_thread")]
    async fn an_aborted_callers_decode_is_kept_rather_than_dropped() {
        let dir = scratch("art-abort-keeps");
        let art = Arc::new(art_in(&dir));
        // Big for the same reason as above: the abort has to land while the
        // decode is still going, which is the case worth keeping.
        let server = serving(vec![png_of(3072, 3072)], Duration::ZERO).await;
        let url = format!("http://{}/Artwork?album=Replaced", server.addr);

        let before = art.arrivals();
        let getting = tokio::spawn({
            let art = Arc::clone(&art);
            let url = url.clone();
            async move { art.get(&url, 72).await }
        });

        // Aborted once the decode holds a permit, which is the window a walk
        // stood down for a re-read lands in.
        let deadline = Instant::now() + Duration::from_secs(20);
        while art.decoding.available_permits() == CONCURRENT_DECODES {
            assert!(Instant::now() < deadline, "the decode never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        getting.abort();
        let _ = getting.await;

        let deadline = Instant::now() + Duration::from_secs(20);
        while art.cached(&url, 72).is_none() {
            assert!(
                Instant::now() < deadline,
                "the decode finished into nothing, so the walk that replaced \
                 this one decodes the same cover again"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            art.arrivals() > before,
            "and it was announced, so a list waiting on it rebuilds"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two writes of one cover name the same file, so before this they named
    /// the same temporary too — each truncating what the other had put there
    /// and then renaming whatever was in it onto the cover.
    #[test]
    fn a_temporary_name_is_never_reused() {
        let path = PathBuf::from("/var/cache/azzurro/artwork/00112233445566aa");
        let first = temp_name(&path);
        let second = temp_name(&path);

        assert_ne!(first, second, "two writes of one cover would collide");
        assert_ne!(first, path, "and neither is the cover itself");
        assert_eq!(first.parent(), path.parent(), "written beside the target");
        assert!(
            first.to_string_lossy().ends_with(".part"),
            "still recognizable as a part file: {first:?}"
        );

        // Not only the process id either: a second copy of the Flatpak is
        // process 2 as well, with a counter that starts where this one did.
        let this_run = format!(".{}-{:x}-", std::process::id(), crate::instance::token());
        assert!(
            first.to_string_lossy().contains(&this_run),
            "a second copy of the app would write the same file: {first:?}"
        );
    }

    #[test]
    fn file_names_are_stable_and_distinct() {
        let a = file_name("http://192.168.1.155:11000/Artwork?service=LocalMusic&album=A");
        let b = file_name("http://192.168.1.155:11000/Artwork?service=LocalMusic&album=B");
        assert_eq!(
            a,
            file_name("http://192.168.1.155:11000/Artwork?service=LocalMusic&album=A")
        );
        assert_ne!(a, b);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn decodes_and_scales_to_fit() {
        // A 4x2 PNG, so the aspect ratio has something to preserve.
        let mut png = Vec::new();
        {
            let mut source = image::RgbaImage::new(4, 2);
            source
                .pixels_mut()
                .for_each(|p| *p = image::Rgba([1, 2, 3, 255]));
            image::DynamicImage::ImageRgba8(source)
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
        }

        let scaled = decode(&png, 2).expect("a valid PNG decodes");
        assert_eq!(scaled.width(), 2);
        assert_eq!(scaled.height(), 1);

        // Smaller than the box: left alone rather than blown up. `thumbnail`
        // would happily have enlarged it to 64x32.
        let same = decode(&png, 64).expect("a valid PNG decodes");
        assert_eq!(same.width(), 4);
        assert_eq!(same.height(), 2);
    }

    /// Build a buffer of one repeated color, the way a test cover would be.
    fn swatch(r: u8, g: u8, b: u8) -> Pixels {
        let pixel = [r, g, b, 255];
        let data: Vec<u8> = std::iter::repeat_n(pixel, 32 * 32).flatten().collect();
        SharedPixelBuffer::clone_from_slice(&data, 32, 32)
    }

    #[test]
    fn takes_its_color_from_the_colored_pixels() {
        // A saturated cover gives its own hue back, lifted to a usable
        // brightness rather than reproduced exactly.
        let tint = dominant(&swatch(120, 30, 30)).expect("a red cover has a color");
        assert!(
            tint[0] > tint[1] && tint[0] > tint[2],
            "still red: {tint:?}"
        );
        assert!(tint[0] > 150, "lifted out of the dark: {tint:?}");

        // Gray, black and white have no hue to take, and a muddy tint is worse
        // than none.
        assert_eq!(dominant(&swatch(128, 128, 128)), None);
        assert_eq!(dominant(&swatch(0, 0, 0)), None);
        assert_eq!(dominant(&swatch(255, 255, 255)), None);
        // Nearly gray is still gray.
        assert_eq!(dominant(&swatch(130, 140, 136)), None);
    }

    #[test]
    fn a_dark_and_a_light_version_of_one_hue_tint_alike() {
        let dark = dominant(&swatch(40, 20, 90)).unwrap();
        let light = dominant(&swatch(120, 60, 230)).unwrap();
        // Same hue, so the lift should land them close together.
        for channel in 0..3 {
            let gap = (dark[channel] as i32 - light[channel] as i32).abs();
            assert!(
                gap < 40,
                "channel {channel} differs by {gap}: {dark:?} vs {light:?}"
            );
        }
    }

    #[test]
    fn rubbish_is_not_an_image() {
        assert!(decode(b"", 64).is_none());
        assert!(decode(b"<html>404</html>", 64).is_none());
    }

    /// Covers parked in `give_way` for one player must not hold global
    /// `CONCURRENT_FETCHES` permits and starve covers fetched from another
    /// player or CDN.
    #[tokio::test]
    async fn making_way_on_one_host_does_not_starve_other_hosts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        crate::install_tls_provider();
        // `host_a` never dials because `make_way` parks its fetches before any
        // connection opens; `host_b` binds 127.0.0.1, which works on macOS
        // (where 127.0.0.2 is not configured on lo0 by default) as well as
        // Linux and Windows.
        let host_a: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        let host_b: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let players = Players::default();
        players.lock().unwrap().extend([host_a, host_b]);
        let art = Arc::new(Artwork::in_memory(reqwest::Client::new(), players));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_b = listener.local_addr().unwrap().port();
        let png = png_of(8, 8);
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let png = png.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&png).await;
                });
            }
        });

        let _way = art.make_way(host_a);
        let mut parked = Vec::new();
        for i in 0..CONCURRENT_FETCHES {
            let art = art.clone();
            parked.push(tokio::spawn(async move {
                art.get(&format!("http://192.0.2.1:9/cover-{i}.png"), 72)
                    .await
            }));
        }
        // Let all CONCURRENT_FETCHES tasks enter `read_or_fetch` and park.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let url_b = format!("http://127.0.0.1:{port_b}/cover.png");
        let got = tokio::time::timeout(Duration::from_millis(500), art.get(&url_b, 72))
            .await
            .expect("a cover on another host must not be starved while host_a is making way");
        assert!(got.is_some(), "host_b cover should decode cleanly");

        for h in parked {
            h.abort();
        }
    }

    /// Concurrent callers awaiting the same uncached network URL at different
    /// sizes must persist the fetched bytes to disk only once.
    #[tokio::test]
    async fn concurrent_waiters_write_a_network_cover_to_disk_once() {
        let dir = scratch("art-single-disk-write");
        let art = Arc::new(art_in(&dir));
        let server = serving(vec![png_of(64, 64)], Duration::from_millis(80)).await;
        let url = format!("http://{}/Artwork?album=SharedWrite", server.addr);

        let (a, b, c) = tokio::join!(art.get(&url, 72), art.get(&url, 232), art.get(&url, 720),);
        assert!(a.is_some() && b.is_some() && c.is_some());
        assert_eq!(
            server.served.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one HTTP fetch shared across all three sizes"
        );
        assert_eq!(
            art.written.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "only the first successful decoder should write the cover to disk"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod frost_timing {
    use super::*;

    #[test]
    fn frosting_a_cover_is_quick_enough_to_do_per_track() {
        let mut data = vec![0u8; 500 * 500 * 4];
        // Hard edges, which is the case the blur has to work hardest on.
        for (i, p) in data.chunks_mut(4).enumerate() {
            let on = (i / 25) % 2 == 0;
            p.copy_from_slice(if on {
                &[240, 30, 10, 255]
            } else {
                &[5, 5, 40, 255]
            });
        }
        let cover = SharedPixelBuffer::clone_from_slice(&data, 500, 500);

        let start = std::time::Instant::now();
        let out = frosted(&cover).expect("frosts");
        let took = start.elapsed();

        assert_eq!(out.width(), 144);
        println!("frosted in {took:?}");
        // 3ms in release, ~170ms unoptimized. The bound is loose on purpose:
        // it is here to catch the blur becoming a whole different order of
        // cost, not to police a few milliseconds on a busy machine.
        assert!(
            took.as_millis() < 1500,
            "too slow for a track change: {took:?}"
        );
    }
}
