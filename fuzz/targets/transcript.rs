// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! A podcast's transcript, in each of the formats a feed can say it is.

#![no_main]

use libfuzzer_sys::fuzz_target;

include!("server.rs");

const MIMES: [&str; 6] = [
    "application/json",
    "text/vtt",
    "application/x-subrip",
    "text/html",
    "text/plain",
    "application/octet-stream",
];

fuzz_target!(|input: &[u8]| {
    // The first byte picks the format: '0' is JSON, '1' WebVTT, and so on.
    let Some((format, body)) = input.split_first() else {
        return;
    };
    let mime = MIMES[usize::from(format.wrapping_sub(b'0')) % MIMES.len()];
    if let Some(transcript) = media::transcript(body, mime) {
        serde_json::to_string(&transcript).unwrap();
    }
});
