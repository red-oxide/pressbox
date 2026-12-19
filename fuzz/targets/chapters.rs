// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! A podcast's chapters file.

#![no_main]

use libfuzzer_sys::fuzz_target;

include!("server.rs");

fuzz_target!(|body: &[u8]| {
    if let Some(chapters) = media::chapters(body, "https://example.com/chapters.json") {
        assert!(chapters.chapters.is_sorted_by(|a, b| a.start <= b.start));
        serde_json::to_string(&chapters).unwrap();
    }
});
