+++
title = "Install the server"
description = "Add the flake, enable the NixOS module, and make it reachable over HTTPS."
weight = 1
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

pressbox's server, `pressboxd`, is installed with its NixOS module. You need a
NixOS host with flakes enabled that your devices can reach: a home server, a
VPS, or a machine on your tailnet.

## Add the flake

Add pressbox to your system flake's inputs:

```nix
{
  inputs.pressbox.url = "github:red-oxide/pressbox";
}
```

pressbox pins its own inputs with [tack](https://github.com/manic-systems/tack)
rather than flake inputs, so there is nothing to `follows`. It builds with its
own nixpkgs, which is what the red-oxide Cachix cache has builds for. To use the
cache instead of building from source, add it to your system:

```nix
{
  nix.settings = {
    extra-substituters = [ "https://red-oxide.cachix.org" ];
    extra-trusted-public-keys = [
      "red-oxide.cachix.org-1:kX7CnXH4XIGlSiCojVBNK3zcka8p2po2PnfNToDYauI="
    ];
  };
}
```

## Enable the module

Import `inputs.pressbox.nixosModules.default` in the host's configuration and
turn the service on with a feed or two to start with:

```nix
{ inputs, ... }:
{
  imports = [ inputs.pressbox.nixosModules.default ];

  services.pressbox = {
    enable = true;
    feeds = {
      lwn = "https://lwn.net/headlines/rss";
      nixos = "https://nixos.org/blog/announcements-rss.xml";
    };
  };
}
```

Run `nixos-rebuild switch`. The generated configuration is checked at build
time, so a mistake in it fails the rebuild rather than the service. Then check
that it is running:

```sh
systemctl status pressbox    # e.g. "2 feeds, 1 user, 14 new at 14:30"
sudo pressboxctl status
```

The server listens on `127.0.0.1:8470`, and keeps its data in
`/var/lib/private/pressbox`, with a daily backup.

## Make it reachable

Clients need to reach the server, and the iPhone app needs HTTPS: iOS only allows
plain HTTP to addresses on the local network. The Android app allows HTTP but
warns about it outside the local network or a tailnet.

### With Tailscale

If the server is on your tailnet, `tailscale serve` gives it an HTTPS address
with a certificate, without opening any ports:

```sh
sudo tailscale serve --bg 8470
```

The server is then at `https://<host>.<tailnet>.ts.net`. Requests now arrive
from Tailscale on the same machine, so tell pressbox to use the address Tailscale
passes on:

```nix
{
  services.pressbox.behindProxy = true;
}
```

### With a reverse proxy

Any reverse proxy with a certificate works. With Caddy, which gets one from
Let's Encrypt by itself:

```nix
{
  services.caddy = {
    enable = true;
    virtualHosts."pressbox.example.org".extraConfig = ''
      reverse_proxy 127.0.0.1:8470
    '';
  };
  networking.firewall.allowedTCPPorts = [ 80 443 ];

  services.pressbox.behindProxy = true;
}
```

`behindProxy` makes pressbox count the address in `X-Forwarded-For` when it
limits pairing requests. Leave it off when clients connect directly, since they
could then send any address they like.

### Directly

On a trusted local network you can also listen on every interface and open the
port:

```nix
{
  services.pressbox = {
    address = "0.0.0.0";
    openFirewall = true;
  };
}
```

Clients then use `http://<host>:8470`, which works for the terminal, desktop and
Android clients but not the iPhone app unless the address is on the local
network.

Whichever you choose, `curl https://<your server>/health` should answer `ok`.
