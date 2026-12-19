// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! SQLite storage for users, feeds, items, read state and paired devices.
//!
//! Each feed URL is a *source*, fetched once however many users follow it.
//! A user's feeds are *subscriptions* to sources (with their own id, title
//! and tags), and read/starred flags live in `item_state`, per user.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

use anyhow::{Context, Result, bail};
use pressbox_api::{
    ChangeEvent, Changes, Device, Feed, FeedRequest, FoundFeed, Item, ItemPage, ItemQuery, Media,
    MovedFeed, UserInfo,
};
use rusqlite::{Connection, OptionalExtension, ToSql, params, params_from_iter};

use crate::{
    config::Config,
    images,
    parse::{NewItem, hash_fields, media_json},
    sanitize,
};

pub const DEFAULT_LIMIT: u32 = 50;
pub const MAX_LIMIT: u32 = 500;
/// Changes per answer of `changes`, unless asked for more or fewer.
const DEFAULT_CHANGES: u32 = 200;

/// Schema changes, applied in order. `PRAGMA user_version` records how many
/// have run. Never edit one that has shipped; append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: the original schema.
    r"
    CREATE TABLE IF NOT EXISTS feeds (
        id               TEXT PRIMARY KEY,
        url              TEXT NOT NULL,
        configured_title TEXT,
        title            TEXT,
        site_url         TEXT,
        tags             TEXT NOT NULL DEFAULT '[]',
        etag             TEXT,
        last_modified    TEXT,
        last_fetched     INTEGER,
        last_error       TEXT
    );
    CREATE TABLE IF NOT EXISTS items (
        id         INTEGER PRIMARY KEY,
        feed_id    TEXT NOT NULL REFERENCES feeds(id) ON DELETE CASCADE,
        guid       TEXT NOT NULL,
        title      TEXT NOT NULL,
        url        TEXT,
        author     TEXT,
        summary    TEXT,
        content    TEXT,
        published  INTEGER NOT NULL,
        read       INTEGER NOT NULL DEFAULT 0,
        starred    INTEGER NOT NULL DEFAULT 0,
        UNIQUE (feed_id, guid)
    );
    CREATE INDEX IF NOT EXISTS items_by_date ON items (published DESC, id DESC);
    CREATE INDEX IF NOT EXISTS items_by_feed ON items (feed_id, published DESC, id DESC);
    ",
    // 2: archived feeds, per-feed scheduling, devices, full-text search.
    // Existing items are cleaned and indexed by `reindex_all` afterwards.
    r"
    ALTER TABLE feeds ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE feeds ADD COLUMN refresh_interval INTEGER;
    ALTER TABLE feeds ADD COLUMN next_fetch INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE feeds ADD COLUMN fail_count INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE devices (
        id         INTEGER PRIMARY KEY,
        name       TEXT NOT NULL UNIQUE,
        token_hash TEXT NOT NULL UNIQUE,
        created    INTEGER NOT NULL,
        last_seen  INTEGER
    );
    CREATE VIRTUAL TABLE items_fts USING fts5(title, body, tokenize = 'unicode61 remove_diacritics 2');
    CREATE TRIGGER items_fts_delete AFTER DELETE ON items BEGIN
        DELETE FROM items_fts WHERE rowid = old.id;
    END;
    ",
    // 3: multiple users. Items are stored once per feed URL (`sources`);
    // users subscribe to sources, and read/starred state is per user. The
    // existing data goes to user 1, a placeholder `sync` renames to the
    // first configured user. Runs with foreign keys off.
    r"
    CREATE TABLE users (
        id    INTEGER PRIMARY KEY,
        name  TEXT NOT NULL UNIQUE,
        admin INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO users (id, name, admin) VALUES (1, '', 1);

    CREATE TABLE sources (
        url           TEXT PRIMARY KEY,
        title         TEXT,
        site_url      TEXT,
        etag          TEXT,
        last_modified TEXT,
        last_fetched  INTEGER,
        last_error    TEXT,
        next_fetch    INTEGER NOT NULL DEFAULT 0,
        fail_count    INTEGER NOT NULL DEFAULT 0
    );
    INSERT OR IGNORE INTO sources
        (url, title, site_url, etag, last_modified, last_fetched, last_error, next_fetch, fail_count)
        SELECT url, title, site_url, etag, last_modified, last_fetched, last_error, next_fetch, fail_count
        FROM feeds;

    CREATE TABLE subscriptions (
        user_id          INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        feed_id          TEXT NOT NULL,
        source           TEXT NOT NULL REFERENCES sources(url) ON DELETE CASCADE,
        title            TEXT,
        tags             TEXT NOT NULL DEFAULT '[]',
        refresh_interval INTEGER,
        archived         INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (user_id, feed_id)
    );
    CREATE INDEX subscriptions_by_source ON subscriptions (source, archived);
    INSERT INTO subscriptions (user_id, feed_id, source, title, tags, refresh_interval, archived)
        SELECT 1, id, url, configured_title, tags, refresh_interval, archived FROM feeds;

    CREATE TABLE items_new (
        id        INTEGER PRIMARY KEY,
        source    TEXT NOT NULL REFERENCES sources(url) ON DELETE CASCADE,
        guid      TEXT NOT NULL,
        title     TEXT NOT NULL,
        url       TEXT,
        author    TEXT,
        summary   TEXT,
        content   TEXT,
        published INTEGER NOT NULL,
        UNIQUE (source, guid)
    );
    INSERT OR IGNORE INTO items_new (id, source, guid, title, url, author, summary, content, published)
        SELECT i.id, f.url, i.guid, i.title, i.url, i.author, i.summary, i.content, i.published
        FROM items i JOIN feeds f ON f.id = i.feed_id;

    CREATE TABLE item_state (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
        read    INTEGER NOT NULL DEFAULT 0,
        starred INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (user_id, item_id)
    ) WITHOUT ROWID;
    INSERT INTO item_state (user_id, item_id, read, starred)
        SELECT 1, id, read, starred FROM items
        WHERE (read = 1 OR starred = 1) AND id IN (SELECT id FROM items_new);
    CREATE INDEX item_state_by_item ON item_state (item_id, starred);

    DROP TRIGGER items_fts_delete;
    DROP TABLE items;
    ALTER TABLE items_new RENAME TO items;
    CREATE INDEX items_by_date ON items (published DESC, id DESC);
    CREATE INDEX items_by_source ON items (source, published DESC, id DESC);
    CREATE TRIGGER items_fts_delete AFTER DELETE ON items BEGIN
        DELETE FROM items_fts WHERE rowid = old.id;
    END;
    DELETE FROM items_fts WHERE rowid NOT IN (SELECT id FROM items);

    ALTER TABLE devices ADD COLUMN user_id INTEGER NOT NULL DEFAULT 1 REFERENCES users(id) ON DELETE CASCADE;
    DROP TABLE feeds;
    ",
    // 4: faster Starred lists, and a digest of each item's text in a
    // covering index, so a re-fetch can tell unchanged items without reading
    // their (large) rows. `rebuild_search` then fills the digests and
    // rebuilds the search index smaller (content only, not content + summary).
    r"
    CREATE INDEX item_state_starred ON item_state (user_id, starred);
    ALTER TABLE items ADD COLUMN digest TEXT NOT NULL DEFAULT '';
    CREATE INDEX items_lookup ON items (source, guid, digest, published);
    ",
    // 5: full articles. A subscription can ask for each item's page to be
    // fetched and its main content extracted into `full_content` (NULL: not
    // tried yet, '': tried and failed), kept apart from the feed's content
    // so re-fetching the feed doesn't overwrite it.
    r"
    ALTER TABLE subscriptions ADD COLUMN full_text INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE items ADD COLUMN full_content TEXT;
    ",
    // 6: a digest of each item as the feed sent it, before sanitizing, so a
    // re-fetch can skip sanitizing entries it has already stored. It joins
    // the covering lookup index; '' (older rows) never matches, so those are
    // sanitized once more and then get one.
    r"
    ALTER TABLE items ADD COLUMN source_digest TEXT NOT NULL DEFAULT '';
    DROP INDEX items_lookup;
    CREATE INDEX items_lookup ON items (source, guid, digest, published, source_digest);
    ",
    // 7: podcasts. An item's audio/video and what describes it, as the API's
    // `Media` in JSON (NULL: none); a feed's artwork and `podcast:medium`;
    // each user's playback position (seconds; 0: none) beside their flags;
    // and chapters and transcripts read from their files, by URL, as the
    // API's JSON, so they are fetched once rather than per request.
    r"
    ALTER TABLE items ADD COLUMN media TEXT;
    ALTER TABLE sources ADD COLUMN image TEXT;
    ALTER TABLE sources ADD COLUMN medium TEXT;
    ALTER TABLE item_state ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
    CREATE INDEX item_state_in_progress ON item_state (user_id, position) WHERE position > 0;
    CREATE TABLE media_files (
        url     TEXT PRIMARY KEY,
        json    TEXT NOT NULL,
        fetched INTEGER NOT NULL
    );
    ",
    // 8: fetch every feed in full once, and soon. Items stored before 7 have
    // no media, and a feed only gets read again when it changes: most
    // podcast hosts answer the cached ETag with 304, which would leave
    // existing episodes without their audio until the next one comes out.
    r"
    UPDATE sources SET etag = NULL, last_modified = NULL, next_fetch = 0;
    ",
    // 9: each user's Up Next queue of episodes, in `rank` order. Entries go
    // with their item or user.
    r"
    CREATE TABLE queue (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
        rank    INTEGER NOT NULL,
        PRIMARY KEY (user_id, item_id)
    ) WITHOUT ROWID;
    CREATE INDEX queue_by_item ON queue (item_id);
    ",
    // 10: fetch feeds with no artwork in full once. A 304 used to clear a
    // feed's artwork and medium, so feeds that answer their ETag lost them
    // after the first unchanged fetch.
    r"
    UPDATE sources SET etag = NULL, last_modified = NULL, next_fetch = 0
    WHERE image IS NULL;
    ",
    // 11: try articles that failed once more. Under the NixOS module's
    // sandbox, listing the machine's own addresses failed (no netlink), so
    // every article fetched from a public address was refused and stored
    // as failed, never to be tried again.
    r"
    UPDATE items SET full_content = NULL WHERE full_content = '';
    ",
    // 12: syncing. When each part of a user's state was last changed, so an
    // older change arriving late (from a client that was offline) is told
    // from a newer one; 0: before this was kept. And `changes`, what
    // `GET /api/v1/changes` reads: one row for each item that changed, for
    // everyone (user 0: stored, updated or deleted) or for one user (read,
    // starred, position), under the number of its latest change. A deleted
    // item leaves a `gone` row for a while. Item 0 stands for the user's
    // queue. Triggers keep it, so no write can forget to. They delete and
    // insert rather than replace, since a statement's own `OR IGNORE` would
    // override an `OR REPLACE` in a trigger. `changes_from` is the oldest
    // change a user can still catch up from.
    r"
    ALTER TABLE item_state ADD COLUMN read_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE item_state ADD COLUMN starred_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE item_state ADD COLUMN position_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE users ADD COLUMN queue_at INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE users ADD COLUMN changes_from INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE changes (
        seq     INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        item_id INTEGER NOT NULL,
        at      INTEGER NOT NULL DEFAULT (unixepoch()),
        gone    INTEGER NOT NULL DEFAULT 0
    );
    CREATE UNIQUE INDEX changes_by_item ON changes (item_id, user_id);
    CREATE INDEX changes_gone ON changes (at) WHERE gone = 1;

    CREATE TRIGGER item_added AFTER INSERT ON items BEGIN
        DELETE FROM changes WHERE item_id = new.id;
        INSERT INTO changes (user_id, item_id) VALUES (0, new.id);
    END;
    CREATE TRIGGER item_updated AFTER UPDATE OF
        title, url, author, summary, content, published, media, full_content ON items BEGIN
        DELETE FROM changes WHERE item_id = new.id AND user_id = 0;
        INSERT INTO changes (user_id, item_id) VALUES (0, new.id);
    END;
    CREATE TRIGGER item_deleted AFTER DELETE ON items BEGIN
        DELETE FROM changes WHERE item_id = old.id;
        INSERT INTO changes (user_id, item_id, gone) VALUES (0, old.id, 1);
    END;
    CREATE TRIGGER item_state_added AFTER INSERT ON item_state
    WHEN new.read != 0 OR new.starred != 0 OR new.position != 0 BEGIN
        DELETE FROM changes WHERE item_id = new.item_id AND user_id = new.user_id;
        INSERT INTO changes (user_id, item_id) VALUES (new.user_id, new.item_id);
    END;
    CREATE TRIGGER item_state_updated AFTER UPDATE OF read, starred, position ON item_state
    WHEN new.read != old.read OR new.starred != old.starred OR new.position != old.position BEGIN
        DELETE FROM changes WHERE item_id = new.item_id AND user_id = new.user_id;
        INSERT INTO changes (user_id, item_id) VALUES (new.user_id, new.item_id);
    END;
    CREATE TRIGGER user_deleted AFTER DELETE ON users BEGIN
        DELETE FROM changes WHERE user_id = old.id;
    END;
    ",
    // 13: where a feed says it moved for good, and whether it says it is gone,
    // for whoever keeps the configuration.
    r"
    ALTER TABLE sources ADD COLUMN moved_to TEXT;
    ALTER TABLE sources ADD COLUMN gone INTEGER NOT NULL DEFAULT 0;
    ",
    // 14: feeds people asked for, with what was found at the address they gave
    // (the API's `[FoundFeed]` in JSON).
    r"
    CREATE TABLE feed_requests (
        id        INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id   INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        url       TEXT NOT NULL,
        feeds     TEXT NOT NULL,
        requested INTEGER NOT NULL,
        UNIQUE (user_id, url)
    );
    ",
    // 15: the artwork URLs feeds gave, by the id clients ask for them with.
    // `list_images` then adds those of the feeds and items there already are.
    r"
    CREATE TABLE images (
        id  TEXT PRIMARY KEY,
        url TEXT NOT NULL
    ) WITHOUT ROWID;
    ",
    // 16: WebSub. The hub a feed names, what the feed is called there, and the
    // secret part of the address the hub calls. `base` is the `public_url` it
    // was told, `asked` when, `expires` when its promise to call runs out (0:
    // none yet), and `renew` when to ask (again). `sources.pinged` is when a
    // hub last said the feed changed, until that has been looked into.
    r"
    CREATE TABLE hubs (
        source   TEXT PRIMARY KEY REFERENCES sources(url) ON DELETE CASCADE,
        hub      TEXT NOT NULL,
        topic    TEXT NOT NULL,
        callback TEXT NOT NULL UNIQUE,
        base     TEXT,
        asked    INTEGER NOT NULL DEFAULT 0,
        expires  INTEGER NOT NULL DEFAULT 0,
        renew    INTEGER NOT NULL DEFAULT 0
    );
    ALTER TABLE sources ADD COLUMN pinged INTEGER NOT NULL DEFAULT 0;
    ",
];

/// A requested refresh leaves alone feeds fetched within this many seconds
/// (the shortest `refresh_interval` there is).
pub const REFRESH_GAP: i64 = 60;
/// The same for feeds whose last fetch failed, which are backing off.
pub const FAILING_REFRESH_GAP: i64 = 600;

/// How long a deleted item is reported as removed, in seconds. A client
/// that last synced longer ago starts over.
const REMOVED_KEPT: i64 = 30 * 86_400;

/// The shortest time between fetches of a feed whose hub keeps calling.
const CALLED_GAP: i64 = 10;
/// How long after a hub's call to look again, when nothing new was there.
const LOOK_AGAIN: i64 = 120;

/// The most feed requests a user can have waiting.
const MAX_FEED_REQUESTS: u32 = 20;

/// The most episodes a user's queue holds.
pub const MAX_QUEUE: usize = 500;

/// What the fetcher needs to poll a feed URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchTarget {
    /// The feed URL, which is also its key.
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Seconds between fetches: the shortest any follower asked for.
    pub interval: u64,
    /// Consecutive failed fetches so far.
    pub fail_count: u32,
    /// Whether any follower wants full articles fetched.
    pub full_text: bool,
    /// Whether the feed's hub says when it changes.
    pub pushed: bool,
}

/// A hub to ask for a subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubTarget {
    /// The feed URL.
    pub source: String,
    pub hub: String,
    pub topic: String,
    pub callback: String,
}

/// The outcome of polling a feed.
#[derive(Debug, Clone, Default)]
pub struct FetchResult {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub title: Option<String>,
    pub site_url: Option<String>,
    /// The feed's artwork and `podcast:medium`.
    pub image: Option<String>,
    pub medium: Option<String>,
    pub error: Option<String>,
    /// The feed's WebSub hub, and what the feed calls itself there.
    pub hub: Option<String>,
    pub topic: Option<String>,
    /// The server answered 304: the feed is as last read, so its artwork and
    /// medium stay as stored rather than being cleared.
    pub not_modified: bool,
    /// Where a permanent redirect led.
    pub moved_to: Option<String>,
    /// The server answered 410: the feed is gone for good.
    pub gone: bool,
    /// When to fetch next (Unix seconds).
    pub next_fetch: i64,
    pub fail_count: u32,
}

