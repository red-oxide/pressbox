// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! [WebSub](https://www.w3.org/TR/websub/): being told when a feed changes,
//! rather than only asking.
//!
//! A feed can name a hub. pressboxd asks the hub to call `public_url`'s
//! `/websub/{callback}` when the feed (its *topic*) changes, the hub calls once
//! with a challenge to check that it really was asked, and subscriptions last
//! for a time, so they are renewed. This needs an address hubs can reach, so it
//! is off without `public_url`.
//!
//! A hub sends the feed's new contents along. They are ignored: a call only
//! has pressboxd fetch the feed from its own server, as it would anyway, just
//! sooner. So nothing a hub, or anyone who learns a callback, sends is
//! believed, and there are no signatures to check.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::StreamExt;

use crate::{AppState, api::ApiError, db::HubTarget, fetch::now};

/// How long subscriptions are asked for, in seconds; hubs may decide otherwise.
const LEASE: i64 = 10 * 86_400;
/// The shortest and longest a hub's answer counts for.
const LEASES: std::ops::RangeInclusive<i64> = 300..=30 * 86_400;
/// How long a hub has to answer before it is asked again.
pub const ASK_AGAIN: i64 = 6 * 3600;
/// How long to leave a hub that said no alone.
const DENIED: i64 = 7 * 86_400;
/// Hubs asked at once.
const CONCURRENCY: usize = 4;
/// The most of a hub's message read, to throw away.
const MAX_MESSAGE: usize = 20 * 1024 * 1024;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/websub/{callback}", get(verify).post(notified))
}

/// Subscribes to the hubs whose turn it is: new ones, and those whose time is
/// nearly up. In the background, as hubs can be slow.
pub async fn subscribe(state: Arc<AppState>) {
    let Some(base) = state.public_url.clone() else {
        return;
    };
    let due = match state
        .write(move |db| db.hubs_to_ask(&base, now(), ASK_AGAIN))
        .await
    {
        Ok(due) => due,
        Err(e) => {
            tracing::warn!("listing hubs to subscribe to: {e:#}");
            return;
        }
    };
    if due.is_empty() {
        return;
    }
    tokio::spawn(async move {
        futures::stream::iter(due)
            .for_each_concurrent(CONCURRENCY, |target| ask(&state, target))
            .await;
    });
}

/// Asks a hub for a subscription. It answers by calling [`verify`]; if it never
/// does, it is asked again later.
async fn ask(state: &Arc<AppState>, target: HubTarget) {
    let base = state.public_url.as_deref().unwrap_or_default();
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("hub.mode", "subscribe")
        .append_pair("hub.topic", &target.topic)
        .append_pair(
            "hub.callback",
            &format!("{base}/websub/{}", target.callback),
        )
        .append_pair("hub.lease_seconds", &LEASE.to_string())
        // Asked for by hubs of the older PubSubHubbub.
        .append_pair("hub.verify", "async")
        .finish();
    match state.links.post_form(&target.hub, form).await {
        Ok(()) => tracing::debug!(feed = target.source, "asked {} to push", target.hub),
        Err(e) => tracing::info!(feed = target.source, "asking {} to push: {e}", target.hub),
    }
}

/// What a hub says when it calls to check on a subscription.
#[derive(serde::Deserialize)]
struct Verification {
    #[serde(rename = "hub.mode")]
    mode: String,
    #[serde(rename = "hub.topic")]
    topic: Option<String>,
    #[serde(rename = "hub.challenge")]
    challenge: Option<String>,
    #[serde(rename = "hub.lease_seconds")]
    lease_seconds: Option<i64>,
    #[serde(rename = "hub.reason")]
    reason: Option<String>,
}

/// A hub checking that pressboxd did ask, or saying no.
async fn verify(
    State(state): State<Arc<AppState>>,
    Path(callback): Path<String>,
    Query(says): Query<Verification>,
) -> Result<Response, ApiError> {
    let topic = says.topic.unwrap_or_default();
    match (says.mode.as_str(), says.challenge) {
        ("subscribe", Some(challenge)) => {
            let lease = says
                .lease_seconds
                .unwrap_or(LEASE)
                .clamp(*LEASES.start(), *LEASES.end());
            let source = state
                .write(move |db| db.hub_agreed(&callback, &topic, lease, now()))
                .await?
                .ok_or(ApiError::NotFound)?;
            tracing::info!(feed = source, "subscribed at its hub for {lease} seconds");
            // As plain text: anyone could have a browser open this.
            let headers = [
                (CONTENT_TYPE, "text/plain; charset=utf-8"),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ];
            Ok((headers, challenge).into_response())
        }
        ("denied", _) => {
            let source = state
                .write(move |db| db.hub_denied(&callback, &topic, now() + DENIED))
                .await?
                .ok_or(ApiError::NotFound)?;
            let reason = says.reason.unwrap_or_default();
            tracing::info!(feed = source, "its hub won't push: {reason:?}");
            Ok(StatusCode::OK.into_response())
        }
        // pressboxd never asks to unsubscribe: it lets a subscription it no
        // longer has run out.
        _ => Err(ApiError::NotFound),
    }
}

