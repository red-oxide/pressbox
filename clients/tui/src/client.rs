// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! Blocking HTTP client for the pressbox API, plus client configuration.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use pressbox_api::{
    ApproveRequest, Approved, Changes, ChangesQuery, Chapters, Device, ErrorResponse, Feed,
    FeedRequest, Flag, Item, ItemPage, ItemQuery, MarkRead, Me, NewFeedRequest, PairApproved,
    PairRequest, PairStart, PendingPairing, Position, Queue, QueueOrder, Transcript, Updated,
    Version,
};
use serde::Deserialize;

/// `~/.config/pressbox/client.json`, written by the Home Manager module.
/// Birdland's bar reads the same file for its feeds indicator.
#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClientConfig {
    pub server: Option<String>,
    pub token_file: Option<PathBuf>,
    /// The mpv to play podcasts with; `mpv` on the `PATH` if unset.
    pub player: Option<String>,
}

impl ClientConfig {
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("pressbox/client.json"))
    }

    /// Where `pressbox pair` saves the token when no `tokenFile` is set:
    /// `$XDG_STATE_HOME/pressbox/token`. Birdland's bar uses it too.
    pub fn default_token_path() -> Option<PathBuf> {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .map(|d| d.join("pressbox/token"))
    }

    /// Reads the config file; a missing file is an empty config.
    pub fn load(path: &std::path::Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

/// Finding a feed's address can take the server this long.
const FIND_FEEDS: Duration = Duration::from_secs(60);
/// How long one connection for events is kept. It is opened again after that,
/// in case it died without either side noticing (a suspended laptop, say).
const WATCH: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct Client {
    http: reqwest::blocking::Client,
    base: String,
    token: Option<String>,
}

impl Client {
    pub fn new(server: &str, token: Option<String>) -> Result<Self> {
        Ok(Self {
            http: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()?,
            base: server.trim_end_matches('/').to_owned(),
            token,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        let req = self.http.request(method, format!("{}{path}", self.base));
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    fn send(req: reqwest::blocking::RequestBuilder) -> Result<reqwest::blocking::Response> {
        Self::send_checked(req.send()?)
    }

    pub fn feeds(&self) -> Result<Vec<Feed>> {
        Ok(Self::send(self.request(reqwest::Method::GET, "/api/v1/feeds"))?.json()?)
    }

    pub fn items(&self, query: &ItemQuery) -> Result<ItemPage> {
        // `ItemQuery` serializes to exactly the query string the server
        // reads, unset fields left out, so new fields can't be forgotten.
        Ok(Self::send(
            self.request(reqwest::Method::GET, "/api/v1/items")
                .query(query),
        )?
        .json()?)
    }

    pub fn item(&self, id: i64) -> Result<Item> {
        Ok(
            Self::send(self.request(reqwest::Method::GET, &format!("/api/v1/items/{id}")))?
                .json()?,
        )
    }

    pub fn set_read(&self, id: i64, value: bool) -> Result<()> {
        let path = format!("/api/v1/items/{id}/read");
        Self::send(
            self.request(reqwest::Method::PUT, &path)
                .json(&Flag { value, at: None }),
        )?;
        Ok(())
    }

    pub fn set_starred(&self, id: i64, value: bool) -> Result<()> {
        let path = format!("/api/v1/items/{id}/starred");
        Self::send(
            self.request(reqwest::Method::PUT, &path)
                .json(&Flag { value, at: None }),
        )?;
        Ok(())
    }

    /// Saves where playback of an item's media stopped, in seconds.
    pub fn set_position(&self, id: i64, position: u32) -> Result<()> {
        let path = format!("/api/v1/items/{id}/position");
        Self::send(
            self.request(reqwest::Method::PUT, &path)
                .json(&Position { position, at: None }),
        )?;
        Ok(())
    }

    /// An item's chapters; none if it has no chapters file.
    pub fn chapters(&self, id: i64) -> Result<Chapters> {
        let path = format!("/api/v1/items/{id}/chapters");
        let resp = self.request(reqwest::Method::GET, &path).send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Chapters::default());
        }
        Ok(Self::send_checked(resp)?.json()?)
    }

    /// An item's transcript; `None` if it has none.
    pub fn transcript(&self, id: i64) -> Result<Option<Transcript>> {
        let path = format!("/api/v1/items/{id}/transcript");
        let resp = self.request(reqwest::Method::GET, &path).send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Self::send_checked(resp)?.json()?))
    }

    /// The Up Next queue, in order.
    pub fn queue(&self) -> Result<Vec<Item>> {
        let resp = self.request(reqwest::Method::GET, "/api/v1/queue").send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("the server has no Up Next queue; upgrade pressboxd");
        }
        Ok(Self::send_checked(resp)?.json::<Queue>()?.items)
    }

    /// Replaces the Up Next queue with `ids`, in order; returns what the
    /// server kept.
    pub fn set_queue(&self, ids: &[i64]) -> Result<Vec<Item>> {
        let resp = self
            .request(reqwest::Method::PUT, "/api/v1/queue")
            .json(&QueueOrder {
                ids: ids.to_vec(),
                at: None,
            })
            .send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("the server has no Up Next queue; upgrade pressboxd");
        }
        Ok(Self::send_checked(resp)?.json::<Queue>()?.items)
    }

    pub fn mark_feed_read(&self, feed: &str) -> Result<u32> {
        let path = format!("/api/v1/feeds/{feed}/read-all");
        let updated: Updated = Self::send(self.request(reqwest::Method::POST, &path))?.json()?;
        Ok(updated.updated)
    }

    /// Marks a list's items read (from `request.from` down, if set).
    pub fn mark_read(&self, request: &MarkRead) -> Result<u32> {
        let resp = self
            .request(reqwest::Method::POST, "/api/v1/items/read-all")
            .json(request)
            .send()?;
        // Servers without the route answer 404, or 405 (for /items/{id}).
        if matches!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
        ) {
            bail!("the server is too old to mark a list read; upgrade pressboxd");
        }
        let updated: Updated = Self::send_checked(resp)?.json()?;
        Ok(updated.updated)
    }

    /// What changed since `since`, or (without it) where to start from.
    /// `None` from a server too old to say.
    pub fn changes(&self, since: Option<&str>) -> Result<Option<Changes>> {
        let query = ChangesQuery {
            since: since.map(str::to_owned),
            limit: None,
        };
        let resp = self
            .request(reqwest::Method::GET, "/api/v1/changes")
            .query(&query)
            .send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(Self::send_checked(resp)?.json()?))
    }

    /// Calls `changed` each time the server says something did, until the
    /// connection ends or `changed` returns false. Returns whether there is
    /// any use in connecting again.
    pub fn watch(&self, mut changed: impl FnMut() -> bool) -> Result<bool> {
        let resp = self
            .request(reqwest::Method::GET, "/api/v1/events")
            .timeout(WATCH)
            .send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        // Each event has one line of data. What it says is of no use here: the
        // changes themselves are asked for.
        for line in BufReader::new(Self::send_checked(resp)?).lines() {
            if line?.starts_with("data:") && !changed() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The devices signed in: everyone's for an admin.
    pub fn devices(&self) -> Result<Vec<Device>> {
        let resp = self
            .request(reqwest::Method::GET, "/api/v1/devices")
            .send()?;
        Ok(Self::supported(resp, "list devices")?.json()?)
    }

    /// Signs a device out.
    pub fn remove_device(&self, name: &str) -> Result<()> {
        // A device's name can have anything in it.
        let mut url = reqwest::Url::parse(&format!("{}/api/v1/devices", self.base))?;
        if let Ok(mut path) = url.path_segments_mut() {
            path.push(name);
        }
        let path = url.as_str().strip_prefix(&self.base).unwrap_or_default();
        Self::send(self.request(reqwest::Method::DELETE, path))?;
        Ok(())
    }

    /// The feeds asked for and not followed yet: everyone's for an admin.
    pub fn feed_requests(&self) -> Result<Vec<FeedRequest>> {
        let resp = self
            .request(reqwest::Method::GET, "/api/v1/feed-requests")
            .send()?;
        Ok(Self::supported(resp, "ask for feeds")?.json()?)
    }

    /// Asks for the feeds at `url`, which takes a while.
    pub fn request_feed(&self, url: &str) -> Result<FeedRequest> {
        let request = self
            .request(reqwest::Method::POST, "/api/v1/feed-requests")
            .timeout(FIND_FEEDS)
            .json(&NewFeedRequest {
                url: url.to_owned(),
            });
        Ok(Self::send(request)?.json()?)
    }

    pub fn remove_feed_request(&self, id: i64) -> Result<()> {
        let path = format!("/api/v1/feed-requests/{id}");
        Self::send(self.request(reqwest::Method::DELETE, &path))?;
        Ok(())
    }

    /// As [`Self::send_checked`], for a route older servers don't have.
    fn supported(
        resp: reqwest::blocking::Response,
        what: &str,
    ) -> Result<reqwest::blocking::Response> {
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("the server is too old to {what}; upgrade pressboxd");
        }
        Self::send_checked(resp)
    }

    pub fn refresh(&self) -> Result<()> {
        Self::send(self.request(reqwest::Method::POST, "/api/v1/refresh"))?;
        Ok(())
    }

    pub fn pair_start(&self, name: &str) -> Result<PairStart> {
        let req = self
            .request(reqwest::Method::POST, "/api/v1/pair")
            .json(&PairRequest {
                name: name.to_owned(),
            });
        let resp = req.send()?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            bail!(
                "{}; an admin can add this device with `pressboxctl add-device`",
                failure(resp)
            );
        }
        Ok(Self::send_checked(resp)?.json()?)
    }

    /// `Some` once approved, `None` while still waiting.
    pub fn pair_poll(&self, poll_id: &str) -> Result<Option<PairApproved>> {
        let resp = self
            .request(reqwest::Method::GET, &format!("/api/v1/pair/{poll_id}"))
            .send()?;
        match resp.status() {
            reqwest::StatusCode::OK => Ok(Some(resp.json()?)),
            reqwest::StatusCode::ACCEPTED => Ok(None),
            reqwest::StatusCode::NOT_FOUND => bail!("the request was denied or expired"),
            _ => bail!(failure(resp)),
        }
    }

    pub fn pairings(&self) -> Result<Vec<PendingPairing>> {
        Ok(Self::send(self.request(reqwest::Method::GET, "/api/v1/pairings"))?.json()?)
    }

    /// The server's version; needs no token.
    pub fn version(&self) -> Result<Version> {
        Ok(Self::send(self.request(reqwest::Method::GET, "/api/v1/version"))?.json()?)
    }

    pub fn me(&self) -> Result<Me> {
        Ok(Self::send(self.request(reqwest::Method::GET, "/api/v1/me"))?.json()?)
    }

    /// Approves a pairing code, for `user` if given (admins only).
    pub fn approve(&self, code: &str, user: Option<String>) -> Result<Approved> {
        let code = code.trim();
        let path = format!("/api/v1/pairings/{code}/approve");
        let resp = self
            .request(reqwest::Method::POST, &path)
            .json(&ApproveRequest { user })
            .send()?;
        match resp.status() {
            reqwest::StatusCode::NOT_FOUND => bail!("no pending request with code {code}"),
            reqwest::StatusCode::FORBIDDEN => {
                bail!("only admins can approve devices for other users")
            }
            reqwest::StatusCode::BAD_REQUEST => bail!("no such user"),
            _ => Ok(Self::send_checked(resp)?.json()?),
        }
    }

    fn send_checked(resp: reqwest::blocking::Response) -> Result<reqwest::blocking::Response> {
        match resp.status() {
            s if s.is_success() => Ok(resp),
            reqwest::StatusCode::UNAUTHORIZED => bail!("the server rejected the token (401)"),
            _ => bail!(failure(resp)),
        }
    }
}

