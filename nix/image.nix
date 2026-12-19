# SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
# SPDX-License-Identifier: GPL-3.0-only

# The server as an OCI image, ghcr.io/red-oxide/pressbox. `nix build .#image`
# makes a script that writes the image to stdout: `./result | podman load`.
# .github/workflows/image.yml tests it and publishes it on release tags.
{ self, ... }:
{
  perSystem =
    {
      pkgs,
      lib,
      config,
      ...
    }:
    let
      inherit (config.packages) pressboxd;

      id = "8470";
      state = "/var/lib/pressbox";

      # The commit's date, "20261219111500" as "2026-12-19T11:15:00Z".
      created =
        let
          part = from: n: lib.substring from n self.lastModifiedDate;
        in
        "${part 0 4}-${part 4 2}-${part 6 2}T${part 8 2}:${part 10 2}:${part 12 2}Z";

      users = pkgs.writeTextDir "etc/passwd" ''
        root:x:0:0:root:/root:/noshell
        pressbox:x:${id}:${id}:pressbox:${state}:/noshell
      '';
      groups = pkgs.writeTextDir "etc/group" ''
        root:x:0:
        pressbox:x:${id}:
      '';
    in
    {
      packages = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        image = pkgs.dockerTools.streamLayeredImage {
          name = "ghcr.io/red-oxide/pressbox";
          tag = pressboxd.version;
          inherit created;

          contents = [
            pressboxd
            users
            groups
          ];

          # A new named volume takes its owner and mode from here. /tmp is for
          # SQLite's temporary files.
          fakeRootCommands = ''
            mkdir -p .${state} ./etc/pressbox ./tmp
            chown ${id}:${id} .${state}
            chmod 0700 .${state}
            chmod 1777 ./tmp
          '';

          config = {
            Entrypoint = [ "/bin/pressboxd" ];
            User = "${id}:${id}";
            # Relative paths in pressbox.toml (database and backups, by
            # default) are in the volume, and so is pressboxctl's socket.
            WorkingDir = state;
            Env = [
              "PATH=/bin"
              "PRESSBOX_CONFIG=/etc/pressbox/pressbox.toml"
              "PRESSBOX_CONTROL_SOCKET=${state}/pressbox.sock"
              "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
              "TZDIR=${pkgs.tzdata}/share/zoneinfo"
            ];
            ExposedPorts."8470/tcp" = { };
            Volumes.${state} = { };
            # Docker's format only: the OCI one has no health checks, so
            # contrib/ and the docs set the same one.
            Healthcheck = {
              Test = [
                "CMD"
                "pressboxctl"
                "status"
              ];
              Interval = 30 * 1000000000;
            };
            Labels = {
              "org.opencontainers.image.title" = "pressbox";
              "org.opencontainers.image.description" = pressboxd.meta.description;
              "org.opencontainers.image.url" = "https://pressbox.red-oxide.org";
              "org.opencontainers.image.source" = "https://github.com/red-oxide/pressbox";
              "org.opencontainers.image.version" = pressboxd.version;
              "org.opencontainers.image.licenses" = pressboxd.meta.license.spdxId;
            };
          };
        };
      };
    };
}
