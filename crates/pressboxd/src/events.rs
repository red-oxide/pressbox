// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Telling connected clients that something changed, as server-sent events
//! (`GET /api/v1/events`).
//!
//! Every write goes through [`AppState::announce`], which publishes the number
//! of the latest change (see `Db::changes`). Each connection waits for that,
//! looks at whether any of it concerns its user, and sends an event if so. An
//! event says what kind of thing changed, not what: clients ask
//! `GET /api/v1/changes`, which works the same when they were away.

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use futures::Stream;
use pressbox_api::ChangeEvent;
use tokio::sync::watch;

use crate::{AppState, db::AuthUser};

/// How long to gather changes before sending an event: one refresh stores many
/// feeds, and marking a few items read is several requests.
const GATHER: Duration = Duration::from_millis(300);
/// How often to check that the device is still signed in.
const CHECK_DEVICE: Duration = Duration::from_secs(60);

/// What connections listen to.
pub struct Events {
    /// The number of the latest change.
    latest: watch::Sender<i64>,
    /// Whether the server is shutting down. Connections never end by
    /// themselves, and shutting down waits for every one.
    closing: watch::Sender<bool>,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            latest: watch::Sender::new(0),
            closing: watch::Sender::new(false),
        }
    }
}

impl Events {
    /// Publishes the number of the latest change, if it is news.
    pub fn publish(&self, seq: i64) {
        self.latest.send_if_modified(|latest| {
            let news = seq > *latest;
            *latest = seq.max(*latest);
            news
        });
    }

    /// Ends every connection, and any made from now on.
    pub fn close(&self) {
        self.closing.send_replace(true);
    }
}

struct Connection {
    state: Arc<AppState>,
    user: AuthUser,
    latest: watch::Receiver<i64>,
    closing: watch::Receiver<bool>,
    /// The latest change this client was told about; `None` before the first
    /// event.
    told: Option<i64>,
}

/// The events for a user: one right away, with how things are, then one each
/// time something changes for them. Ends when the server shuts down or the
/// device is signed out.
pub fn stream(state: Arc<AppState>, user: AuthUser) -> impl Stream<Item = Result<ChangeEvent>> {
    let connection = Connection {
        latest: state.events.latest.subscribe(),
        closing: state.events.closing.subscribe(),
        state,
        user,
        told: None,
    };
    futures::stream::unfold(Some(connection), |connection| async move {
        let mut connection = connection?;
        match connection.next().await {
            Ok(Some(event)) => Some((Ok(event), Some(connection))),
            Ok(None) => None,
            // The client connects again, and is told how things are.
            Err(e) => Some((Err(e), None)),
        }
    })
}

impl Connection {
    /// The next event, or `None` once there are no more.
    async fn next(&mut self) -> Result<Option<ChangeEvent>> {
        loop {
            if *self.closing.borrow() {
                return Ok(None);
            }
            if self.told.is_some() {
                tokio::select! {
                    _ = self.closing.changed() => continue,
                    _ = self.latest.changed() => tokio::time::sleep(GATHER).await,
                    () = tokio::time::sleep(CHECK_DEVICE) => {}
                }
            }
            let (user, device) = (self.user.id, self.user.device.clone());
            let told = self.told;
            let (signed_in, seq, event) = self
                .state
                .read(move |db| {
                    let signed_in = db.signed_in(user, device.as_deref())?;
                    let seq = db.latest_change()?;
                    Ok((signed_in, seq, db.change_event(user, told)?))
                })
                .await?;
            if !signed_in {
                return Ok(None);
            }
            self.told = Some(seq);
            if event.is_some() {
                return Ok(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::{config::Config, db::Db, parse::NewItem};

    fn item(guid: &str) -> NewItem {
        NewItem {
            guid: guid.into(),
            title: guid.into(),
            url: None,
            author: None,
            summary: None,
            content: None,
            published: Some(1),
            media: Some(pressbox_api::Media::default()),
        }
    }

    fn state() -> (Arc<AppState>, AuthUser, AuthUser) {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(
            &Config::parse(
                "[feeds.shared]\nurl = \"https://shared.example/\"\n\
                 [users.chris.feeds.mine]\nurl = \"https://chris.example/\"\n[users.anna]",
            )
            .unwrap(),
        )
        .unwrap();
        let chris = db.user("chris").unwrap().unwrap();
        let anna = db.user("anna").unwrap().unwrap();
        (Arc::new(AppState::new(db, None, 500).unwrap()), chris, anna)
    }

    /// The next event, which has to come, or `None` if none does for a while.
    async fn soon(
        events: &mut (impl Stream<Item = Result<ChangeEvent>> + Unpin),
    ) -> Option<ChangeEvent> {
        tokio::time::timeout(GATHER * 4, events.next())
            .await
            .ok()
            .map(|e| e.expect("still connected").unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tells_each_user_what_concerns_them() {
        let (s, chris, anna) = state();
        let mut c = Box::pin(stream(s.clone(), chris.clone()));
        let mut a = Box::pin(stream(s.clone(), anna.clone()));
        let first = soon(&mut c).await.unwrap();
        assert!(first.items && first.queue, "look at everything once");
        assert_eq!((first.unread, first.unread_episodes), (0, 0));
        soon(&mut a).await.unwrap();

        // Several writes in a row are one event.
        for guid in ["1", "2"] {
            s.write(move |db| db.upsert_items("https://shared.example/", 1, &[item(guid)]))
                .await
                .unwrap();
        }
        for events in [&mut c, &mut a] {
            let event = soon(events).await.unwrap();
            assert!(event.items && !event.queue);
            assert_eq!((event.unread, event.unread_episodes), (2, 2));
            assert_eq!(soon(events).await, None);
        }

        // Only Chris follows this one, and only his queue changes.
        s.write(|db| db.upsert_items("https://chris.example/", 1, &[item("3")]))
            .await
            .unwrap();
        assert_eq!(soon(&mut c).await.unwrap().unread, 3);
        let id = chris.id;
        s.write(move |db| {
            let first = db.items(id, &Default::default())?.items[0].id;
            db.set_queue(id, &[first], 1)
        })
        .await
        .unwrap();
        let event = soon(&mut c).await.unwrap();
        assert!(event.queue && !event.items);
        assert_eq!(soon(&mut a).await, None);

        // A write that changes nothing anyone sees.
        s.write(|db| db.force_refresh(0)).await.unwrap();
        assert_eq!(soon(&mut c).await, None);

        s.events.close();
        assert!(c.next().await.is_none());
        assert!(a.next().await.is_none());
        let mut late = Box::pin(stream(s, chris));
        assert!(late.next().await.is_none(), "nor any new ones");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ends_when_signed_out_or_broken() {
        let (s, chris, _) = state();
        let device = {
            let db = s.db();
            crate::pairing::create_device(&db, &chris, "bar", 0).unwrap();
            AuthUser {
                device: Some("bar".into()),
                ..chris.clone()
            }
        };
        let mut events = Box::pin(stream(s.clone(), device));
        soon(&mut events).await.unwrap();
        s.write(|db| {
            db.remove_device("bar", None)?;
            db.upsert_items("https://shared.example/", 1, &[item("1")])
        })
        .await
        .unwrap();
        assert!(events.next().await.is_none());

        let mut events = Box::pin(stream(s.clone(), chris));
        soon(&mut events).await.unwrap();
        s.db().break_with("DROP TABLE queue; DROP TABLE changes;");
        s.events.publish(i64::MAX);
        assert!(events.next().await.unwrap().is_err());
        assert!(events.next().await.is_none());
    }
}
