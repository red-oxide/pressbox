+++
title = "Pair a device"
description = "Give each client its own token by approving the code it shows."
weight = 3
+++

<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

Every client has its own token, so you can sign one out without touching the
others. A client gets its token by pairing:

1. **Start pairing on the new client.** Run `pressbox pair` in the terminal
   client, or tap "Pair this device" in the iPhone or Android app, or follow the
   desktop app's first screen. It shows a code like `K7W-4QX`.

1. **Approve the code.** On the server:

   ```sh
   sudo pressboxctl approve K7W-4QX
   ```

   Add `--user anna` once there is more than one user. Or approve it from a
   client that is already paired: `pressbox approve K7W-4QX`, Approve a device
   in the apps' Settings, or the desktop app's sidebar. A device approved from a
   client goes to that client's user; admins can name another.

1. **That's it.** The client picks up its token by itself. Codes expire after ten
   minutes.

{{ <screenshot name="iphone-pairing" alt="The iPhone app showing a pairing code" caption="The iPhone app waiting for its code to be approved." phone={true} /> }}

Anyone who can reach the server can ask to pair, and the device name in a request
is whatever they typed. So approve by the code the new device shows, never by
its name. `sudo pressboxctl pairings` lists the requests waiting, and
`sudo pressboxctl deny CODE` turns one down.

## Managing devices

```sh
sudo pressboxctl devices          # every device, its user, and when it was last seen
sudo pressboxctl revoke "anna's phone"
pressbox whoami                   # which user and device this machine is
```

For something that can't pair, such as a script,
`sudo pressboxctl add-device NAME --user USER` prints a token. The Android app
can also use one ("Use a token instead").
