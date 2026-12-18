# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only

# Languages devfmt formats beyond its defaults (Nix, shell, just, TOML,
# Markdown, JSON, YAML).
_: {
  perSystem.treefmt.devfmt = {
    rust.enable = true;
    # The website's Zola templates and stylesheet (site/).
    css.enable = true;
    html.enable = true;
    # demo/demo.py.
    python.enable = true;
  };
}