/// Counts for `pressboxctl status` and the systemd status line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Feed URLs being fetched.
    pub feeds: u32,
    /// Removed feeds kept for someone's starred items.
    pub archived_feeds: u32,
    pub failing_feeds: u32,
    pub items: u32,
    pub users: u32,
    pub devices: u32,
}

/// Who a request is from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    pub id: i64,
    pub name: String,
    pub admin: bool,
    /// The device's name, or `None` for the static token.
    pub device: Option<String>,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        Self::init(Connection::open(path)?)
    }

    /// A read-only connection to an existing, migrated database, for the
    /// read pool. With WAL, readers never wait for the writer.
    pub fn open_reader(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "query_only", "ON")?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // With WAL, NORMAL is crash-safe (a power cut can lose only the last
        // commits, never corrupt the database) and skips an fsync per commit.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut db = Self { conn };
        db.migrate()?;
        db.conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(db)
    }

    /// Runs pending migrations with foreign keys off (table rebuilds need
    /// that), then checks the result is consistent.
    fn migrate(&mut self) -> Result<()> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        let version = usize::try_from(version).unwrap_or(0);
        if version > MIGRATIONS.len() {
            bail!(
                "database schema version {version} is newer than this pressboxd ({}); upgrade pressboxd",
                MIGRATIONS.len()
            );
        }
        self.conn.pragma_update(None, "foreign_keys", "OFF")?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)
                .with_context(|| format!("database migration {}", i + 1))?;
            let number = i + 1;
            tx.pragma_update(None, "user_version", i64::try_from(number)?)?;
            tx.commit()?;
            // Data work a migration's comment promises, done in Rust.
            match number {
                2 => self.reindex_all()?,
                4 => self.rebuild_search()?,
                15 => self.list_images()?,
                _ => {}
            }
        }
        let broken: Option<String> = self
            .conn
            .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
            .optional()?;
        if let Some(table) = broken {
            bail!("database is inconsistent after migrating (table {table})");
        }
        Ok(())
    }

    /// Gives the artwork of every stored feed and item its id. Run once when
    /// upgrading from a version without `images`.
    fn list_images(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        let urls: Vec<String> = tx
            .prepare(
                "SELECT image FROM sources WHERE image IS NOT NULL
                 UNION
                 SELECT json_extract(media, '$.image') FROM items
                 WHERE json_extract(media, '$.image') IS NOT NULL",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for url in urls {
            add_image(&tx, &url)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The artwork URL an id stands for.
    pub fn image_url(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT url FROM images WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?)
    }

    /// Re-sanitizes every stored item and rebuilds the search index. Run once
    /// when upgrading from a version that stored feed HTML as-is.
    fn reindex_all(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut select = tx.prepare(
                "SELECT i.id, i.title, i.summary, i.content, i.url, f.url
                 FROM items i JOIN feeds f ON f.id = i.feed_id",
            )?;
            type Row = (
                i64,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                String,
            );
            let rows: Vec<Row> = select
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            let mut update =
                tx.prepare("UPDATE items SET summary = ?2, content = ?3 WHERE id = ?1")?;
            tx.execute("DELETE FROM items_fts", [])?;
            let mut index = tx.prepare(FTS_INSERT)?;
            for (id, title, summary, content, item_url, feed_url) in rows {
                let base = sanitize::base_url(item_url.as_deref(), &feed_url);
                let summary = summary.map(|s| sanitize::html(&s, Some(&base)));
                let content = content.map(|c| sanitize::html(&c, Some(&base)));
                update.execute(params![id, summary, content])?;
                index.execute(params![
                    id,
                    title,
                    search_body(summary.as_deref(), content.as_deref())
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Fills item digests and rebuilds the search index from the stored items.
    fn rebuild_search(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            tx.execute("DELETE FROM items_fts", [])?;
            let mut select =
                tx.prepare("SELECT id, title, url, author, summary, content FROM items")?;
            let mut index = tx.prepare(FTS_INSERT)?;
            let mut set_digest = tx.prepare("UPDATE items SET digest = ?2 WHERE id = ?1")?;
            let mut rows = select.query([])?;
            while let Some(r) = rows.next()? {
                let item = NewItem {
                    guid: String::new(),
                    title: r.get(1)?,
                    url: r.get(2)?,
                    author: r.get(3)?,
                    summary: r.get(4)?,
                    content: r.get(5)?,
                    published: None,
                    media: None,
                };
                let id: i64 = r.get(0)?;
                set_digest.execute(params![id, digest(&item)])?;
                index.execute(params![
                    id,
                    item.title,
                    search_body(item.summary.as_deref(), item.content.as_deref())
                ])?;
            }
        }
        tx.execute("INSERT INTO items_fts (items_fts) VALUES ('optimize')", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Makes users and their subscriptions match the configuration.
    ///
    /// A feed removed from a user's config loses its read and unread items
    /// for that user; if they starred some, it is kept as archived (not
    /// fetched for them) until they unstar them. Removing a user deletes
    /// their devices and state.
    pub fn sync(&mut self, config: &Config) -> Result<()> {
        let users = config.users();
        let tx = self.conn.transaction()?;
        let before = followed(&tx)?;
        {
            // The placeholder from migration 3 becomes the first admin (or
            // first user), keeping the state of the single-user days.
            let heir = users
                .iter()
                .find(|(_, u)| u.admin)
                .or_else(|| users.iter().next())
                .map(|(name, _)| name.clone());
            if let Some(heir) = heir {
                let taken: bool = tx
                    .query_row("SELECT 1 FROM users WHERE name = ?1", [&heir], |_| Ok(()))
                    .optional()?
                    .is_some();
                if !taken {
                    tx.execute("UPDATE users SET name = ?1 WHERE name = ''", [&heir])?;
                }
            }
            tx.execute("DELETE FROM users WHERE name = ''", [])?;

            let names: Vec<&String> = users.keys().collect();
            tx.execute(
                &format!(
                    "DELETE FROM users WHERE name NOT IN ({})",
                    vec!["?"; names.len()].join(",")
                ),
                params_from_iter(&names),
            )?;

            for (name, user) in &users {
                tx.execute(
                    "INSERT INTO users (name, admin) VALUES (?1, ?2)
                     ON CONFLICT (name) DO UPDATE SET admin = excluded.admin",
                    params![name, user.admin],
                )?;
                let uid: i64 =
                    tx.query_row("SELECT id FROM users WHERE name = ?1", [name], |r| r.get(0))?;

                for (feed_id, feed) in &user.feeds {
                    let followed: bool = tx
                        .query_row(
                            "SELECT 1 FROM subscriptions WHERE source = ?1 AND archived = 0",
                            [&feed.url],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    tx.execute(
                        "INSERT OR IGNORE INTO sources (url) VALUES (?1)",
                        [&feed.url],
                    )?;
                    if !followed {
                        // Not fetched until now: its cached headers would
                        // hide items deleted meanwhile, so fetch it fully.
                        tx.execute(
                            "UPDATE sources SET etag = NULL, last_modified = NULL, next_fetch = 0,
                                fail_count = 0
                             WHERE url = ?1",
                            [&feed.url],
                        )?;
                    }
                    let tags = serde_json::to_string(&feed.tags)?;
                    let interval = feed.refresh_interval.map(i64::try_from).transpose()?;
                    tx.execute(
                        "INSERT INTO subscriptions
                            (user_id, feed_id, source, title, tags, refresh_interval, full_text)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT (user_id, feed_id) DO UPDATE SET
                            source = excluded.source, title = excluded.title, tags = excluded.tags,
                            refresh_interval = excluded.refresh_interval,
                            full_text = excluded.full_text, archived = 0",
                        params![
                            uid,
                            feed_id,
                            feed.url,
                            feed.title,
                            tags,
                            interval,
                            feed.full_text
                        ],
                    )?;
                }

                let configured: BTreeSet<&String> = user.feeds.keys().collect();
                let existing: Vec<String> = tx
                    .prepare("SELECT feed_id FROM subscriptions WHERE user_id = ?1")?
                    .query_map([uid], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                for feed_id in existing.iter().filter(|f| !configured.contains(f)) {
                    // Archive it; garbage collection drops it again if the
                    // user starred nothing in it.
                    tx.execute(
                        "UPDATE subscriptions SET archived = 1 WHERE user_id = ?1 AND feed_id = ?2",
                        params![uid, feed_id],
                    )?;
                }
                // A feed given a new id (or one moved to another feed's
                // URL) is followed under the new id; kept as removed too,
                // its starred items would be listed once for each.
                tx.execute(
                    "DELETE FROM subscriptions WHERE user_id = ?1 AND archived = 1
                       AND source IN (SELECT source FROM subscriptions
                                      WHERE user_id = ?1 AND archived = 0)",
                    [uid],
                )?;
            }
            collect_garbage(&tx)?;
            tx.execute(
                "DELETE FROM feed_requests WHERE EXISTS (
                     SELECT 1 FROM json_each(feeds) found JOIN subscriptions s
                       ON s.source = json_extract(found.value, '$.url')
                     WHERE s.user_id = feed_requests.user_id AND s.archived = 0)",
                [],
            )?;
        }
        // Following a feed someone else already did, or no longer following
        // one they still do, changes what a user sees without any item
        // changing: they start over.
        for (user, feeds) in followed(&tx)? {
            if before.get(&user) != Some(&feeds) {
                let seq = record_queue_change(&tx, user)?;
                tx.execute(
                    "UPDATE users SET changes_from = ?2 WHERE id = ?1",
                    params![user, seq],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// What changed for a user since `since`, a `next` from an earlier call:
    /// up to `limit` changes, oldest first. Without `since`, nothing but
    /// where to start from.
    pub fn changes(
        &self,
        user: i64,
        since: Option<&str>,
        limit: Option<u32>,
        now: i64,
    ) -> Result<Changes> {
        // Read before the changes: one made in between is then seen again
        // next time rather than missed.
        let latest = self.latest_change()?;
        let start = |reset| Changes {
            next: format!("{latest}.{now}"),
            reset,
            ..Changes::default()
        };
        let Some(since) = since else {
            return Ok(start(false));
        };
        let (since, issued) = parse_cursor(since)?;
        if since > latest || self.too_old(user, since, issued)? {
            return Ok(start(true));
        }

        let limit = limit.unwrap_or(DEFAULT_CHANGES).clamp(1, MAX_LIMIT);
        let mut rows: Vec<(i64, i64, bool, bool)> = self
            .conn
            .prepare_cached(
                "SELECT seq, item_id, user_id = ?1, gone FROM changes
                 WHERE seq > ?2 AND seq <= ?3 AND user_id IN (0, ?1)
                 ORDER BY seq LIMIT ?4",
            )?
            .query_map(params![user, since, latest, limit + 1], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next = match rows.last() {
            Some((seq, ..)) if more => *seq,
            _ => latest,
        };

        let mut item = self.conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS}, NULL FROM items i {USER_JOINS}
             WHERE i.id = ?2 AND {VISIBLE}"
        ))?;
        let mut changes = Changes {
            next: format!("{next}.{now}"),
            more,
            ..Changes::default()
        };
        let mut seen = BTreeSet::new();
        for (_, id, own, gone) in rows {
            if id == 0 {
                changes.queue = Some(self.queue(user)?.iter().map(|i| i.id).collect());
            } else if gone {
                changes.removed.push(id);
            } else if let Some(found) = item
                .query_row(params![user, id], item_from_row)
                .optional()?
            {
                // Once, though it may have changed for everyone and for
                // this user.
                if seen.insert(id) {
                    changes.items.push(found);
                }
            } else if own {
                // Out of sight now (the last star in a removed feed). Other
                // items the user can't see belong to feeds they don't follow.
                changes.removed.push(id);
            }
        }
        Ok(changes)
    }

    /// The number of the latest change there was, for anyone.
    pub fn latest_change(&self) -> Result<i64> {
        Ok(self
            .conn
            .prepare_cached("SELECT seq FROM sqlite_sequence WHERE name = 'changes'")?
            .query_row([], |r| r.get(0))
            .optional()?
            .unwrap_or(0))
    }

    /// What kind of things changed for a user after the change numbered
    /// `since`, and their unread counts; `None` if nothing did. Without
    /// `since`, everything counts as changed.
    pub fn change_event(&self, user: i64, since: Option<i64>) -> Result<Option<ChangeEvent>> {
        let (items, queue) = match since {
            None => (true, true),
            Some(since) => self
                .conn
                .prepare_cached(&format!(
                    "SELECT COALESCE(MAX(c.item_id != 0), 0), COALESCE(MAX(c.item_id = 0), 0)
                     FROM changes c WHERE c.seq > ?2 AND (c.user_id = ?1
                       OR (c.user_id = 0 AND (c.gone = 1 OR EXISTS (
                           SELECT 1 FROM items i {USER_JOINS}
                           WHERE i.id = c.item_id AND {VISIBLE}))))"
                ))?
                .query_row(params![user, since], |r| Ok((r.get(0)?, r.get(1)?)))?,
        };
        if !items && !queue {
            return Ok(None);
        }
        let feeds = self.feeds(user)?;
        Ok(Some(ChangeEvent {
            items,
            queue,
            unread: feeds.iter().map(|f| f.unread).sum(),
            unread_episodes: feeds.iter().map(|f| f.unread_episodes).sum(),
        }))
    }

    /// Whether a device (or, for `None`, the static token) still signs in as
    /// this user.
    pub fn signed_in(&self, user: i64, device: Option<&str>) -> Result<bool> {
        let Some(device) = device else {
            return Ok(true);
        };
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM devices WHERE name = ?2 AND user_id = ?1")?
            .exists(params![user, device])?)
    }

    /// Whether changes after `since` can't all be told any more: the user's
    /// feeds changed, or deleted items were forgotten. Or the database was
    /// restored from a backup and has counted past `since` again: then the
    /// change with that number is newer than the `issued` time of the client's
    /// copy.
    fn too_old(&self, user: i64, since: i64, issued: i64) -> Result<bool> {
        let from: i64 = self
            .conn
            .prepare_cached("SELECT changes_from FROM users WHERE id = ?1")?
            .query_row([user], |r| r.get(0))?;
        let last_seen: Option<i64> = self
            .conn
            .prepare_cached("SELECT at FROM changes WHERE seq <= ?1 ORDER BY seq DESC LIMIT 1")?
            .query_row([since], |r| r.get(0))
            .optional()?;
        Ok(since < from || last_seen.is_some_and(|at| at > issued))
    }

    /// Forgets items deleted before `before`. Clients that haven't synced
    /// since can't be told about them, so they start over.
    fn forget_removed(&self, before: i64) -> Result<()> {
        let last: Option<i64> = self.conn.query_row(
            "SELECT MAX(seq) FROM changes WHERE gone = 1 AND at < ?1",
            [before],
            |r| r.get(0),
        )?;
        if let Some(last) = last {
            self.conn.execute(
                "UPDATE users SET changes_from = MAX(changes_from, ?1)",
                [last],
            )?;
            self.conn
                .execute("DELETE FROM changes WHERE gone = 1 AND at < ?1", [before])?;
        }
        Ok(())
    }

    /// A trivial query, used by the systemd watchdog to see the database answers.
    pub fn ping(&self) -> Result<()> {
        self.conn.query_row("SELECT 1", [], |_| Ok(()))?;
        Ok(())
    }

    /// Feed URLs whose next fetch is due at `now`.
    pub fn due_targets(&self, now: i64, default_interval: u64) -> Result<Vec<FetchTarget>> {
        let default_interval = i64::try_from(default_interval)?;
        let mut stmt = self.conn.prepare(
            "SELECT src.url, src.etag, src.last_modified,
                    (SELECT MIN(COALESCE(refresh_interval, ?2)) FROM subscriptions
                     WHERE source = src.url AND archived = 0),
                    src.fail_count,
                    (SELECT MAX(full_text) FROM subscriptions
                     WHERE source = src.url AND archived = 0),
                    EXISTS (SELECT 1 FROM hubs WHERE source = src.url AND expires > ?1)
             FROM sources src
             WHERE src.next_fetch <= ?1
               AND EXISTS (SELECT 1 FROM subscriptions WHERE source = src.url AND archived = 0)
             ORDER BY src.next_fetch, src.url",
        )?;
        let rows = stmt.query_map(params![now, default_interval], |r| {
            Ok(FetchTarget {
                url: r.get(0)?,
                etag: r.get(1)?,
                last_modified: r.get(2)?,
                interval: r.get::<_, i64>(3)?.try_into().unwrap_or(1800),
                fail_count: r.get(4)?,
                full_text: r.get(5)?,
                pushed: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// When the next feed is due, if any feed is followed at all.
    pub fn next_due(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MIN(next_fetch) FROM sources
             WHERE url IN (SELECT source FROM subscriptions WHERE archived = 0)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Makes followed feeds due now (for `POST /api/v1/refresh`), except the
    /// ones fetched within the last [`REFRESH_GAP`] seconds, or, if their
    /// last fetch failed, [`FAILING_REFRESH_GAP`]. Any paired device can ask
    /// for a refresh as often as it likes, and feeds' servers shouldn't pay
    /// for that; a failing one may have asked to be left alone for a while.
    pub fn force_refresh(&self, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE sources SET next_fetch = 0
             WHERE url IN (SELECT source FROM subscriptions WHERE archived = 0)
               AND COALESCE(last_fetched, 0)
                   <= ?1 - CASE WHEN fail_count > 0 THEN ?3 ELSE ?2 END",
            params![now, REFRESH_GAP, FAILING_REFRESH_GAP],
        )?;
        Ok(())
    }

    /// Records a poll. On success the etag and last-modified are replaced;
    /// on failure they are kept so the next poll is still conditional.
    pub fn record_fetch(&self, url: &str, now: i64, result: &FetchResult) -> Result<()> {
        if result.error.is_some() {
            self.conn.execute(
                "UPDATE sources SET last_fetched = ?2, last_error = ?3, next_fetch = ?4,
                    fail_count = ?5, moved_to = COALESCE(?6, moved_to), gone = ?7
                 WHERE url = ?1",
                params![
                    url,
                    now,
                    result.error,
                    result.next_fetch,
                    result.fail_count,
                    result.moved_to,
                    result.gone,
                ],
            )?;
        } else {
            self.conn.execute(
                "UPDATE sources SET last_fetched = ?2, last_error = NULL,
                    etag = ?3, last_modified = ?4,
                    title = COALESCE(?5, title), site_url = COALESCE(?6, site_url),
                    next_fetch = ?7, fail_count = 0,
                    image = CASE WHEN ?10 THEN image ELSE ?8 END,
                    medium = CASE WHEN ?10 THEN medium ELSE ?9 END,
                    moved_to = ?11, gone = 0
                 WHERE url = ?1",
                params![
                    url,
                    now,
                    result.etag,
                    result.last_modified,
                    result.title,
                    result.site_url,
                    result.next_fetch,
                    result.image,
                    result.medium,
                    result.not_modified,
                    result.moved_to,
                ],
            )?;
            if let Some(image) = &result.image {
                add_image(&self.conn, image)?;
            }
            if !result.not_modified {
                self.set_hub(url, result)?;
            }
        }
        Ok(())
    }

    /// Stores the hub a feed names now, if any. A subscription there already is
    /// goes on if it is still for the same.
    fn set_hub(&self, url: &str, result: &FetchResult) -> Result<()> {
        let Some(hub) = &result.hub else {
            self.conn
                .prepare_cached("DELETE FROM hubs WHERE source = ?1")?
                .execute([url])?;
            return Ok(());
        };
        let topic = result.topic.as_deref().unwrap_or(url);
        self.conn
            .prepare_cached(
                "INSERT INTO hubs (source, hub, topic, callback) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (source) DO UPDATE SET
                    hub = excluded.hub, topic = excluded.topic, callback = excluded.callback,
                    asked = 0, expires = 0, renew = 0
                 WHERE hub != excluded.hub OR topic != excluded.topic",
            )?
            .execute(params![url, hub, topic, crate::pairing::new_token()])?;
        Ok(())
    }

    /// The hubs to ask to call at `base`: ones not asked yet, or not for this
    /// `base`, and those whose time is nearly up. Each then counts as asked, and
    /// is left alone for `patience` seconds unless it answers.
    pub fn hubs_to_ask(&self, base: &str, now: i64, patience: i64) -> Result<Vec<HubTarget>> {
        let mut stmt = self.conn.prepare_cached(
            "UPDATE hubs SET expires = CASE WHEN base IS ?1 THEN expires ELSE 0 END,
                base = ?1, asked = ?2, renew = ?2 + ?3
             WHERE (renew <= ?2 OR base IS NOT ?1)
               AND source IN (SELECT source FROM subscriptions WHERE archived = 0)
             RETURNING source, hub, topic, callback",
        )?;
        let rows = stmt.query_map(params![base, now, patience], |r| {
            Ok(HubTarget {
                source: r.get(0)?,
                hub: r.get(1)?,
                topic: r.get(2)?,
                callback: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// A hub will call for `lease` seconds. Returns the feed, or `None` if it
    /// wasn't asked (lately) about this topic.
    pub fn hub_agreed(
        &self,
        callback: &str,
        topic: &str,
        lease: i64,
        now: i64,
    ) -> Result<Option<String>> {
        // Renewed a day early, or with a quarter of a short lease left.
        let early = (lease / 4).min(86_400);
        Ok(self
            .conn
            .query_row(
                "UPDATE hubs SET expires = ?3 + ?4, renew = ?3 + ?4 - ?5
                 WHERE callback = ?1 AND topic = ?2 AND asked > ?3 - 86400
                 RETURNING source",
                params![callback, topic, now, lease, early],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// A hub won't call, so it isn't asked again before `again`. Returns the
    /// feed, if there is such a subscription.
    pub fn hub_denied(&self, callback: &str, topic: &str, again: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "UPDATE hubs SET expires = 0, renew = ?3 WHERE callback = ?1 AND topic = ?2
                 RETURNING source",
                params![callback, topic, again],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// A hub says a feed changed: makes it due, though not within a few seconds
    /// of the last fetch. Returns the feed, if there is such a subscription.
    pub fn hub_called(&self, callback: &str, now: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "UPDATE sources SET pinged = ?2,
                    next_fetch = MIN(next_fetch, MAX(?2, COALESCE(last_fetched, 0) + ?3))
                 WHERE url = (SELECT source FROM hubs WHERE callback = ?1 AND asked > 0)
                 RETURNING url",
                params![callback, now, CALLED_GAP],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// After a fetch that began at `began`: whether the hub's last call has been
    /// looked into. If it called since, the feed is due again. If nothing new
    /// was there, the hub was quicker than the feed's own server (a cache in
    /// front of it, usually), so it is looked at once more shortly.
    pub fn record_call_answered(&self, url: &str, began: i64, new_items: bool) -> Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE sources SET
                    next_fetch = CASE
                        WHEN pinged > ?2 THEN MIN(next_fetch, ?2 + ?4)
                        WHEN ?3 THEN next_fetch
                        ELSE MIN(next_fetch, ?2 + ?5) END,
                    pinged = CASE WHEN pinged > ?2 THEN pinged ELSE 0 END
                 WHERE url = ?1 AND pinged > 0 AND fail_count = 0",
            )?
            .execute(params![url, began, new_items, CALLED_GAP, LOOK_AGAIN])?;
        Ok(())
    }

    /// How many feeds have a hub that says when they change.
    pub fn pushed_feeds(&self, now: i64) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM hubs WHERE expires > ?1
               AND source IN (SELECT source FROM subscriptions WHERE archived = 0)",
            [now],
            |r| r.get(0),
        )?)
    }

    /// Inserts new items and refreshes the text of changed ones, keeping the
    /// search index in step. Unchanged items (most of them, on most fetches)
    /// are not written at all. Returns how many items were new.
    pub fn upsert_items(&mut self, source: &str, now: i64, items: &[NewItem]) -> Result<usize> {
        self.store_items(source, now, items.iter().map(|i| (i, "")))
    }

    /// The source digest of each stored item of a feed URL, by guid, to tell
    /// which fetched entries are unchanged before sanitizing them.
    pub fn source_digests(&self, source: &str) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT guid, source_digest FROM items INDEXED BY items_lookup
             WHERE source = ?1 AND source_digest != ''",
        )?;
        let rows = stmt.query_map([source], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Like `upsert_items`, also recording each item's source digest (see
    /// `source_digests`).
    pub fn upsert_fetched(
        &mut self,
        source: &str,
        now: i64,
        items: &[(NewItem, String)],
    ) -> Result<usize> {
        self.store_items(source, now, items.iter().map(|(i, d)| (i, d.as_str())))
    }

    fn store_items<'a>(
        &mut self,
        source: &str,
        now: i64,
        items: impl Iterator<Item = (&'a NewItem, &'a str)>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut inserted = 0;
        {
            // Answered from the items_lookup index alone. SQLite would rather
            // use the unique (source, guid) index and then read the row, whose
            // later columns sit behind the large text in overflow pages.
            let mut existing = tx.prepare(
                "SELECT id, digest, published, source_digest FROM items INDEXED BY items_lookup
                 WHERE source = ?1 AND guid = ?2",
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO items
                    (source, guid, title, url, author, summary, content, published, digest,
                     source_digest, media)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING id",
            )?;
            let mut update = tx.prepare(
                "UPDATE items SET title = ?2, url = ?3, author = ?4, summary = ?5, content = ?6,
                    published = ?7, digest = ?8, source_digest = ?9, media = ?10
                 WHERE id = ?1 RETURNING NULLIF(full_content, '')",
            )?;
            let mut set_source_digest =
                tx.prepare("UPDATE items SET source_digest = ?2 WHERE id = ?1")?;
            let mut unindex = tx.prepare(FTS_DELETE)?;
            let mut index = tx.prepare(FTS_INSERT)?;
            for (item, source_digest) in items {
                let stored: Option<(i64, String, i64, String)> = existing
                    .query_row(params![source, item.guid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .optional()?;
                let digest = digest(item);
                let media = media_json(item.media.as_ref());
                let image = item.media.as_ref().and_then(|m| m.image.as_deref());
                let (id, article) = match stored {
                    None => {
                        inserted += 1;
                        let published = item.published.unwrap_or(now);
                        let row = (
                            source,
                            &item.guid,
                            &item.title,
                            &item.url,
                            &item.author,
                            &item.summary,
                            &item.content,
                            published,
                            &digest,
                            source_digest,
                            &media,
                        );
                        let id = insert.query_row(row, |r| r.get::<_, i64>(0))?;
                        (id, None)
                    }
                    Some((id, stored_digest, published, stored_source)) => {
                        // An undated item keeps the time it was first seen.
                        let new_published = item.published.unwrap_or(published);
                        if stored_digest == digest && published == new_published {
                            if !source_digest.is_empty() && stored_source != source_digest {
                                set_source_digest.execute(params![id, source_digest])?;
                            }
                            continue;
                        }
                        // The extracted article (if any) is kept, and stays
                        // what search sees.
                        let row = (
                            id,
                            &item.title,
                            &item.url,
                            &item.author,
                            &item.summary,
                            &item.content,
                            new_published,
                            &digest,
                            source_digest,
                            &media,
                        );
                        let article: Option<String> = update.query_row(row, |r| r.get(0))?;
                        unindex.execute([id])?;
                        (id, article)
                    }
                };
                if let Some(image) = image {
                    add_image(&tx, image)?;
                }
                let body = match article {
                    Some(article) => sanitize::text(&article),
                    None => search_body(item.summary.as_deref(), item.content.as_deref()),
                };
                index.execute(params![id, item.title, body])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Deletes the oldest items beyond `max` for a feed URL, and any
    /// published before `older_than`, except ones anybody starred or queued.
    pub fn prune(&self, source: &str, max: u32, older_than: Option<i64>) -> Result<usize> {
        let pruned = self.conn.execute(
            "DELETE FROM items WHERE source = ?1
               AND id NOT IN (SELECT item_id FROM item_state WHERE starred = 1)
               AND id NOT IN (SELECT item_id FROM queue)
               AND (published < ?3
                    OR id NOT IN (SELECT id FROM items WHERE source = ?1
                                  ORDER BY published DESC, id DESC LIMIT ?2))",
            params![source, max, older_than.unwrap_or(i64::MIN)],
        )?;
        self.forget_removed(jiff::Timestamp::now().as_second() - REMOVED_KEPT)?;
        Ok(pruned)
    }

    /// The newest items of a feed URL whose full article hasn't been
    /// fetched yet: (id, page URL).
    pub fn full_text_pending(&self, source: &str, limit: u32) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, url FROM items
             WHERE source = ?1 AND full_content IS NULL AND url IS NOT NULL
             ORDER BY published DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![source, limit], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Stores an item's extracted article (already sanitized), or `None` if
    /// it couldn't be had, so it isn't tried again. The article replaces the
    /// feed's text in the search index.
    pub fn store_full_text(&mut self, id: i64, article: Option<&str>) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE items SET full_content = ?2 WHERE id = ?1",
            params![id, article.unwrap_or_default()],
        )?;
        if let Some(article) = article {
            let title: Option<String> = tx
                .query_row("SELECT title FROM items WHERE id = ?1", [id], |r| r.get(0))
                .optional()?;
            if let Some(title) = title {
                tx.execute(FTS_DELETE, [id])?;
                tx.execute(FTS_INSERT, params![id, title, sanitize::text(article)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// A user's feeds with their unread counts.
    pub fn feeds(&self, user: i64) -> Result<Vec<Feed>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.feed_id, COALESCE(s.title, src.title, s.feed_id), src.url, src.site_url,
                    s.tags, COUNT(i.id) - COALESCE(SUM(st.read), 0), COUNT(i.id),
                    src.last_fetched, CASE WHEN s.archived = 0 THEN src.last_error END,
                    s.archived, src.image, src.medium, COUNT(i.media),
                    COUNT(i.media) - COALESCE(SUM(CASE WHEN i.media IS NOT NULL THEN st.read END), 0),
                    CASE WHEN s.archived = 0 THEN src.moved_to END
             FROM subscriptions s
             JOIN sources src ON src.url = s.source
             LEFT JOIN items i ON i.source = s.source
             LEFT JOIN item_state st ON st.item_id = i.id AND st.user_id = s.user_id
             WHERE s.user_id = ?1 AND (s.archived = 0 OR st.starred = 1 OR i.id IS NULL)
             GROUP BY s.feed_id
             ORDER BY s.archived, 2 COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([user], |r| {
            let tags: String = r.get(4)?;
            Ok(Feed {
                id: r.get(0)?,
                title: r.get(1)?,
                url: r.get(2)?,
                site_url: r.get(3)?,
                tags: serde_json::from_str(&tags).unwrap_or_default(),
                unread: r.get(5)?,
                total: r.get(6)?,
                last_fetched: r.get(7)?,
                last_error: r.get(8)?,
                archived: r.get(9)?,
                image_id: r.get::<_, Option<String>>(10)?.map(|url| images::id(&url)),
                image: r.get(10)?,
                medium: r.get(11)?,
                episodes: r.get(12)?,
                unread_episodes: r.get(13)?,
                moved_to: r.get(14)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn items(&self, user: i64, query: &ItemQuery) -> Result<ItemPage> {
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let offset = query.offset.unwrap_or(0);
        let Filters {
            mut clauses,
            mut args,
            index,
        } = Filters::new(user, query, true);
        // A cursor continues from where the last page ended, walking the
        // index from there instead of counting past every earlier item.
        let cursor = query.cursor.as_deref().map(parse_cursor).transpose()?;
        let offset = if cursor.is_some() { 0 } else { offset };
        if let Some((published, id)) = cursor {
            clauses.push("(i.published, i.id) < (?, ?)");
            args.push(Box::new(published));
            args.push(Box::new(id));
        }
        // Fetch one extra row to learn whether there is another page.
        args.push(Box::new(limit + 1));
        args.push(Box::new(offset));
        let sql = format!(
            "SELECT {ITEM_COLUMNS}, NULL FROM items i {index} {USER_JOINS}
             WHERE {} ORDER BY i.published DESC, i.id DESC LIMIT ? OFFSET ?",
            clauses.join(" AND ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut items = stmt
            .query_map(params_from_iter(args.iter()), item_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let more = items.len() > limit as usize;
        items.truncate(limit as usize);
        let next_cursor = more
            .then(|| items.last())
            .flatten()
            .map(|last| format!("{}.{}", last.published, last.id));
        let next_offset = (more && cursor.is_none()).then_some(offset + limit);
        Ok(ItemPage {
            items,
            next_cursor,
            next_offset,
        })
    }

    /// Marks read every unread item a list shows (its filters, not its
    /// paging), or, given `from`, that item and the ones after it in the
    /// list. Returns how many were unread; 0 if the user can't see `from`.
    pub fn mark_read(
        &self,
        user: i64,
        query: &ItemQuery,
        from: Option<i64>,
        at: i64,
    ) -> Result<u32> {
        let Filters {
            mut clauses,
            mut args,
            index,
        } = Filters::new(user, query, false);
        if let Some(from) = from {
            let Some(published) = self.item(user, from)?.map(|i| i.published) else {
                return Ok(0);
            };
            // The list is newest first: "after" is older, or as old with a
            // lower id.
            clauses.push("(i.published, i.id) <= (?, ?)");
            args.push(Box::new(published));
            args.push(Box::new(from));
        }
        // Touches only the unread items, so the rows changed are the count.
        clauses.push("COALESCE(st.read, 0) = 0");
        // Marked unread since then: that stands.
        clauses.push("COALESCE(st.read_at, 0) <= ?2");
        // `?2`: the clauses' own `?`s are numbered from there on.
        args.insert(1, Box::new(at));
        let marked = self.conn.execute(
            &format!(
                "INSERT INTO item_state (user_id, item_id, read, read_at)
                 SELECT ?1, i.id, 1, ?2 FROM items i {index} {USER_JOINS}
                 WHERE {}
                 ON CONFLICT (user_id, item_id) DO UPDATE
                 SET read = 1, read_at = excluded.read_at",
                clauses.join(" AND ")
            ),
            params_from_iter(args.iter()),
        )?;
        Ok(u32::try_from(marked)?)
    }

    /// One item with its content, if the user may see it.
    pub fn item(&self, user: i64, id: i64) -> Result<Option<Item>> {
        Ok(self
            .conn
            .prepare_cached(&format!(
                "SELECT {ITEM_COLUMNS}, COALESCE(NULLIF(i.full_content, ''), i.content)
                 FROM items i {USER_JOINS}
                 WHERE i.id = ?2 AND {VISIBLE}"
            ))?
            .query_row(params![user, id], item_from_row)
            .optional()?)
    }

    /// Sets one part of a user's state for an item, changed at `at`, in one
    /// statement. It writes nothing if the user cannot see the item, or if a
    /// later change is stored already. Checking visibility with `item` first
    /// would read the item's whole text.
    fn set_state(
        &self,
        user: i64,
        id: i64,
        column: Column,
        value: impl ToSql,
        at: i64,
    ) -> Result<Write> {
        let column = column.name();
        // The WHERE clause also keeps SQLite from reading `ON CONFLICT` as
        // part of the join.
        let changed = self
            .conn
            .prepare_cached(&format!(
                "INSERT INTO item_state (user_id, item_id, {column}, {column}_at)
                 SELECT ?1, i.id, ?3, ?4 FROM items i {USER_JOINS}
                 WHERE i.id = ?2 AND {VISIBLE}
                 ON CONFLICT (user_id, item_id) DO UPDATE
                 SET {column} = excluded.{column}, {column}_at = excluded.{column}_at
                 WHERE excluded.{column}_at >= {column}_at"
            ))?
            .execute(params![user, id, value, at])?;
        if changed > 0 {
            return Ok(Write::Done);
        }
        let visible = self
            .conn
            .prepare_cached(&format!(
                "SELECT 1 FROM items i {USER_JOINS} WHERE i.id = ?2 AND {VISIBLE}"
            ))?
            .exists(params![user, id])?;
        Ok(if visible { Write::Stale } else { Write::NoItem })
    }

    /// Marks an item read or unread, as of `at`. Returns false if the user
    /// cannot see that item. Marking it read (finishing an episode, say)
    /// takes it out of the user's queue.
    pub fn set_read(&self, user: i64, id: i64, read: bool, at: i64) -> Result<bool> {
        let write = self.set_state(user, id, Column::Read, read, at)?;
        if write == Write::Done && read {
            let queued = self
                .conn
                .prepare_cached("DELETE FROM queue WHERE user_id = ?1 AND item_id = ?2")?
                .execute(params![user, id])?;
            if queued > 0 {
                record_queue_change(&self.conn, user)?;
            }
        }
        Ok(write != Write::NoItem)
    }

    /// Stars or unstars an item, as of `at`. Returns false if the user cannot
    /// see that item. Unstarring the last starred item of a removed feed
    /// drops the feed for that user.
    pub fn set_starred(&self, user: i64, id: i64, starred: bool, at: i64) -> Result<bool> {
        let write = self.set_state(user, id, Column::Starred, starred, at)?;
        if write == Write::Done && !starred {
            collect_garbage(&self.conn)?;
        }
        Ok(write != Write::NoItem)
    }

    /// Saves where the user stopped playing an item's media, as of `at`.
    /// Returns false if they cannot see the item.
    pub fn set_position(&self, user: i64, id: i64, position: u32, at: i64) -> Result<bool> {
        Ok(self.set_state(user, id, Column::Position, position, at)? != Write::NoItem)
    }

    /// The user's Up Next queue, in order: the queued items they can still
    /// see, without content.
    pub fn queue(&self, user: i64) -> Result<Vec<Item>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS}, NULL FROM queue q JOIN items i ON i.id = q.item_id
             {USER_JOINS}
             WHERE q.user_id = ?1 AND {VISIBLE}
             ORDER BY q.rank"
        ))?;
        let items = stmt
            .query_map(params![user], item_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    /// Replaces the user's queue with `ids`, in that order, leaving out items
    /// they can't see, items without media, repeats, and items marked read
    /// after `at`, when the list was made. A list older than the queue is
    /// ignored. Returns the queue as it is then.
    pub fn set_queue(&mut self, user: i64, ids: &[i64], at: i64) -> Result<Vec<Item>> {
        let tx = self.conn.transaction()?;
        let newer = tx.execute(
            "UPDATE users SET queue_at = ?2 WHERE id = ?1 AND queue_at <= ?2",
            params![user, at],
        )?;
        if newer == 0 {
            drop(tx);
            return self.queue(user);
        }
        tx.execute("DELETE FROM queue WHERE user_id = ?1", params![user])?;
        {
            // `OR IGNORE` drops repeats: the first place an item is listed
            // wins.
            let mut insert = tx.prepare_cached(&format!(
                "INSERT OR IGNORE INTO queue (user_id, item_id, rank)
                 SELECT ?1, i.id, ?3 FROM items i {USER_JOINS}
                 WHERE i.id = ?2 AND i.media IS NOT NULL AND {VISIBLE}
                   AND NOT (COALESCE(st.read, 0) = 1 AND st.read_at > ?4)"
            ))?;
            for (rank, id) in ids.iter().enumerate() {
                insert.execute(params![user, id, i64::try_from(rank)?, at])?;
            }
        }
        record_queue_change(&tx, user)?;
        tx.commit()?;
        self.queue(user)
    }

    /// An item's media, if the user can see the item. `Some(None)`: they
    /// can, and it has none.
    pub fn item_media(&self, user: i64, id: i64) -> Result<Option<Option<Media>>> {
        Ok(self.item(user, id)?.map(|i| i.media))
    }

    /// A chapters or transcript file read before, as the API's JSON, if it
    /// was fetched at `since` or later.
    pub fn media_file(&self, url: &str, since: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT json FROM media_files WHERE url = ?1 AND fetched >= ?2",
                params![url, since],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Keeps a chapters or transcript file, and forgets ones fetched before
    /// `forget_before`, which nothing is likely to ask for again.
    pub fn store_media_file(
        &self,
        url: &str,
        json: &str,
        now: i64,
        forget_before: i64,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM media_files WHERE fetched < ?1",
            [forget_before],
        )?;
        self.conn.execute(
            "INSERT INTO media_files (url, json, fetched) VALUES (?1, ?2, ?3)
             ON CONFLICT (url) DO UPDATE SET json = excluded.json, fetched = excluded.fetched",
            params![url, json, now],
        )?;
        Ok(())
    }

    /// Marks every item of one of the user's feeds read. `None` if they have
    /// no such feed.
    pub fn mark_feed_read(&self, user: i64, feed_id: &str, now: i64) -> Result<Option<u32>> {
        let source: Option<String> = self
            .conn
            .query_row(
                "SELECT source FROM subscriptions WHERE user_id = ?1 AND feed_id = ?2",
                params![user, feed_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(source) = source else {
            return Ok(None);
        };
        // Touches only the unread items, so the rows changed are the count.
        let marked = self.conn.execute(
            "INSERT INTO item_state (user_id, item_id, read, read_at)
             SELECT ?1, i.id, 1, ?3 FROM items i
             LEFT JOIN item_state st ON st.item_id = i.id AND st.user_id = ?1
             WHERE i.source = ?2 AND COALESCE(st.read, 0) = 0
             ON CONFLICT (user_id, item_id) DO UPDATE SET read = 1, read_at = excluded.read_at",
            params![user, source, now],
        )?;
        Ok(Some(u32::try_from(marked)?))
    }

    pub fn counts(&self) -> Result<Counts> {
        Ok(self.conn.query_row(
            "SELECT
                (SELECT COUNT(DISTINCT source) FROM subscriptions WHERE archived = 0),
                (SELECT COUNT(*) FROM subscriptions WHERE archived = 1),
                (SELECT COUNT(*) FROM sources WHERE last_error IS NOT NULL
                   AND url IN (SELECT source FROM subscriptions WHERE archived = 0)),
                (SELECT COUNT(*) FROM items),
                (SELECT COUNT(*) FROM users),
                (SELECT COUNT(*) FROM devices)",
            [],
            |r| {
                Ok(Counts {
                    feeds: r.get(0)?,
                    archived_feeds: r.get(1)?,
                    failing_feeds: r.get(2)?,
                    items: r.get(3)?,
                    users: r.get(4)?,
                    devices: r.get(5)?,
                })
            },
        )?)
    }

    /// The feeds whose servers say they moved for good, and the URLs of those
    /// that are gone.
    pub fn moved_and_gone(&self) -> Result<(Vec<MovedFeed>, Vec<String>)> {
        let mut stmt = self.conn.prepare(
            "SELECT url, moved_to, gone FROM sources
             WHERE (moved_to IS NOT NULL OR gone = 1)
               AND url IN (SELECT source FROM subscriptions WHERE archived = 0)
             ORDER BY url",
        )?;
        let (mut moved, mut gone) = (Vec::new(), Vec::new());
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let url: String = row.get(0)?;
            if row.get(2)? {
                gone.push(url);
            } else {
                let moved_to = row.get(1)?;
                moved.push(MovedFeed { url, moved_to });
            }
        }
        Ok((moved, gone))
    }

    pub fn users(&self) -> Result<Vec<UserInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT u.name, u.admin,
                    (SELECT COUNT(*) FROM devices WHERE user_id = u.id),
                    (SELECT COUNT(*) FROM subscriptions WHERE user_id = u.id AND archived = 0)
             FROM users u ORDER BY u.name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(UserInfo {
                name: r.get(0)?,
                admin: r.get(1)?,
                devices: r.get(2)?,
                feeds: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// A user by name.
    pub fn user(&self, name: &str) -> Result<Option<AuthUser>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, name, admin FROM users WHERE name = ?1",
                [name],
                user_from_row,
            )
            .optional()?)
    }

    /// Who the static token acts as: the user named by `token_user`, or
    /// without one, the first admin by name, else the first user.
    pub fn static_token_user(&self, name: Option<&str>) -> Result<Option<AuthUser>> {
        let user = match name {
            Some(name) => self
                .conn
                .prepare_cached("SELECT id, name, admin FROM users WHERE name = ?1")?
                .query_row([name], user_from_row),
            None => self
                .conn
                .prepare_cached(
                    "SELECT id, name, admin FROM users ORDER BY admin DESC, name LIMIT 1",
                )?
                .query_row([], user_from_row),
        };
        Ok(user.optional()?)
    }

    /// The only user, if there is exactly one.
    pub fn only_user(&self) -> Result<Option<AuthUser>> {
        let users: Vec<AuthUser> = self
            .conn
            .prepare("SELECT id, name, admin FROM users LIMIT 2")?
            .query_map([], user_from_row)?
            .collect::<Result<_, _>>()?;
        Ok(<[_; 1]>::try_from(users).ok().map(|[only]| only))
    }

    /// Registers a device for a user. If `name` is taken, `name-2`,
    /// `name-3`, ... is used; the name actually stored is returned.
    pub fn add_device(&self, user: i64, name: &str, token_hash: &str, now: i64) -> Result<String> {
        for n in 1..1000 {
            let candidate = if n == 1 {
                name.to_owned()
            } else {
                format!("{name}-{n}")
            };
            let inserted = self.conn.execute(
                "INSERT INTO devices (name, token_hash, created, user_id) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (name) DO NOTHING",
                params![candidate, token_hash, now, user],
            )?;
            if inserted == 1 {
                return Ok(candidate);
            }
        }
        bail!("too many devices named {name}");
    }

    /// Who a device token belongs to, and whether its `last_seen` is stale
    /// (older than a minute) and worth updating. Read-only, so it can run on
    /// the read pool for every request.
    pub fn find_device(&self, token_hash: &str, now: i64) -> Result<Option<(AuthUser, bool)>> {
        // Runs on every request, so the statement is kept prepared.
        Ok(self
            .conn
            .prepare_cached(
                "SELECT u.id, u.name, u.admin, d.name, d.last_seen FROM devices d
                 JOIN users u ON u.id = d.user_id WHERE d.token_hash = ?1",
            )?
            .query_row([token_hash], |r| {
                let last_seen: Option<i64> = r.get(4)?;
                let user = AuthUser {
                    device: Some(r.get(3)?),
                    ..user_from_row(r)?
                };
                Ok((user, last_seen.is_none_or(|seen| seen < now - 60)))
            })
            .optional()?)
    }

    /// Records that a device was seen.
    pub fn touch_device(&self, token_hash: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE devices SET last_seen = ?2 WHERE token_hash = ?1",
            params![token_hash, now],
        )?;
        Ok(())
    }

    /// [`Self::find_device`] and, when stale, [`Self::touch_device`] on one
    /// connection.
    pub fn authenticate(&self, token_hash: &str, now: i64) -> Result<Option<AuthUser>> {
        let found = self.find_device(token_hash, now)?;
        if let Some((_, true)) = &found {
            self.touch_device(token_hash, now)?;
        }
        Ok(found.map(|(user, _)| user))
    }

    /// Records that a user would like to follow one of `feeds`, found at
    /// `url`. Asking again updates the request there is.
    pub fn add_feed_request(
        &self,
        user: i64,
        url: &str,
        feeds: &[FoundFeed],
        now: i64,
    ) -> Result<Requested> {
        let found = serde_json::to_string(feeds)?;
        let follows = self
            .conn
            .prepare(
                "SELECT 1 FROM subscriptions WHERE user_id = ?1 AND archived = 0
                   AND source IN (SELECT json_extract(value, '$.url') FROM json_each(?2))",
            )?
            .exists(params![user, found])?;
        if follows {
            return Ok(Requested::Followed);
        }
        let others: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM feed_requests WHERE user_id = ?1 AND url != ?2",
            params![user, url],
            |r| r.get(0),
        )?;
        if others >= MAX_FEED_REQUESTS {
            return Ok(Requested::TooMany);
        }
        self.conn.execute(
            "INSERT INTO feed_requests (user_id, url, feeds, requested) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (user_id, url) DO UPDATE SET feeds = excluded.feeds",
            params![user, url, found, now],
        )?;
        let request = self
            .feed_requests(Some(user))?
            .into_iter()
            .find(|r| r.url == url);
        Ok(Requested::Added(
            request.context("the request was just stored")?,
        ))
    }

    /// The feed requests of `user`, or of everyone, oldest first.
    pub fn feed_requests(&self, user: Option<i64>) -> Result<Vec<FeedRequest>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, u.name, r.url, r.feeds, r.requested FROM feed_requests r
             JOIN users u ON u.id = r.user_id
             WHERE ?1 IS NULL OR u.id = ?1
             ORDER BY r.requested, r.id",
        )?;
        let rows = stmt.query_map([user], |r| {
            let feeds: String = r.get(3)?;
            Ok(FeedRequest {
                id: r.get(0)?,
                user: r.get(1)?,
                url: r.get(2)?,
                feeds: serde_json::from_str(&feeds).unwrap_or_default(),
                requested: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Returns false if there is no such request, or it isn't `user`'s, when
    /// one is given.
    pub fn remove_feed_request(&self, id: i64, user: Option<i64>) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM feed_requests WHERE id = ?1 AND (?2 IS NULL OR user_id = ?2)",
            params![id, user],
        )? > 0)
    }

    /// The devices of `user`, or of everyone.
    pub fn devices(&self, user: Option<i64>) -> Result<Vec<Device>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.name, u.name, d.created, d.last_seen FROM devices d
             JOIN users u ON u.id = d.user_id
             WHERE ?1 IS NULL OR u.id = ?1
             ORDER BY u.name, d.name",
        )?;
        let rows = stmt.query_map([user], |r| {
            Ok(Device {
                name: r.get(0)?,
                user: r.get(1)?,
                created: r.get(2)?,
                last_seen: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Returns false if there is no such device, or it isn't `user`'s, when
    /// one is given.
    pub fn remove_device(&self, name: &str, user: Option<i64>) -> Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM devices WHERE name = ?1 AND (?2 IS NULL OR user_id = ?2)",
            params![name, user],
        )? > 0)
    }

    /// Runs SQL on the connection, for tests that need a broken database
    /// (a dropped table, a trigger that fails writes) to reach error paths.
    #[cfg(test)]
    pub fn break_with(&self, sql: &str) {
        self.conn.execute_batch(sql).unwrap();
    }

    /// Writes a consistent copy of the database to `path`.
    pub fn backup_to(&self, path: &Path) -> Result<()> {
        let path = path.to_str().context("backup path is not valid UTF-8")?;
        self.conn.execute("VACUUM INTO ?1", [path])?;
        Ok(())
    }
}

/// A fingerprint of an item's text, to skip rewriting unchanged items.
fn digest(item: &NewItem) -> String {
    let media = media_json(item.media.as_ref());
    let mut fields = vec![
        Some(item.title.as_str()),
        item.url.as_deref(),
        item.author.as_deref(),
        item.summary.as_deref(),
        item.content.as_deref(),
    ];
    // Only when there is some, so items without media keep the digests
    // stored before pressbox knew about media.
    if media.is_some() {
        fields.push(media.as_deref());
    }
    hash_fields(&fields)
}

/// A `next_cursor` from `items`, the (published, id) of the last item sent,
/// or a `next` from `changes`, the number of the last change and when that
/// was.
fn parse_cursor(cursor: &str) -> Result<(i64, i64)> {
    cursor
        .rsplit_once('.')
        .and_then(|(p, i)| Some((p.parse().ok()?, i.parse().ok()?)))
        .ok_or_else(|| anyhow::Error::new(BadCursor))
}

/// A `cursor` or `since` that isn't one the server gave out.
#[derive(Debug)]
pub struct BadCursor;

impl std::fmt::Display for BadCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid cursor")
    }
}

impl std::error::Error for BadCursor {}

/// Text indexed for search: the content without markup, or the summary
/// when there is no content (a summary is usually the start of the content,
/// so indexing both doubles the index for nothing).
fn search_body(summary: Option<&str>, content: Option<&str>) -> String {
    content
        .filter(|c| !c.trim().is_empty())
        .or(summary)
        .map(sanitize::text)
        .unwrap_or_default()
}

/// Turns user input into an FTS5 query: every word must appear, as a prefix.
/// Quoting each word means punctuation and FTS5 syntax are matched literally
/// instead of causing errors.
fn fts_query(input: &str) -> Option<String> {
    let words: Vec<String> = input
        .split_whitespace()
        .map(|w| w.replace('"', ""))
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// SQL conditions for an item query's filters (not its paging), joined
/// with `AND` after `items i {index} {USER_JOINS}`. `args` starts with the
/// user's id, for `?1`; the rest follow the clauses' `?`s in order.
struct Filters {
    clauses: Vec<&'static str>,
    args: Vec<Box<dyn ToSql>>,
    /// An index hint for `items i`, or "".
    index: &'static str,
}

impl Filters {
    /// `paged`: the query reads one page, newest first, rather than every
    /// match, which changes the best plan for a search.
    fn new(user: i64, query: &ItemQuery, paged: bool) -> Self {
        let mut clauses = vec![VISIBLE];
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(user)];
        let mut index = "";
        if let Some(feed) = &query.feed {
            clauses.push("s.feed_id = ?");
            args.push(Box::new(feed.clone()));
        }
        if let Some(tag) = &query.tag {
            clauses.push("EXISTS (SELECT 1 FROM json_each(s.tags) WHERE value = ?)");
            args.push(Box::new(tag.clone()));
        }
        if let Some(unread) = query.unread {
            clauses.push("COALESCE(st.read, 0) = ?");
            args.push(Box::new(!unread));
        }
        match query.starred {
            // Start from the user's stars instead of scanning every item.
            Some(true) => clauses.push(
                "i.id IN (SELECT item_id FROM item_state WHERE user_id = ?1 AND starred = 1)",
            ),
            Some(false) => clauses.push("COALESCE(st.starred, 0) = 0"),
            None => {}
        }
        match query.media {
            Some(true) => clauses.push("i.media IS NOT NULL"),
            Some(false) => clauses.push("i.media IS NULL"),
            None => {}
        }
        match query.in_progress {
            // Start from the user's positions instead of scanning every item.
            Some(true) => clauses.push(
                "i.id IN (SELECT item_id FROM item_state
                          WHERE user_id = ?1 AND position > 0 AND read = 0)",
            ),
            Some(false) => {
                clauses.push("(COALESCE(st.position, 0) = 0 OR COALESCE(st.read, 0) = 1)");
            }
            None => {}
        }
        if let Some(fts) = query.q.as_deref().and_then(fts_query) {
            if paged && query.feed.is_none() && query.starred != Some(true) {
                // Walk items newest first and stop after a page, checking
                // each against the matches, rather than sorting every match:
                // a common word matches most items (300ms -> 16ms on 100k
                // items), and no match at all costs one index scan (~5ms).
                // A feed or starred filter has a narrower index to start from.
                index = "INDEXED BY items_by_date";
                clauses.push("+i.id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)");
            } else {
                clauses.push("i.id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH ?)");
            }
            args.push(Box::new(fts));
        }
        Self {
            clauses,
            args,
            index,
        }
    }
}

/// Item columns as one user sees them, from `items i` with [`USER_JOINS`].
const ITEM_COLUMNS: &str =
    "i.id, COALESCE(s.feed_id, i.source), i.title, i.url, i.author, i.summary,
     i.published, COALESCE(st.read, 0), COALESCE(st.starred, 0), i.media,
     COALESCE(st.position, 0)";

/// Follows `items i`: joins each item with one user's subscription (`s`)
/// and state (`st`). Needs `?1` bound to the user's id.
const USER_JOINS: &str = "
     LEFT JOIN subscriptions s ON s.source = i.source AND s.user_id = ?1
     LEFT JOIN item_state st ON st.item_id = i.id AND st.user_id = ?1";

/// Adds an item's text to the search index: (rowid, title, body).
const FTS_INSERT: &str = "INSERT INTO items_fts (rowid, title, body) VALUES (?1, ?2, ?3)";
/// Removes an item from the search index before it is indexed again.
const FTS_DELETE: &str = "DELETE FROM items_fts WHERE rowid = ?1";

/// The parts of a user's state for an item.
#[derive(Debug, Clone, Copy)]
enum Column {
    Read,
    Starred,
    Position,
}

impl Column {
    /// Its `item_state` column; with `_at`, the one for when it changed.
    /// Only these fixed names are ever put in SQL.
    const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Starred => "starred",
            Self::Position => "position",
        }
    }
}

/// What came of asking for a feed.
#[derive(Debug, PartialEq, Eq)]
pub enum Requested {
    Added(FeedRequest),
    /// The user follows it already.
    Followed,
    /// The user has [`MAX_FEED_REQUESTS`] already.
    TooMany,
}

/// What came of changing a user's state for an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    Done,
    /// A later change is stored already.
    Stale,
    /// The user can't see the item, or there is none.
    NoItem,
}

/// Lets clients ask for the artwork at `url`, by its id.
fn add_image(conn: &Connection, url: &str) -> Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO images (id, url) VALUES (?1, ?2)")?
        .execute([&images::id(url), url])?;
    Ok(())
}

/// Records that a user's queue changed, and returns the change's number.
fn record_queue_change(conn: &Connection, user: i64) -> Result<i64> {
    conn.execute(
        "DELETE FROM changes WHERE item_id = 0 AND user_id = ?1",
        [user],
    )?;
    conn.execute(
        "INSERT INTO changes (user_id, item_id) VALUES (?1, 0)",
        [user],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The feed URLs each user follows, with the removed ones they kept.
fn followed(conn: &Connection) -> Result<HashMap<i64, BTreeSet<(String, bool)>>> {
    let mut stmt = conn.prepare(
        "SELECT u.id, s.source, s.archived FROM users u
         LEFT JOIN subscriptions s ON s.user_id = u.id",
    )?;
    let mut feeds: HashMap<i64, BTreeSet<(String, bool)>> = HashMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let user = feeds.entry(row.get(0)?).or_default();
        if let Some(source) = row.get(1)? {
            user.insert((source, row.get(2)?));
        }
    }
    Ok(feeds)
}

/// A user sees items of the feeds they follow, of removed feeds only their
/// starred ones, and every item they starred.
const VISIBLE: &str =
    "((s.feed_id IS NOT NULL AND (s.archived = 0 OR st.starred = 1)) OR st.starred = 1)";

/// Removes what nobody needs any more: removed feeds a user has no starred
/// items in, items no followed feed has and nobody starred, and sources
/// with neither subscribers nor items.
fn collect_garbage(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DELETE FROM subscriptions WHERE archived = 1 AND NOT EXISTS (
             SELECT 1 FROM items i JOIN item_state st ON st.item_id = i.id
             WHERE i.source = subscriptions.source AND st.user_id = subscriptions.user_id
               AND st.starred = 1);
         DELETE FROM items
         WHERE source NOT IN (SELECT source FROM subscriptions WHERE archived = 0)
           AND id NOT IN (SELECT item_id FROM item_state WHERE starred = 1);
         DELETE FROM sources
         WHERE url NOT IN (SELECT source FROM subscriptions)
           AND NOT EXISTS (SELECT 1 FROM items WHERE source = sources.url);",
    )?;
    Ok(())
}

/// An [`AuthUser`] from `id, name, admin` columns, without a device.
fn user_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AuthUser> {
    Ok(AuthUser {
        id: r.get(0)?,
        name: r.get(1)?,
        admin: r.get(2)?,
        device: None,
    })
}

fn item_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        feed_id: r.get(1)?,
        title: r.get(2)?,
        url: r.get(3)?,
        author: r.get(4)?,
        summary: r.get(5)?,
        published: r.get(6)?,
        read: r.get(7)?,
        starred: r.get(8)?,
        // Written by `media_json`; unreadable JSON (from a newer pressboxd)
        // is left out rather than failing the list.
        media: r
            .get::<_, Option<String>>(9)?
            .and_then(|m| serde_json::from_str::<Media>(&m).ok())
            .map(|media| Media {
                image_id: media.image.as_deref().map(images::id),
                ..media
            }),
        position: r.get(10)?,
        content: r.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> Config {
        Config::parse(text).unwrap()
    }

    fn item(guid: &str, published: Option<i64>) -> NewItem {
        NewItem {
            guid: guid.into(),
            title: format!("title {guid}"),
            url: Some(format!("https://example.com/{guid}")),
            author: None,
            summary: Some("<p>summary</p>".into()),
            content: Some("<p>content</p>".into()),
            published,
            media: None,
        }
    }

    #[test]
    fn pages_by_cursor() {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!("[feeds.a]\nurl = \"{A}\"")))
            .unwrap();
        // Several items share each time, so the id has to break ties.
        let items: Vec<_> = (0..25).map(|n| item(&n.to_string(), Some(n / 3))).collect();
        db.upsert_items(A, 0, &items).unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let all: Vec<i64> = db
            .items(
                user,
                &ItemQuery {
                    limit: Some(100),
                    ..ItemQuery::default()
                },
            )
            .unwrap()
            .items
            .iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(all.len(), 25);

        let (mut seen, mut cursor, mut pages) = (Vec::new(), None, 0);
        loop {
            let page = db
                .items(
                    user,
                    &ItemQuery {
                        limit: Some(4),
                        // Ignored when there is a cursor.
                        offset: cursor.is_some().then_some(3),
                        cursor,
                        ..ItemQuery::default()
                    },
                )
                .unwrap();
            pages += 1;
            if pages > 1 {
                assert_eq!(page.next_offset, None, "cursor pages give cursors");
            }
            seen.extend(page.items.iter().map(|i| i.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, all, "every item once, in order");
        assert_eq!(pages, 7);

        let first = db
            .items(
                user,
                &ItemQuery {
                    limit: Some(4),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        assert_eq!(first.next_offset, Some(4), "offset paging still works");
        assert!(first.next_cursor.is_some());

        for bad in ["", "x", "1", "1.x", "a.2"] {
            let err = db
                .items(
                    user,
                    &ItemQuery {
                        cursor: Some(bad.into()),
                        ..ItemQuery::default()
                    },
                )
                .unwrap_err();
            assert!(err.is::<BadCursor>(), "{bad:?}: {err:#}");
        }
    }

    #[test]
    fn marks_a_list_read_from_an_item_down() {
        let (mut db, chris, anna) = two_users();
        // a1..a5, newest first is a5; a2 and a3 share a time, so the id
        // decides their order.
        let items: Vec<_> = [1, 2, 2, 4, 5]
            .iter()
            .enumerate()
            .map(|(n, &t)| item(&format!("a{}", n + 1), Some(t)))
            .collect();
        db.upsert_items(A, 0, &items).unwrap();
        db.upsert_items(B, 0, &[item("b1", Some(3))]).unwrap();
        db.upsert_items(C, 0, &[item("c1", Some(9))]).unwrap();
        let list = |user, query: &ItemQuery| -> Vec<String> {
            titles(&db.items(user, query).unwrap())
                .into_iter()
                .map(|t| t.trim_start_matches("title ").to_owned())
                .collect()
        };
        let feed_a = ItemQuery {
            feed: Some("a".into()),
            ..q()
        };
        assert_eq!(list(chris, &feed_a), ["a5", "a4", "a3", "a2", "a1"]);
        let id = |title: &str| {
            let page = db.items(chris, &q()).unwrap();
            page.items
                .iter()
                .find(|i| i.title == format!("title {title}"))
                .unwrap()
                .id
        };

        // From a3 down, in feed a only: a3 and the older a2 (same time,
        // lower id) and a1. Already-read items don't count.
        db.set_read(chris, id("a1"), true, 0).unwrap();
        assert_eq!(db.mark_read(chris, &feed_a, Some(id("a3")), 0).unwrap(), 2);
        let unread = ItemQuery {
            unread: Some(true),
            ..q()
        };
        assert_eq!(
            list(chris, &unread),
            ["a5", "a4", "b1"],
            "b1 is another feed"
        );
        assert_eq!(list(anna, &unread).len(), 7, "anna's state is her own");

        // Every list filter applies; search too.
        let search = ItemQuery {
            q: Some("b1".into()),
            ..q()
        };
        assert_eq!(db.mark_read(chris, &search, None, 0).unwrap(), 1);
        assert_eq!(list(chris, &unread), ["a5", "a4"]);

        // An item the user can't see marks nothing.
        let c1 = db.items(anna, &q()).unwrap().items[0].id;
        assert_eq!(db.mark_read(chris, &q(), Some(c1), 0).unwrap(), 0);
        assert_eq!(list(chris, &unread), ["a5", "a4"]);

        // No `from`: the whole list, however many pages.
        assert_eq!(db.mark_read(chris, &q(), None, 0).unwrap(), 2);
        assert!(list(chris, &unread).is_empty());
        assert!(db.feeds(chris).unwrap().iter().all(|f| f.unread == 0));
    }

    #[test]
    fn source_digests_are_kept() {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!("[feeds.a]\nurl = \"{A}\"")))
            .unwrap();
        let one = (item("1", Some(1)), "d1".to_owned());
        db.upsert_fetched(A, 0, std::slice::from_ref(&one)).unwrap();
        assert_eq!(db.source_digests(A).unwrap()["1"], "d1");

        // Same text, new source digest (say, after an upgrade): recorded
        // without rewriting the item.
        let again = (one.0.clone(), "d2".to_owned());
        assert_eq!(db.upsert_fetched(A, 0, &[again]).unwrap(), 0);
        assert_eq!(db.source_digests(A).unwrap()["1"], "d2");

        // Items stored without one aren't listed, so they get sanitized.
        db.upsert_items(A, 0, &[item("2", Some(2))]).unwrap();
        assert!(!db.source_digests(A).unwrap().contains_key("2"));
    }

    const A: &str = "https://a.example/feed";
    const B: &str = "https://b.example/feed";
    const C: &str = "https://c.example/feed";

    /// chris (admin) and anna share feed `a`; chris also has `b`, anna `c`.
    const TWO_USERS: &str = r#"
        [feeds.a]
        url = "https://a.example/feed"
        tags = ["tech"]
        [users.chris]
        admin = true
        [users.chris.feeds.b]
        url = "https://b.example/feed"
        title = "Bee"
        refresh_interval = 600
        [users.anna]
        [users.anna.feeds.c]
        url = "https://c.example/feed"
        [users.anna.feeds.also-b]
        url = "https://b.example/feed"
        refresh_interval = 3600
    "#;

    fn two_users() -> (Db, i64, i64) {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(TWO_USERS)).unwrap();
        let chris = db.user("chris").unwrap().unwrap().id;
        let anna = db.user("anna").unwrap().unwrap().id;
        (db, chris, anna)
    }

    fn q() -> ItemQuery {
        ItemQuery::default()
    }

    fn titles(page: &ItemPage) -> Vec<String> {
        page.items.iter().map(|i| i.title.clone()).collect()
    }

    #[test]
    fn single_user_by_default() {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config("[feeds.a]\nurl = \"https://a.example/feed\""))
            .unwrap();
        let users = db.users().unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!((users[0].name.as_str(), users[0].admin), ("default", true));
        let only = db.only_user().unwrap().unwrap();
        assert_eq!(db.feeds(only.id).unwrap()[0].id, "a");
        assert_eq!(db.static_token_user(None).unwrap().unwrap().name, "default");
    }

    #[test]
    fn users_see_only_their_feeds_and_state() {
        let (mut db, chris, anna) = two_users();
        db.upsert_items(A, 0, &[item("a1", Some(3)), item("a2", Some(2))])
            .unwrap();
        db.upsert_items(B, 0, &[item("b1", Some(1))]).unwrap();
        db.upsert_items(C, 0, &[item("c1", Some(4))]).unwrap();

        let ids = |u| {
            db.feeds(u)
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(chris), ["a", "b"]);
        assert_eq!(ids(anna), ["a", "also-b", "c"]);
        assert_eq!(
            titles(&db.items(chris, &q()).unwrap()),
            ["title a1", "title a2", "title b1"]
        );
        let anna_items = db.items(anna, &q()).unwrap();
        assert_eq!(
            titles(&anna_items),
            ["title c1", "title a1", "title a2", "title b1"]
        );
        assert_eq!(
            anna_items.items[3].feed_id, "also-b",
            "each user's own feed id"
        );

        // anna's private feed is invisible to chris, even by id.
        let c1 = anna_items.items[0].id;
        assert!(db.item(chris, c1).unwrap().is_none());
        assert!(!db.set_read(chris, c1, true, 0).unwrap());
        assert!(!db.set_starred(chris, c1, true, 0).unwrap());

        // Read state is per user.
        let a1 = anna_items.items[1].id;
        db.set_read(chris, a1, true, 0).unwrap();
        assert!(db.item(chris, a1).unwrap().unwrap().read);
        assert!(!db.item(anna, a1).unwrap().unwrap().read);
        let unread = |u| {
            db.feeds(u)
                .unwrap()
                .into_iter()
                .find(|f| f.id == "a")
                .unwrap()
                .unread
        };
        assert_eq!((unread(chris), unread(anna)), (1, 2));
        assert_eq!(db.mark_feed_read(anna, "a", 0).unwrap(), Some(2));
        assert_eq!(
            db.mark_feed_read(anna, "b", 0).unwrap(),
            None,
            "not anna's feed id"
        );
        assert_eq!((unread(chris), unread(anna)), (1, 0));
        // Only what was still unread counts: chris had read one of two.
        assert_eq!(db.mark_feed_read(chris, "a", 0).unwrap(), Some(1));
        assert_eq!(db.mark_feed_read(chris, "a", 0).unwrap(), Some(0));
        // Marking read keeps a star.
        db.set_starred(anna, a1, true, 0).unwrap();
        db.set_read(anna, a1, false, 0).unwrap();
        assert_eq!(db.mark_feed_read(anna, "a", 0).unwrap(), Some(1));
        let starred = db.item(anna, a1).unwrap().unwrap();
        assert!(starred.read && starred.starred);
        db.set_starred(anna, a1, false, 0).unwrap();
        db.set_read(chris, a1, false, 0).unwrap();

        // Filters work per user.
        let unread_a = ItemQuery {
            feed: Some("a".into()),
            unread: Some(true),
            ..q()
        };
        assert_eq!(db.items(chris, &unread_a).unwrap().items.len(), 1);
        assert_eq!(db.items(anna, &unread_a).unwrap().items.len(), 0);
        let tagged = ItemQuery {
            tag: Some("tech".into()),
            ..q()
        };
        assert_eq!(db.items(anna, &tagged).unwrap().items.len(), 2);
        let search = ItemQuery {
            q: Some("c1".into()),
            ..q()
        };
        assert_eq!(db.items(anna, &search).unwrap().items.len(), 1);
        assert!(
            db.items(chris, &search).unwrap().items.is_empty(),
            "search respects visibility"
        );
    }

    #[test]
    fn a_url_is_fetched_once_at_the_shortest_interval() {
        let (db, _, _) = two_users();
        let due = db.due_targets(0, 1800).unwrap();
        let urls: Vec<&str> = due.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(urls, [A, B, C]);
        let b = due.iter().find(|t| t.url == B).unwrap();
        assert_eq!(b.interval, 600, "chris asked for 600, anna 3600");
        assert_eq!(due.iter().find(|t| t.url == A).unwrap().interval, 1800);
        assert_eq!(db.counts().unwrap().feeds, 3);
    }

    #[test]
    fn a_renamed_feed_keeps_its_items_once() {
        const URL: &str = "https://a.example/feed";
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!("[feeds.old]\nurl = \"{URL}\"")))
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        db.upsert_items(URL, 0, &[item("1", Some(1)), item("2", Some(2))])
            .unwrap();
        let all = ItemQuery::default();
        let starred = db.items(user, &all).unwrap().items[0].id;
        db.set_starred(user, starred, true, 0).unwrap();
        db.set_read(user, starred, true, 0).unwrap();

        // The same URL under a new id: one feed, each item once, state kept.
        db.sync(&config(&format!("[feeds.new]\nurl = \"{URL}\"")))
            .unwrap();
        let feeds = db.feeds(user).unwrap();
        assert_eq!(feeds.len(), 1, "{feeds:?}");
        assert_eq!(
            (feeds[0].id.as_str(), feeds[0].archived, feeds[0].unread),
            ("new", false, 1)
        );
        let items = db.items(user, &all).unwrap().items;
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items.iter().all(|i| i.feed_id == "new"));
        assert!(items[0].starred && items[0].read);

        // An id moved onto another feed's URL takes that feed's place too.
        db.sync(&config(&format!(
            "[feeds.new]\nurl = \"{URL}\"\n[feeds.other]\nurl = \"https://b.example/\""
        )))
        .unwrap();
        db.sync(&config(&format!("[feeds.other]\nurl = \"{URL}\"")))
            .unwrap();
        let feeds = db.feeds(user).unwrap();
        assert_eq!(feeds.len(), 1, "{feeds:?}");
        assert_eq!(feeds[0].id, "other");
        assert_eq!(db.items(user, &all).unwrap().items.len(), 2);
    }

    #[test]
    fn removed_feeds_are_archived_per_user() {
        let (mut db, chris, anna) = two_users();
        db.upsert_items(A, 0, &[item("a1", Some(2)), item("a2", Some(1))])
            .unwrap();
        let a1 = db.items(chris, &q()).unwrap().items[0].id;
        db.set_starred(anna, a1, true, 0).unwrap();
        db.record_fetch(
            A,
            1,
            &FetchResult {
                etag: Some("\"e\"".into()),
                next_fetch: 100,
                ..Default::default()
            },
        )
        .unwrap();

        // Feed `a` stops being shared: chris keeps it as his own, anna drops it.
        let without_a = TWO_USERS.replace(
            "[feeds.a]\n        url = \"https://a.example/feed\"\n        tags = [\"tech\"]\n",
            "",
        ) + "\n[users.chris.feeds.a]\nurl = \"https://a.example/feed\"\n";
        db.sync(&config(&without_a)).unwrap();
        let anna_a = db
            .feeds(anna)
            .unwrap()
            .into_iter()
            .find(|f| f.id == "a")
            .unwrap();
        assert!(anna_a.archived);
        assert_eq!(anna_a.total, 1, "only her starred item");
        assert_eq!(
            titles(
                &db.items(
                    anna,
                    &ItemQuery {
                        feed: Some("a".into()),
                        ..q()
                    }
                )
                .unwrap()
            ),
            ["title a1"]
        );
        assert_eq!(
            db.items(
                chris,
                &ItemQuery {
                    feed: Some("a".into()),
                    ..q()
                }
            )
            .unwrap()
            .items
            .len(),
            2
        );
        let due = db.due_targets(100, 60).unwrap();
        assert_eq!(
            due.iter().find(|t| t.url == A).unwrap().etag.as_deref(),
            Some("\"e\""),
            "still followed by chris"
        );

        // Unstarring her last item drops the feed for anna only.
        db.set_starred(anna, a1, false, 0).unwrap();
        assert!(db.feeds(anna).unwrap().iter().all(|f| f.id != "a"));
        assert_eq!(
            db.items(chris, &q())
                .unwrap()
                .items
                .iter()
                .filter(|i| i.feed_id == "a")
                .count(),
            2
        );
    }

    #[test]
    fn unfollowed_urls_are_cleaned_up_and_refetched_fully_when_followed_again() {
        let mut db = Db::open_in_memory().unwrap();
        let one = "[feeds.a]\nurl = \"https://a.example/feed\"";
        db.sync(&config(one)).unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        db.upsert_items(A, 0, &[item("1", Some(1)), item("2", Some(2))])
            .unwrap();
        let starred = db.items(user, &q()).unwrap().items[0].id;
        db.set_starred(user, starred, true, 0).unwrap();
        db.record_fetch(
            A,
            1,
            &FetchResult {
                etag: Some("\"e\"".into()),
                last_modified: Some("yesterday".into()),
                next_fetch: 100,
                ..Default::default()
            },
        )
        .unwrap();

        db.sync(&config("")).unwrap();
        let feeds = db.feeds(user).unwrap();
        assert!(feeds[0].archived);
        assert_eq!(db.counts().unwrap().items, 1, "unstarred item deleted");
        assert!(
            db.due_targets(i64::MAX, 60).unwrap().is_empty(),
            "archived feeds are not fetched"
        );

        db.sync(&config(one)).unwrap();
        let target = &db.due_targets(0, 60).unwrap()[0];
        assert_eq!(
            (target.etag.clone(), target.last_modified.clone()),
            (None, None)
        );
        assert!(!db.feeds(user).unwrap()[0].archived);

        db.sync(&config("")).unwrap();
        db.set_starred(user, starred, false, 0).unwrap();
        assert!(db.feeds(user).unwrap().is_empty());
        assert_eq!(db.counts().unwrap().items, 0);
        let sources: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sources, 0, "unused URLs are forgotten");
    }

    #[test]
    fn removing_a_user_removes_their_devices_and_state() {
        let (mut db, chris, anna) = two_users();
        db.upsert_items(A, 0, &[item("a1", Some(1))]).unwrap();
        let a1 = db.items(anna, &q()).unwrap().items[0].id;
        db.set_starred(anna, a1, true, 0).unwrap();
        db.add_device(anna, "phone", "h1", 0).unwrap();
        db.add_device(chris, "laptop", "h2", 0).unwrap();

        let only_chris = TWO_USERS[..TWO_USERS.find("[users.anna]").unwrap()].to_owned();
        db.sync(&config(&only_chris)).unwrap();
        assert!(db.user("anna").unwrap().is_none());
        assert_eq!(db.authenticate("h1", 1).unwrap(), None);
        assert_eq!(db.devices(None).unwrap().len(), 1);
        let states: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM item_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(states, 0);
        assert_eq!(db.feeds(chris).unwrap().len(), 2);
    }

    #[test]
    fn devices_belong_to_users() {
        let (db, chris, anna) = two_users();
        assert_eq!(db.add_device(chris, "phone", "h1", 1).unwrap(), "phone");
        assert_eq!(
            db.add_device(anna, "phone", "h2", 2).unwrap(),
            "phone-2",
            "names are global"
        );
        let who = db.authenticate("h2", 100).unwrap().unwrap();
        assert_eq!(
            (who.name.as_str(), who.admin, who.device.as_deref()),
            ("anna", false, Some("phone-2"))
        );
        assert!(db.authenticate("h1", 100).unwrap().unwrap().admin);
        assert_eq!(db.authenticate("nope", 100).unwrap(), None);
        db.authenticate("h2", 130).unwrap();
        let devices = db.devices(None).unwrap();
        assert_eq!(
            (devices[0].user.as_str(), devices[0].last_seen),
            ("anna", Some(100))
        );
        assert!(db.remove_device("phone", None).unwrap());
        assert!(!db.remove_device("phone", None).unwrap());
        assert_eq!(db.static_token_user(None).unwrap().unwrap().name, "chris");
        let anna = db.static_token_user(Some("anna")).unwrap().unwrap();
        assert_eq!((anna.name.as_str(), anna.admin), ("anna", false));
        assert!(db.static_token_user(Some("nobody")).unwrap().is_none());
        assert!(db.only_user().unwrap().is_none());
        let users = db.users().unwrap();
        assert_eq!(
            (users[0].name.as_str(), users[0].devices, users[0].feeds),
            ("anna", 1, 3)
        );
        assert_eq!(db.counts().unwrap().users, 2);
    }

    #[test]
    fn upsert_and_prune() {
        let (mut db, chris, anna) = two_users();
        assert_eq!(
            db.upsert_items(A, 100, &[item("1", Some(10)), item("2", None)])
                .unwrap(),
            2
        );
        let page = db.items(chris, &q()).unwrap();
        assert_eq!(page.items[0].published, 100, "undated item uses first-seen");
        let mut renamed = item("1", Some(10));
        renamed.title = "renamed".into();
        assert_eq!(db.upsert_items(A, 200, &[renamed]).unwrap(), 0);
        assert_eq!(
            db.items(
                chris,
                &ItemQuery {
                    q: Some("renamed".into()),
                    ..q()
                }
            )
            .unwrap()
            .items
            .len(),
            1
        );
        assert_eq!(page.items[0].content, None, "lists leave out content");
        assert_eq!(
            db.item(chris, page.items[1].id)
                .unwrap()
                .unwrap()
                .content
                .as_deref(),
            Some("<p>content</p>")
        );

        let many: Vec<_> = (0..10)
            .map(|n| item(&format!("m{n}"), Some(1000 + n)))
            .collect();
        db.upsert_items(A, 0, &many).unwrap();
        let oldest = db.items(chris, &q()).unwrap().items.last().unwrap().id;
        db.set_starred(anna, oldest, true, 0).unwrap();
        db.prune(A, 3, None).unwrap();
        let left = db.items(chris, &q()).unwrap().items;
        assert_eq!(left.len(), 4, "3 newest + one anna starred");
        assert!(left.iter().any(|i| i.id == oldest));
    }

    #[test]
    fn full_articles() {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!(
            "[feeds.a]\nurl = \"{A}\"\nfull_text = true\n[feeds.b]\nurl = \"{B}\""
        )))
        .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let due = db.due_targets(i64::MAX, 1800).unwrap();
        let wants = |url| due.iter().find(|t| t.url == url).unwrap().full_text;
        assert!(wants(A) && !wants(B));

        db.upsert_items(A, 0, &[item("1", Some(10)), item("2", Some(20))])
            .unwrap();
        let pending = db.full_text_pending(A, 10).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].1, "https://example.com/2", "newest first");
        let (one, two) = (pending[1].0, pending[0].0);
        db.store_full_text(one, Some("<p>the whole zeppelin story</p>"))
            .unwrap();
        db.store_full_text(two, None).unwrap();
        assert!(
            db.full_text_pending(A, 10).unwrap().is_empty(),
            "failures aren't retried"
        );

        let content = |db: &Db, id| db.item(user, id).unwrap().unwrap().content;
        assert_eq!(
            content(&db, one).as_deref(),
            Some("<p>the whole zeppelin story</p>")
        );
        assert_eq!(
            content(&db, two).as_deref(),
            Some("<p>content</p>"),
            "fell back"
        );

        // An edited entry keeps its article, and search still finds it.
        let mut edited = item("1", Some(10));
        edited.content = Some("<p>edited</p>".into());
        db.upsert_items(A, 0, &[edited]).unwrap();
        assert_eq!(
            content(&db, one).as_deref(),
            Some("<p>the whole zeppelin story</p>")
        );
        let found = db
            .items(
                user,
                &ItemQuery {
                    q: Some("zeppelin".into()),
                    ..q()
                },
            )
            .unwrap();
        assert_eq!(found.items.len(), 1);
    }

    #[test]
    fn prune_by_age() {
        let (mut db, chris, anna) = two_users();
        let items: Vec<_> = (0..6)
            .map(|n| item(&format!("a{n}"), Some(n * 100)))
            .collect();
        db.upsert_items(A, 0, &items).unwrap();
        let page = db.items(chris, &q()).unwrap().items;
        let old_starred = page.last().unwrap().id; // published 0
        db.set_starred(anna, old_starred, true, 0).unwrap();
        // Older than 300 goes, unless starred; the count limit still applies.
        assert_eq!(db.prune(A, 500, Some(300)).unwrap(), 2);
        let left: Vec<_> = db
            .items(chris, &q())
            .unwrap()
            .items
            .iter()
            .map(|i| i.published)
            .collect();
        assert_eq!(left, [500, 400, 300, 0]);
        assert_eq!(db.prune(A, 2, Some(300)).unwrap(), 1);
        assert_eq!(db.items(chris, &q()).unwrap().items.len(), 3);
    }

    #[test]
    fn feeds_count_episodes_apart() {
        let (mut db, chris, anna) = two_users();
        let mut items: Vec<_> = (0..3)
            .map(|n| NewItem {
                media: Some(Media::default()),
                ..item(&format!("e{n}"), Some(n * 100))
            })
            .collect();
        items.push(item("news", Some(500)));
        db.upsert_items(A, 0, &items).unwrap();
        let newest_episode = db
            .items(chris, &q())
            .unwrap()
            .items
            .into_iter()
            .find(|i| i.media.is_some())
            .unwrap()
            .id;
        db.set_read(chris, newest_episode, true, 0).unwrap();
        let counts = |user| {
            let feed = db
                .feeds(user)
                .unwrap()
                .into_iter()
                .find(|f| f.url == A)
                .unwrap();
            (feed.total, feed.episodes, feed.unread, feed.unread_episodes)
        };
        assert_eq!(counts(chris), (4, 3, 3, 2));
        assert_eq!(counts(anna), (4, 3, 4, 3), "read state is per user");
    }

    fn episode(guid: &str, published: i64) -> NewItem {
        NewItem {
            media: Some(Media::default()),
            ..item(guid, Some(published))
        }
    }

    const NOW: i64 = 4_000_000_000;

    /// What changed for `user` since `since`, which moves on to the answer's
    /// `next`.
    fn sync(db: &Db, user: i64, since: &mut String) -> Changes {
        let changes = db.changes(user, Some(since), None, NOW).unwrap();
        since.clone_from(&changes.next);
        changes
    }

    fn ids(changes: &Changes) -> Vec<i64> {
        changes.items.iter().map(|i| i.id).collect()
    }

    #[test]
    fn reports_what_changed() {
        let (mut db, chris, anna) = two_users();
        let start = |db: &Db, user| {
            let start = db.changes(user, None, None, NOW).unwrap();
            assert!(start.items.is_empty() && !start.reset && !start.more);
            start.next
        };
        let (mut c, mut a) = (start(&db, chris), start(&db, anna));
        assert_eq!(ids(&sync(&db, chris, &mut c)), [0; 0], "nothing yet");

        // New items, for those who follow the feed.
        let a_url = db.feeds(chris).unwrap()[0].url.clone();
        let both = [episode("a1", 1), episode("a2", 2)];
        db.upsert_items(&a_url, 1, &both).unwrap();
        let news = sync(&db, chris, &mut c);
        let [a1, a2] = ids(&news)[..] else {
            panic!("{news:?}")
        };
        assert_eq!(ids(&sync(&db, anna, &mut a)), [a1, a2]);
        // Fetched again unchanged: nothing to say.
        db.upsert_items(&a_url, 2, &both).unwrap();
        assert_eq!(ids(&sync(&db, chris, &mut c)), [0; 0]);

        // State is the user's own, and told once however often it changed.
        db.set_read(chris, a1, true, 10).unwrap();
        db.set_position(chris, a1, 30, 10).unwrap();
        db.set_starred(chris, a1, true, 10).unwrap();
        let mine = sync(&db, chris, &mut c);
        assert_eq!(ids(&mine), [a1]);
        let one = &mine.items[0];
        assert!(one.read && one.starred && one.position == 30);
        assert_eq!(one.content, None);
        assert_eq!(mine.queue, None);
        assert_eq!(ids(&sync(&db, anna, &mut a)), [0; 0]);
        // Set to what it was: no change.
        db.set_starred(chris, a1, true, 11).unwrap();
        assert_eq!(ids(&sync(&db, chris, &mut c)), [0; 0]);

        // The item and its state both changed: still listed once.
        let mut edited = episode("a1", 1);
        edited.title = "edited".into();
        db.upsert_items(&a_url, 3, &[edited]).unwrap();
        db.set_starred(chris, a1, false, 12).unwrap();
        assert_eq!(ids(&sync(&db, chris, &mut c)), [a1]);

        // Up Next, and an episode leaving it when read.
        db.set_queue(chris, &[a2, a1], 20).unwrap();
        assert_eq!(sync(&db, chris, &mut c).queue, Some(vec![a2, a1]));
        db.set_read(chris, a2, true, 21).unwrap();
        let after = sync(&db, chris, &mut c);
        assert_eq!((ids(&after), after.queue), (vec![a2], Some(vec![a1])));
        assert_eq!(sync(&db, anna, &mut a).queue, None);

        // Marking lists read.
        assert_eq!(db.mark_feed_read(anna, "a", 5).unwrap(), Some(2));
        let mut read = ids(&sync(&db, anna, &mut a));
        read.sort_unstable();
        assert_eq!(read, [a1, a2]);

        // Pruned.
        db.set_queue(chris, &[], 30).unwrap();
        sync(&db, chris, &mut c);
        db.prune(&a_url, 1, None).unwrap();
        assert_eq!(sync(&db, chris, &mut c).removed, [a1]);
        assert_eq!(sync(&db, anna, &mut a).removed, [a1]);
    }

    #[test]
    fn changes_come_in_pages() {
        let (mut db, chris, _) = two_users();
        let mut since = db.changes(chris, None, None, NOW).unwrap().next;
        let url = db.feeds(chris).unwrap()[0].url.clone();
        let items: Vec<_> = (0..5).map(|n| item(&format!("p{n}"), Some(n))).collect();
        db.upsert_items(&url, 1, &items).unwrap();
        let mut sizes = Vec::new();
        loop {
            let page = db.changes(chris, Some(&since), Some(2), NOW).unwrap();
            sizes.push(page.items.len());
            since = page.next;
            if !page.more {
                break;
            }
        }
        assert_eq!(sizes, [2, 2, 1]);
        assert!(sync(&db, chris, &mut since).items.is_empty());
        let bad = db.changes(chris, Some("yesterday"), None, NOW).unwrap_err();
        assert!(bad.is::<BadCursor>());
    }

    #[test]
    fn starts_over_when_changes_cant_be_told() {
        const ONE: &str = "[feeds.a]\nurl = \"https://a.example/\"\n[users.chris]\nadmin = true\n";
        const ANNA_TOO: &str = "[users.anna.feeds.b]\nurl = \"https://b.example/\"\n";
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!("{ONE}{ANNA_TOO}"))).unwrap();
        db.upsert_items("https://b.example/", 1, &[item("b1", Some(1))])
            .unwrap();
        let chris = db.user("chris").unwrap().unwrap().id;
        let anna = db.user("anna").unwrap().unwrap().id;
        let mut c = db.changes(chris, None, None, NOW).unwrap().next;
        let mut a = db.changes(anna, None, None, NOW).unwrap().next;

        // A restart with the same feeds is nothing new.
        db.sync(&config(&format!("{ONE}{ANNA_TOO}"))).unwrap();
        assert!(!sync(&db, chris, &mut c).reset);

        // Chris follows a feed Anna already did: its items are old.
        let shared = "[feeds.a]\nurl = \"https://a.example/\"\n[feeds.b]\nurl = \"https://b.example/\"\n\
             [users.chris]\nadmin = true\n[users.anna]\n";
        db.sync(&config(shared)).unwrap();
        assert!(sync(&db, chris, &mut c).reset);
        assert!(!sync(&db, chris, &mut c).reset, "and goes on from there");
        assert!(!sync(&db, anna, &mut a).reset, "hers are the same");

        // Too long ago: a removed item is forgotten by then.
        let before = c.clone();
        db.prune("https://b.example/", 0, None).unwrap();
        assert_eq!(sync(&db, chris, &mut c).removed.len(), 1);
        db.forget_removed(NOW).unwrap();
        assert!(!sync(&db, chris, &mut c).reset, "this one heard of it");
        assert!(sync(&db, chris, &mut before.clone()).reset);

        // A database from before `since`, which has yet to count that far...
        let (seq, _) = parse_cursor(&c).unwrap();
        let ahead = format!("{}.{NOW}", seq + 2);
        assert!(sync(&db, chris, &mut ahead.clone()).reset);
        // ... and once it has, with changes newer than the client's copy.
        db.upsert_items(
            "https://b.example/",
            1,
            &[item("x", None), item("y", None), item("z", None)],
        )
        .unwrap();
        assert!(sync(&db, chris, &mut format!("{}.1", seq + 2)).reset);

        // A user's changes go with them.
        db.set_starred(anna, sync_first(&db, anna), true, 1)
            .unwrap();
        db.sync(&config(ONE)).unwrap();
        let left: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM changes WHERE user_id = ?1",
                [anna],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    /// Any item the user has.
    fn sync_first(db: &Db, user: i64) -> i64 {
        db.items(user, &q()).unwrap().items[0].id
    }

    #[test]
    fn an_unstarred_item_of_a_removed_feed_is_gone() {
        let (mut db, chris, anna) = two_users();
        let url = db.feeds(chris).unwrap()[0].url.clone();
        db.upsert_items(&url, 1, &[item("a1", Some(1))]).unwrap();
        let a1 = sync_first(&db, chris);
        db.set_starred(chris, a1, true, 1).unwrap();
        // Chris no longer follows it, Anna still does.
        db.sync(&config(&format!(
            "[users.chris]\nadmin = true\n[users.anna.feeds.a]\nurl = {url:?}\n"
        )))
        .unwrap();
        let mut c = db.changes(chris, None, None, NOW).unwrap().next;
        let mut a = db.changes(anna, None, None, NOW).unwrap().next;
        db.set_starred(chris, a1, false, 2).unwrap();
        assert_eq!(sync(&db, chris, &mut c).removed, [a1]);
        assert_eq!(sync(&db, anna, &mut a).removed, [0; 0]);
        // What happens to it now is none of Chris's business.
        let mut edited = item("a1", Some(1));
        edited.title = "edited".into();
        db.upsert_items(&url, 2, &[edited]).unwrap();
        let changes = sync(&db, chris, &mut c);
        assert!(changes.items.is_empty() && changes.removed.is_empty());
        assert_eq!(ids(&sync(&db, anna, &mut a)), [a1]);
    }

    #[test]
    fn keeps_up_with_hubs() {
        const A: &str = "https://a.example/";
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config(&format!("[feeds.a]\nurl = {A:?}")))
            .unwrap();
        let fetched = |db: &Db, at: i64, hub: Option<&str>, new: bool| {
            let result = FetchResult {
                hub: hub.map(str::to_owned),
                next_fetch: at + 1800,
                ..FetchResult::default()
            };
            db.record_fetch(A, at, &result).unwrap();
            db.record_call_answered(A, at, new).unwrap();
        };
        let ask = |db: &Db, base: &str, at: i64| db.hubs_to_ask(base, at, 100).unwrap();
        let hub = Some("https://hub.example/");
        fetched(&db, 1000, hub, true);
        let first = ask(&db, "https://me.example", 1000).remove(0);
        assert_eq!(first.topic, A, "itself, if it doesn't say");
        assert!(ask(&db, "https://me.example", 1099).is_empty());
        let again = ask(&db, "https://me.example", 1100).remove(0);
        assert_eq!(again, first, "no answer: asked again, the same way");

        let agreed = |db: &Db, at| db.hub_agreed(&first.callback, A, 4000, at).unwrap();
        assert_eq!(agreed(&db, 1100).as_deref(), Some(A));
        assert!(
            db.due_targets(9999, 1800)
                .unwrap()
                .iter()
                .all(|t| !t.pushed)
        );
        assert!(db.due_targets(5000, 1800).unwrap()[0].pushed);
        // Renewed with a quarter left, and unchanged by the feed naming it again.
        fetched(&db, 2000, hub, true);
        assert!(ask(&db, "https://me.example", 4099).is_empty());
        assert_eq!(ask(&db, "https://me.example", 4100).len(), 1);
        assert_eq!(db.pushed_feeds(4100).unwrap(), 1, "still good meanwhile");
        assert_eq!(agreed(&db, 4100 + 90_000), None, "nobody asked lately");

        // Called just after a fetch: not at once. Nothing new: soon again, but
        // only once.
        let due = |db: &Db| db.next_due().unwrap().unwrap();
        fetched(&db, 5000, hub, true);
        db.hub_called(&first.callback, 5001).unwrap();
        assert_eq!(due(&db), 5000 + CALLED_GAP);
        fetched(&db, 5010, hub, false);
        assert_eq!(due(&db), 5010 + LOOK_AGAIN);
        fetched(&db, 5130, hub, false);
        assert_eq!(due(&db), 5130 + 1800);
        // Called during a fetch, which may have missed it.
        db.hub_called(&first.callback, 6001).unwrap();
        fetched(&db, 6000, hub, true);
        assert_eq!(due(&db), 6000 + CALLED_GAP);
        fetched(&db, 6010, hub, true);
        assert_eq!(due(&db), 6010 + 1800);

        // A new address for this server, then another hub, then none.
        assert_eq!(ask(&db, "https://moved.example", 6011).len(), 1);
        assert_eq!(db.pushed_feeds(6011).unwrap(), 0);
        fetched(&db, 7000, Some("https://other.example/"), true);
        let other = ask(&db, "https://moved.example", 7000).remove(0);
        assert_ne!(other.callback, first.callback);
        assert_eq!(db.hub_called(&first.callback, 7001).unwrap(), None);
        fetched(&db, 8000, None, true);
        assert!(ask(&db, "https://third.example", 8000).is_empty());
    }

    #[test]
    fn a_request_goes_away_with_its_feed() {
        let (mut db, chris, anna) = two_users();
        let feed = |url: &str| FoundFeed {
            url: url.into(),
            title: None,
            format: "RSS".into(),
        };
        let both = [
            feed("https://new.example/rss"),
            feed("https://new.example/atom"),
        ];
        for user in [chris, anna] {
            let added = db.add_feed_request(user, "https://new.example/", &both, 1);
            assert!(matches!(added.unwrap(), Requested::Added(_)));
        }
        // Added for Chris alone: Anna is still waiting.
        let text =
            format!("{TWO_USERS}\n[users.chris.feeds.new]\nurl = \"https://new.example/atom\"\n");
        db.sync(&config(&text)).unwrap();
        assert!(db.feed_requests(Some(chris)).unwrap().is_empty());
        assert_eq!(db.feed_requests(None).unwrap().len(), 1);
        let again = db.add_feed_request(chris, "https://new.example/", &both, 1);
        assert_eq!(again.unwrap(), Requested::Followed);
    }

    #[test]
    fn older_changes_lose_to_newer_ones() {
        let (mut db, chris, anna) = two_users();
        let url = db.feeds(chris).unwrap()[0].url.clone();
        db.upsert_items(&url, 1, &[episode("a1", 1), episode("a2", 2)])
            .unwrap();
        let [a2, a1] = db
            .items(chris, &q())
            .unwrap()
            .items
            .iter()
            .filter(|i| i.media.is_some())
            .map(|i| i.id)
            .collect::<Vec<_>>()[..]
        else {
            panic!("two episodes")
        };
        let state = |db: &Db| {
            let i = db.item(chris, a1).unwrap().unwrap();
            (i.read, i.starred, i.position)
        };

        // Played to 900 at home at 100, then the phone sends where it was at
        // 50. It is answered as done: there is nothing for it to fix.
        assert!(db.set_position(chris, a1, 900, 100).unwrap());
        assert!(db.set_position(chris, a1, 60, 50).unwrap());
        assert_eq!(state(&db), (false, false, 900));
        assert!(db.set_position(chris, a1, 950, 100).unwrap(), "a tie wins");
        assert!(db.set_position(chris, a1, 0, 110).unwrap(), "starting over");
        assert_eq!(state(&db), (false, false, 0));

        // Each part has its own time.
        assert!(db.set_read(chris, a1, true, 60).unwrap());
        assert!(db.set_starred(chris, a1, true, 70).unwrap());
        assert!(db.set_starred(chris, a1, false, 65).unwrap());
        assert!(db.set_read(chris, a1, false, 59).unwrap());
        assert_eq!(state(&db), (true, true, 0));
        assert!(!db.set_read(chris, 99, true, 1).unwrap(), "no such item");
        // Another user's times are their own.
        assert!(db.set_read(anna, a1, false, 1).unwrap());

        // Marking a list read is a change like any other.
        db.mark_read(chris, &q(), None, 200).unwrap();
        db.set_read(chris, a2, false, 150).unwrap();
        assert!(db.item(chris, a2).unwrap().unwrap().read);
        db.set_read(chris, a2, false, 201).unwrap();
        assert_eq!(db.mark_read(chris, &q(), None, 190).unwrap(), 0);
        assert!(!db.item(chris, a2).unwrap().unwrap().read, "unread since");
        db.mark_feed_read(chris, "a", 300).unwrap();
        db.set_read(chris, a2, false, 250).unwrap();
        assert!(db.item(chris, a2).unwrap().unwrap().read);

        // The queue: a list made before the one stored is ignored, and one
        // made before an episode was finished doesn't bring it back.
        let queue = |items: Vec<Item>| items.iter().map(|i| i.id).collect::<Vec<_>>();
        db.set_read(chris, a1, false, 400).unwrap();
        db.set_read(chris, a2, false, 400).unwrap();
        assert_eq!(queue(db.set_queue(chris, &[a1], 500).unwrap()), [a1]);
        assert_eq!(queue(db.set_queue(chris, &[a2], 450).unwrap()), [a1]);
        db.set_read(chris, a1, true, 600).unwrap();
        assert_eq!(queue(db.set_queue(chris, &[a1, a2], 550).unwrap()), [a2]);
        assert_eq!(
            queue(db.set_queue(chris, &[a1, a2], 650).unwrap()),
            [a1, a2],
            "queued again on purpose"
        );
    }

    #[test]
    fn queues_are_per_user_and_kept_from_pruning() {
        let (mut db, chris, anna) = two_users();
        let episodes: Vec<_> = (0..4)
            .map(|n| NewItem {
                media: Some(Media::default()),
                ..item(&format!("e{n}"), Some(n * 100))
            })
            .collect();
        db.upsert_items(A, 0, &episodes).unwrap();
        let ids: Vec<_> = db
            .items(chris, &q())
            .unwrap()
            .items
            .iter()
            .map(|i| i.id)
            .collect();
        let (newest, oldest) = (ids[0], ids[3]);

        let queued = db.set_queue(chris, &[oldest, newest], 0).unwrap();
        assert_eq!(
            queued.iter().map(|i| i.id).collect::<Vec<_>>(),
            [oldest, newest]
        );
        assert_eq!(queued[0].content, None, "like lists, without content");
        assert!(
            db.queue(anna).unwrap().is_empty(),
            "each user has their own"
        );

        // The oldest would go, but it is queued.
        assert_eq!(db.prune(A, 2, None).unwrap(), 1);
        assert_eq!(db.queue(chris).unwrap().len(), 2);
        assert!(db.item(chris, oldest).unwrap().is_some());

        // Emptied, it can be pruned.
        db.set_queue(chris, &[], 0).unwrap();
        assert_eq!(db.prune(A, 2, None).unwrap(), 1);
        assert!(db.item(chris, oldest).unwrap().is_none());
    }

    #[test]
    fn not_modified_keeps_artwork() {
        let (db, chris, _) = two_users();
        let image = |db: &Db| {
            let feeds = db.feeds(chris).unwrap();
            let feed = feeds.iter().find(|f| f.url == A).unwrap();
            (feed.image.clone(), feed.medium.clone())
        };
        db.record_fetch(
            A,
            1,
            &FetchResult {
                etag: Some("\"e\"".into()),
                image: Some("https://a.example/art.png".into()),
                medium: Some("podcast".into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.record_fetch(
            A,
            2,
            &FetchResult {
                etag: Some("\"e\"".into()),
                not_modified: true,
                ..Default::default()
            },
        )
        .unwrap();
        let kept = (
            Some("https://a.example/art.png".to_owned()),
            Some("podcast".to_owned()),
        );
        assert_eq!(image(&db), kept);
        // A fresh read without them clears them.
        db.record_fetch(A, 3, &FetchResult::default()).unwrap();
        assert_eq!(image(&db), (None, None));
    }

    #[test]
    fn scheduling_state() {
        let (db, _, _) = two_users();
        db.record_fetch(
            A,
            10,
            &FetchResult {
                error: Some("HTTP 500".into()),
                next_fetch: 500,
                fail_count: 3,
                ..Default::default()
            },
        )
        .unwrap();
        for url in [B, C] {
            db.record_fetch(
                url,
                10,
                &FetchResult {
                    next_fetch: 300,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        assert_eq!(db.next_due().unwrap(), Some(300));
        assert_eq!(db.counts().unwrap().failing_feeds, 1);
        assert_eq!(
            db.due_targets(500, 1800)
                .unwrap()
                .iter()
                .find(|t| t.url == A)
                .unwrap()
                .fail_count,
            3
        );
        // A refresh so soon after those fetches changes nothing.
        let due = |db: &Db| -> Vec<String> {
            let targets = db.due_targets(0, 1800).unwrap();
            targets.into_iter().map(|t| t.url).collect()
        };
        db.force_refresh(10 + REFRESH_GAP - 1).unwrap();
        assert!(due(&db).is_empty());
        // A minute on, the healthy feeds are fetched; the failing one is
        // left to back off for ten.
        db.force_refresh(10 + REFRESH_GAP).unwrap();
        assert_eq!(due(&db), [B, C]);
        db.force_refresh(10 + FAILING_REFRESH_GAP - 1).unwrap();
        assert_eq!(due(&db), [B, C]);
        db.force_refresh(10 + FAILING_REFRESH_GAP).unwrap();
        assert_eq!(due(&db), [A, B, C]);
    }

    #[test]
    fn upgrading_from_the_first_schema_cleans_stored_html() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch(
            r#"INSERT INTO feeds (id, url) VALUES ('blog', 'https://blog.example/feed.xml');
               INSERT INTO items (id, feed_id, guid, title, url, summary, content, published)
               VALUES (1, 'blog', 'g', 'Post', '/posts/1',
                       '<p onclick="x()">Hi</p>',
                       '<p>Unique <script>bad()</script><a href="/about">words</a></p>', 5);"#,
        )
        .unwrap();
        // As `open` does, minus the file.
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        let mut db = Db { conn };
        db.migrate().unwrap();
        db.conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        db.sync(&config(
            "[feeds.blog]\nurl = \"https://blog.example/feed.xml\"",
        ))
        .unwrap();

        let user = db.only_user().unwrap().unwrap().id;
        let item = db.item(user, 1).unwrap().unwrap();
        let content = item.content.unwrap();
        assert!(
            !content.contains("script") && !content.contains("bad()"),
            "{content}"
        );
        assert!(
            content.contains(r#"href="https://blog.example/about""#),
            "relative to the item's link: {content}"
        );
        assert!(!item.summary.unwrap().contains("onclick"));
        let search = ItemQuery {
            q: Some("unique".into()),
            ..q()
        };
        assert_eq!(db.items(user, &search).unwrap().items.len(), 1, "indexed");
    }

    #[test]
    fn refuses_an_inconsistent_database() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in MIGRATIONS {
            conn.execute_batch(sql).unwrap();
        }
        let current = i64::try_from(MIGRATIONS.len()).unwrap();
        conn.pragma_update(None, "user_version", current).unwrap();
        // State for an item that doesn't exist, as foreign keys allow
        // while they are off.
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO users (id, name) VALUES (2, 'x');
             INSERT INTO item_state (user_id, item_id, read) VALUES (2, 99, 1);",
        )
        .unwrap();
        let error = Db::init(conn).err().unwrap();
        assert_eq!(
            error.to_string(),
            "database is inconsistent after migrating (table item_state)"
        );
    }

    #[test]
    fn migration_8_fetches_every_feed_in_full() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..7] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 7).unwrap();
        conn.execute(
            "INSERT INTO sources (url, etag, last_modified, next_fetch)
             VALUES ('https://pod.example/', '\"v1\"', 'Tue, 03 Nov 2026 10:00:00 GMT', 9999)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let row: (Option<String>, Option<String>, i64) = db
            .conn
            .query_row(
                "SELECT etag, last_modified, next_fetch FROM sources",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (None, None, 0));
    }

    #[test]
    fn migration_11_retries_failed_articles() {
        let conn = Connection::open_in_memory().unwrap();
        for sql in &MIGRATIONS[..10] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 10).unwrap();
        conn.execute_batch(
            "INSERT INTO sources (url) VALUES ('https://news.example/');
             INSERT INTO items (id, source, guid, title, published, full_content) VALUES
                 (1, 'https://news.example/', 'failed', 'Failed', 0, ''),
                 (2, 'https://news.example/', 'kept', 'Kept', 0, '<p>article</p>'),
                 (3, 'https://news.example/', 'untried', 'Untried', 0, NULL);",
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let rows: Vec<Option<String>> = db
            .conn
            .prepare("SELECT full_content FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, [None, Some("<p>article</p>".to_owned()), None]);
    }

    #[test]
    fn migration_15_lists_the_artwork_there_is() {
        let (mut db, chris, _) = two_users();
        let url = db.feeds(chris).unwrap()[0].url.clone();
        let mut one = episode("e", 1);
        one.media.as_mut().unwrap().image = Some("https://a.example/e.jpg".into());
        db.upsert_items(&url, 1, &[one, item("plain", Some(1))])
            .unwrap();
        db.break_with(&format!(
            "UPDATE sources SET image = 'https://a.example/f.jpg' WHERE url = '{url}';
             DROP TABLE images;"
        ));
        db.conn.execute_batch(MIGRATIONS[14]).unwrap();
        db.list_images().unwrap();
        for art in ["https://a.example/e.jpg", "https://a.example/f.jpg"] {
            let found = db.image_url(&images::id(art)).unwrap();
            assert_eq!(found.as_deref(), Some(art));
        }
        assert_eq!(db.image_url("0").unwrap(), None);
    }

    #[test]
    fn refuses_a_newer_schema() {
        let conn = Connection::open_in_memory().unwrap();
        let newer = i64::try_from(MIGRATIONS.len()).unwrap() + 1;
        conn.pragma_update(None, "user_version", newer).unwrap();
        let error = Db::init(conn).err().unwrap();
        assert!(format!("{error}").contains("upgrade pressboxd"), "{error}");
    }

    #[test]
    fn filters_unstarred_and_names_devices() {
        let (mut db, chris, _) = two_users();
        db.upsert_items(A, 0, &[item("a1", Some(1)), item("a2", Some(2))])
            .unwrap();
        let a1 = db.items(chris, &q()).unwrap().items[1].id;
        db.set_starred(chris, a1, true, 0).unwrap();
        let unstarred = ItemQuery {
            starred: Some(false),
            ..q()
        };
        assert_eq!(titles(&db.items(chris, &unstarred).unwrap()), ["title a2"]);

        for (n, expected) in ["pc", "pc-2", "pc-3"].iter().enumerate() {
            let name = db.add_device(chris, "pc", &format!("h{n}"), 0).unwrap();
            assert_eq!(&name, expected);
        }
        assert!(db.remove_device("pc-2", None).unwrap());
        assert_eq!(
            db.add_device(chris, "pc", "h9", 0).unwrap(),
            "pc-2",
            "freed"
        );
        assert!(
            db.add_device(chris, "pc", "h9", 0).is_err(),
            "tokens are unique"
        );
        // Every numbered name taken: give up rather than loop forever.
        db.break_with(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 999)
             INSERT INTO devices (name, token_hash, created, user_id)
             SELECT CASE WHEN i = 1 THEN 'tv' ELSE 'tv-' || i END, 'tv' || i, 0, 1 FROM n;",
        );
        let error = db.add_device(chris, "tv", "fresh", 0).unwrap_err();
        assert_eq!(error.to_string(), "too many devices named tv");
        assert_eq!(BadCursor.to_string(), "invalid cursor");
    }

    #[test]
    fn migrates_a_single_user_database() {
        let path =
            std::env::temp_dir().join(format!("pressboxd-migrate3-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.execute_batch(MIGRATIONS[1]).unwrap();
            conn.pragma_update(None, "user_version", 2).unwrap();
            conn.execute_batch(
                "INSERT INTO feeds (id, url, configured_title) VALUES
                    ('lwn', 'https://lwn.net/rss', 'LWN'), ('gone', 'https://gone.example/', NULL);
                 INSERT INTO items (id, feed_id, guid, title, published, read, starred) VALUES
                    (1, 'lwn', 'g1', 'Read one', 1, 1, 0),
                    (2, 'lwn', 'g2', 'Unread one', 2, 0, 0),
                    (3, 'gone', 'g3', 'Starred elsewhere', 3, 0, 1);
                 INSERT INTO items_fts (rowid, title, body) VALUES (1, 'Read one', ''), (2, 'Unread one', ''), (3, 'Starred elsewhere', '');
                 INSERT INTO devices (name, token_hash, created) VALUES ('laptop', 'h', 0);",
            )
            .unwrap();
        }
        let mut db = Db::open(&path).unwrap();
        db.sync(&config(
            r#"
            [users.anna]
            [users.anna.feeds.lwn]
            url = "https://lwn.net/rss"
            [users.chris]
            admin = true
            [users.chris.feeds.lwn]
            url = "https://lwn.net/rss"
            "#,
        ))
        .unwrap();

        // The single user's state and devices went to chris, the admin.
        let chris = db.user("chris").unwrap().unwrap().id;
        let anna = db.user("anna").unwrap().unwrap().id;
        assert_eq!(db.authenticate("h", 1).unwrap().unwrap().name, "chris");
        let feeds = db.feeds(chris).unwrap();
        let lwn = feeds.iter().find(|f| f.id == "lwn").unwrap();
        assert_eq!((lwn.title.as_str(), lwn.unread, lwn.total), ("lwn", 1, 2));
        let gone = feeds.iter().find(|f| f.id == "gone").unwrap();
        assert!(gone.archived, "removed feed kept for chris's starred item");
        assert_eq!(
            db.items(
                chris,
                &ItemQuery {
                    starred: Some(true),
                    ..q()
                }
            )
            .unwrap()
            .items
            .len(),
            1
        );
        // anna starts fresh on the shared URL.
        assert_eq!(db.feeds(anna).unwrap()[0].unread, 2);
        assert_eq!(
            db.items(
                anna,
                &ItemQuery {
                    q: Some("unread".into()),
                    ..q()
                }
            )
            .unwrap()
            .items
            .len(),
            1
        );
        drop(db);
        Db::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
mod bench {
    use std::time::Instant;

    use super::*;

    /// Not a test: `cargo test --release -p pressboxd bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing only"]
    fn timings() {
        let mut feeds = String::new();
        for f in 0..200 {
            feeds.push_str(&format!("[feeds.f{f}]\nurl = \"https://f{f}.example/\"\n"));
        }
        for u in 0..5 {
            feeds.push_str(&format!("[users.u{u}]\nadmin = {}\n", u == 0));
        }
        let path = std::env::temp_dir().join("pressboxd-bench.db");
        let _ = std::fs::remove_file(&path);
        let mut db = Db::open(&path).unwrap();
        db.sync(&Config::parse(&feeds).unwrap()).unwrap();
        let body = "<p>".to_owned() + &"lorem ipsum dolor sit amet ".repeat(80) + "</p>";
        let t = Instant::now();
        for f in 0..200 {
            let items: Vec<NewItem> = (0..500)
                .map(|n| NewItem {
                    guid: format!("{f}-{n}"),
                    title: format!("Item {n} of feed {f} about rust and nix"),
                    url: Some(format!("https://f{f}.example/{n}")),
                    author: None,
                    summary: Some(body.clone()),
                    content: Some(body.clone()),
                    published: Some(i64::from(n)),
                    media: None,
                })
                .collect();
            db.upsert_items(&format!("https://f{f}.example/"), 0, &items)
                .unwrap();
        }
        println!("insert 100k items: {:?}", t.elapsed());
        let t = Instant::now();
        let again: Vec<NewItem> = (0..500)
            .map(|n| NewItem {
                guid: format!("0-{n}"),
                title: format!("Item {n} of feed 0 about rust and nix"),
                url: Some(format!("https://f0.example/{n}")),
                author: None,
                summary: Some(body.clone()),
                content: Some(body.clone()),
                published: Some(i64::from(n)),
                media: None,
            })
            .collect();
        db.upsert_items("https://f0.example/", 0, &again).unwrap();
        println!("re-store one unchanged 500-item feed: {:?}", t.elapsed());
        let mut changed = again.clone();
        for item in changed.iter_mut().take(5) {
            item.title.push_str(" (updated)");
        }
        let t = Instant::now();
        db.upsert_items("https://f0.example/", 0, &changed).unwrap();
        println!("re-store it with 5 of 500 items changed: {:?}", t.elapsed());
        let u = db.user("u1").unwrap().unwrap().id;
        let t = Instant::now();
        for i in 0..20_000 {
            db.set_read(u, i * 5 + 1, true, 0).unwrap();
        }
        println!("set_read 20k items: {:?}", t.elapsed());
        let time = |name: &str, f: &mut dyn FnMut()| {
            f();
            let t = Instant::now();
            for _ in 0..10 {
                f();
            }
            println!("{name}: {:?}", t.elapsed() / 10);
        };
        time("feeds (200, unread counts)", &mut || {
            db.feeds(u).unwrap();
        });
        time("items page 1, all", &mut || {
            db.items(
                u,
                &ItemQuery {
                    limit: Some(100),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("items page 1, unread", &mut || {
            db.items(
                u,
                &ItemQuery {
                    limit: Some(100),
                    unread: Some(true),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("items page 1, one feed unread", &mut || {
            db.items(
                u,
                &ItemQuery {
                    feed: Some("f7".into()),
                    unread: Some(true),
                    limit: Some(100),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("items page 50 (offset 4900)", &mut || {
            db.items(
                u,
                &ItemQuery {
                    limit: Some(100),
                    offset: Some(4900),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        let cursor = db
            .items(
                u,
                &ItemQuery {
                    limit: Some(4900),
                    ..ItemQuery::default()
                },
            )
            .unwrap()
            .next_cursor;
        time("items page 50 (cursor after 4900)", &mut || {
            db.items(
                u,
                &ItemQuery {
                    limit: Some(100),
                    cursor: cursor.clone(),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("starred", &mut || {
            db.items(
                u,
                &ItemQuery {
                    starred: Some(true),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("search 'rust nix'", &mut || {
            db.items(
                u,
                &ItemQuery {
                    q: Some("rust nix".into()),
                    limit: Some(100),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("search with no match", &mut || {
            db.items(
                u,
                &ItemQuery {
                    q: Some("zeppelin".into()),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("search one feed", &mut || {
            db.items(
                u,
                &ItemQuery {
                    q: Some("rust".into()),
                    feed: Some("f7".into()),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("search rare word", &mut || {
            db.items(
                u,
                &ItemQuery {
                    q: Some("499".into()),
                    ..ItemQuery::default()
                },
            )
            .unwrap();
        });
        time("mark feed read", &mut || {
            db.mark_feed_read(u, "f3", 0).unwrap();
        });
        time("prune feed", &mut || {
            db.prune("https://f9.example/", 500, None).unwrap();
        });
        println!(
            "db size: {} MB",
            std::fs::metadata(&path).unwrap().len() / 1_000_000
        );
    }
}
