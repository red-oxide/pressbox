// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Polling feeds and turning them into items.
//!
//! Each feed has its own schedule. After a successful fetch the next one is
//! `interval` seconds later, or later still if the server's `Cache-Control:
//! max-age` asks for that. After a failure the delay doubles each time (up to
//! a day), and a `Retry-After` from a 429 or 503 is honored. A feed that is
//! gone (410) is tried once a day.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use futures::StreamExt;
use reqwest::{
    StatusCode,
    header::{
        CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderMap, IF_MODIFIED_SINCE, IF_NONE_MATCH,
        LAST_MODIFIED, LOCATION, RETRY_AFTER,
    },
};
use tracing::{info, warn};

use crate::{
    AppState,
    db::{self, FetchResult, FetchTarget, NewItem},
    media, sanitize,
};

const MAX_BODY: usize = 20 * 1024 * 1024;
const CONCURRENCY: usize = 8;
/// Largest article page fetched for full text.
const MAX_PAGE: usize = 5 * 1024 * 1024;
/// Feeds whose articles are fetched at once (each fetches its pages in turn).
pub const ARTICLE_TASKS: usize = 4;
/// Article pages fetched per feed per round; the rest wait for the next one.
const ARTICLES_PER_ROUND: u32 = 10;
/// Less text than this is not taken to be an article.
const MIN_ARTICLE_CHARS: usize = 200;
/// The longest pressbox waits between fetches of a feed, whatever the reason.
pub const MAX_DELAY: u64 = 24 * 60 * 60;

fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!(
            "pressbox/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/red-oxide/pressbox)"
        ))
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
}

/// The client for the feeds the configuration names. Whoever wrote the
/// configuration chose those URLs, so they may be anywhere, the local
/// network included. It leaves redirects to [`get_feed`].
pub fn client() -> Result<reqwest::Client> {
    Ok(builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// Whether an address is out on the internet, rather than loopback, the
/// local network, a VPN's range (CGNAT, which Tailscale uses) or a range
/// set aside for something else.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
                // "This network", CGNAT, protocol assignments, benchmarking
                // and reserved.
                || a == 0
                || (a == 100 && b & 0xc0 == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && b & 0xfe == 18)
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            let embedded = || Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7]));
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public(v4.into());
            }
            // NAT64 reaches the IPv4 address it carries.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public(embedded().into());
            }
            // 6to4 carries an IPv4 address in its prefix, and a relay
            // delivers to it.
            if s[0] == 0x2002 {
                return is_public(Ipv4Addr::from((u32::from(s[1]) << 16) | u32::from(s[2])).into());
            }
            !(ip.is_multicast()
                // Unspecified, loopback and IPv4-compatible.
                || s[..6] == [0; 6]
                // Unique local, link-local, the old site-local and
                // documentation.
                || s[0] & 0xfe00 == 0xfc00
                || s[0] & 0xffc0 == 0xfe80
                || s[0] & 0xffc0 == 0xfec0
                || (s[0] == 0x2001 && s[1] == 0xdb8)
                // Teredo, a tunnel whose far end the address doesn't show.
                || (s[0] == 0x2001 && s[1] == 0)
                // Local-use NAT64 (RFC 8215), which reaches whatever the
                // network's own translator is set up for.
                || s[..3] == [0x64, 0xff9b, 1]
                // Discard-only.
                || s[..4] == [0x100, 0, 0, 0])
        }
    }
}

/// An address as compared with this machine's: IPv4-mapped IPv6 as IPv4.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// This machine's own addresses, on any interface. A server with a public
/// address would otherwise reach its own services that way, as if from the
/// internet but past any firewall in between. Looked up each time, so
/// addresses that change are still caught.
///
/// Needs a netlink socket: a systemd unit has to allow `AF_NETLINK` in
/// `RestrictAddressFamilies`.
fn own_addresses() -> Result<Vec<IpAddr>, String> {
    let addrs = nix::ifaddrs::getifaddrs().map_err(|e| e.to_string())?;
    Ok(addrs
        .filter_map(|a| a.address)
        .filter_map(|a| {
            a.as_sockaddr_in()
                .map(|v4| IpAddr::V4(v4.ip()))
                .or_else(|| a.as_sockaddr_in6().map(|v6| IpAddr::V6(v6.ip())))
        })
        .map(canonical)
        .collect())
}

/// Why a URL fetched for a feed may not connect to an address.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refusal {
    NotPublic,
    Own,
    /// This machine's addresses couldn't be listed, so a public address
    /// might be one of them: refused rather than risk it.
    Unchecked(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPublic => f.write_str(NOT_PUBLIC),
            Self::Own => f.write_str("one of this machine's own addresses"),
            Self::Unchecked(e) => write!(
                f,
                "unchecked, as this machine's own addresses couldn't be listed ({e})"
            ),
        }
    }
}

/// Whether a URL fetched for a feed may connect to an address: public, and
/// not one of `own` (this machine's, from [`own_addresses`]).
fn refusal(ip: IpAddr, own: &Result<Vec<IpAddr>, String>) -> Option<Refusal> {
    if !is_public(ip) {
        return Some(Refusal::NotPublic);
    }
    match own {
        Ok(own) => own.contains(&canonical(ip)).then_some(Refusal::Own),
        Err(e) => Some(Refusal::Unchecked(e.clone())),
    }
}

/// Why a URL names an address it may not reach outright
/// (`http://10.0.0.1/`), if it does. Host names are checked when they are
/// resolved, by [`PublicOnly`].
fn names_refused_address(url: &reqwest::Url) -> Option<Refusal> {
    let ip: IpAddr = match url.host()? {
        url::Host::Ipv4(ip) => ip.into(),
        url::Host::Ipv6(ip) => ip.into(),
        url::Host::Domain(_) => return None,
    };
    refusal(ip, &own_addresses())
}

const NOT_PUBLIC: &str = "not a public address";

/// Resolves host names to their public addresses only. The addresses
/// returned are the ones connected to, so a name can't pass the check and
/// then resolve to something else.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str();
            let own = own_addresses();
            let mut refused = None;
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
                .await?
                .filter(|a| match refusal(a.ip(), &own) {
                    Some(why) => {
                        refused.get_or_insert(why);
                        false
                    }
                    None => true,
                })
                .collect();
            if addrs.is_empty() {
                let why = refused.unwrap_or(Refusal::NotPublic);
                return Err(format!("{host} is {why}").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Follows up to ten redirects, as reqwest does itself, but none to a
/// non-public address.
fn public_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("too many redirects")
        } else if let Some(why) = names_refused_address(attempt.url()) {
            let to = attempt.url().to_string();
            attempt.error(format!("redirected to {to}, {why}"))
        } else {
            attempt.follow()
        }
    })
}

/// A client that only reaches public addresses, whatever a URL, its DNS or
/// a redirect says. (Through an HTTP proxy, if the environment sets one,
/// the proxy resolves names, and only addresses written out are refused.)
fn public_builder() -> reqwest::ClientBuilder {
    builder()
        .dns_resolver(Arc::new(PublicOnly))
        .redirect(public_redirects())
}

/// Fetches the URLs feeds supply: article pages, chapters and transcripts.
///
/// A feed's author picks those, not whoever runs the server, and pressboxd
/// often sits on a home network next to routers, printers and other
/// services that trust local requests. So unless the configuration sets
/// `fetch_private_addresses`, these fetches only go to public addresses.
#[derive(Clone)]
pub struct Links {
    http: reqwest::Client,
    public_only: bool,
}

impl Links {
    /// Reaches public addresses only.
    pub fn public() -> Result<Self> {
        Ok(Self {
            http: public_builder().build()?,
            public_only: true,
        })
    }

    #[cfg(test)]
    pub fn public_only(&self) -> bool {
        self.public_only
    }

    /// Reaches anything, the local network and this machine included.
    pub fn anywhere() -> Result<Self> {
        Ok(Self::unrestricted(builder().build()?))
    }

    /// Reaches whatever `http` does.
    pub fn unrestricted(http: reqwest::Client) -> Self {
        Self {
            http,
            public_only: false,
        }
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, String> {
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        if let Some(why) = self
            .public_only
            .then(|| names_refused_address(&parsed))
            .flatten()
        {
            return Err(format!("{url} is {why}"));
        }
        let resp = self.http.get(parsed).send().await.map_err(|e| {
            // reqwest's own message stops at "error sending request"; the
            // reason (a refused address, say) is further down.
            let mut message = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(cause) = source {
                message.push_str(&format!(": {cause}"));
                source = cause.source();
            }
            message
        })?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        Ok(resp)
    }
}

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// How a poll went, for scheduling the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Fetched or not modified. `max_age` is from `Cache-Control`.
    Ok { max_age: Option<u64> },
    /// Failed. `retry_after` is from a `Retry-After` header.
    Failed { retry_after: Option<u64> },
    /// The server says the feed is gone for good, so it is only looked at
    /// once a day in case that was a mistake.
    Gone,
}

