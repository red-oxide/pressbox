// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! A whole feed, well-formed or not.

#![no_main]

use libfuzzer_sys::fuzz_target;

include!("server.rs");

fuzz_target!(|body: &[u8]| read_feed(body));
