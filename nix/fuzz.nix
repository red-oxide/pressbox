# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only

# The shell `just fuzz` runs in: the toolchain pressboxd is built with and
# cargo-fuzz, without everything the default shell has for the clients.
_: {
  perSystem =
    { pkgs, rustToolchain, ... }:
    {
      devShells.fuzz = pkgs.mkShell {
        packages = [
          rustToolchain
          pkgs.cargo-fuzz
          pkgs.just
        ];
      };
    };
}