/// When to fetch a feed next, and its new consecutive-failure count.
pub fn schedule(now: i64, interval: u64, fails_before: u32, outcome: Outcome) -> (i64, u32) {
    let (delay, fails) = match outcome {
        Outcome::Ok { max_age } => (interval.max(max_age.unwrap_or(0).min(MAX_DELAY)), 0),
        Outcome::Failed { retry_after } => {
            let fails = fails_before.saturating_add(1);
            let backoff = interval.saturating_mul(1 << (fails - 1).min(6));
            (backoff.max(retry_after.unwrap_or(0)), fails)
        }
        Outcome::Gone => (MAX_DELAY, fails_before.saturating_add(1)),
    };
    let delay = i64::try_from(delay.min(MAX_DELAY)).unwrap_or(i64::MAX);
    (now.saturating_add(delay), fails)
}

/// `max-age` from a `Cache-Control` header.
pub fn max_age(headers: &HeaderMap) -> Option<u64> {
    headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|d| {
            d.trim()
                .strip_prefix("max-age=")?
                .trim_matches('"')
                .parse()
                .ok()
        })
}

/// Seconds to wait from a `Retry-After` header (seconds or an HTTP date).
pub fn retry_after(headers: &HeaderMap, now: i64) -> Option<u64> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse() {
        return Some(secs);
    }
    let at = jiff::fmt::rfc2822::parse(value)
        .ok()?
        .timestamp()
        .as_second();
    Some(u64::try_from(at - now).unwrap_or(0))
}

/// What one pass over the due feeds did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RefreshStats {
    pub fetched: usize,
    pub failed: usize,
    pub new_items: usize,
    /// Failed feeds whose outcome could not be written down either, so they
    /// are still due.
    pub unrecorded: usize,
}

/// How fetching one feed went.
enum Refreshed {
    /// Fetched and stored, with this many new items.
    New(usize),
    Failed,
    /// Failed, and the database wouldn't take when to try again.
    Unrecorded,
}

/// Fetches every feed that is due, a few at a time. `None` if none was due.
pub async fn run_due(state: Arc<AppState>, default_interval: u64) -> Option<RefreshStats> {
    let targets = match state
        .read(move |db| db.due_targets(now(), default_interval))
        .await
    {
        Ok(t) if t.is_empty() => return None,
        Ok(t) => t,
        Err(e) => {
            warn!("listing due feeds: {e:#}");
            return None;
        }
    };
    let fetched = targets.len();
    let results: Vec<Refreshed> = futures::stream::iter(targets)
        .map(|target| refresh_one(state.clone(), target))
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let count = |wanted: fn(&Refreshed) -> bool| results.iter().filter(|r| wanted(r)).count();
    let stats = RefreshStats {
        fetched,
        failed: count(|r| !matches!(r, Refreshed::New(_))),
        unrecorded: count(|r| matches!(r, Refreshed::Unrecorded)),
        new_items: results
            .iter()
            .map(|r| match r {
                Refreshed::New(new) => *new,
                Refreshed::Failed | Refreshed::Unrecorded => 0,
            })
            .sum(),
    };
    info!(
        "fetched {} feeds: {} new items, {} failed",
        stats.fetched, stats.new_items, stats.failed
    );
    Some(stats)
}

async fn refresh_one(state: Arc<AppState>, target: FetchTarget) -> Refreshed {
    let now = now();
    let (mut result, items, outcome) = match poll(&state.http, &target, now).await {
        Ok(Polled::Fresh {
            result,
            items,
            max_age,
        }) => (*result, items, Outcome::Ok { max_age }),
        Ok(Polled::NotModified { max_age, moved_to }) => (
            FetchResult {
                etag: target.etag.clone(),
                last_modified: target.last_modified.clone(),
                not_modified: true,
                moved_to,
                ..Default::default()
            },
            Vec::new(),
            Outcome::Ok { max_age },
        ),
        Err(e) => {
            warn!(feed = target.url, "{}", e.message);
            (
                FetchResult {
                    error: Some(e.message),
                    moved_to: e.moved_to,
                    gone: e.gone,
                    ..Default::default()
                },
                Vec::new(),
                if e.gone {
                    Outcome::Gone
                } else {
                    Outcome::Failed {
                        retry_after: e.retry_after,
                    }
                },
            )
        }
    };
    (result.next_fetch, result.fail_count) =
        schedule(now, target.interval, target.fail_count, outcome);
    let failed = result.error.is_some();
    // Too old to keep: skipped here too, or they would come back as unread
    // on every fetch after being pruned.
    let cutoff = state
        .max_age_days
        .map(|days| now - i64::from(days) * 86_400);
    let url = target.url.clone();
    let stored = {
        let state = state.clone();
        tokio::task::spawn_blocking(move || store(&state, &url, now, cutoff, items, &result))
            .await
            .unwrap_or_else(|e| Err(e.into()))
    };
    if target.full_text && !failed {
        spawn_articles(&state, target.url.clone());
    }
    match stored {
        Ok(new) if !failed => Refreshed::New(new),
        Ok(_) => Refreshed::Failed,
        Err(e) => {
            warn!(feed = target.url, "storing: {e:#}");
            record_unstored(&state, &target, now, &e).await
        }
    }
}

/// Records a fetch whose entries couldn't be stored as a failure, so the
/// feed backs off like any failing feed. `store` writes when to fetch next
/// last of all; without that the feed stays due, and the scheduler would
/// ask its server again every second for as long as storing fails. The
/// ETag stays as it was, so the next fetch gets the entries again.
async fn record_unstored(
    state: &Arc<AppState>,
    target: &FetchTarget,
    now: i64,
    error: &anyhow::Error,
) -> Refreshed {
    let (next_fetch, fail_count) = schedule(
        now,
        target.interval,
        target.fail_count,
        Outcome::Failed { retry_after: None },
    );
    let result = FetchResult {
        error: Some(format!("storing: {error:#}")),
        next_fetch,
        fail_count,
        ..Default::default()
    };
    let url = target.url.clone();
    match state
        .write(move |db| db.record_fetch(&url, now, &result))
        .await
    {
        Ok(()) => Refreshed::Failed,
        Err(e) => {
            warn!(feed = target.url, "recording the failure: {e:#}");
            Refreshed::Unrecorded
        }
    }
}

/// The publication time of the oldest of the newest `max` entries, when a
/// feed lists more than `max`: anything older would be pruned as soon as it
/// was stored. Undated entries count as new, as they are stored. `None` if
/// everything fits.
fn oldest_kept(items: &[RawItem], max: u32) -> Option<i64> {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    if items.len() <= max {
        return None;
    }
    let mut published: Vec<i64> = items
        .iter()
        .map(|i| i.published.unwrap_or(i64::MAX))
        .collect();
    let (_, oldest, _) = published.select_nth_unstable_by(max - 1, |a, b| b.cmp(a));
    Some(*oldest)
}

/// Stores a poll's entries and outcome. Blocking: sanitizes and writes.
/// Entries stored before, unchanged, are skipped without sanitizing them.
fn store(
    state: &AppState,
    url: &str,
    now: i64,
    cutoff: Option<i64>,
    items: Vec<RawItem>,
    result: &FetchResult,
) -> Result<usize> {
    let items: Vec<_> = items
        .into_iter()
        .filter(|i| cutoff.is_none_or(|c| i.published.is_none_or(|p| p >= c)))
        .collect();
    // Read before taking the writer, which the reader falls back to when
    // there is no pool.
    let known = if items.is_empty() {
        HashMap::new()
    } else {
        state.reader().source_digests(url)?
    };
    // A feed can list more entries than are kept (a podcast's whole run,
    // say). The ones past the limit were pruned after an earlier fetch, so
    // they are not known, and storing them again would only have them
    // counted as new, shown as unread and pruned once more, every fetch.
    // Entries that are stored (starred or queued ones outlive the limit)
    // still get their updates.
    let oldest = oldest_kept(&items, state.max_items_per_feed);
    let fresh: Vec<_> = items
        .into_iter()
        .filter(|raw| {
            oldest.is_none_or(|o| raw.published.is_none_or(|p| p >= o))
                || known.contains_key(&raw.guid)
        })
        .filter_map(|raw| {
            let digest = raw.digest();
            (known.get(&raw.guid) != Some(&digest)).then(|| (raw.sanitize(), digest))
        })
        .collect();
    let mut db = state.db();
    let new = db.upsert_fetched(url, now, &fresh)?;
    // Only new items can push a feed over its limit; age needs a check
    // every time.
    if new > 0 || cutoff.is_some() {
        db.prune(url, state.max_items_per_feed, cutoff)?;
    }
    db.record_fetch(url, now, result)?;
    Ok(new)
}

/// Starts fetching a feed's full articles in the background, unless that is
/// already under way, so slow article pages never hold up feed polling.
fn spawn_articles(state: &Arc<AppState>, feed: String) {
    let running = || {
        state
            .articles_running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if !running().insert(feed.clone()) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        /// Forgets the feed when the task ends, however it ends.
        struct Done<'a>(&'a AppState, &'a str);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0
                    .articles_running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(self.1);
            }
        }
        let _done = Done(&state, &feed);
        let Ok(_slot) = state.article_slots.acquire().await else {
            return;
        };
        fetch_articles(&state, &feed).await;
    });
}

