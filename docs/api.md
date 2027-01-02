<!--
SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
SPDX-License-Identifier: GPL-3.0-only
-->

## API

The API is versioned: everything lives under `/api/v1/`, except `/health`.
Pairing routes, `version` and `openapi.json` need no token (pairing is how a
client gets one); every other route needs `Authorization: Bearer <token>`, a
paired device's token or the static `tokenFile` token. A token belongs to one
user, and every answer is about that user's feeds and state. Timestamps are Unix
seconds.

| Method | Path | Body / query | Response |
| ------ | --------------------------------- | ---------------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| GET | `/health` | | `ok` |
| GET | `/api/v1/version` | | `{version, api}`, e.g. `{"version": "26.0.0", "api": 1}` |
| GET | `/api/v1/openapi.json` | | the OpenAPI description |
| POST | `/api/v1/pair` | `{"name": str}` | `{code, poll_id, expires_in}`; 429 when too many wait, 403 when pairing is off |
| GET | `/api/v1/pair/{poll_id}` | | 202 pending; `{token, name}` once; 404 |
| GET | `/api/v1/me` | | `{user, admin, device}` |
| DELETE | `/api/v1/me` | | 204; revokes the token sent, 400 for the static token |
| GET | `/api/v1/devices` | | `[{name, user, created, last_seen}]`; everyone's for admins |
| DELETE | `/api/v1/devices/{name}` | | 204; 404 if it isn't yours, unless admin |
| GET | `/api/v1/feeds` | | `[Feed]` |
| GET | `/api/v1/feed-requests` | | `[{id, user, url, feeds, requested}]`; everyone's for admins |
| POST | `/api/v1/feed-requests` | `{"url": str}` | 201 with the request; 400 if no feed is there, 409 if followed |
| DELETE | `/api/v1/feed-requests/{id}` | | 204; 404 if it isn't yours, unless admin |
| GET | `/api/v1/items` | `feed`, `tag`, `unread`, `starred`, `media`, `in_progress`, `q`, `limit`, `cursor` | `{items, next_cursor}` |
| GET | `/api/v1/changes` | `since`, `limit` | `{items, removed, queue?, next, more, reset}` |
| GET | `/api/v1/events` | | server-sent `change` events: `{items, queue, unread, unread_episodes}` |
| GET | `/api/v1/items/{id}` | | `Item` with `content` |
| PUT | `/api/v1/items/{id}/read` | `{"value": bool}`, optional `at` | 204 |
| PUT | `/api/v1/items/{id}/starred` | `{"value": bool}`, optional `at` | 204 |
| PUT | `/api/v1/items/{id}/position` | `{"position": seconds}`, optional `at` | 204 |
| GET | `/api/v1/items/{id}/chapters` | | `{chapters: [Chapter]}`; 404 if none; 502 if unreachable or unreadable |
| GET | `/api/v1/items/{id}/transcript` | | `{segments: [Segment]}`; 404 if none; 502 if unreachable or unreadable |
| GET | `/api/v1/images/{id}` | `size`: 200 or 600 | the artwork, a JPEG or PNG; 404 if unknown; 502 if unreachable or unreadable |
| GET | `/api/v1/queue` | | `{items}` |
| PUT | `/api/v1/queue` | `{"ids": [id]}`, optional `at` | `{items}`; 400 over 500 |
| POST | `/api/v1/feeds/{id}/read-all` | | `{"updated": n}` |
| POST | `/api/v1/items/read-all` | the list's filters, optional `from` item id and `at` | `{"updated": n}` |
| POST | `/api/v1/refresh` | | 202 |
| GET | `/api/v1/pairings` | | `[{code, name, requested}]`; 403 unless admin |
| POST | `/api/v1/pairings/{code}/approve` | optional `{"user": str}` (admins only) | `{name, user}` |
| DELETE | `/api/v1/pairings/{code}` | | 204; 403 unless admin |

[`openapi.json`](./openapi.json) describes every route, parameter and JSON shape
as OpenAPI 3.1, for generating clients or checking them against the server. The
server serves the same document at `GET /api/v1/openapi.json`. It is built from
the server's routes and the `pressbox-api` types, and a test fails when the
checked-in copy falls behind them; `just openapi` rewrites it. Errors are
`{"error": "message"}`, with a message meant for showing to the user.

Item lists come newest first. To get the next page, pass the previous page's
`next_cursor` as `cursor` with the same filters; it is absent on the last page.
A cursor is opaque, and a malformed one is a 400. The older `offset` parameter
(answered with `next_offset`) still works, but gets slower the further into a
list it goes.

`POST /api/v1/refresh` fetches every feed now, except those fetched within the
last minute (ten minutes for a feed whose last fetch failed), so asking often
doesn't hammer the feeds' servers.

A feed has `moved_to` when its server says it moved for good: the address to put
in the configuration. It is still fetched meanwhile.

`unread=false` lists only read items. `POST /api/v1/items/read-all` marks read
every item a list shows, however many pages it has: its body takes the same
filters as `GET /api/v1/items` (`feed`, `tag`, `unread`, `starred`, `q`), and
with `"from": id` only that item and the older ones after it. `updated` counts
the items that were unread.

A chapters or transcript file that can't be fetched or read is a 502, and stays
one for 15 minutes without being fetched again. Requests for the same file that
arrive together share one fetch.

`DELETE /api/v1/me` is for signing out: it revokes the device whose token it is
sent with, which then gets 401s like any revoked device. `DELETE /api/v1/devices/{name}` does the same to another device, a lost phone say: one of
the user's own, or anyone's for an admin.

Responses are compressed (gzip or brotli) when the request's `Accept-Encoding`
allows it.

