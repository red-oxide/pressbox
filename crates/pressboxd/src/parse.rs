// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Turning a feed's RSS, Atom or JSON into items.
//!
//! Feeds come from servers pressbox doesn't control, so nothing here may
//! panic or run away, whatever they send. `fuzz/` builds this file, `media`
//! and `sanitize` by themselves to check that, so they use nothing else of
//! pressboxd.

use anyhow::Result;
use pressbox_api::Media;

use crate::{media, sanitize};

/// An entry parsed (and sanitized) from a feed, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewItem {
    pub guid: String,
    pub title: String,
    pub url: Option<String>,
    pub author: Option<String>,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub published: Option<i64>,
    pub media: Option<Media>,
}

/// What a feed says about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub site_url: Option<String>,
    /// The feed's artwork and `podcast:medium`.
    pub image: Option<String>,
    pub medium: Option<String>,
    /// The WebSub hub that says when the feed changes, and what the feed calls
    /// itself there.
    pub hub: Option<String>,
    pub topic: Option<String>,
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
    pub media: Option<Media>,
}

impl RawItem {
    /// Identifies the entry's text as sent: equal digests mean sanitizing
    /// would give what is already stored.
    pub fn digest(&self) -> String {
        let published = self.published.map(|p| p.to_string());
        let media = media_json(self.media.as_ref());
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
        hash_fields(&fields)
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
pub fn parse(body: &[u8], uri: Option<&str>) -> Result<(ParsedFeed, Vec<NewItem>)> {
    let (result, items) = parse_raw(body, uri)?;
    Ok((result, items.into_iter().map(RawItem::sanitize).collect()))
}

/// Parses RSS, Atom or JSON Feed into feed metadata and unsanitized items.
pub fn parse_raw(body: &[u8], uri: Option<&str>) -> Result<(ParsedFeed, Vec<RawItem>)> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(uri)
        .id_generator(|links, title, uri| {
            // With neither a link nor a title to make one from, feed-rs's
            // would be random: a new item on every fetch. See `RawItem::guid`
            // below for those.
            if links.is_empty() && (title.is_none() || uri.is_none()) {
                String::new()
            } else {
                feed_rs::parser::generate_id(links, title, uri)
            }
        })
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
            let mut item = RawItem {
                media,
                base: sanitize::base_url(url.as_deref(), feed_url),
                guid: e.id,
                title_markup: e.title.as_ref().map_or(plain, |t| markup(feed_type, t)),
                title: e.title.map(|t| t.content),
                author: e.authors.into_iter().find_map(|p| p.name),
                summary: e.summary.map(|s| s.content),
                content: e.content.and_then(|c| c.body),
                published: e.published.or(e.updated).map(|d| d.timestamp().as_second()),
                url,
            };
            if item.guid.is_empty() {
                // What it says is all there is to know it by.
                item.guid = item.digest();
            }
            item
        })
        .collect();
    let image = image.or_else(|| {
        let logo = feed.logo.or(feed.icon)?;
        media::http_url(&logo.uri, feed_url)
    });
    let link = |rel: &str| {
        let mut links = feed.links.iter();
        let link = links.find(|l| l.rel.as_deref() == Some(rel))?;
        media::http_url(&link.href, feed_url)
    };
    let parsed = ParsedFeed {
        title: feed
            .title
            .map(|t| sanitize::title(&t.content, markup(feed_type, &t))),
        site_url: alternate(&feed.links).and_then(|l| media::http_url(&l.href, feed_url)),
        image,
        medium,
        hub: link("hub"),
        topic: link("self"),
    };
    Ok((parsed, items))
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

/// How an item's media is stored: the API's JSON.
pub fn media_json(media: Option<&Media>) -> Option<String> {
    // Serializing plain structs of strings and numbers can't fail.
    media.map(|m| serde_json::to_string(m).unwrap_or_default())
}

/// A short hex digest of a list of optional fields.
pub fn hash_fields(parts: &[Option<&str>]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        // A marker per field keeps ("ab", None) and ("a", "b") apart.
        match part {
            Some(text) => {
                hasher.update([1]);
                hasher.update(text.len().to_le_bytes());
                hasher.update(text.as_bytes());
            }
            None => hasher.update([0]),
        }
    }
    hex(&hasher.finalize()[..16])
}

/// Lowercase hex of some bytes.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    s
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
        assert_eq!(meta.topic.as_deref(), Some("https://example.com/atom.xml"));
        assert_eq!(meta.hub, None);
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
    fn untitled_entries_fall_back() {
        let rss = br#"<?xml version="1.0"?><rss version="2.0"><channel><title>T</title>
              <item><guid>a</guid><title>  </title></item>
            </channel></rss>"#;
        let (_, items) = parse(rss, None).unwrap();
        assert_eq!(items[0].title, "(untitled)");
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
    fn items_without_an_id_keep_the_one_they_get() {
        let rss = br#"<rss version="2.0"><channel><title>T</title>
            <item><description>just text</description></item>
            <item><description>other text</description></item>
            <item><title>titled</title></item>
            <item><link>https://example.com/1</link></item></channel></rss>"#;
        let guids = |uri| -> Vec<String> {
            let (_, items) = parse(rss, uri).unwrap();
            items.into_iter().map(|i| i.guid).collect()
        };
        for uri in [Some("https://example.com/feed"), None] {
            let first = guids(uri);
            assert_eq!(first, guids(uri), "the same on every fetch");
            let distinct: std::collections::HashSet<_> = first.iter().collect();
            assert_eq!(distinct.len(), 4);
        }
    }

    /// Found by fuzzing: feed-rs before 3.1 panicked on each of these.
    #[test]
    fn absurd_durations_dont_lose_the_feed() {
        for duration in [
            "99999999999999999999999",
            "99999999999999999999:00:00",
            "5124095576030432:00:00",
            "\u{663}\u{664}",
        ] {
            let rss = format!(
                r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
                <channel><title>T</title><item><title>one</title><guid>1</guid>
                <enclosure url="https://example.com/1.mp3" type="audio/mpeg"/>
                <itunes:duration>{duration}</itunes:duration></item></channel></rss>"#
            );
            let (_, items) = parse(rss.as_bytes(), None).unwrap();
            assert_eq!(items[0].title, "one", "{duration}");
            assert_eq!(items[0].media.as_ref().unwrap().duration, None);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"<html>not a feed</html>", None).is_err());
    }
}