/// Fetches the pages of a feed's newest items that don't have their full
/// article yet, a few per round, and stores what can be extracted.
async fn fetch_articles(state: &Arc<AppState>, feed: &str) {
    let source = feed.to_owned();
    let pending = match state
        .read(move |db| db.full_text_pending(&source, ARTICLES_PER_ROUND))
        .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(feed, "listing articles to fetch: {e:#}");
            return;
        }
    };
    for (id, url) in pending {
        let article = match fetch_page(&state.links, &url).await {
            Ok(html) => {
                let page = url.clone();
                tokio::task::spawn_blocking(move || extract(&String::from_utf8_lossy(&html), &page))
                    .await
                    .ok()
                    .flatten()
            }
            Err(e) => {
                warn!(feed, url, "fetching article: {e}");
                None
            }
        };
        if article.is_none() {
            info!(feed, url, "no article found; keeping the feed's text");
        }
        if let Err(e) = state
            .write(move |db| db.store_full_text(id, article.as_deref()))
            .await
        {
            warn!(feed, url, "storing article: {e:#}");
        }
    }
}

/// Fetches a small file (a podcast's chapters or transcript), up to `max`
/// bytes.
pub async fn download(links: &Links, url: &str, max: usize) -> Result<Vec<u8>, String> {
    let resp = links.get(url).await?;
    read_limited(resp, max, "file").await
}

async fn fetch_page(links: &Links, url: &str) -> Result<Vec<u8>, String> {
    let resp = links.get(url).await?;
    let html = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|t| t.contains("html"));
    if !html {
        return Err("not an HTML page".to_owned());
    }
    read_limited(resp, MAX_PAGE, "page").await
}

