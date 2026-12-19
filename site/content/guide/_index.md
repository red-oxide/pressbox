+++
title = "Guide"
description = "From an empty host to reading on every client."
sort_by = "weight"
template = "guide-section.html"
page_template = "guide-page.html"
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

The guide sets the server up on NixOS, where its feeds, users and settings are
options of a module. On other systems it runs from a container image or a systemd
unit, with the same settings in a TOML file; see
[Server (other systems)](@/reference/manual.md). The clients run on Linux (through Home Manager or as plain Nix packages), iPhone and Android.

Work through the first three steps once, then set up whichever clients you use.