`q` matches every word as a prefix, in titles and text; it may have at most 16
words and 500 characters, or the request is a 400. With `q`, `unread` is usually
left out so read items are found too. Breaking changes will go to a new version
(`/api/v2/`), served alongside `v1` for a while.

### Syncing

A client that keeps its own copy of the items asks what changed rather than
fetching its lists again:

1. `GET /api/v1/changes` without `since`, and keep the `next` it answers.
1. Fetch the lists.
1. From then on, `GET /api/v1/changes?since=<next>`, keeping the new `next` each
   time. While `more` is true, ask again right away.

`items` has every item that is new, was updated by its feed, or whose read,
starred or position changed, as it is now and as in lists (without `content`).
`removed` has the ids of items that are gone, pruned ones included; some may be
ones the client never had. `queue` is there when Up Next changed, with its item
ids in order. A client's own changes come back to it too. `limit` is how many
changes to answer with, 200 by default and at most 500. `next` is opaque.

When `reset` is true the server can't tell what changed: it has been more than 30
days, the user's feeds changed, or the database was restored from a backup. Fetch
the lists again, drop what isn't in them, and go on from `next`. Feeds, their unread
counts and their errors still come from `GET /api/v1/feeds`.

Read, starred, position and queue writes can say when the user made the change,
in `at`, and so can marking a list read (`items/read-all`), which then leaves
items marked unread since alone. One older than what the server has is ignored, though still answered as
if it was done, so a client coming back online can send everything it kept
without undoing newer changes from elsewhere. Read, starred and position each
have their own time, and on a tie the later write wins. Without `at` a change is
made now, and an `at` in the future counts as now. For the queue, `at` is when
the list was made: episodes marked read since are left out, and the answer is the
queue as it then is.

### Connections

A connection is closed after 75 seconds without a new request, when a request's
body stops arriving for a minute, and when an answer isn't read for two. Ask
again on a new one; HTTP libraries do so by themselves.

### Events

`GET /api/v1/events` stays open and says when something changes, as server-sent
events, so a client doesn't have to poll:

```
event: change
data: {"items":true,"queue":false,"unread":12,"unread_episodes":3}
```

The first comes right away. After that there is one each time something changes
for the user, with changes made close together in one. `items` means items are
new, updated or gone, or their read, starred or position changed, and `queue`
that Up Next did. `GET /api/v1/changes` says what exactly, which also covers the
time a client wasn't connected. For an unread count alone, the event is enough.

The connection ends when the server stops or the device is signed out (within a
minute). Clients connect again after a short wait. Lines starting with `:` are
only there to keep it open. A reverse proxy must not buffer it: nginx is told so
by the response, and Caddy and `tailscale serve` don't.

### Feed requests

Feeds are declared in the server's configuration, so an app can't add one, but it
can ask. `POST /api/v1/feed-requests` takes the address of a feed or of a site
that has one (`example.org` will do), looks for its feeds the way
`pressboxctl discover` does, and answers with the request: `feeds` has each one
found as `{url, title?, format}`. That can take up to 45 seconds. Only public
addresses are looked at, unless `fetchPrivateAddresses` is on.

A request goes away by itself once the user follows one of its feeds. Until then
they can take it back with `DELETE`, and an admin can turn it down the same way.
Each user can have 20 waiting (429 after that).

### Artwork

A feed's `image` and an episode's `media.image` are where their podcast hosts
them, often several megabytes each. Beside each is an `image_id`, for
`GET /api/v1/images/{id}`, which answers with the same artwork scaled down to at
most 600 pixels, or 200 with `size=200`. The server fetches it once and keeps it
for a month, so clients neither download the originals nor contact their hosts.
It needs the token like any other route, and has an `ETag`.

It reads GIF, JPEG, PNG and WebP. For anything else, or when the host can't be
reached, it is a 502, and a client can fall back to the original URL.

### Podcasts

An item with audio or video has `media`: its `enclosures` (the feed's own
`<enclosure>` first, then any Podcasting 2.0 `podcast:alternateEnclosure`s,
which is where video and other bitrates come from), and, when the feed says,
`duration` (seconds), `image`, `season`, `episode`, `chapters` and
`transcripts`. RSS `<enclosure>`, Atom `rel="enclosure"` links and JSON Feed
attachments all count. Every URL is absolute `http(s)`. A feed has `image` (its
artwork) and `medium` (`podcast:medium`) when it says, and always `episodes` and
`unread_episodes`: how many of its `total` and `unread` items have media, so
clients can tell podcasts from news.

`position` is where this user stopped playing, in seconds; it is left out
when 0. Clients save it with `PUT /api/v1/items/{id}/position` every so often
while playing and when pausing or stopping. When an episode is finished, clients
mark it read and set its position to 0.
`in_progress=true` lists unread items with a saved position (started, not
finished); `media=true` lists only items with media, and `media=false` only
items without.

Each user has an Up Next queue: `GET /api/v1/queue` lists the episodes to play
next, in order, as list items (without `content`). `PUT /api/v1/queue` replaces
it with `ids` in the order given, so clients add, remove and reorder by sending
the list they want, and answers with the new queue. Items the user can't see,
items without media and repeats are left out, and it holds at most 500. Marking
an item read takes it out, so finishing an episode on any client leaves Up Next
everywhere. When an episode ends, clients start the first episode in the queue.
Queued episodes are kept when a feed's old items are pruned.

`chapters` and `transcript` read the episode's chapters file and its best
transcript (one in the show's language before a translation, then JSON, WebVTT,
SRT, HTML and plain text) so clients don't have to: chapters come as
`{start, end?, title?, image?, url?, hidden?}` sorted by `start` (`hidden`
chapters only change the artwork), and transcripts as
`{start, end, speaker?, text}` segments, with runs of very short cues joined
into sentences. Files are fetched once and kept for a week.