/// Reads a response body, giving up as soon as it passes `max` bytes rather
/// than after reading it all: `Content-Length` may be missing (chunked or
/// compressed responses) or wrong.
async fn read_limited(
    mut resp: reqwest::Response,
    max: usize,
    what: &str,
) -> Result<Vec<u8>, String> {
    let too_large = || format!("{what} is larger than {max} bytes");
    let expected = resp.content_length().unwrap_or(0);
    if expected > max as u64 {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The main content of an HTML page, sanitized, if there is enough of it to
/// be an article rather than a cookie banner or an index page.
pub fn extract(html: &str, url: &str) -> Option<String> {
    let article = dom_smoothie::Readability::new(html, Some(url), None)
        .ok()?
        .parse()
        .ok()?;
    if article.text_content.trim().chars().count() < MIN_ARTICLE_CHARS {
        return None;
    }
    Some(sanitize::html(&article.content, Some(url))).filter(|a| !a.trim().is_empty())
}

enum Polled {
    Fresh {
        result: Box<FetchResult>,
        items: Vec<RawItem>,
        max_age: Option<u64>,
    },
    NotModified {
        max_age: Option<u64>,
        moved_to: Option<String>,
    },
}

#[derive(Default)]
struct PollError {
    message: String,
    retry_after: Option<u64>,
    /// Where a permanent redirect led before it failed.
    moved_to: Option<String>,
    gone: bool,
}

impl<E: std::fmt::Display> From<E> for PollError {
    fn from(e: E) -> Self {
        Self {
            message: e.to_string(),
            ..Self::default()
        }
    }
}

/// The most redirects followed for one fetch, as reqwest does by itself.
const MAX_REDIRECTS: usize = 10;

/// Where a response redirects to, if it does.
fn redirect_target(resp: &reqwest::Response, from: &reqwest::Url) -> Option<reqwest::Url> {
    if !matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = resp.headers().get(LOCATION)?.to_str().ok()?;
    let mut to = from.join(location).ok()?;
    // A name and password in the configured URL are for its server only.
    if to.origin() == from.origin() && to.username().is_empty() && to.password().is_none() {
        let _ = to.set_username(from.username());
        let _ = to.set_password(from.password());
    }
    Some(to)
}

/// Requests a feed, following redirects, and says where it has moved for
/// good: as far as the redirects are permanent. After a temporary one the
/// address may be different next time. `http` must not follow redirects
/// itself, as it wouldn't say which kind they were.
async fn get_feed(
    http: &reqwest::Client,
    target: &FetchTarget,
) -> Result<(reqwest::Response, Option<String>), PollError> {
    let mut url = reqwest::Url::parse(&target.url)?;
    let mut moved_to = None;
    let mut permanent = true;
    for _ in 0..=MAX_REDIRECTS {
        let mut req = http.get(url.clone());
        if let Some(etag) = &target.etag {
            req = req.header(IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &target.last_modified {
            req = req.header(IF_MODIFIED_SINCE, lm);
        }
        let resp = req.send().await?;
        let Some(to) = redirect_target(&resp, &url) else {
            return Ok((resp, moved_to));
        };
        permanent &= matches!(
            resp.status(),
            StatusCode::MOVED_PERMANENTLY | StatusCode::PERMANENT_REDIRECT
        );
        if permanent {
            moved_to = Some(to.to_string());
        }
        url = to;
    }
    Err("too many redirects".into())
}

async fn poll(http: &reqwest::Client, target: &FetchTarget, now: i64) -> Result<Polled, PollError> {
    let (resp, moved_to) = get_feed(http, target).await?;
    let status = resp.status();
    let headers = resp.headers();
    let max_age = max_age(headers);
    if status == StatusCode::NOT_MODIFIED {
        return Ok(Polled::NotModified { max_age, moved_to });
    }
    if status == StatusCode::GONE {
        return Err(PollError {
            message: "the feed is gone (HTTP 410)".to_owned(),
            moved_to,
            gone: true,
            ..PollError::default()
        });
    }
    if !status.is_success() {
        let throttled = matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        );
        return Err(PollError {
            message: format!("HTTP {status}"),
            retry_after: throttled.then(|| retry_after(headers, now)).flatten(),
            moved_to,
            gone: false,
        });
    }
    // Taken before the body is read, which consumes the response.
    let header = |name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let (etag, last_modified) = (header(ETAG), header(LAST_MODIFIED));
    let body = read_limited(resp, MAX_BODY, "feed").await?;
    // Parsing a large feed takes a while; keep it off the runtime threads.
    let uri = target.url.clone();
    let (mut result, items) = tokio::task::spawn_blocking(move || parse_raw(&body, Some(&uri)))
        .await?
        .map_err(|e| format!("{e:#}"))?;
    result.etag = etag;
    result.last_modified = last_modified;
    result.moved_to = moved_to;
    Ok(Polled::Fresh {
        result: Box::new(result),
        items,
        max_age,
    })
}

/// An entry as the feed sent it, not yet sanitized.
#[derive(Debug, Clone)]
pub struct RawItem {
    pub guid: String,
    title: Option<String>,
    /// Whether the feed wrote the title as text or HTML.
    title_markup: sanitize::Markup,
    url: Option<String>,
    author: Option<String>,
    summary: Option<String>,
    content: Option<String>,
    pub published: Option<i64>,
    /// What relative links resolve against.
    base: String,
    /// Already checked: URLs are absolute `http(s)` and text is plain.
    media: Option<pressbox_api::Media>,
}

impl RawItem {
    /// Identifies the entry's text as sent: equal digests mean sanitizing
    /// would give what is already stored.
    pub fn digest(&self) -> String {
        let published = self.published.map(|p| p.to_string());
        let media = db::media_json(self.media.as_ref());
        let mut fields = vec![
            Some(self.guid.as_str()),
            self.title.as_deref(),
            self.url.as_deref(),
            self.author.as_deref(),
            self.summary.as_deref(),
            self.content.as_deref(),
            published.as_deref(),
            Some(self.base.as_str()),
            Some(sanitize::VERSION),
        ];
        // Only when there is some, so items without media keep the digests
        // stored before pressbox knew about media.
        if media.is_some() {
            fields.push(media.as_deref());
        }
        db::hash_fields(&fields)
    }

    pub fn sanitize(self) -> NewItem {
        let base = (!self.base.is_empty()).then_some(self.base.as_str());
        NewItem {
            title: self
                .title
                .map(|t| sanitize::title(&t, self.title_markup))
                .filter(|t| !t.is_empty())
                .or_else(|| self.url.clone())
                .unwrap_or_else(|| "(untitled)".to_owned()),
            summary: self.summary.map(|s| sanitize::html(&s, base)),
            content: self.content.map(|c| sanitize::html(&c, base)),
            guid: self.guid,
            url: self.url,
            author: self.author,
            published: self.published,
            media: self.media,
        }
    }
}

/// Parses RSS, Atom or JSON Feed into feed metadata and sanitized items.
#[cfg(test)]
pub fn parse(body: &[u8], uri: Option<&str>) -> Result<(FetchResult, Vec<NewItem>)> {
    let (result, items) = parse_raw(body, uri)?;
    Ok((result, items.into_iter().map(RawItem::sanitize).collect()))
}

/// Parses RSS, Atom or JSON Feed into feed metadata and unsanitized items.
pub fn parse_raw(body: &[u8], uri: Option<&str>) -> Result<(FetchResult, Vec<RawItem>)> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(uri)
        .build()
        .parse(body)?;
    let feed_url = uri.unwrap_or_default();
    let feed_type = &feed.feed_type;
    let plain = sanitize::Markup::Text;
    // RSS media tags, by item (feed-rs keeps the feed's order). If the
    // counts differ the two parsers disagree about the items; skip theirs,
    // but keep the channel's artwork and medium.
    let (image, medium, mut rss_items) = match media::rss(body, feed_url) {
        Some(m) => {
            let items = Some(m.items).filter(|items| items.len() == feed.entries.len());
            (m.image, m.medium, items.unwrap_or_default().into_iter())
        }
        None => (None, None, Vec::new().into_iter()),
    };
    let items = feed
        .entries
        .into_iter()
        .map(|e| {
            // Clients hand this to a browser (`xdg-open`, `open`), so, like
            // media URLs, only `http(s)` gets through.
            let url = alternate(&e.links)
                .or_else(|| e.links.first())
                .and_then(|l| media::http_url(&l.href, feed_url));
            let media = match rss_items.next() {
                Some(m) => m,
                None => media::from_links(&e.links, feed_url),
            };
            RawItem {
                media,
                base: sanitize::base_url(url.as_deref(), feed_url),
                guid: e.id,
                title_markup: e.title.as_ref().map_or(plain, |t| markup(feed_type, t)),
                title: e.title.map(|t| t.content),
                author: e.authors.into_iter().find_map(|p| p.name),
                summary: e.summary.map(|s| s.content),
                content: e.content.and_then(|c| c.body),
                published: e.published.or(e.updated).map(|d| d.timestamp()),
                url,
            }
        })
        .collect();
    let image = image.or_else(|| {
        let logo = feed.logo.or(feed.icon)?;
        media::http_url(&logo.uri, feed_url)
    });
    let result = FetchResult {
        title: feed
            .title
            .map(|t| sanitize::title(&t.content, markup(feed_type, &t))),
        site_url: alternate(&feed.links).and_then(|l| media::http_url(&l.href, feed_url)),
        image,
        medium,
        ..Default::default()
    };
    Ok((result, items))
}

/// How a title is written. Atom says (`type`), JSON Feed titles are plain
/// text, and RSS leaves it open.
fn markup(feed_type: &feed_rs::model::FeedType, title: &feed_rs::model::Text) -> sanitize::Markup {
    use feed_rs::model::FeedType;
    match feed_type {
        FeedType::Atom => match title.content_type.subty().as_str() {
            "html" | "xhtml" => sanitize::Markup::Html,
            _ => sanitize::Markup::Text,
        },
        FeedType::JSON => sanitize::Markup::Text,
        FeedType::RSS0 | FeedType::RSS1 | FeedType::RSS2 => sanitize::Markup::Unknown,
    }
}

/// The link to the page itself: `rel="alternate"`, or no `rel` at all.
fn alternate(links: &[feed_rs::model::Link]) -> Option<&feed_rs::model::Link> {
    links
        .iter()
        .find(|l| l.rel.as_deref().is_none_or(|r| r == "alternate"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss() {
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0"><channel>
              <title> Example </title><link>https://example.com/</link>
              <item>
                <title>First</title><link>https://example.com/1</link>
                <guid>urn:1</guid><description>&lt;p&gt;Hi&lt;/p&gt;</description>
                <pubDate>Tue, 03 Nov 2026 10:00:00 GMT</pubDate>
              </item>
              <item><link>https://example.com/2</link><guid>urn:2</guid></item>
            </channel></rss>"#;
        let (meta, items) = parse(rss, None).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Example"));
        assert_eq!(meta.site_url.as_deref(), Some("https://example.com/"));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].guid, "urn:1");
        assert_eq!(items[0].summary.as_deref(), Some("<p>Hi</p>"));
        assert_eq!(items[0].published, Some(1_793_700_000));
        assert_eq!(
            items[1].title, "https://example.com/2",
            "untitled uses the link"
        );
        assert_eq!(items[1].published, None);
    }

    #[test]
    fn parses_atom() {
        let atom = br#"<?xml version="1.0" encoding="utf-8"?>
            <feed xmlns="http://www.w3.org/2005/Atom">
              <title>Atom</title><id>urn:feed</id><updated>2026-11-01T00:00:00Z</updated>
              <link rel="self" href="https://example.com/atom.xml"/>
              <link href="https://example.com/"/>
              <entry>
                <title>Post</title><id>urn:post</id>
                <link rel="alternate" href="https://example.com/post"/>
                <updated>2026-11-01T00:00:00Z</updated>
                <author><name>Chris</name></author>
                <content type="html">&lt;b&gt;body&lt;/b&gt;</content>
              </entry>
            </feed>"#;
        let (meta, items) = parse(atom, None).unwrap();
        assert_eq!(meta.site_url.as_deref(), Some("https://example.com/"));
        assert_eq!(items[0].url.as_deref(), Some("https://example.com/post"));
        assert_eq!(items[0].author.as_deref(), Some("Chris"));
        assert_eq!(items[0].content.as_deref(), Some("<b>body</b>"));
        assert_eq!(items[0].published, Some(1_793_491_200));
    }

    #[test]
    fn sanitizes_entries() {
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0"><channel><title>T &amp;amp; &lt;b&gt;x&lt;/b&gt;</title>
              <item><title>A &lt;b&gt;bold&lt;/b&gt; title</title>
                <link>https://example.com/posts/1</link><guid>g</guid>
                <description>&lt;p&gt;hi&lt;script&gt;bad()&lt;/script&gt;
                  &lt;a href="../2"&gt;next&lt;/a&gt;
                  &lt;img src="https://t.example/p.gif" width="1" height="1"&gt;&lt;/p&gt;</description>
              </item>
            </channel></rss>"#;
        let (meta, items) = parse(rss, Some("https://example.com/feed.xml")).unwrap();
        assert_eq!(meta.title.as_deref(), Some("T & x"));
        assert_eq!(items[0].title, "A bold title", "titles are plain text");
        let summary = items[0].summary.as_deref().unwrap();
        assert!(
            !summary.contains("script") && !summary.contains("p.gif"),
            "{summary}"
        );
        assert!(
            summary.contains(r#"href="https://example.com/2""#),
            "{summary}"
        );
    }

    #[test]
    fn titles_follow_what_the_feed_says_they_are() {
        let rss = br#"<rss version="2.0"><channel><title>Vec&lt;T&gt; weekly</title>
              <item><title>Why Vec&lt;T&gt; beats &lt;i&gt;lists&lt;/i&gt;</title><guid>1</guid></item>
              <item><title>When a &lt; b and c &gt; d</title><guid>2</guid></item>
            </channel></rss>"#;
        let (meta, items) = parse(rss, None).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Vec<T> weekly"));
        assert_eq!(items[0].title, "Why Vec<T> beats lists");
        assert_eq!(items[1].title, "When a < b and c > d");

        let atom = br#"<feed xmlns="http://www.w3.org/2005/Atom">
              <title type="html">&lt;b&gt;Bold&lt;/b&gt; news</title><id>urn:f</id>
              <entry><title>Plain &lt;b&gt; tag</title><id>urn:1</id></entry>
              <entry><title type="html">An &lt;x-tag&gt;odd&lt;/x-tag&gt; one</title><id>urn:2</id></entry>
              <entry><title type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml">X <em>html</em></div></title><id>urn:3</id></entry>
            </feed>"#;
        let (meta, items) = parse(atom, None).unwrap();
        assert_eq!(meta.title.as_deref(), Some("Bold news"));
        assert_eq!(items[0].title, "Plain <b> tag", "text is kept as written");
        assert_eq!(items[1].title, "An odd one", "HTML loses every tag");
        assert_eq!(items[2].title, "X html");

        let json = br#"{"version": "https://jsonfeed.org/version/1.1", "title": "J <b>",
            "items": [{"id": "1", "title": "Option<i> &amp; more"}]}"#;
        let (meta, items) = parse(json, None).unwrap();
        assert_eq!(meta.title.as_deref(), Some("J <b>"));
        assert_eq!(items[0].title, "Option<i> &amp; more");
    }

    #[test]
    fn links_are_http_or_dropped() {
        let rss = br#"<rss version="2.0"><channel><title>T</title>
              <link>javascript:alert(2)</link>
              <item><title>a</title><link>javascript:alert(1)</link><guid>1</guid></item>
              <item><title>b</title><link>file:///etc/passwd</link><guid>2</guid></item>
              <item><title>c</title><link>/posts/3</link><guid>3</guid></item>
              <item><title>d</title><link>HTTPS://Example.com/4</link><guid>4</guid></item>
              <item><link>ftp://example.com/5</link><guid>5</guid></item>
            </channel></rss>"#;
        let (meta, items) = parse(rss, Some("https://example.com/feed.xml")).unwrap();
        assert_eq!(meta.site_url, None);
        let urls: Vec<_> = items.iter().map(|i| i.url.as_deref()).collect();
        assert_eq!(
            urls,
            [
                None,
                None,
                Some("https://example.com/posts/3"),
                Some("https://example.com/4"),
                None
            ]
        );
        assert_eq!(items[4].title, "(untitled)", "a dropped link is no title");
    }

    #[test]
    fn schedules_successes_and_backs_off_failures() {
        let ok = |max_age| Outcome::Ok { max_age };
        let fail = |retry_after| Outcome::Failed { retry_after };
        assert_eq!(schedule(0, 600, 2, Outcome::Gone), (86_400, 3));
        assert_eq!(schedule(1000, 600, 3, ok(None)), (1600, 0));
        assert_eq!(
            schedule(1000, 600, 0, ok(Some(60))),
            (1600, 0),
            "never sooner than interval"
        );
        assert_eq!(
            schedule(1000, 600, 0, ok(Some(7200))),
            (8200, 0),
            "max-age slows it down"
        );
        assert_eq!(
            schedule(0, 600, 0, ok(Some(10_000_000))).0,
            86400,
            "capped at a day"
        );

        assert_eq!(schedule(0, 600, 0, fail(None)), (600, 1));
        assert_eq!(schedule(0, 600, 1, fail(None)), (1200, 2));
        assert_eq!(schedule(0, 600, 2, fail(None)), (2400, 3));
        assert_eq!(
            schedule(0, 600, 30, fail(None)).0,
            38400,
            "doubling stops at 64x"
        );
        assert_eq!(
            schedule(0, 1800, 30, fail(None)).0,
            86400,
            "capped at a day"
        );
        assert_eq!(
            schedule(0, 600, 0, fail(Some(5000))),
            (5000, 1),
            "Retry-After wins"
        );
    }

    #[test]
    fn reads_cache_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(max_age(&h), None);
        h.insert(CACHE_CONTROL, "public, max-age=3600".parse().unwrap());
        assert_eq!(max_age(&h), Some(3600));
        h.insert(RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(retry_after(&h, 0), Some(120));
        h.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        let at = 1_445_412_480;
        assert_eq!(retry_after(&h, at - 90), Some(90));
        assert_eq!(
            retry_after(&h, at + 90),
            Some(0),
            "dates in the past mean now"
        );
    }

    #[test]
    fn parses_json_feed_and_rss1() {
        let json = br#"{
            "version": "https://jsonfeed.org/version/1.1",
            "title": "JSON blog",
            "home_page_url": "https://example.org/",
            "items": [{
                "id": "j1",
                "url": "https://example.org/posts/1",
                "title": "Hello JSON",
                "content_html": "<p>Body<script>x()</script></p>",
                "date_published": "2026-11-01T00:00:00Z",
                "authors": [{ "name": "Ana" }]
            }]
        }"#;
        let (meta, items) = parse(json, Some("https://example.org/feed.json")).unwrap();
        assert_eq!(meta.title.as_deref(), Some("JSON blog"));
        assert_eq!(items[0].guid, "j1");
        assert_eq!(items[0].url.as_deref(), Some("https://example.org/posts/1"));
        assert_eq!(items[0].author.as_deref(), Some("Ana"));
        assert_eq!(
            items[0].content.as_deref(),
            Some("<p>Body</p>"),
            "sanitized"
        );
        assert_eq!(items[0].published, Some(1_793_491_200));

        let rdf = br#"<?xml version="1.0"?>
            <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
                     xmlns="http://purl.org/rss/1.0/">
              <channel rdf:about="https://example.net/"><title>RSS 1.0</title>
                <link>https://example.net/</link></channel>
              <item rdf:about="https://example.net/a"><title>RDF item</title>
                <link>https://example.net/a</link></item>
            </rdf:RDF>"#;
        let (meta, items) = parse(rdf, None).unwrap();
        assert_eq!(meta.title.as_deref(), Some("RSS 1.0"));
        assert_eq!(items[0].title, "RDF item");
        assert_eq!(items[0].url.as_deref(), Some("https://example.net/a"));
    }

    #[test]
    fn stores_and_skips_by_source_digest() {
        const FEED: &str = "https://example.com/feed.xml";
        let rss = |second: &str| {
            format!(
                r#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>
                  <item><title>First</title><guid>urn:1</guid>
                    <description>&lt;p&gt;one&lt;/p&gt;</description></item>
                  <item><title>{second}</title><guid>urn:2</guid></item>
                </channel></rss>"#
            )
        };
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&format!("[feeds.a]\nurl = \"{FEED}\"")).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let state = AppState::new(db, None, 100).unwrap();
        let titles = || -> Vec<String> {
            let page = state
                .reader()
                .items(user, &pressbox_api::ItemQuery::default())
                .unwrap();
            let mut t: Vec<_> = page.items.into_iter().map(|i| i.title).collect();
            t.sort();
            t
        };
        let digests = |items: &[RawItem]| -> HashMap<String, String> {
            items.iter().map(|i| (i.guid.clone(), i.digest())).collect()
        };

        let (result, items) = parse_raw(rss("Second").as_bytes(), Some(FEED)).unwrap();
        let expected = digests(&items);
        assert_eq!(store(&state, FEED, 0, None, items, &result).unwrap(), 2);
        assert_eq!(state.reader().source_digests(FEED).unwrap(), expected);
        assert_eq!(titles(), ["First", "Second"]);

        // Unchanged entries match what is stored, so `store` skips them.
        let (result, items) = parse_raw(rss("Second").as_bytes(), Some(FEED)).unwrap();
        assert_eq!(digests(&items), expected);
        assert_eq!(store(&state, FEED, 0, None, items, &result).unwrap(), 0);

        // A changed one is sanitized and stored.
        let (result, items) =
            parse_raw(rss("Second &lt;b&gt;edit&lt;/b&gt;").as_bytes(), Some(FEED)).unwrap();
        let changed = digests(&items);
        assert_ne!(changed["urn:2"], expected["urn:2"]);
        assert_eq!(store(&state, FEED, 0, None, items, &result).unwrap(), 0);
        assert_eq!(titles(), ["First", "Second edit"]);
        assert_eq!(state.reader().source_digests(FEED).unwrap(), changed);
    }

    #[test]
    fn entries_past_the_limit_are_not_stored_again() {
        const FEED: &str = "https://example.com/feed.xml";
        // Six dated entries (and maybe a seventh), oldest first.
        let rss = |count: u32, second: &str| {
            let items: String = (1..=count)
                .map(|n| {
                    let title = if n == 2 { second } else { "Item" };
                    format!(
                        "<item><title>{title} {n}</title><guid>urn:{n}</guid>
                         <pubDate>0{n} Nov 2026 10:00:00 GMT</pubDate></item>"
                    )
                })
                .collect();
            format!(r#"<rss version="2.0"><channel><title>T</title>{items}</channel></rss>"#)
        };
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&format!("[feeds.a]\nurl = \"{FEED}\"")).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let mut state = AppState::new(db, None, 100).unwrap();
        let titles = |state: &AppState| -> Vec<String> {
            let page = state
                .reader()
                .items(user, &pressbox_api::ItemQuery::default())
                .unwrap();
            page.items.into_iter().map(|i| i.title).collect()
        };
        let fetch = |state: &AppState, body: String| {
            let (result, items) = parse_raw(body.as_bytes(), Some(FEED)).unwrap();
            store(state, FEED, 0, None, items, &result).unwrap()
        };

        // Everything fits: all six are stored, and the oldest is starred.
        assert_eq!(fetch(&state, rss(6, "Item")), 6);
        let oldest = state.reader().items(user, &Default::default()).unwrap();
        let oldest = oldest.items.last().unwrap().id;
        state.db().set_starred(user, oldest, true, 0).unwrap();

        // With room for three, the rest are pruned, except the starred one.
        state.max_items_per_feed = 3;
        assert_eq!(fetch(&state, rss(7, "Item")), 1);
        assert_eq!(titles(&state), ["Item 7", "Item 6", "Item 5", "Item 1"]);

        // The feed still lists all seven: nothing is new, nothing comes back.
        assert_eq!(fetch(&state, rss(7, "Item")), 0);
        assert_eq!(titles(&state), ["Item 7", "Item 6", "Item 5", "Item 1"]);
        // An edit to a pruned entry doesn't bring it back either...
        assert_eq!(fetch(&state, rss(7, "Edited")), 0);
        assert_eq!(titles(&state).len(), 4);
        // ...but one to a stored entry past the limit is still taken.
        let edited = rss(7, "Item").replace("Item 1<", "Starred 1<");
        assert_eq!(fetch(&state, edited), 0);
        assert_eq!(titles(&state)[3], "Starred 1");

        // Undated entries count as new, as they are stored.
        let undated: Vec<RawItem> = parse_raw(
            rss(7, "Item").replace("pubDate", "x").as_bytes(),
            Some(FEED),
        )
        .unwrap()
        .1;
        assert_eq!(oldest_kept(&undated, 3), Some(i64::MAX));
        assert_eq!(oldest_kept(&undated, 7), None);
    }

    #[test]
    fn tells_public_addresses_from_the_rest() {
        for (ip, public) in [
            ("93.184.216.34", true),
            ("100.63.255.255", true),
            ("100.128.0.1", true),
            ("198.17.0.1", true),
            ("2606:2800:220:1::1", true),
            ("64:ff9b::5db8:d822", true),
            ("::ffff:93.184.216.34", true),
            ("0.0.0.0", false),
            ("0.1.2.3", false),
            ("10.1.2.3", false),
            ("100.64.0.1", false),
            ("100.127.255.254", false),
            ("127.0.0.1", false),
            ("169.254.169.254", false),
            ("172.16.0.1", false),
            ("192.0.0.8", false),
            ("192.0.2.1", false),
            ("192.168.1.1", false),
            ("198.18.0.1", false),
            ("198.19.255.255", false),
            ("224.0.0.1", false),
            ("240.0.0.1", false),
            ("255.255.255.255", false),
            ("::", false),
            ("::1", false),
            ("::10.0.0.1", false),
            ("::ffff:127.0.0.1", false),
            ("::ffff:192.168.1.1", false),
            ("64:ff9b::a00:1", false),
            ("fc00::1", false),
            ("fd12:3456::1", false),
            ("fe80::1", false),
            ("ff02::1", false),
            ("2001:db8::1", false),
            // 6to4 is as public as the IPv4 address it carries.
            ("2002:5db8:d822::1", true),
            ("2002:a00:1::1", false),
            ("2002:c0a8:101::1", false),
            ("2002:7f00:1::1", false),
            ("2001::1", false),
            ("2001:0:4136:e378:8000:63bf:3fff:fdd2", false),
            ("2001:4860:4860::8888", true),
            ("fec0::1", false),
            ("feff::1", false),
            ("64:ff9b:1::a00:1", false),
            ("64:ff9b:2::1", true),
            ("100::1", false),
        ] {
            assert_eq!(is_public(ip.parse().unwrap()), public, "{ip}");
        }
    }

    #[test]
    fn knows_this_machines_own_addresses() {
        let own = own_addresses();
        let listed = own.clone().unwrap();
        assert!(!listed.is_empty(), "loopback at least");
        // An address no test machine has.
        let elsewhere: IpAddr = "93.184.216.34".parse().unwrap();
        assert_eq!(refusal(elsewhere, &own), None);
        // Pretend it is this machine's: refused, written either way.
        let mine = Ok(vec![elsewhere]);
        assert_eq!(refusal(elsewhere, &mine), Some(Refusal::Own));
        let IpAddr::V4(v4) = elsewhere else {
            unreachable!()
        };
        let mapped = IpAddr::V6(v4.to_ipv6_mapped());
        assert_eq!(refusal(mapped, &mine), Some(Refusal::Own));
        assert_eq!(
            Refusal::Own.to_string(),
            "one of this machine's own addresses"
        );
        // Private addresses are refused before this machine's are listed.
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(refusal(loopback, &own), Some(Refusal::NotPublic));
    }

    #[test]
    fn refuses_public_addresses_when_its_own_cant_be_listed() {
        // As under a systemd sandbox without AF_NETLINK.
        let unlisted = Err("EAFNOSUPPORT: Address family not supported by protocol".to_owned());
        let elsewhere: IpAddr = "93.184.216.34".parse().unwrap();
        let why = refusal(elsewhere, &unlisted).unwrap();
        assert!(matches!(why, Refusal::Unchecked(_)), "{why:?}");
        let message = why.to_string();
        assert!(
            message.contains("couldn't be listed") && message.contains("EAFNOSUPPORT"),
            "{message}"
        );
        assert!(!message.contains(NOT_PUBLIC), "{message}");
    }

    #[tokio::test]
    async fn links_only_reach_public_addresses() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Router, response::Redirect, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let by_name = format!("http://localhost:{}", addr.port());
        let hits = Arc::new(AtomicUsize::new(0));
        let app = {
            let hits = hits.clone();
            let to_address = format!("http://{addr}/file");
            let around = format!("{by_name}/loop");
            Router::new()
                .route(
                    "/file",
                    get(move || async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "ok"
                    }),
                )
                .route(
                    "/to-address",
                    get(move || async move { Redirect::temporary(&to_address) }),
                )
                .route(
                    "/loop",
                    get(move || async move { Redirect::temporary(&around) }),
                )
        };
        tokio::spawn(async move { axum::serve(listener, app).await });

        // Refused whether the address is written out or behind a name.
        let public = Links {
            http: public_builder().no_proxy().build().unwrap(),
            public_only: true,
        };
        let error = download(&public, &format!("http://{addr}/file"), 100)
            .await
            .unwrap_err();
        assert!(error.ends_with(NOT_PUBLIC), "{error}");
        let error = download(&public, &format!("{by_name}/file"), 100)
            .await
            .unwrap_err();
        assert!(
            error.contains("localhost is not a public address"),
            "{error}"
        );
        assert!(fetch_page(&public, "no url at all").await.is_err());
        assert!(Links::public().unwrap().public_only());

        // Nor may a redirect lead to one. (With the ordinary resolver, so
        // the first request gets as far as being redirected.)
        let redirected = Links::unrestricted(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(public_redirects())
                .build()
                .unwrap(),
        );
        let error = download(&redirected, &format!("{by_name}/to-address"), 100)
            .await
            .unwrap_err();
        assert!(error.contains("redirected to"), "{error}");
        assert!(error.ends_with(NOT_PUBLIC), "{error}");
        let error = download(&redirected, &format!("{by_name}/loop"), 100)
            .await
            .unwrap_err();
        assert!(error.ends_with("too many redirects"), "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing got through");

        // `fetch_private_addresses` lifts all of that.
        let any = Links::unrestricted(reqwest::Client::builder().no_proxy().build().unwrap());
        assert!(!any.public_only());
        let body = download(&any, &format!("{by_name}/to-address"), 100).await;
        assert_eq!(body.unwrap(), b"ok");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn says_where_feeds_moved_and_which_are_gone() {
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            routing::get,
        };
        let to = |status: u16, to: &'static str| {
            let status = StatusCode::from_u16(status).unwrap();
            get(move || async move { (status, [("location", to)]) })
        };
        let app = Router::new()
            .route(
                "/feed",
                get(|headers: HeaderMap| async move {
                    if headers.contains_key("if-none-match") {
                        return Err(StatusCode::NOT_MODIFIED);
                    }
                    let feed = r#"<rss version="2.0"><channel><title>F</title></channel></rss>"#;
                    Ok(([("etag", "\"1\"")], feed))
                }),
            )
            .route("/old", to(301, "/older"))
            .route("/older", to(308, "/feed"))
            .route("/away", to(302, "/old"))
            .route("/moved-then-away", to(301, "/away"))
            .route("/moved-and-lost", to(301, "/nothing"))
            .route("/loop", to(301, "/loop"))
            .route("/nowhere", get(|| async { StatusCode::FOUND }))
            .route("/gone", get(|| async { StatusCode::GONE }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let paths = [
            "feed",
            "old",
            "away",
            "moved-then-away",
            "moved-and-lost",
            "loop",
            "nowhere",
            "gone",
        ];
        let config: String = paths
            .iter()
            .map(|p| format!("[feeds.{p}]\nurl = \"http://{addr}/{p}\"\n"))
            .collect();
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&config).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let mut state = AppState::new(db, None, 100).unwrap();
        state.http = builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let state = Arc::new(state);
        let before = now();
        // The second time, with an ETag, the feeds that work answer 304.
        for _ in 0..2 {
            let stats = run_due(state.clone(), 1800).await.unwrap();
            assert_eq!((stats.fetched, stats.failed), (8, 4));
            let db = state.reader();
            let feeds = db.feeds(user).unwrap();
            let feed = |id: &str| feeds.iter().find(|f| f.id == id).unwrap();
            let moved = |id: &str| {
                let to = feed(id).moved_to.clone();
                to.map(|to| to.replace(&format!("http://{addr}"), ""))
            };
            assert_eq!(moved("feed"), None);
            assert_eq!(moved("old").as_deref(), Some("/feed"), "all the way");
            assert_eq!(moved("away"), None, "only for now");
            assert_eq!(
                moved("moved-then-away").as_deref(),
                Some("/away"),
                "as far as it is permanent"
            );
            assert_eq!(moved("moved-and-lost").as_deref(), Some("/nothing"));
            let error = |id: &str| feed(id).last_error.as_deref();
            for id in ["feed", "old", "away", "moved-then-away"] {
                assert_eq!(error(id), None, "{id}");
            }
            assert_eq!(error("moved-and-lost"), Some("HTTP 404 Not Found"));
            assert_eq!(error("loop"), Some("too many redirects"));
            assert_eq!(error("nowhere"), Some("HTTP 302 Found"));
            assert_eq!(error("gone"), Some("the feed is gone (HTTP 410)"));
            let (moved, gone) = db.moved_and_gone().unwrap();
            assert_eq!(moved.len(), 3);
            assert_eq!(gone, [format!("http://{addr}/gone")]);
            // Gone: tomorrow. The other failures sooner.
            let due: Vec<_> = db
                .due_targets(before + i64::try_from(MAX_DELAY).unwrap() - 1, 1800)
                .unwrap();
            assert_eq!(due.len(), 7);
            assert!(!due.iter().any(|t| t.url.ends_with("/gone")));
            drop(db);
            state.db().break_with("UPDATE sources SET next_fetch = 0");
        }

        // Back where it was, or back at all: nothing to report.
        let url = format!("http://{addr}/gone");
        state
            .db()
            .record_fetch(&url, 1, &FetchResult::default())
            .unwrap();
        assert!(state.reader().moved_and_gone().unwrap().1.is_empty());
    }

    #[test]
    fn credentials_stay_with_their_server() {
        let redirect = |location: &str| {
            let resp = axum::http::Response::builder()
                .status(301)
                .header("location", location)
                .body("")
                .unwrap();
            let from = reqwest::Url::parse("https://me:secret@a.example/feed").unwrap();
            redirect_target(&resp.into(), &from).map(String::from)
        };
        let same = "https://me:secret@a.example/new";
        assert_eq!(redirect("/new").as_deref(), Some(same));
        assert_eq!(redirect("https://a.example/new").as_deref(), Some(same));
        assert_eq!(
            redirect("https://b.example/new").as_deref(),
            Some("https://b.example/new")
        );
        assert_eq!(redirect("https://"), None);
    }

    #[tokio::test]
    async fn bodies_are_limited_without_content_length() {
        use axum::{Router, body::Body, routing::get};
        // Streamed in chunks, so there is no Content-Length to check first.
        let app = Router::new()
            .route("/sized", get(|| async { vec![b'x'; 6000] }))
            .route(
                "/{n}",
                get(
                    |axum::extract::Path(n): axum::extract::Path<usize>| async move {
                        let chunks = (0..n).map(|_| Ok::<_, std::io::Error>(vec![b'x'; 1000]));
                        Body::from_stream(futures::stream::iter(chunks))
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let get = |n: usize| {
            let http = http.clone();
            async move {
                let resp = http.get(format!("http://{addr}/{n}")).send().await.unwrap();
                assert_eq!(resp.content_length(), None);
                read_limited(resp, 5000, "body").await
            }
        };
        assert_eq!(get(5).await.unwrap().len(), 5000);
        // With a Content-Length, a large body is refused before reading it.
        let sized = http
            .get(format!("http://{addr}/sized"))
            .send()
            .await
            .unwrap();
        assert_eq!(sized.content_length(), Some(6000));
        assert_eq!(
            read_limited(sized, 5000, "page").await.unwrap_err(),
            "page is larger than 5000 bytes"
        );
        assert_eq!(
            get(1000).await.unwrap_err(),
            "body is larger than 5000 bytes"
        );
    }

    /// A local feed server for the polling tests:
    /// - `/feed`: RSS with ETag `"v1"`, or 304 with `max-age=7200` when
    ///   asked with that ETag. Its items link to `/post`, `/missing` and
    ///   `/json`.
    /// - `/down`: 503 with `Retry-After: 5000`.
    /// - `/garbage`: 200, but not a feed.
    /// - `/post`: an article page; `/json`: not HTML; `/missing`: 404.
    async fn feed_server() -> std::net::SocketAddr {
        use axum::{
            Router,
            http::{HeaderMap as Headers, StatusCode as Code, header},
            response::IntoResponse,
            routing::get,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rss = format!(
            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Local</title>
              <link>http://{addr}/</link>
              <item><title>Post</title><guid>p</guid><link>http://{addr}/post</link>
                <description>short</description>
                <pubDate>Tue, 03 Nov 2026 10:00:00 GMT</pubDate></item>
              <item><title>Gone</title><guid>m</guid><link>http://{addr}/missing</link></item>
              <item><title>Data</title><guid>j</guid><link>http://{addr}/json</link></item>
            </channel></rss>"#
        );
        let story = "Polling feeds is a patient business, one request at a time. ".repeat(10);
        let page = format!(
            "<html><body><article><h1>Post</h1><p>{story}</p><p>{story}</p></article></body></html>"
        );
        let app = Router::new()
            .route(
                "/feed",
                get(move |headers: Headers| async move {
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .is_some_and(|v| v == "\"v1\"")
                    {
                        (
                            Code::NOT_MODIFIED,
                            [(header::CACHE_CONTROL, "max-age=7200")],
                        )
                            .into_response()
                    } else {
                        let modified = "Tue, 03 Nov 2026 10:00:00 GMT";
                        let headers = [(header::ETAG, "\"v1\""), (header::LAST_MODIFIED, modified)];
                        (headers, rss).into_response()
                    }
                }),
            )
            .route(
                "/down",
                get(|| async { (Code::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "5000")]) }),
            )
            .route("/garbage", get(|| async { "<html>not a feed</html>" }))
            .route(
                "/post",
                get(move || async move { ([(header::CONTENT_TYPE, "text/html")], page) }),
            )
            .route(
                "/json",
                get(|| async { ([(header::CONTENT_TYPE, "application/json")], "{}") }),
            )
            .route("/missing", get(|| async { Code::NOT_FOUND }));
        tokio::spawn(async move { axum::serve(listener, app).await });
        addr
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn polls_schedules_and_fetches_articles() {
        use pressbox_api::ItemQuery;
        let addr = feed_server().await;
        let config = format!(
            r#"
            [feeds.ok]
            url = "http://{addr}/feed"
            full_text = true
            [feeds.down]
            url = "http://{addr}/down"
            [feeds.garbage]
            url = "http://{addr}/garbage"
            "#
        );
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&config).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let mut state = AppState::new(db, None, 100).unwrap();
        state.http = reqwest::Client::builder().no_proxy().build().unwrap();
        state.links = Links::unrestricted(state.http.clone());
        let state = Arc::new(state);
        let target = |path: &str| {
            let url = format!("http://{addr}/{path}");
            state
                .reader()
                .due_targets(i64::MAX, 1800)
                .unwrap()
                .into_iter()
                .find(|t| t.url == url)
                .unwrap()
        };

        // First pass: the feed is stored, the others fail.
        let before = now();
        let stats = run_due(state.clone(), 1800).await.unwrap();
        assert_eq!(
            stats,
            RefreshStats {
                fetched: 3,
                failed: 2,
                new_items: 3,
                unrecorded: 0,
            }
        );
        assert_eq!(run_due(state.clone(), 1800).await, None, "nothing due");
        let ok = target("feed");
        assert_eq!((ok.etag.as_deref(), ok.fail_count), (Some("\"v1\""), 0));
        assert!(ok.full_text);
        let down = target("down");
        assert_eq!(down.fail_count, 1);
        let feeds = state.reader().feeds(user).unwrap();
        let error = |id: &str| {
            feeds
                .iter()
                .find(|f| f.id == id)
                .unwrap()
                .last_error
                .clone()
        };
        assert_eq!(
            error("down").as_deref(),
            Some("HTTP 503 Service Unavailable")
        );
        assert!(error("garbage").is_some());
        assert_eq!(error("ok"), None);
        assert_eq!(
            feeds.iter().find(|f| f.id == "ok").unwrap().site_url,
            Some(format!("http://{addr}/"))
        );
        // The interval (1800s) for the others; Retry-After (5000s) wins for
        // the 503.
        let next = state.reader().next_due().unwrap().unwrap();
        assert!((before + 1800..=now() + 1800).contains(&next), "{next}");
        let due_by = |at: i64| -> Vec<String> {
            let targets = state.reader().due_targets(at, 1800).unwrap();
            targets.into_iter().map(|t| t.url).collect()
        };
        assert!(!due_by(before + 4999).contains(&down.url));
        assert!(due_by(now() + 5000).contains(&down.url));

        // Articles are fetched in the background: the page's text replaces
        // the feed's; failures are recorded so they aren't tried again.
        let pending = || state.reader().full_text_pending(&ok.url, 10).unwrap();
        for _ in 0..100 {
            if pending().is_empty() && state.articles_running.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(pending().is_empty());
        let items = state.reader().items(user, &ItemQuery::default()).unwrap();
        let content = |title: &str| {
            let id = items.items.iter().find(|i| i.title == title).unwrap().id;
            state.reader().item(user, id).unwrap().unwrap().content
        };
        assert!(
            content("Post").unwrap().contains("patient business"),
            "article stored"
        );
        assert_eq!(content("Gone"), None, "feed text kept when the page 404s");
        assert_eq!(content("Data"), None, "and when it isn't HTML");
        let search = ItemQuery {
            q: Some("patient".into()),
            ..ItemQuery::default()
        };
        assert_eq!(
            state.reader().items(user, &search).unwrap().items.len(),
            1,
            "the article is searchable"
        );

        // Second pass: 304 keeps the ETag and honours max-age; the 503
        // backs off again. (A refresh only takes feeds not just fetched.)
        state
            .db()
            .break_with("UPDATE sources SET last_fetched = last_fetched - 3600");
        state.request_refresh().await;
        let second = now();
        let stats = run_due(state.clone(), 1800).await.unwrap();
        assert_eq!((stats.fetched, stats.failed, stats.new_items), (3, 2, 0));
        let ok = target("feed");
        assert_eq!((ok.etag.as_deref(), ok.fail_count), (Some("\"v1\""), 0));
        assert_eq!(target("down").fail_count, 2);
        let due: Vec<_> = state.reader().due_targets(second + 7199, 1800).unwrap();
        assert!(!due.iter().any(|t| t.url == ok.url), "max-age=7200 waits");
    }

    /// A state following `feed_server`'s feed with full text on.
    fn local_state(addr: std::net::SocketAddr) -> Arc<AppState> {
        let config = format!("[feeds.ok]\nurl = \"http://{addr}/feed\"\nfull_text = true");
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&config).unwrap())
            .unwrap();
        let mut state = AppState::new(db, None, 100).unwrap();
        state.http = reqwest::Client::builder().no_proxy().build().unwrap();
        state.links = Links::unrestricted(state.http.clone());
        Arc::new(state)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn database_failures_are_logged_not_fatal() {
        let addr = feed_server().await;
        let feed = format!("http://{addr}/feed");

        // Can't store what was fetched: the feed counts as failed.
        let state = local_state(addr);
        state.db().break_with(
            "CREATE TRIGGER full BEFORE INSERT ON items
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        );
        let stats = run_due(state.clone(), 1800).await.unwrap();
        assert_eq!((stats.fetched, stats.failed, stats.new_items), (1, 1, 0));
        // It backs off like any failing feed, rather than staying due.
        assert_eq!(stats.unrecorded, 0);
        assert_eq!(run_due(state.clone(), 1800).await, None, "not due again");
        let listed = state.reader().feeds(1).unwrap();
        let error = listed[0].last_error.as_deref().unwrap();
        assert!(error.starts_with("storing: "), "{error}");
        state.db().break_with("UPDATE sources SET next_fetch = 0");
        let again = state.reader().due_targets(now(), 1800).unwrap();
        assert_eq!((again[0].fail_count, again[0].etag.as_deref()), (1, None));

        // Can't even record that: the scheduler is told, and holds off.
        state.db().break_with(
            "CREATE TRIGGER stuck BEFORE UPDATE ON sources
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        );
        let stats = run_due(state.clone(), 1800).await.unwrap();
        assert_eq!((stats.failed, stats.unrecorded), (1, 1));

        // Can't store an article: logged, and left to try again.
        let state = local_state(addr);
        let post = NewItem {
            guid: "p".into(),
            title: "Post".into(),
            url: Some(format!("http://{addr}/post")),
            author: None,
            summary: None,
            content: None,
            published: Some(1),
            media: None,
        };
        state.db().upsert_items(&feed, 0, &[post]).unwrap();
        state.db().break_with(
            "CREATE TRIGGER no_articles BEFORE UPDATE OF full_content ON items
             BEGIN SELECT RAISE(ABORT, 'read-only'); END;",
        );
        fetch_articles(&state, &feed).await;
        let pending = state.reader().full_text_pending(&feed, 10).unwrap();
        assert_eq!(pending.len(), 1);

        // Can't even list what to do: nothing happens.
        state.db().break_with("DROP TABLE items;");
        fetch_articles(&state, &feed).await;
        state.db().break_with("DROP TABLE subscriptions;");
        assert_eq!(run_due(state.clone(), 1800).await, None);
    }

    #[tokio::test]
    async fn one_article_task_per_feed() {
        let state = local_state("127.0.0.1:9".parse().unwrap());
        let running = || state.articles_running.lock().unwrap().len();
        // Already running for this feed: nothing new starts.
        state.articles_running.lock().unwrap().insert("f".into());
        spawn_articles(&state, "f".into());
        assert_eq!(running(), 1);
        state.articles_running.lock().unwrap().clear();

        // Shutting down (no slots left): the task ends and forgets the feed.
        state.article_slots.close();
        spawn_articles(&state, "g".into());
        for _ in 0..100 {
            if running() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the task didn't finish");
    }

    #[test]
    fn untitled_entries_fall_back() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>
              <item><guid>a</guid><title>  </title></item>
            </channel></rss>"#;
        let (_, items) = parse(rss, None).unwrap();
        assert_eq!(items[0].title, "(untitled)");
    }

    #[test]
    fn reads_podcast_media() {
        const FEED: &str = "https://pod.example/feed.xml";
        let rss = br#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"
                 xmlns:podcast="https://podcastindex.org/namespace/1.0"><channel>
              <title>Pod</title><itunes:image href="show.jpg"/>
              <podcast:medium>podcast</podcast:medium>
              <item><title>Ep</title><guid>e1</guid>
                <enclosure url="e1.mp3" type="audio/mpeg" length="5"/>
                <itunes:duration>10:00</itunes:duration></item>
              <item><title>Post</title><guid>p1</guid></item>
            </channel></rss>"#;
        let (meta, items) = parse_raw(rss, Some(FEED)).unwrap();
        assert_eq!(meta.image.as_deref(), Some("https://pod.example/show.jpg"));
        assert_eq!(meta.medium.as_deref(), Some("podcast"));
        let media = items[0].media.clone().unwrap();
        assert_eq!(media.enclosures[0].url, "https://pod.example/e1.mp3");
        assert_eq!(media.duration, Some(600));
        assert_eq!(items[1].media, None);

        // Media is part of the digest, but only when there is some: items
        // without keep the digests stored before pressbox read media.
        let post = &items[1];
        let old = db::hash_fields(&[
            Some("p1"),
            Some("Post"),
            None,
            None,
            None,
            None,
            None,
            Some(FEED),
            Some(sanitize::VERSION),
        ]);
        assert_eq!(post.digest(), old);
        let mut without = items[0].clone();
        without.media = None;
        assert_ne!(items[0].digest(), without.digest());

        // Stored and listed.
        let mut db = crate::db::Db::open_in_memory().unwrap();
        db.sync(&crate::config::Config::parse(&format!("[feeds.pod]\nurl = \"{FEED}\"")).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let state = AppState::new(db, None, 100).unwrap();
        store(&state, FEED, 0, None, items, &meta).unwrap();
        let feed = &state.reader().feeds(user).unwrap()[0];
        assert_eq!(
            (feed.image.as_deref(), feed.medium.as_deref()),
            (Some("https://pod.example/show.jpg"), Some("podcast"))
        );
        let page = state
            .reader()
            .items(user, &pressbox_api::ItemQuery::default())
            .unwrap();
        let ep = page.items.iter().find(|i| i.title == "Ep").unwrap();
        assert_eq!(ep.media.as_ref().unwrap().duration, Some(600));

        // A media change alone is stored.
        let changed = String::from_utf8_lossy(rss).replace("10:00", "11:00");
        let (meta, items) = parse_raw(changed.as_bytes(), Some(FEED)).unwrap();
        store(&state, FEED, 0, None, items, &meta).unwrap();
        let item = state.reader().item(user, ep.id).unwrap().unwrap();
        assert_eq!(item.media.unwrap().duration, Some(660));
    }

    #[test]
    fn reads_atom_enclosures_and_logos() {
        let atom = br#"<?xml version="1.0" encoding="utf-8"?>
            <feed xmlns="http://www.w3.org/2005/Atom">
              <title>Atom pod</title><id>urn:f</id><updated>2026-11-01T00:00:00Z</updated>
              <logo>/logo.png</logo>
              <entry><title>Ep</title><id>urn:e</id><updated>2026-11-01T00:00:00Z</updated>
                <link rel="enclosure" type="audio/ogg" length="7" href="/e.ogg"/></entry>
            </feed>"#;
        let (meta, items) = parse_raw(atom, Some("https://a.example/feed")).unwrap();
        assert_eq!(meta.image.as_deref(), Some("https://a.example/logo.png"));
        assert_eq!(meta.medium, None);
        let media = items[0].media.clone().unwrap();
        assert_eq!(media.enclosures[0].url, "https://a.example/e.ogg");
        assert_eq!(media.enclosures[0].mime.as_deref(), Some("audio/ogg"));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"<html>not a feed</html>", None).is_err());
    }

    #[test]
    fn extracts_articles() {
        let story = "The quick brown fox jumps over the lazy dog. ".repeat(20);
        let page = format!(
            r#"<html><head><title>Story</title></head><body>
            <nav><a href="/">Home</a> <a href="/about">About</a></nav>
            <article><h1>Story</h1><p>{story}</p>
              <p><img src="/fox.png" onerror="alert(1)"> More: {story}</p>
              <script>track()</script></article>
            <footer>Copyright</footer></body></html>"#
        );
        let article = extract(&page, "https://example.org/posts/1").unwrap();
        assert!(article.contains("quick brown fox"));
        assert!(article.contains("https://example.org/fox.png"), "{article}");
        assert!(!article.contains("onerror") && !article.contains("track()"));
        assert!(
            !article.contains("About"),
            "navigation is left out: {article}"
        );

        let stub = "<html><body><p>Please enable cookies.</p></body></html>";
        assert_eq!(extract(stub, "https://example.org/"), None);
    }
}
