// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! What a podcast feed puts in its tags. The `feed` target mostly makes feeds
//! that don't parse, and seldom one that does with something odd in it, so
//! here the feed is always well formed and each line of the input fills in one
//! of its values.

#![no_main]

use libfuzzer_sys::fuzz_target;

include!("server.rs");

fuzz_target!(|input: &[u8]| {
    let input = String::from_utf8_lossy(input);
    let mut lines = input.lines();
    let mut next = || {
        lines
            .next()
            .unwrap_or_default()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
            // Not allowed in XML at all.
            .replace(|c: char| c.is_control() && c != '\t', "")
    };
    // feed-rs 3.0 panics on a duration whose digits don't fit a number, or
    // aren't ASCII; 3.1 doesn't. Kept from it until pressboxd has that.
    let short =
        |value: String| -> String { value.chars().filter(char::is_ascii).take(15).collect() };
    let feed = format!(
        r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:podcast="https://podcastindex.org/namespace/1.0">
<channel><title>{}</title><link>{}</link><itunes:image href="{}"/><podcast:medium>{}</podcast:medium>
<item><title>{}</title><link>{}</link><guid>{}</guid><pubDate>{}</pubDate><description>{}</description>
<enclosure url="{}" type="{}" length="{}"/>
<itunes:duration>{}</itunes:duration><itunes:season>{}</itunes:season><itunes:episode>{}</itunes:episode>
<podcast:chapters url="{}" type="application/json"/>
<podcast:transcript url="{}" type="{}" language="{}"/>
<podcast:alternateEnclosure type="{}" length="{}" bitrate="{}" height="{}" title="{}"><podcast:source uri="{}"/></podcast:alternateEnclosure>
</item></channel></rss>"#,
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        short(next()),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
    );
    read_feed(feed.as_bytes());
});