/// Why the server refused: the message it sent, or the status if it sent none
/// (a proxy's error page, say).
fn failure(resp: reqwest::blocking::Response) -> String {
    let status = resp.status();
    match resp.json::<ErrorResponse>() {
        Ok(e) if !e.error.is_empty() => e.error,
        _ => format!("server returned {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::server;

    const PAGE: &str = r#"{"items":[],"next_cursor":null}"#;

    #[test]
    fn items_send_every_query_field() {
        let (base, requests) = server(vec![(200, PAGE)]);
        let client = Client::new(&format!("{base}/"), Some("tok".into())).unwrap();
        let query = ItemQuery {
            q: Some("rust nix".into()),
            feed: Some("a".into()),
            unread: Some(true),
            limit: Some(100),
            cursor: Some("1793700000.42".into()),
            ..ItemQuery::default()
        };
        assert!(client.items(&query).unwrap().items.is_empty());
        let head = requests.recv().unwrap();
        let line = head.lines().next().unwrap();
        assert!(line.starts_with("get /api/v1/items?"), "{line}");
        for part in [
            "q=rust+nix",
            "feed=a",
            "unread=true",
            "limit=100",
            "cursor=1793700000.42",
        ] {
            assert!(line.contains(part), "{part} missing from {line}");
        }
        assert!(!line.contains("offset") && !line.contains("tag"), "{line}");
        assert!(head.contains("authorization: bearer tok"), "{head}");
    }

    #[test]
    fn errors_are_explained() {
        let (base, _requests) = server(vec![
            (401, "{}"),
            (500, "{}"),
            (202, r#"{"status":"pending"}"#),
            (404, "{}"),
            (500, "{}"),
            (404, "{}"),
            (403, "{}"),
            (200, r#"{"name":"phone","user":"chris"}"#),
        ]);
        let client = Client::new(&base, None).unwrap();
        let error = |r: Result<Vec<Feed>>| format!("{:#}", r.unwrap_err());
        assert_eq!(error(client.feeds()), "the server rejected the token (401)");
        assert!(error(client.feeds()).contains("500"));
        assert_eq!(client.pair_poll("p").unwrap(), None, "still waiting");
        assert!(format!("{:#}", client.pair_poll("p").unwrap_err()).contains("denied or expired"));
        assert!(format!("{:#}", client.pair_poll("p").unwrap_err()).contains("500"));
        assert!(
            format!("{:#}", client.approve(" K7W-4QX ", None).unwrap_err())
                .ends_with("with code K7W-4QX")
        );
        assert!(
            format!(
                "{:#}",
                client.approve("K7W-4QX", Some("anna".into())).unwrap_err()
            )
            .contains("only admins")
        );
        let approved = client.approve("K7W-4QX", None).unwrap();
        assert_eq!(
            (approved.name.as_str(), approved.user.as_str()),
            ("phone", "chris")
        );
    }

    #[test]
    fn the_servers_message_is_shown() {
        let (base, _requests) = server(vec![
            (
                403,
                r#"{"error":"only admins can list pairings; approve a device by its code"}"#,
            ),
            (502, "<html>Bad gateway</html>"),
            (500, r#"{"error":""}"#),
            (429, r#"{"error":"too many pending pairings"}"#),
            (403, r#"{"error":"pairing is turned off on this server"}"#),
            (500, r#"{"error":"internal error"}"#),
        ]);
        let client = Client::new(&base, Some("tok".into())).unwrap();
        assert_eq!(
            client.pairings().unwrap_err().to_string(),
            "only admins can list pairings; approve a device by its code"
        );
        let refresh = || client.refresh().unwrap_err().to_string();
        assert_eq!(refresh(), "server returned 502 Bad Gateway");
        assert_eq!(refresh(), "server returned 500 Internal Server Error");
        let pair = || client.pair_start("laptop").unwrap_err().to_string();
        assert_eq!(pair(), "too many pending pairings");
        assert_eq!(
            pair(),
            "pairing is turned off on this server; \
             an admin can add this device with `pressboxctl add-device`"
        );
        assert_eq!(
            client.pair_poll("p").unwrap_err().to_string(),
            "internal error"
        );
    }

    #[test]
    fn writes_use_the_right_routes() {
        let (base, requests) = server(vec![
            (204, ""),
            (204, ""),
            (200, r#"{"updated":3}"#),
            (202, ""),
            (200, r#"{"updated":2}"#),
            (404, "{}"),
        ]);
        let client = Client::new(&base, Some("tok".into())).unwrap();
        client.set_read(7, true).unwrap();
        client.set_starred(7, false).unwrap();
        assert_eq!(client.mark_feed_read("blog").unwrap(), 3);
        client.refresh().unwrap();
        let request = MarkRead {
            query: ItemQuery {
                feed: Some("blog".into()),
                ..ItemQuery::default()
            },
            from: Some(9),
            at: None,
        };
        assert_eq!(client.mark_read(&request).unwrap(), 2);
        let old = client.mark_read(&request).unwrap_err();
        assert!(format!("{old:#}").contains("too old"), "{old:#}");
        let lines: Vec<String> = requests
            .iter()
            .take(6)
            .map(|h| h.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "put /api/v1/items/7/read http/1.1",
                "put /api/v1/items/7/starred http/1.1",
                "post /api/v1/feeds/blog/read-all http/1.1",
                "post /api/v1/refresh http/1.1",
                "post /api/v1/items/read-all http/1.1",
                "post /api/v1/items/read-all http/1.1",
            ]
        );
    }

    #[test]
    fn podcast_routes() {
        let (base, requests) = server(vec![
            (204, ""),
            (200, r#"{"chapters":[{"start":0.0,"title":"Intro"}]}"#),
            (404, "{}"),
            (200, r#"{"segments":[{"start":0.0,"end":1.0,"text":"Hi"}]}"#),
            (404, "{}"),
            (502, "{}"),
        ]);
        let client = Client::new(&base, Some("tok".into())).unwrap();
        client.set_position(7, 95).unwrap();
        assert_eq!(
            client.chapters(7).unwrap().chapters[0].title.as_deref(),
            Some("Intro")
        );
        assert!(client.chapters(8).unwrap().chapters.is_empty());
        assert_eq!(
            client.transcript(7).unwrap().unwrap().segments[0].text,
            "Hi"
        );
        assert_eq!(client.transcript(8).unwrap(), None);
        assert!(format!("{:#}", client.transcript(9).unwrap_err()).contains("502"));
        let lines: Vec<String> = requests
            .iter()
            .take(6)
            .map(|h| h.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "put /api/v1/items/7/position http/1.1",
                "get /api/v1/items/7/chapters http/1.1",
                "get /api/v1/items/8/chapters http/1.1",
                "get /api/v1/items/7/transcript http/1.1",
                "get /api/v1/items/8/transcript http/1.1",
                "get /api/v1/items/9/transcript http/1.1",
            ]
        );
    }

    #[test]
    fn queue_routes() {
        let one = r#"{"items":[{"id":7,"feed_id":"a","title":"Seven","url":null,"author":null,
            "summary":null,"published":0,"read":false,"starred":false}]}"#;
        let (base, requests) = server(vec![(200, one), (200, one), (404, "{}"), (404, "{}")]);
        let client = Client::new(&base, Some("tok".into())).unwrap();
        assert_eq!(client.queue().unwrap()[0].id, 7);
        assert_eq!(client.set_queue(&[7, 8]).unwrap().len(), 1);
        // An older server.
        assert!(format!("{:#}", client.queue().unwrap_err()).contains("upgrade pressboxd"));
        assert!(format!("{:#}", client.set_queue(&[7]).unwrap_err()).contains("upgrade pressboxd"));
        let lines: Vec<String> = requests
            .iter()
            .take(4)
            .map(|h| h.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "get /api/v1/queue http/1.1",
                "put /api/v1/queue http/1.1",
                "get /api/v1/queue http/1.1",
                "put /api/v1/queue http/1.1",
            ]
        );
    }

    #[test]
    fn reads_home_manager_config() {
        let dir = std::env::temp_dir().join(format!("pressbox-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.json");
        std::fs::write(
            &path,
            r#"{"server":"https://rss.example","tokenFile":"/run/secrets/pressbox","player":"/bin/mpv"}"#,
        )
        .unwrap();
        let config = ClientConfig::load(&path).unwrap();
        assert_eq!(config.server.as_deref(), Some("https://rss.example"));
        assert_eq!(config.player.as_deref(), Some("/bin/mpv"));
        assert_eq!(
            config.token_file.as_deref(),
            Some(std::path::Path::new("/run/secrets/pressbox"))
        );
        assert_eq!(
            ClientConfig::load(&dir.join("missing.json")).unwrap(),
            ClientConfig::default()
        );
        let error = ClientConfig::load(&dir).unwrap_err();
        assert!(format!("{error:#}").starts_with("reading "), "{error:#}");
        if let Some(default) = ClientConfig::default_path() {
            assert!(default.ends_with("pressbox/client.json"));
        }
        if let Some(token) = ClientConfig::default_token_path() {
            assert!(token.ends_with("pressbox/token"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_and_feed_requests() {
        let request =
            r#"{"id":4,"user":"chris","url":"https://a.example","feeds":[],"requested":0}"#;
        let (base, requests) = server(vec![
            (
                200,
                r#"[{"name":"my phone","user":"chris","created":0,"last_seen":null}]"#,
            ),
            (204, ""),
            (404, "{}"),
            (200, &format!("[{request}]")),
            (201, request),
            (400, r#"{"error":"no feeds found there"}"#),
            (204, ""),
            (404, "{}"),
        ]);
        let client = Client::new(&base, Some("t".into())).unwrap();
        assert_eq!(client.devices().unwrap()[0].name, "my phone");
        client.remove_device("my phone/2?").unwrap();
        let old = client.devices().unwrap_err();
        assert!(old.to_string().contains("too old to list devices"), "{old}");
        assert_eq!(client.feed_requests().unwrap()[0].id, 4);
        assert_eq!(client.request_feed("a.example").unwrap().id, 4);
        let none = client.request_feed("b.example").unwrap_err();
        assert_eq!(none.to_string(), "no feeds found there");
        client.remove_feed_request(4).unwrap();
        assert!(client.feed_requests().is_err());
        let lines: Vec<String> = requests
            .iter()
            .map(|r| {
                r.lines()
                    .next()
                    .unwrap()
                    .trim_end_matches(" http/1.1")
                    .to_owned()
            })
            .collect();
        assert_eq!(lines[1], "delete /api/v1/devices/my%20phone%2f2%3f");
        assert_eq!(lines[6], "delete /api/v1/feed-requests/4");
    }

    #[test]
    fn follows_changes() {
        let (base, requests) = server(vec![
            (
                200,
                r#"{"items":[],"removed":[],"next":"n2","more":false,"reset":false}"#,
            ),
            (404, "{}"),
            (
                200,
                ": hello\n\nevent: change\ndata: {}\n\nevent: change\ndata: {}\n\n",
            ),
            (200, "event: change\ndata: {}\n\n"),
            (404, "{}"),
            (500, "{}"),
        ]);
        let client = Client::new(&base, Some("t".into())).unwrap();
        assert_eq!(client.changes(Some("n1")).unwrap().unwrap().next, "n2");
        assert!(
            requests
                .recv()
                .unwrap()
                .starts_with("get /api/v1/changes?since=n1 ")
        );
        assert_eq!(client.changes(None).unwrap(), None, "an older server");
        let mut heard = 0;
        let again = client.watch(|| {
            heard += 1;
            true
        });
        assert!(again.unwrap(), "the connection ended: worth another");
        assert_eq!(heard, 2);
        assert!(!client.watch(|| false).unwrap(), "nobody is listening");
        assert!(!client.watch(|| true).unwrap(), "an older server");
        assert!(client.watch(|| true).is_err());
    }
}