/// A hub saying a feed has changed: has it fetched.
async fn notified(
    State(state): State<Arc<AppState>>,
    Path(callback): Path<String>,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let source = state
        .write(move |db| db.hub_called(&callback, now()))
        .await?;
    // Read to the end, or the hub may see the connection break and send it
    // again.
    let mut message = body.into_data_stream();
    let mut read = 0;
    while let Some(Ok(chunk)) = message.next().await {
        read += chunk.len();
        if read > MAX_MESSAGE {
            break;
        }
    }
    let Some(source) = source else {
        // Tells the hub to stop.
        return Ok(StatusCode::GONE);
    };
    tracing::debug!(feed = source, "its hub says it changed");
    state.refresh.notify_one();
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{extract::Form, http::Request, routing::post};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::{config::Config, db::Db, fetch};

    type Asked = Arc<Mutex<Vec<HashMap<String, String>>>>;

    /// A site whose feed names the hub beside it. The feed gets a new item each
    /// time `posts` goes up.
    async fn site() -> (String, Asked, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (asked, posts) = (Asked::default(), Arc::new(AtomicUsize::new(1)));
        let (seen, n, at) = (asked.clone(), posts.clone(), base.clone());
        let app = Router::new()
            .route(
                "/feed",
                get(move || async move {
                    let items: String = (0..n.load(Ordering::SeqCst))
                        .map(|i| format!("<item><title>{i}</title><guid>{i}</guid></item>"))
                        .collect();
                    format!(
                        r#"<rss version="2.0" xmlns:a="http://www.w3.org/2005/Atom"><channel>
                        <title>F</title><a:link rel="hub" href="{at}/hub"/>
                        <a:link rel="self" href="{at}/topic"/>{items}</channel></rss>"#
                    )
                }),
            )
            .route(
                "/hub",
                post(
                    move |Form(form): Form<HashMap<String, String>>| async move {
                        seen.lock().unwrap().push(form);
                        StatusCode::ACCEPTED
                    },
                ),
            );
        tokio::spawn(async move { axum::serve(listener, app).await });
        (base, asked, posts)
    }

    async fn call(state: &Arc<AppState>, method: &str, uri: &str) -> (StatusCode, String) {
        let app = router().with_state(state.clone());
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::from("<rss>not to be believed</rss>"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn subscribes_and_fetches_when_told() {
        let (base, asked, posts) = site().await;
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&Config::parse(&format!("[feeds.f]\nurl = \"{base}/feed\"")).unwrap())
            .unwrap();
        let user = db.only_user().unwrap().unwrap().id;
        let mut state = AppState::new(db, None, 100).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        state.http = http.clone();
        state.links = fetch::Links::unrestricted(http);
        state.public_url = Some("https://rss.example".into());
        let state = Arc::new(state);
        let unread = || state.reader().feeds(user).unwrap()[0].unread;
        let wait = |n: usize| {
            let asked = asked.clone();
            async move {
                for _ in 0..200 {
                    if asked.lock().unwrap().len() >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("the hub wasn't asked");
            }
        };

        // Nothing to ask before the feed has been read.
        subscribe(state.clone()).await;
        fetch::run_due(state.clone(), 1800).await.unwrap();
        subscribe(state.clone()).await;
        wait(1).await;
        subscribe(state.clone()).await; // It has time to answer.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let form = asked.lock().unwrap()[0].clone();
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(form["hub.mode"], "subscribe");
        assert_eq!(form["hub.topic"], format!("{base}/topic"));
        let callback = form["hub.callback"]
            .strip_prefix("https://rss.example")
            .unwrap();

        // The hub checks. Only the right callback and topic will do.
        let uri = |callback: &str, mode: &str, topic: &str| {
            format!(
                "{callback}?hub.mode={mode}&hub.topic={topic}&hub.challenge=abc&hub.lease_seconds=864000"
            )
        };
        let topic = format!("{base}/topic");
        for wrong in [
            uri("/websub/0000", "subscribe", &topic),
            uri(callback, "subscribe", "https://other.example/"),
            uri(callback, "unsubscribe", &topic),
        ] {
            assert_eq!(call(&state, "GET", &wrong).await.0, StatusCode::NOT_FOUND);
        }
        assert_eq!(state.reader().pushed_feeds(now()).unwrap(), 0);
        let (status, body) = call(&state, "GET", &uri(callback, "subscribe", &topic)).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "abc"));
        assert_eq!(state.reader().pushed_feeds(now()).unwrap(), 1);

        // Told of a change, it fetches the feed itself.
        assert_eq!(unread(), 1);
        assert_eq!(fetch::run_due(state.clone(), 1800).await, None);
        state
            .db()
            .break_with("UPDATE sources SET last_fetched = last_fetched - 60");
        posts.store(2, Ordering::SeqCst);
        let (status, _) = call(&state, "POST", callback).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        fetch::run_due(state.clone(), 1800).await.unwrap();
        assert_eq!(unread(), 2);
        let (status, _) = call(&state, "POST", "/websub/0000").await;
        assert_eq!(status, StatusCode::GONE);

        // Refused: it isn't asked again for a while.
        let denied = format!("{callback}?hub.mode=denied&hub.topic={topic}&hub.reason=no");
        assert_eq!(call(&state, "GET", &denied).await.0, StatusCode::OK);
        assert_eq!(state.reader().pushed_feeds(now()).unwrap(), 0);
        subscribe(state.clone()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn is_off_without_a_public_url_and_survives_failures() {
        let state = AppState::new(Db::open_in_memory().unwrap(), None, 100).unwrap();
        state.db().break_with("DROP TABLE hubs");
        let mut state = Arc::new(state);
        subscribe(state.clone()).await;
        Arc::get_mut(&mut state).unwrap().public_url = Some("https://rss.example".into());
        subscribe(state.clone()).await;
        // A hub at a private address is refused.
        let target = HubTarget {
            source: "f".into(),
            hub: "http://127.0.0.1:1/hub".into(),
            topic: "t".into(),
            callback: "c".into(),
        };
        ask(&state, target).await;
        let (status, _) = call(&state, "POST", "/websub/c").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
