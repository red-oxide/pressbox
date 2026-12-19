// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

// pressboxd is a program, not a library, so the files under test are built
// into each target from where they are. Included, rather than a module, so
// `crate::media` in them means the same as it does in pressboxd. No target
// uses everything in them.

#[allow(dead_code)]
#[path = "../../crates/pressboxd/src/media.rs"]
mod media;
#[allow(dead_code)]
#[path = "../../crates/pressboxd/src/parse.rs"]
mod parse;
#[allow(dead_code)]
#[path = "../../crates/pressboxd/src/sanitize.rs"]
mod sanitize;

/// Takes a feed, as it arrives from its server, all the way to what is stored.
#[allow(dead_code)]
fn read_feed(body: &[u8]) {
    let Ok((_, items)) = parse::parse_raw(body, Some("https://example.com/feed")) else {
        return;
    };
    for item in items {
        item.digest();
        let item = item.sanitize();
        // Clients hand these to a browser.
        if let Some(url) = &item.url {
            assert!(url.starts_with("http://") || url.starts_with("https://"));
        }
        for html in [&item.summary, &item.content].into_iter().flatten() {
            // `<` in text is escaped, so this could only be a tag.
            assert!(!html.to_ascii_lowercase().contains("<script"));
            sanitize::text(html);
        }
    }
}
