// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Finding the feeds a web page or site offers, for `pressboxctl discover`
//! and for feed requests. Both programs build this file, and each fetches its
//! own way: whoever runs `pressboxctl` may look anywhere, but a request comes
//! from any user, so pressboxd only looks at public addresses.

use pressbox_api::FoundFeed;

/// Where sites commonly put a feed without announcing it.
const COMMON_FEED_PATHS: &[&str] = &[
    "/feed",
    "/feed.xml",
    "/rss",
    "/rss.xml",
    "/atom.xml",
    "/index.xml",
    "/feed.json",
];

/// The feeds at `url`: itself, if it is one, or else those its page announces,
/// or else any at the usual places. `get` fetches a URL, and answers with where
/// that ended up and what was there. Fails if `url` can't be fetched.
pub async fn discover<F, E>(url: String, get: impl Fn(String) -> F) -> Result<Vec<FoundFeed>, E>
where
    F: Future<Output = Result<(String, Vec<u8>), E>>,
{
    let (page_url, body) = get(url).await?;
    if let Some(feed) = as_feed(&page_url, &body) {
        return Ok(vec![feed]);
    }
    let mut candidates = feed_links(&String::from_utf8_lossy(&body), &page_url);
    if candidates.is_empty() {
        let base = url::Url::parse(&page_url).ok();
        candidates = COMMON_FEED_PATHS
            .iter()
            .filter_map(|p| base.as_ref()?.join(p).ok().map(String::from))
            .collect();
    }
    let mut found: Vec<FoundFeed> = Vec::new();
    for candidate in candidates.into_iter().take(MAX_CANDIDATES) {
        let Ok((final_url, body)) = get(candidate).await else {
            continue;
        };
        if let Some(feed) = as_feed(&final_url, &body)
            && !found.iter().any(|f| f.url == feed.url)
        {
            found.push(feed);
        }
    }
    Ok(found)
}

/// The most links looked at on one page.
const MAX_CANDIDATES: usize = 10;

/// The body as a feed, if it parses as one.
pub fn as_feed(url: &str, body: &[u8]) -> Option<FoundFeed> {
    let feed = feed_rs::parser::parse(body).ok()?;
    let format = match feed.feed_type {
        feed_rs::model::FeedType::Atom => "Atom",
        feed_rs::model::FeedType::JSON => "JSON Feed",
        _ => "RSS",
    };
    Some(FoundFeed {
        url: url.to_owned(),
        title: feed
            .title
            .map(|t| t.content.trim().to_owned())
            .filter(|t| !t.is_empty()),
        format: format.to_owned(),
    })
}

/// Feed URLs a page announces with `<link rel="alternate" type="…">`,
/// resolved against the page's URL.
fn feed_links(html: &str, page_url: &str) -> Vec<String> {
    const FEED_TYPES: &[&str] = &[
        "application/rss+xml",
        "application/atom+xml",
        "application/feed+json",
        "application/json",
        "application/rdf+xml",
    ];
    let Ok(page) = url::Url::parse(page_url) else {
        return Vec::new();
    };
    let doc = dom_query::Document::from(html);
    let base = doc
        .select("base[href]")
        .attr("href")
        .and_then(|b| page.join(&b).ok())
        .unwrap_or(page);
    let mut links = Vec::new();
    for link in doc.select("link[href]").iter() {
        let rel = link.attr("rel").unwrap_or_default().to_ascii_lowercase();
        let kind = link.attr("type").unwrap_or_default().to_ascii_lowercase();
        if !rel.split_whitespace().any(|r| r == "alternate") || !FEED_TYPES.contains(&kind.trim()) {
            continue;
        }
        if let Some(url) = link
            .attr("href")
            .and_then(|h| base.join(h.trim()).ok())
            .map(String::from)
            && !links.contains(&url)
        {
            links.push(url);
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_announced_feeds() {
        let html = r#"<html><head>
            <link rel="stylesheet" href="/style.css">
            <link rel="alternate" type="application/rss+xml" title="Posts" href="/posts.rss">
            <link rel="Alternate" type="application/atom+xml" href="https://cdn.example.org/atom.xml">
            <link rel="alternate" type="text/html" hreflang="de" href="/de/">
            <link rel="alternate" type="application/feed+json" href="feed.json">
            <link rel="alternate" type="application/rss+xml" href="/posts.rss">
            </head><body><a href="/other.rss">not announced</a></body></html>"#;
        assert_eq!(
            feed_links(html, "https://example.org/blog/post"),
            [
                "https://example.org/posts.rss",
                "https://cdn.example.org/atom.xml",
                "https://example.org/blog/feed.json",
            ]
        );
        let with_base = r#"<base href="https://other.example/x/"><link rel="alternate" type="application/rss+xml" href="rss">"#;
        assert_eq!(
            feed_links(with_base, "https://example.org/"),
            ["https://other.example/x/rss"]
        );
        assert!(feed_links("<link>", "not a url").is_empty());
    }
}
