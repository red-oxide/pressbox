# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only

# The website (site/, pressbox.red-oxide.org): a shell with only Zola, so
# building it doesn't fetch the Rust toolchain. Cloudflare Pages builds with
# the Zola its ZOLA_VERSION names; site/zola.toml's extra.zola_version records
# it, and CI fails when this Zola differs (.github/workflows/site.yml).
_: {
  perSystem =
    { pkgs, ... }:
    {
      devShells.site = pkgs.mkShell {
        packages = [
          pkgs.zola
          pkgs.just
        ];
      };
    };
}
