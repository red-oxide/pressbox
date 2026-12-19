// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! The HTTP API used by every client.
//!
//! Each handler's `#[utoipa::path]` describes it, and routes are added with
//! `utoipa-axum`'s `routes!`, so a route can't be served without being in the
//! OpenAPI description ([`crate::openapi`], checked in as
//! `docs/openapi.json`).
//!
//! Every route except `/health`, `/api/v1/version`, `/api/v1/openapi.json`
//! and `/api/v1/pair*` needs
//! `Authorization: Bearer <token>`, where the token
//! is a paired device's token or the static `token_file` token. A token
//! belongs to one user, and every answer is about that user's feeds and
//! state. Admins may approve a pairing for another user, and only admins
//! may deny one. `DELETE /api/v1/me` revokes the token it is sent with.

use std::{
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{
        StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH},
    },
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::StreamExt;
use pressbox_api::{
    ApproveRequest, Approved, ChangeEvent, Changes, ChangesQuery, Chapters, Device, ErrorResponse,
    Feed, FeedRequest, Flag, Item, ItemPage, ItemQuery, MarkRead, Me, NewFeedRequest, PairApproved,
    PairPending, PairRequest, PairStart, PendingPairing, Position, Queue, QueueOrder, Transcript,
    Updated, Version,
};
use tower_http::compression::CompressionLayer;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::{
    AppState,
    db::{AuthUser, BadCursor, MAX_QUEUE, Requested},
    fetch::{self, now},
    images, media,
    pairing::{PollState, StartError, hash_token},
};

pub type ApiRouter = OpenApiRouter<Arc<AppState>>;

/// The `/api/v1` routes that need a token. [`router`] puts them behind
/// [`auth`], and [`crate::openapi`] marks them as needing one.
pub fn authenticated_routes() -> ApiRouter {
    OpenApiRouter::new()
        .routes(routes!(feeds))
        .routes(routes!(read_all))
        .routes(routes!(items))
        .routes(routes!(changes))
        .routes(routes!(events))
        .routes(routes!(mark_read))
        .routes(routes!(item))
        .routes(routes!(set_read))
        .routes(routes!(set_starred))
        .routes(routes!(set_position))
        .routes(routes!(chapters))
        .routes(routes!(transcript))
        .routes(routes!(image))
        .routes(routes!(queue, set_queue))
        .routes(routes!(refresh))
        .routes(routes!(feed_requests, request_feed))
        .routes(routes!(withdraw_request))
        .routes(routes!(me, unpair))
        .routes(routes!(devices))
        .routes(routes!(revoke_device))
        .routes(routes!(pairings_as))
        .routes(routes!(approve))
        .routes(routes!(deny_as))
}

/// The `/api/v1` routes anyone may call. Pairing is how a client gets a
/// token, so it needs none.
pub fn public_routes() -> ApiRouter {
    OpenApiRouter::new()
        .routes(routes!(pair_start))
        .routes(routes!(pair_poll))
        .routes(routes!(version))
        .routes(routes!(openapi_json))
}

/// Routes outside `/api/v1`.
pub fn root_routes() -> ApiRouter {
    OpenApiRouter::new().routes(routes!(health))
}

pub fn router(state: Arc<AppState>) -> Router {
    let authenticated =
        authenticated_routes().route_layer(middleware::from_fn_with_state(state.clone(), auth));
    let (router, _) = root_routes()
        .nest("/api/v1", public_routes().merge(authenticated))
        .split_for_parts();
    router
        .merge(crate::websub::router())
        // Item HTML and long lists compress several times over; clients
        // that don't ask for it get plain responses.
        .layer(CompressionLayer::new())
        .with_state(state)
}

/// Tags grouping the operations in the OpenAPI description.
pub mod tag {
    pub const FEEDS: &str = "feeds";
    pub const ITEMS: &str = "items";
    pub const PODCASTS: &str = "podcasts";
    pub const PAIRING: &str = "pairing";
    pub const DEVICES: &str = "devices";
    pub const SERVER: &str = "server";
}

/// For load balancers and service managers.
#[utoipa::path(
    get, path = "/health", operation_id = "health", tag = tag::SERVER,
    responses((status = 200, description = "The server is up", body = String, content_type = "text/plain", example = "ok")),
)]
async fn health() -> &'static str {
    "ok"
}

/// This document, the API's OpenAPI description.
#[utoipa::path(
    get, path = "/openapi.json", operation_id = "getOpenApi", tag = tag::SERVER,
    responses((status = 200, description = "The OpenAPI description", content_type = "application/json")),
)]
async fn openapi_json() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        crate::openapi::json(),
    )
        .into_response()
}

/// What the server is. Public, so a client can check what it talks to
/// before pairing.
#[utoipa::path(
    get, path = "/version", operation_id = "getVersion", tag = tag::SERVER,
    responses((status = 200, body = Version)),
)]
async fn version() -> Json<Version> {
    Json(Version {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api: pressbox_api::API_VERSION,
    })
}

pub enum ApiError {
    NotFound,
    Unauthorized,
    Forbidden(&'static str),
    BadRequest(&'static str),
    /// A file the request needed from elsewhere couldn't be had.
    BadGateway(&'static str),
    TooManyRequests(&'static str),
    /// What was asked for is so already.
    Conflict(&'static str),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::NotFound => (StatusCode::NOT_FOUND, "not found"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            Self::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            Self::BadGateway(m) => (StatusCode::BAD_GATEWAY, m),
            Self::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, m),
            Self::Conflict(m) => (StatusCode::CONFLICT, m),
            Self::Internal(e) => {
                tracing::error!("{e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
            }
        };
        let body = ErrorResponse {
            error: message.to_owned(),
        };
        (status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Finds the user a bearer token belongs to and attaches it to the request.
async fn auth(State(state): State<Arc<AppState>>, mut req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);
    let Some(given) = given.filter(|g| !g.is_empty()) else {
        return ApiError::Unauthorized.into_response();
    };
    let static_ok = state
        .token
        .as_ref()
        .is_some_and(|t| constant_time_eq(given.as_bytes(), t.as_bytes()));
    // Device tokens are looked up by hash, so timing reveals nothing useful.
    // Looked up on the read pool; the writer is only needed, at most once a
    // minute per device, to record when it was last seen.
    let user = if static_ok {
        let name = state.token_user.clone();
        state
            .read(move |db| db.static_token_user(name.as_deref()))
            .await
    } else {
        let hash = hash_token(given);
        let lookup = hash.clone();
        let found = state.read(move |db| db.find_device(&lookup, now())).await;
        match found {
            Ok(Some((user, stale))) => {
                if stale && let Err(e) = state.write(move |db| db.touch_device(&hash, now())).await
                {
                    tracing::warn!("recording last_seen: {e:#}");
                }
                Ok(Some(user))
            }
            other => other.map(|_| None),
        }
    };
    match user {
        Ok(Some(user)) => {
            req.extensions_mut().insert(user);
            next.run(req).await
        }
        Ok(None) => ApiError::Unauthorized.into_response(),
        Err(e) => ApiError::Internal(e).into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

type User = Extension<AuthUser>;

/// Who this token belongs to.
#[utoipa::path(
    get, path = "/me", operation_id = "getMe", tag = tag::SERVER,
    responses((status = 200, body = Me)),
)]
async fn me(Extension(user): User) -> Json<Me> {
    Json(Me {
        user: user.name,
        admin: user.admin,
        device: user.device,
    })
}

/// Revokes the device whose token made the request, as when a client
/// signs out. The static token isn't a device: it is removed from the
/// configuration instead.
#[utoipa::path(
    delete, path = "/me", operation_id = "unpair", tag = tag::SERVER,
    responses(
        (status = 204, description = "This device's token is revoked"),
        (status = 400, description = "The static token is not a device", body = ErrorResponse),
        (status = 404, description = "The device was already removed", body = ErrorResponse),
    ),
)]
async fn unpair(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<StatusCode> {
    let device = user.device.ok_or(ApiError::BadRequest(
        "the static token is not a device; remove it from the configuration",
    ))?;
    let name = device.clone();
    let removed = state.write(move |db| db.remove_device(&name, None)).await?;
    if removed {
        tracing::info!("device {device:?} of {} signed out", user.name);
    }
    found(removed)
}

/// Where the user is signed in. Admins see everyone's devices.
#[utoipa::path(
    get, path = "/devices", operation_id = "listDevices", tag = tag::DEVICES,
    responses((status = 200, body = Vec<Device>)),
)]
async fn devices(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<Json<Vec<Device>>> {
    let whose = (!user.admin).then_some(user.id);
    Ok(Json(state.read(move |db| db.devices(whose)).await?))
}

/// Signs a device out by revoking its token: one of the user's own, or, for
/// admins, anyone's.
#[utoipa::path(
    delete, path = "/devices/{name}", operation_id = "revokeDevice", tag = tag::DEVICES,
    params(("name" = String, Path, description = "The device's `name`")),
    responses(
        (status = 204, description = "The device's token is revoked"),
        (status = 404, description = "No such device, or not this user's", body = ErrorResponse),
    ),
)]
async fn revoke_device(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    let whose = (!user.admin).then_some(user.id);
    let device = name.clone();
    let removed = state
        .write(move |db| db.remove_device(&device, whose))
        .await?;
    if removed {
        tracing::info!("{} revoked device {name:?}", user.name);
    }
    found(removed)
}

/// The user's feeds.
#[utoipa::path(
    get, path = "/feeds", operation_id = "listFeeds", tag = tag::FEEDS,
    responses((status = 200, body = Vec<Feed>)),
)]
async fn feeds(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<Json<Vec<Feed>>> {
    Ok(Json(state.read(move |db| db.feeds(user.id)).await?))
}

/// Feeds the user asked for and doesn't follow yet. Admins see everyone's.
#[utoipa::path(
    get, path = "/feed-requests", operation_id = "listFeedRequests", tag = tag::FEEDS,
    responses((status = 200, body = Vec<FeedRequest>)),
)]
async fn feed_requests(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<Json<Vec<FeedRequest>>> {
    let whose = (!user.admin).then_some(user.id);
    Ok(Json(state.read(move |db| db.feed_requests(whose)).await?))
}

/// Asks whoever keeps the configuration to add a feed, by its address or that
/// of a site that has one. Takes as long as looking for it does. Asking for the
/// same address again looks again, and keeps the one request.
#[utoipa::path(
    post, path = "/feed-requests", operation_id = "requestFeed", tag = tag::FEEDS,
    request_body = NewFeedRequest,
    responses(
        (status = 201, body = FeedRequest),
        (status = 400, description = "Not a web address, or no feed was found there", body = ErrorResponse),
        (status = 409, description = "The user follows that feed already", body = ErrorResponse),
        (status = 429, description = "Too many requests are waiting", body = ErrorResponse),
        (status = 502, description = "The address couldn't be fetched", body = ErrorResponse),
    ),
)]
async fn request_feed(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Json(req): Json<NewFeedRequest>,
) -> ApiResult<(StatusCode, Json<FeedRequest>)> {
    let url = web_address(&req.url).ok_or(ApiError::BadRequest("that is not a web address"))?;
    let looked = async {
        let _slot = state.request_slots.acquire().await;
        fetch::find_feeds(&state.links, url.clone()).await
    };
    let feeds = tokio::time::timeout(FIND_FEEDS, looked)
        .await
        .unwrap_or_else(|_| Err("took too long".to_owned()))
        .map_err(|e| {
            tracing::info!(url, "looking for a requested feed: {e}");
            ApiError::BadGateway("could not fetch that address")
        })?;
    if feeds.is_empty() {
        return Err(ApiError::BadRequest("no feed was found at that address"));
    }
    let name = user.name;
    let requested = state
        .write(move |db| db.add_feed_request(user.id, &url, &feeds, now()))
        .await?;
    match requested {
        Requested::Added(request) => {
            tracing::info!("{name} asked for the feed at {}", request.url);
            Ok((StatusCode::CREATED, Json(request)))
        }
        Requested::Followed => Err(ApiError::Conflict("you already follow that feed")),
        Requested::TooMany => Err(ApiError::TooManyRequests(
            "you have asked for too many feeds; wait for some to be added",
        )),
    }
}

/// The longest to look for a requested feed. Apps give up after a minute.
const FIND_FEEDS: Duration = Duration::from_secs(45);

/// An address as people type it, `example.org` included, as a URL.
fn web_address(typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() || typed.len() > 2000 {
        return None;
    }
    let url = if typed.contains("://") {
        url::Url::parse(typed)
    } else {
        url::Url::parse(&format!("https://{typed}"))
    };
    url.ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        .map(String::from)
}

/// Takes back a feed request, or, for admins, turns anyone's down.
#[utoipa::path(
    delete, path = "/feed-requests/{id}", operation_id = "withdrawFeedRequest", tag = tag::FEEDS,
    params(("id" = i64, Path, description = "The request's `id`")),
    responses(
        (status = 204, description = "Done"),
        (status = 404, description = "No such request, or not this user's", body = ErrorResponse),
    ),
)]
async fn withdraw_request(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let whose = (!user.admin).then_some(user.id);
    found(
        state
            .write(move |db| db.remove_feed_request(id, whose))
            .await?,
    )
}

/// A page of items, newest first. To get the next page, pass the previous
/// page's `next_cursor` as `cursor` with the same filters.
#[utoipa::path(
    get, path = "/items", operation_id = "listItems", tag = tag::ITEMS,
    params(ItemQuery),
    responses(
        (status = 200, body = ItemPage),
        (status = 400, description = "A malformed cursor, or a search over 16 words or 500 characters", body = ErrorResponse),
    ),
)]
async fn items(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Query(query): Query<ItemQuery>,
) -> ApiResult<Json<ItemPage>> {
    check_search(&query)?;
    match state.read(move |db| db.items(user.id, &query)).await {
        Ok(page) => Ok(Json(page)),
        Err(e) if e.is::<BadCursor>() => Err(ApiError::BadRequest("invalid cursor")),
        Err(e) => Err(e.into()),
    }
}

/// Most words a search may have; each is a prefix match, and a long
/// enough search is costly to run.
const MAX_SEARCH_WORDS: usize = 16;
/// Longest search, in bytes.
const MAX_SEARCH_LEN: usize = 500;

fn check_search(query: &ItemQuery) -> ApiResult<()> {
    match query.q.as_deref() {
        Some(q) if q.len() > MAX_SEARCH_LEN => {
            Err(ApiError::BadRequest("a search is at most 500 characters"))
        }
        Some(q) if q.split_whitespace().count() > MAX_SEARCH_WORDS => {
            Err(ApiError::BadRequest("a search is at most 16 words"))
        }
        _ => Ok(()),
    }
}

/// One item, with its full `content`.
#[utoipa::path(
    get, path = "/items/{id}", operation_id = "getItem", tag = tag::ITEMS,
    params(("id" = i64, Path, description = "The item's `id`")),
    responses(
        (status = 200, body = Item),
        (status = 404, description = "No such item, or not this user's", body = ErrorResponse),
    ),
)]
async fn item(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
) -> ApiResult<Json<Item>> {
    state
        .read(move |db| db.item(user.id, id))
        .await?
        .map(Json)
        .ok_or(ApiError::NotFound)
}

/// Says when something changes for the user, as server-sent events. The first
/// `change` event comes right away. The connection stays open until the client
/// closes it, the device is signed out or the server stops; clients then
/// connect again.
#[utoipa::path(
    get, path = "/events", operation_id = "streamEvents", tag = tag::ITEMS,
    responses(
        (status = 200, description = "`change` events, each with a `ChangeEvent` as its data",
         body = ChangeEvent, content_type = "text/event-stream"),
    ),
)]
async fn events(State(state): State<Arc<AppState>>, Extension(user): User) -> Response {
    let events = crate::events::stream(state, user).map(|event| match event {
        Ok(event) => Event::default()
            .event("change")
            .json_data(event)
            .map_err(anyhow::Error::from),
        Err(e) => {
            tracing::error!("reading changes for an event: {e:#}");
            Err(e)
        }
    });
    (
        // Keeps nginx from holding events back until it has a bufferful.
        [("x-accel-buffering", "no")],
        // Comments, so proxies don't take the connection for a dead one.
        Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(25))),
    )
        .into_response()
}

/// When a change a client sends was made: now, unless it says earlier. A
/// clock running ahead can't make a change outlast the ones after it.
fn changed_at(at: Option<i64>) -> i64 {
    at.unwrap_or(i64::MAX).min(now())
}

/// What changed since an earlier call: new, updated and removed items, read,
/// starred and position changes, and Up Next. Start with no `since`, then
/// fetch the lists, then keep asking with the `next` of the last answer.
#[utoipa::path(
    get, path = "/changes", operation_id = "listChanges", tag = tag::ITEMS,
    params(ChangesQuery),
    responses(
        (status = 200, body = Changes),
        (status = 400, description = "A malformed `since`", body = ErrorResponse),
    ),
)]
async fn changes(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Query(query): Query<ChangesQuery>,
) -> ApiResult<Json<Changes>> {
    let changes = state
        .read(move |db| db.changes(user.id, query.since.as_deref(), query.limit, now()))
        .await;
    match changes {
        Ok(changes) => Ok(Json(changes)),
        Err(e) if e.is::<BadCursor>() => Err(ApiError::BadRequest("invalid since")),
        Err(e) => Err(e.into()),
    }
}

/// Marks an item read or unread. Marking it read takes it out of Up Next. A
/// change older than the one stored is ignored.
#[utoipa::path(
    put, path = "/items/{id}/read", operation_id = "setRead", tag = tag::ITEMS,
    params(("id" = i64, Path, description = "The item's `id`")), request_body = Flag,
    responses(
        (status = 204, description = "Done"),
        (status = 404, description = "No such item, or not this user's", body = ErrorResponse),
    ),
)]
async fn set_read(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
    Json(flag): Json<Flag>,
) -> ApiResult<StatusCode> {
    found(
        state
            .write(move |db| db.set_read(user.id, id, flag.value, changed_at(flag.at)))
            .await?,
    )
}

/// Stars or unstars an item. A change older than the one stored is ignored.
#[utoipa::path(
    put, path = "/items/{id}/starred", operation_id = "setStarred", tag = tag::ITEMS,
    params(("id" = i64, Path, description = "The item's `id`")), request_body = Flag,
    responses(
        (status = 204, description = "Done"),
        (status = 404, description = "No such item, or not this user's", body = ErrorResponse),
    ),
)]
async fn set_starred(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
    Json(flag): Json<Flag>,
) -> ApiResult<StatusCode> {
    found(
        state
            .write(move |db| db.set_starred(user.id, id, flag.value, changed_at(flag.at)))
            .await?,
    )
}

/// Saves where the user stopped playing an episode. A position older than the
/// one stored is ignored.
#[utoipa::path(
    put, path = "/items/{id}/position", operation_id = "setPosition", tag = tag::PODCASTS,
    params(("id" = i64, Path, description = "The item's `id`")), request_body = Position,
    responses(
        (status = 204, description = "Done"),
        (status = 404, description = "No such item, or not this user's", body = ErrorResponse),
    ),
)]
async fn set_position(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
    Json(body): Json<Position>,
) -> ApiResult<StatusCode> {
    found(
        state
            .write(move |db| db.set_position(user.id, id, body.position, changed_at(body.at)))
            .await?,
    )
}

/// Query parameters for `GET /api/v1/images/{id}`.
#[derive(Debug, Default, serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ImageQuery {
    /// The size wanted, in pixels: 200 or 600 (the default) on the longest
    /// side. Other values get the next size up. Smaller images aren't enlarged.
    size: Option<u32>,
}

/// Artwork, by the `image_id` of a feed or of an item's `media`, as a JPEG, or
/// as a PNG if it is transparent. Fetched once and kept for a month.
#[utoipa::path(
    get, path = "/images/{id}", operation_id = "getImage", tag = tag::FEEDS,
    params(("id" = String, Path, description = "An `image_id`"), ImageQuery),
    responses(
        (status = 200, description = "The image", content(
            (Vec<u8> = "image/jpeg"),
            (Vec<u8> = "image/png"),
        )),
        (status = 304, description = "The client's copy (`If-None-Match`) is current"),
        (status = 404, description = "No such artwork", body = ErrorResponse),
        (status = 502, description = "It couldn't be fetched, or read as an image", body = ErrorResponse),
    ),
)]
async fn image(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<ImageQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    let key = id.clone();
    let url = state
        .read(move |db| db.image_url(&key))
        .await?
        .ok_or(ApiError::NotFound)?;
    let [small, large] = images::SIZES;
    let size = if query.size.is_some_and(|s| s <= small) {
        small
    } else {
        large
    };
    let artwork = images::artwork(&state, &id, url, size)
        .await?
        .ok_or(ApiError::BadGateway("could not fetch the artwork"))?;
    let etag = format!("\"{}\"", &images::digest(&artwork.body)[..32]);
    let current = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|e| e.trim().trim_start_matches("W/") == etag)
        });
    let headers = [
        (CONTENT_TYPE, artwork.mime.to_owned()),
        (ETAG, etag),
        // Only for who asked: other users may not be allowed to know of it.
        (CACHE_CONTROL, "private, max-age=604800".to_owned()),
    ];
    Ok(if current {
        (StatusCode::NOT_MODIFIED, headers).into_response()
    } else {
        (headers, artwork.body).into_response()
    })
}

/// The user's Up Next queue.
#[utoipa::path(
    get, path = "/queue", operation_id = "getQueue", tag = tag::PODCASTS,
    responses((status = 200, body = Queue)),
)]
async fn queue(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<Json<Queue>> {
    let items = state.read(move |db| db.queue(user.id)).await?;
    Ok(Json(Queue { items }))
}

/// Replaces the Up Next queue with `ids`, in order, unless it was replaced
/// later than `at`. Answers with the queue as it is then.
#[utoipa::path(
    put, path = "/queue", operation_id = "setQueue", tag = tag::PODCASTS,
    request_body = QueueOrder,
    responses(
        (status = 200, description = "The queue", body = Queue),
        (status = 400, description = "More than 500 episodes", body = ErrorResponse),
    ),
)]
async fn set_queue(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Json(order): Json<QueueOrder>,
) -> ApiResult<Json<Queue>> {
    if order.ids.len() > MAX_QUEUE {
        return Err(ApiError::BadRequest("the queue holds at most 500 episodes"));
    }
    let items = state
        .write(move |db| db.set_queue(user.id, &order.ids, changed_at(order.at)))
        .await?;
    Ok(Json(Queue { items }))
}

/// How long a chapters or transcript file is used before it is fetched
/// again (they rarely change once an episode is out).
const MEDIA_FILE_FRESH: i64 = 7 * 86_400;
/// Files not fetched for this long are forgotten.
const MEDIA_FILE_KEPT: i64 = 30 * 86_400;
/// The largest chapters or transcript file fetched.
const MAX_MEDIA_FILE: usize = 5 * 1024 * 1024;

/// The episode's chapters, read from its chapters file. Files are fetched
/// once and kept for a week.
#[utoipa::path(
    get, path = "/items/{id}/chapters", operation_id = "getChapters", tag = tag::PODCASTS,
    params(("id" = i64, Path, description = "The item's `id`")),
    responses(
        (status = 200, body = Chapters),
        (status = 404, description = "No such item, or it has no chapters", body = ErrorResponse),
        (status = 502, description = "The chapters file couldn't be fetched or read", body = ErrorResponse),
    ),
)]
async fn chapters(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let media = state
        .read(move |db| db.item_media(user.id, id))
        .await?
        .ok_or(ApiError::NotFound)?;
    let url = media.and_then(|m| m.chapters).ok_or(ApiError::NotFound)?;
    media_file(&state, url, media::chapters).await
}

/// The episode's best transcript (one in the show's language before a
/// translation, then JSON, WebVTT, SRT, HTML and plain text), as timed
/// segments. Files are fetched once and kept for a week.
#[utoipa::path(
    get, path = "/items/{id}/transcript", operation_id = "getTranscript", tag = tag::PODCASTS,
    params(("id" = i64, Path, description = "The item's `id`")),
    responses(
        (status = 200, body = Transcript),
        (status = 404, description = "No such item, or it has no transcript", body = ErrorResponse),
        (status = 502, description = "The transcript couldn't be fetched or read", body = ErrorResponse),
    ),
)]
async fn transcript(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let media = state
        .read(move |db| db.item_media(user.id, id))
        .await?
        .ok_or(ApiError::NotFound)?
        .ok_or(ApiError::NotFound)?;
    let file = media::best_transcript(&media.transcripts)
        .cloned()
        .ok_or(ApiError::NotFound)?;
    let mime = file.mime;
    media_file(&state, file.url, move |body, _| {
        media::transcript(body, &mime)
    })
    .await
}

/// What an earlier request for the file at `url` came to: its JSON if it is
/// fresh, or an error if it just failed.
async fn kept_media_file(state: &Arc<AppState>, url: &str) -> ApiResult<Option<String>> {
    let key = url.to_owned();
    let kept = state
        .read(move |db| db.media_file(&key, now() - MEDIA_FILE_FRESH))
        .await?;
    if kept.is_none() && state.failed_lately(url) {
        return Err(ApiError::BadGateway("could not fetch the file"));
    }
    Ok(kept)
}

/// A chapters or transcript file as the API's JSON: kept from an earlier
/// request if fresh, otherwise fetched, read with `parse` and kept.
async fn media_file<T: serde::Serialize>(
    state: &Arc<AppState>,
    url: String,
    parse: impl FnOnce(&[u8], &str) -> Option<T> + Send + 'static,
) -> ApiResult<Response> {
    let json_response = |json: String| {
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            json,
        )
            .into_response()
    };
    if let Some(json) = kept_media_file(state, &url).await? {
        return Ok(json_response(json));
    }
    // One request fetches the file; others for it wait, then use what that
    // came to. If the one fetching goes away, the next in line takes over.
    let fetch = state.media_fetch(&url);
    let _fetching = fetch.lock().await;
    if let Some(json) = kept_media_file(state, &url).await? {
        return Ok(json_response(json));
    }
    let failed = |error| {
        state.record_failure(url.clone());
        ApiError::BadGateway(error)
    };
    let body = match fetch::download(&state.links, &url, MAX_MEDIA_FILE).await {
        Ok(body) => body,
        Err(e) => {
            tracing::warn!(url, "fetching media file: {e}");
            return Err(failed("could not fetch the file"));
        }
    };
    let key = url.clone();
    let json = tokio::task::spawn_blocking(move || {
        parse(&body, &key).map(|t| serde_json::to_string(&t).unwrap_or_default())
    })
    .await
    .map_err(anyhow::Error::from)?
    .ok_or_else(|| failed("could not read the file"))?;
    let stored = json.clone();
    if let Err(e) = state
        .write(move |db| {
            let now = now();
            db.store_media_file(&url, &stored, now, now - MEDIA_FILE_KEPT)
        })
        .await
    {
        // It is still good for this request.
        tracing::warn!("keeping media file: {e:#}");
    }
    Ok(json_response(json))
}

pub fn found(changed: bool) -> ApiResult<StatusCode> {
    if changed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// Marks every item in a feed read.
#[utoipa::path(
    post, path = "/feeds/{id}/read-all", operation_id = "markFeedRead", tag = tag::FEEDS,
    params(("id" = String, Path, description = "The feed's `id`")),
    responses(
        (status = 200, description = "`updated` counts the items that were unread", body = Updated),
        (status = 404, description = "No such feed, or not this user's", body = ErrorResponse),
    ),
)]
async fn read_all(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Path(id): Path<String>,
) -> ApiResult<Json<Updated>> {
    let updated = state
        .write(move |db| db.mark_feed_read(user.id, &id, now()))
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(Updated { updated }))
}

/// Marks read every item a list shows, however many pages it has, or with
/// `from` only that item and the older ones after it. Items marked unread after
/// `at` stay unread.
#[utoipa::path(
    post, path = "/items/read-all", operation_id = "markItemsRead", tag = tag::ITEMS,
    request_body = MarkRead,
    responses(
        (status = 200, description = "`updated` counts the items that were unread", body = Updated),
        (status = 400, description = "A search over 16 words or 500 characters", body = ErrorResponse),
    ),
)]
async fn mark_read(
    State(state): State<Arc<AppState>>,
    Extension(user): User,
    Json(req): Json<MarkRead>,
) -> ApiResult<Json<Updated>> {
    check_search(&req.query)?;
    let updated = state
        .write(move |db| db.mark_read(user.id, &req.query, req.from, changed_at(req.at)))
        .await?;
    Ok(Json(Updated { updated }))
}

/// Fetches every feed now, except those fetched within the last minute (ten
/// minutes for a feed whose last fetch failed).
#[utoipa::path(
    post, path = "/refresh", operation_id = "refresh", tag = tag::FEEDS,
    responses((status = 202, description = "Fetching has started")),
)]
async fn refresh(State(state): State<Arc<AppState>>) -> StatusCode {
    state.request_refresh().await;
    StatusCode::ACCEPTED
}

/// Who a request came from, for the per-client pairing limit: the peer's
/// address, or, behind a trusted reverse proxy, the last address in
/// `X-Forwarded-For` (the one the proxy itself added; earlier entries could
/// be forged by the client). See [`client_key`] for how IPv6 is counted.
fn client_address(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    peer: Option<SocketAddr>,
) -> String {
    if state.behind_proxy
        && let Some(forwarded) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return forwarded
            .parse()
            .map_or_else(|_| forwarded.to_owned(), client_key);
    }
    peer.map_or_else(|| "unknown".to_owned(), |p| client_key(p.ip()))
}

/// An address as one client. An IPv6 host is normally given a whole /64,
/// so counting single IPv6 addresses would let one machine take every
/// pending pairing; a /64 counts as one client. IPv4 addresses, written
/// either way, count one by one.
fn client_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                let prefix = Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0);
                format!("{prefix}/64")
            }
        },
    }
}

/// Asks to pair a device. Show the `code` to the user, who approves it on
/// another device or with `pressboxctl`, then poll with `poll_id`.
#[utoipa::path(
    post, path = "/pair", operation_id = "startPairing", tag = tag::PAIRING,
    request_body = PairRequest,
    responses(
        (status = 201, body = PairStart),
        (status = 400, description = "An invalid name", body = ErrorResponse),
        (status = 403, description = "Pairing is turned off on this server", body = ErrorResponse),
        (status = 429, description = "Too many pairings are waiting", body = ErrorResponse),
    ),
)]
async fn pair_start(
    State(state): State<Arc<AppState>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<PairRequest>,
) -> ApiResult<(StatusCode, Json<PairStart>)> {
    if !state.pairing {
        return Err(ApiError::Forbidden("pairing is turned off on this server"));
    }
    let client = client_address(&state, &headers, peer.map(|Extension(ConnectInfo(p))| p));
    match state.pairings.start(&req.name, &client, now()) {
        Ok(start) => {
            tracing::info!(
                code = start.code,
                client,
                "pairing requested for {:?}",
                req.name
            );
            Ok((StatusCode::CREATED, Json(start)))
        }
        Err(StartError::InvalidName) => Err(ApiError::BadRequest(
            "name must be 1-40 letters, digits, '-', '_' or '.'",
        )),
        Err(StartError::TooMany | StartError::TooManyFromClient) => {
            Err(ApiError::TooManyRequests("too many pending pairings"))
        }
    }
}

/// Whether a pairing was approved. The token is given once.
#[utoipa::path(
    get, path = "/pair/{poll_id}", operation_id = "pollPairing", tag = tag::PAIRING,
    params(("poll_id" = String, Path, description = "`poll_id` from starting the pairing")),
    responses(
        (status = 200, description = "Approved: the device's token", body = PairApproved),
        (status = 202, description = "Still waiting", body = PairPending),
        (status = 404, description = "Denied, expired, or already collected", body = ErrorResponse),
    ),
)]
async fn pair_poll(State(state): State<Arc<AppState>>, Path(poll_id): Path<String>) -> Response {
    match state.pairings.poll(&poll_id, now()) {
        PollState::Pending => {
            let body = PairPending {
                status: "pending".to_owned(),
            };
            (StatusCode::ACCEPTED, Json(body)).into_response()
        }
        PollState::Approved(approved) => Json(approved).into_response(),
        PollState::Gone => ApiError::NotFound.into_response(),
    }
}

/// Pairing requests waiting for approval. Only admins may list them: the code
/// is what proves a request is yours, so other users approve one they know.
#[utoipa::path(
    get, path = "/pairings", operation_id = "listPairings", tag = tag::PAIRING,
    responses(
        (status = 200, body = Vec<PendingPairing>),
        (status = 403, description = "Only admins can list pairings", body = ErrorResponse),
    ),
)]
async fn pairings_as(
    state: State<Arc<AppState>>,
    Extension(user): User,
) -> ApiResult<Json<Vec<PendingPairing>>> {
    if !user.admin {
        return Err(ApiError::Forbidden(
            "only admins can list pairings; approve a device by its code",
        ));
    }
    Ok(pairings(state).await)
}

/// Pairing requests waiting for approval (shared with the control socket,
/// which needs no admin check).
pub async fn pairings(State(state): State<Arc<AppState>>) -> Json<Vec<PendingPairing>> {
    Json(state.pairings.list(now()))
}

/// Approves a pairing, for the approver's user or, for admins, another one.
#[utoipa::path(
    post, path = "/pairings/{code}/approve", operation_id = "approvePairing", tag = tag::PAIRING,
    params(("code" = String, Path, description = "The code shown on the device, e.g. `K7-4QX`")), request_body = Option<ApproveRequest>,
    responses(
        (status = 200, body = Approved),
        (status = 400, description = "No such user", body = ErrorResponse),
        (status = 403, description = "Only admins can approve for other users", body = ErrorResponse),
        (status = 404, description = "No such pairing code", body = ErrorResponse),
    ),
)]
async fn approve(
    State(state): State<Arc<AppState>>,
    Extension(approver): User,
    Path(code): Path<String>,
    body: Option<Json<ApproveRequest>>,
) -> ApiResult<Json<Approved>> {
    let wanted = body.and_then(|Json(b)| b.user);
    let target = match wanted {
        Some(name) if name != approver.name => {
            if !approver.admin {
                return Err(ApiError::Forbidden(
                    "only admins can approve devices for other users",
                ));
            }
            state
                .read(move |db| db.user(&name))
                .await?
                .ok_or(ApiError::BadRequest("no such user"))?
        }
        _ => approver,
    };
    approve_for(&state, code, target).await
}

/// Approves a pairing code for `user` (shared with the control socket).
pub async fn approve_for(
    state: &Arc<AppState>,
    code: String,
    user: AuthUser,
) -> ApiResult<Json<Approved>> {
    let pairings = state.clone();
    let approved = state
        .write(move |db| pairings.pairings.approve(&code, db, &user, now()))
        .await?
        .ok_or(ApiError::NotFound)?;
    tracing::info!("paired device {:?} for {}", approved.name, approved.user);
    Ok(Json(approved))
}

/// Denies a pairing. Only admins may, so one user can't turn away another's
/// new devices.
#[utoipa::path(
    delete, path = "/pairings/{code}", operation_id = "denyPairing", tag = tag::PAIRING,
    params(("code" = String, Path, description = "The code shown on the device, e.g. `K7-4QX`")),
    responses(
        (status = 204, description = "Denied"),
        (status = 403, description = "Only admins can deny pairings", body = ErrorResponse),
        (status = 404, description = "No such pairing code", body = ErrorResponse),
    ),
)]
async fn deny_as(
    state: State<Arc<AppState>>,
    Extension(user): User,
    code: Path<String>,
) -> ApiResult<StatusCode> {
    if !user.admin {
        return Err(ApiError::Forbidden("only admins can deny pairings"));
    }
    deny(state, code).await
}

/// Denies a pairing (shared with the control socket, which needs no admin
/// check).
pub async fn deny(
    State(state): State<Arc<AppState>>,
    Path(code): Path<String>,
) -> ApiResult<StatusCode> {
    found(state.pairings.deny(&code, now()))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::{config::Config, db::Db, parse::NewItem};

    const T: Option<&str> = Some("static-token");

    fn state() -> Arc<AppState> {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&Config::parse("[feeds.a]\nurl = \"https://a.example/\"").unwrap())
            .unwrap();
        db.upsert_items(
            "https://a.example/",
            0,
            &[NewItem {
                guid: "1".into(),
                title: "One".into(),
                url: None,
                author: None,
                summary: None,
                content: Some("full".into()),
                published: Some(1),
                media: None,
            }],
        )
        .unwrap();
        Arc::new(AppState::new(db, T.map(str::to_owned), 500).unwrap())
    }

    async fn call(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        body: Option<&str>,
        token: Option<&str>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header(AUTHORIZATION, format!("Bearer {t}"));
        }
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_owned())))
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn read_flow() {
        let s = state();
        let (status, body) = call(&s, "GET", "/api/v1/feeds", None, T).await;
        assert_eq!(status, StatusCode::OK);
        let feeds: Vec<Feed> = serde_json::from_str(&body).unwrap();
        assert_eq!(feeds[0].unread, 1);
        assert!(!feeds[0].archived);

        let (_, body) = call(&s, "GET", "/api/v1/items?unread=true&feed=a", None, T).await;
        let page: ItemPage = serde_json::from_str(&body).unwrap();
        let id = page.items[0].id;
        assert!(!body.contains("full"), "lists leave out content");

        let (_, body) = call(&s, "GET", "/api/v1/items?q=one", None, T).await;
        assert_eq!(
            serde_json::from_str::<ItemPage>(&body).unwrap().items.len(),
            1
        );
        let (_, body) = call(&s, "GET", "/api/v1/items?q=nothing", None, T).await;
        assert!(
            serde_json::from_str::<ItemPage>(&body)
                .unwrap()
                .items
                .is_empty()
        );

        let (_, body) = call(&s, "GET", &format!("/api/v1/items/{id}"), None, T).await;
        assert_eq!(
            serde_json::from_str::<Item>(&body)
                .unwrap()
                .content
                .as_deref(),
            Some("full")
        );

        let uri = format!("/api/v1/items/{id}/read");
        let (status, _) = call(&s, "PUT", &uri, Some(r#"{"value":true}"#), T).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, body) = call(&s, "GET", "/api/v1/items?unread=true", None, T).await;
        assert!(
            serde_json::from_str::<ItemPage>(&body)
                .unwrap()
                .items
                .is_empty()
        );

        let uri = format!("/api/v1/items/{id}/starred");
        let (status, _) = call(&s, "PUT", &uri, Some(r#"{"value":true}"#), T).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body) = call(&s, "POST", "/api/v1/feeds/a/read-all", None, T).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"updated":0}"#)
        );
        let (status, _) = call(&s, "POST", "/api/v1/refresh", None, T).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn marks_lists_read() {
        let s = state();
        let (status, body) = call(&s, "POST", "/api/v1/items/read-all", Some("{}"), T).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"updated":1}"#)
        );
        let (_, body) = call(&s, "GET", "/api/v1/items?unread=true", None, T).await;
        assert!(
            serde_json::from_str::<ItemPage>(&body)
                .unwrap()
                .items
                .is_empty()
        );
        let filtered = Some(r#"{"feed":"a","unread":true,"from":1}"#);
        let (status, body) = call(&s, "POST", "/api/v1/items/read-all", filtered, T).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"updated":0}"#)
        );
        let (status, _) = call(&s, "POST", "/api/v1/items/read-all", Some("{}"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn database_failures_are_500s_without_details() {
        let s = state();
        // A device whose last_seen can't be recorded still gets in.
        let user = s.db().only_user().unwrap().unwrap();
        let token = crate::pairing::create_device(&s.db(), &user, "pc", now())
            .unwrap()
            .token;
        s.db().break_with(
            "CREATE TRIGGER read_only BEFORE UPDATE ON devices
             BEGIN SELECT RAISE(ABORT, 'read-only'); END;",
        );
        let (status, _) = call(&s, "GET", "/api/v1/me", None, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);

        s.db()
            .break_with("DROP TABLE subscriptions; DROP TABLE devices;");
        for uri in ["/api/v1/feeds", "/api/v1/items"] {
            let (status, body) = call(&s, "GET", uri, None, T).await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    r#"{"error":"internal error"}"#
                ),
                "{uri}"
            );
        }
        let (status, _) = call(&s, "GET", "/api/v1/me", None, Some(&token)).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "device lookup failed"
        );
    }

    #[tokio::test]
    async fn responses_are_compressed_when_asked() {
        let s = state();
        let get = |encoding: Option<&str>| {
            let mut req =
                Request::get("/api/v1/items/1").header(AUTHORIZATION, "Bearer static-token");
            if let Some(e) = encoding {
                req = req.header("accept-encoding", e);
            }
            router(s.clone()).oneshot(req.body(Body::empty()).unwrap())
        };
        let resp = get(Some("gzip")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-encoding"], "gzip");
        let resp = get(Some("br")).await.unwrap();
        assert_eq!(resp.headers()["content-encoding"], "br");
        let resp = get(None).await.unwrap();
        assert!(resp.headers().get("content-encoding").is_none());
    }

    #[tokio::test]
    async fn searches_are_limited() {
        let s = state();
        let words = |n: usize| vec!["one"; n].join("+");
        let (status, _) = call(
            &s,
            "GET",
            &format!("/api/v1/items?q={}", words(16)),
            None,
            T,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(
            &s,
            "GET",
            &format!("/api/v1/items?q={}", words(17)),
            None,
            T,
        )
        .await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":"a search is at most 16 words"}"#
            )
        );
        let long = "o".repeat(501);
        let (status, body) = call(&s, "GET", &format!("/api/v1/items?q={long}"), None, T).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":"a search is at most 500 characters"}"#
            )
        );
        let body = format!(r#"{{"q":"{}"}}"#, vec!["x"; 17].join(" "));
        let (status, _) = call(&s, "POST", "/api/v1/items/read-all", Some(&body), T).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "marking read too");
    }

    #[tokio::test]
    async fn a_bad_cursor_is_400() {
        let s = state();
        let (status, body) = call(&s, "GET", "/api/v1/items?cursor=nope", None, T).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call(&s, "GET", "/api/v1/items?limit=1", None, T).await;
        assert_eq!(status, StatusCode::OK);
        let page: ItemPage = serde_json::from_str(&body).unwrap();
        assert_eq!(page.next_cursor, None, "one item, one page");
    }

    #[tokio::test]
    async fn missing_things_are_404() {
        let s = state();
        for (method, uri, body) in [
            ("GET", "/api/v1/items/99", None),
            ("PUT", "/api/v1/items/99/read", Some(r#"{"value":true}"#)),
            ("POST", "/api/v1/feeds/nope/read-all", None),
            ("POST", "/api/v1/pairings/AAA-AAA/approve", None),
            ("DELETE", "/api/v1/pairings/AAA-AAA", None),
        ] {
            let (status, _) = call(&s, method, uri, body, T).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        assert_eq!(
            call(&s, "GET", "/api/v1/pair/nope", None, None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_token_is_always_required() {
        let s = state();
        for token in [None, Some("wrong"), Some("")] {
            assert_eq!(
                call(&s, "GET", "/api/v1/feeds", None, token).await.0,
                StatusCode::UNAUTHORIZED,
                "{token:?}"
            );
        }
        assert_eq!(
            call(&s, "GET", "/health", None, None).await.0,
            StatusCode::OK
        );

        // Without a static token, only paired devices get in.
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&Config::parse("").unwrap()).unwrap();
        let open = Arc::new(AppState::new(db, None, 500).unwrap());
        assert_eq!(
            call(&open, "GET", "/api/v1/feeds", None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn pairing_a_device() {
        let s = state();
        let (status, body) = call(
            &s,
            "POST",
            "/api/v1/pair",
            Some(r#"{"name":"new phone"}"#),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let start: PairStart = serde_json::from_str(&body).unwrap();
        let poll = format!("/api/v1/pair/{}", start.poll_id);
        assert_eq!(
            call(&s, "GET", &poll, None, None).await.0,
            StatusCode::ACCEPTED
        );

        // Listing and approving need a token; anyone can't approve themselves.
        assert_eq!(
            call(&s, "GET", "/api/v1/pairings", None, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (_, body) = call(&s, "GET", "/api/v1/pairings", None, T).await;
        let pending: Vec<PendingPairing> = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (pending[0].code.as_str(), pending[0].name.as_str()),
            (start.code.as_str(), "new-phone")
        );
        let approve = format!("/api/v1/pairings/{}/approve", start.code);
        let (status, body) = call(&s, "POST", &approve, None, T).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"name":"new-phone","user":"default"}"#)
        );

        // The new device collects its token once and can use the API with it.
        let (status, body) = call(&s, "GET", &poll, None, None).await;
        assert_eq!(status, StatusCode::OK);
        let approved: PairApproved = serde_json::from_str(&body).unwrap();
        assert_eq!(
            call(&s, "GET", &poll, None, None).await.0,
            StatusCode::NOT_FOUND
        );
        let device = Some(approved.token.as_str());
        assert_eq!(
            call(&s, "GET", "/api/v1/feeds", None, device).await.0,
            StatusCode::OK
        );

        // A paired device can deny other requests.
        let (_, body) = call(
            &s,
            "POST",
            "/api/v1/pair",
            Some(r#"{"name":"intruder"}"#),
            None,
        )
        .await;
        let other: PairStart = serde_json::from_str(&body).unwrap();
        let deny = format!("/api/v1/pairings/{}", other.code);
        assert_eq!(
            call(&s, "DELETE", &deny, None, device).await.0,
            StatusCode::NO_CONTENT
        );
        let poll = format!("/api/v1/pair/{}", other.poll_id);
        assert_eq!(
            call(&s, "GET", &poll, None, None).await.0,
            StatusCode::NOT_FOUND
        );

        // Revoking the device locks it out.
        assert!(s.db().remove_device("new-phone", None).unwrap());
        assert_eq!(
            call(&s, "GET", "/api/v1/feeds", None, device).await.0,
            StatusCode::UNAUTHORIZED
        );

        let (status, _) = call(&s, "POST", "/api/v1/pair", Some(r#"{"name":"a/b"}"#), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// chris (admin) and anna, each with a paired device.
    async fn household() -> (Arc<AppState>, String, String) {
        let mut db = Db::open_in_memory().unwrap();
        db.sync(
            &Config::parse(
                r#"
                [feeds.shared]
                url = "https://shared.example/"
                [users.chris]
                admin = true
                [users.chris.feeds.mine]
                url = "https://chris.example/"
                [users.anna]
                "#,
            )
            .unwrap(),
        )
        .unwrap();
        let one = |guid: &str| NewItem {
            guid: guid.into(),
            title: guid.into(),
            url: None,
            author: None,
            summary: None,
            content: None,
            published: Some(1),
            media: None,
        };
        db.upsert_items("https://shared.example/", 0, &[one("shared-item")])
            .unwrap();
        db.upsert_items("https://chris.example/", 0, &[one("chris-item")])
            .unwrap();
        let chris = db.user("chris").unwrap().unwrap();
        let anna = db.user("anna").unwrap().unwrap();
        let chris_token = crate::pairing::create_device(&db, &chris, "laptop", 0)
            .unwrap()
            .token;
        let anna_token = crate::pairing::create_device(&db, &anna, "phone", 0)
            .unwrap()
            .token;
        (
            Arc::new(AppState::new(db, None, 500).unwrap()),
            chris_token,
            anna_token,
        )
    }

    #[tokio::test]
    async fn users_are_isolated_over_http() {
        let (s, chris, anna) = household().await;
        let (_, body) = call(&s, "GET", "/api/v1/me", None, Some(&anna)).await;
        let me: Me = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (me.user.as_str(), me.admin, me.device.as_deref()),
            ("anna", false, Some("phone"))
        );

        let items = |token: String| {
            let s = s.clone();
            async move {
                let (_, body) = call(&s, "GET", "/api/v1/items", None, Some(&token)).await;
                serde_json::from_str::<ItemPage>(&body).unwrap().items
            }
        };
        let chris_items = items(chris.clone()).await;
        let anna_items = items(anna.clone()).await;
        assert_eq!(chris_items.len(), 2);
        assert_eq!(
            anna_items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<Vec<_>>(),
            ["shared-item"]
        );

        // anna cannot reach chris's private item, and her reads are hers.
        let private = chris_items
            .iter()
            .find(|i| i.title == "chris-item")
            .unwrap()
            .id;
        let uri = format!("/api/v1/items/{private}");
        assert_eq!(
            call(&s, "GET", &uri, None, Some(&anna)).await.0,
            StatusCode::NOT_FOUND
        );
        let shared = anna_items[0].id;
        let uri = format!("/api/v1/items/{shared}/read");
        call(&s, "PUT", &uri, Some(r#"{"value":true}"#), Some(&anna)).await;
        assert!(items(anna.clone()).await[0].read);
        assert!(
            !items(chris.clone())
                .await
                .iter()
                .find(|i| i.id == shared)
                .unwrap()
                .read
        );
    }

    #[tokio::test]
    async fn only_admins_approve_for_others() {
        let (s, chris, anna) = household().await;
        let pair = |name: &'static str| {
            let s = s.clone();
            async move {
                let body = format!(r#"{{"name":"{name}"}}"#);
                let (_, body) = call(&s, "POST", "/api/v1/pair", Some(&body), None).await;
                serde_json::from_str::<PairStart>(&body).unwrap()
            }
        };

        // anna may approve for herself, but not for chris.
        let p = pair("tablet").await;
        let uri = format!("/api/v1/pairings/{}/approve", p.code);
        let (status, _) = call(&s, "POST", &uri, Some(r#"{"user":"chris"}"#), Some(&anna)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = call(&s, "POST", &uri, None, Some(&anna)).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"name":"tablet","user":"anna"}"#)
        );

        // chris, an admin, may approve for anna.
        let p = pair("kindle").await;
        let uri = format!("/api/v1/pairings/{}/approve", p.code);
        let (status, _) = call(&s, "POST", &uri, Some(r#"{"user":"nobody"}"#), Some(&chris)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = call(&s, "POST", &uri, Some(r#"{"user":"anna"}"#), Some(&chris)).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"name":"kindle","user":"anna"}"#)
        );
        let (_, body) = call(
            &s,
            "GET",
            &format!("/api/v1/pair/{}", p.poll_id),
            None,
            None,
        )
        .await;
        let token = serde_json::from_str::<PairApproved>(&body).unwrap().token;
        let (_, body) = call(&s, "GET", "/api/v1/me", None, Some(&token)).await;
        assert!(body.contains(r#""user":"anna""#), "{body}");
    }

    #[tokio::test]
    async fn pairing_is_limited_per_client() {
        let pair = |s: &Arc<AppState>, forwarded: &'static str| {
            let s = s.clone();
            async move {
                let req = Request::post("/api/v1/pair")
                    .header("content-type", "application/json")
                    .header("x-forwarded-for", forwarded)
                    .body(Body::from(r#"{"name":"d"}"#))
                    .unwrap();
                router(s).oneshot(req).await.unwrap().status()
            }
        };
        // Behind a proxy, the address the proxy added counts; a forged
        // earlier entry does not help.
        let mut proxied = AppState::new(Db::open_in_memory().unwrap(), None, 500).unwrap();
        proxied.behind_proxy = true;
        let s = Arc::new(proxied);
        for _ in 0..crate::pairing::MAX_PER_CLIENT {
            assert_eq!(pair(&s, "1.2.3.4").await, StatusCode::CREATED);
        }
        assert_eq!(
            pair(&s, "9.9.9.9, 1.2.3.4").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(pair(&s, "5.6.7.8").await, StatusCode::CREATED);

        // Not behind a proxy, the header is ignored: it would be trivial to
        // forge, so every request counts as the same (peer) client here.
        let s = Arc::new(AppState::new(Db::open_in_memory().unwrap(), None, 500).unwrap());
        for _ in 0..crate::pairing::MAX_PER_CLIENT {
            assert_eq!(pair(&s, "1.1.1.1").await, StatusCode::CREATED);
        }
        assert_eq!(pair(&s, "2.2.2.2").await, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn an_ipv6_slash_64_is_one_client() {
        let key = |s: &str| client_key(s.parse().unwrap());
        assert_eq!(key("203.0.113.7"), "203.0.113.7");
        assert_eq!(key("::ffff:203.0.113.7"), "203.0.113.7", "mapped IPv4");
        assert_eq!(key("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
        assert_eq!(key("2001:db8:1:2:bbbb::9"), key("2001:db8:1:2::1"));
        assert_ne!(key("2001:db8:1:3::1"), key("2001:db8:1:2::1"));
    }

    #[tokio::test]
    async fn pairing_is_limited_per_ipv6_prefix() {
        let pair = |s: &Arc<AppState>, ip: &str| {
            let s = s.clone();
            let peer: SocketAddr = format!("[{ip}]:5000").parse().unwrap();
            async move {
                let mut req = Request::post("/api/v1/pair")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"d"}"#))
                    .unwrap();
                req.extensions_mut().insert(ConnectInfo(peer));
                router(s).oneshot(req).await.unwrap().status()
            }
        };
        let s = Arc::new(AppState::new(Db::open_in_memory().unwrap(), None, 500).unwrap());
        for n in 0..crate::pairing::MAX_PER_CLIENT {
            assert_eq!(
                pair(&s, &format!("2001:db8:0:1::{n:x}")).await,
                StatusCode::CREATED
            );
        }
        assert_eq!(
            pair(&s, "2001:db8:0:1:ffff::1").await,
            StatusCode::TOO_MANY_REQUESTS,
            "another address in the same /64"
        );
        assert_eq!(pair(&s, "2001:db8:0:2::1").await, StatusCode::CREATED);

        // Behind a proxy, the forwarded address is grouped the same way;
        // one that isn't an address still counts as itself.
        let mut proxied = AppState::new(Db::open_in_memory().unwrap(), None, 500).unwrap();
        proxied.behind_proxy = true;
        let headers = |v: &'static str| {
            let mut h = axum::http::HeaderMap::new();
            h.insert("x-forwarded-for", v.parse().unwrap());
            h
        };
        assert_eq!(
            client_address(&proxied, &headers("9.9.9.9, 2001:db8::5"), None),
            "2001:db8::/64"
        );
        assert_eq!(
            client_address(&proxied, &headers("not-an-address"), None),
            "not-an-address"
        );
        assert_eq!(
            client_address(&proxied, &axum::http::HeaderMap::new(), None),
            "unknown"
        );
    }

    #[tokio::test]
    async fn changes_sync_a_second_client() {
        let (s, chris, anna) = household().await;
        let changes = async |query: &str, token: &String| {
            let uri = format!("/api/v1/changes{query}");
            let (status, body) = call(&s, "GET", &uri, None, Some(token)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            serde_json::from_str::<Changes>(&body).unwrap()
        };
        let start = changes("", &chris).await;
        assert!(start.items.is_empty());
        let (_, body) = call(&s, "GET", "/api/v1/items", None, Some(&chris)).await;
        let item = serde_json::from_str::<ItemPage>(&body).unwrap().items[0].id;

        let read = format!("/api/v1/items/{item}/read");
        let put = async |body: &str| {
            let (status, _) = call(&s, "PUT", &read, Some(body), Some(&chris)).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        };
        put(r#"{"value":true}"#).await;
        // Made before that, sent after.
        put(r#"{"value":false,"at":5}"#).await;
        let since = format!("?since={}&limit=10", start.next);
        let news = changes(&since, &chris).await;
        assert_eq!(news.items.len(), 1);
        assert!(news.items[0].read && news.items[0].id == item);
        assert!(changes(&since, &anna).await.items.is_empty());

        // A clock running ahead doesn't hold off later changes.
        put(r#"{"value":true,"at":99999999999}"#).await;
        put(r#"{"value":false}"#).await;
        let news = changes(&format!("?since={}", news.next), &chris).await;
        assert!(!news.items[0].read);

        let uri = "/api/v1/changes?since=nonsense";
        let (status, body) = call(&s, "GET", uri, None, Some(&chris)).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::BAD_REQUEST, r#"{"error":"invalid since"}"#)
        );
    }

    #[tokio::test]
    async fn devices_are_listed_and_signed_out() {
        let (s, chris, anna) = household().await;
        let names = async |token: &String| {
            let (status, body) = call(&s, "GET", "/api/v1/devices", None, Some(token)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let devices: Vec<Device> = serde_json::from_str(&body).unwrap();
            devices.into_iter().map(|d| d.name).collect::<Vec<_>>()
        };
        assert_eq!(names(&anna).await, ["phone"], "her own");
        assert_eq!(names(&chris).await, ["phone", "laptop"], "an admin: all");

        // Someone else's device looks like no device.
        let revoke = async |name: &str, token: &String| {
            let uri = format!("/api/v1/devices/{name}");
            call(&s, "DELETE", &uri, None, Some(token)).await.0
        };
        assert_eq!(revoke("laptop", &anna).await, StatusCode::NOT_FOUND);
        assert_eq!(revoke("nothing", &chris).await, StatusCode::NOT_FOUND);
        assert_eq!(revoke("phone", &chris).await, StatusCode::NO_CONTENT);
        let (status, _) = call(&s, "GET", "/api/v1/devices", None, Some(&anna)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out");
        // Itself, too.
        assert_eq!(revoke("laptop", &chris).await, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn feeds_are_asked_for() {
        let site = Router::new()
            .route(
                "/",
                get(|| async {
                    r#"<link rel="alternate" type="application/rss+xml" href="/rss">"#
                }),
            )
            .route(
                "/rss",
                get(|| async { "<rss version=\"2.0\"><channel><title>S</title></channel></rss>" }),
            )
            .route("/empty/page", get(|| async { "nothing here" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, site).await });
        let (s, chris, anna) = household().await;
        let mut s = Arc::into_inner(s).unwrap();
        let ask = async |s: &Arc<AppState>, url: &str, token: &String| {
            let body = serde_json::json!({ "url": url }).to_string();
            call(s, "POST", "/api/v1/feed-requests", Some(&body), Some(token)).await
        };

        // A user can't have the server look around its own network.
        let private = Arc::new(s);
        let (status, _) = ask(&private, &format!("http://{addr}/"), &anna).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        s = Arc::into_inner(private).unwrap();
        s.links =
            fetch::Links::unrestricted(reqwest::Client::builder().no_proxy().build().unwrap());
        let s = Arc::new(s);

        let (status, body) = ask(&s, &format!(" http://{addr} "), &anna).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let request: FeedRequest = serde_json::from_str(&body).unwrap();
        assert_eq!(request.user, "anna");
        assert_eq!(request.url, format!("http://{addr}/"));
        assert_eq!(request.feeds.len(), 1);
        assert_eq!(request.feeds[0].url, format!("http://{addr}/rss"));
        // Asked again: the same one.
        let (_, again) = ask(&s, &format!("http://{addr}/"), &anna).await;
        assert_eq!(again, body);

        for (url, expected) in [
            ("", StatusCode::BAD_REQUEST),
            ("ftp://example.org/", StatusCode::BAD_REQUEST),
            (&format!("http://{addr}/empty/page"), StatusCode::CREATED),
            (&format!("http://{addr}/missing"), StatusCode::BAD_GATEWAY),
        ] {
            // The empty page has no links, but its site has one at `/rss`.
            assert_eq!(ask(&s, url, &chris).await.0, expected, "{url}");
        }

        let list = async |token: &String| {
            let (_, body) = call(&s, "GET", "/api/v1/feed-requests", None, Some(token)).await;
            let requests: Vec<FeedRequest> = serde_json::from_str(&body).unwrap();
            requests.into_iter().map(|r| r.user).collect::<Vec<_>>()
        };
        assert_eq!(list(&anna).await, ["anna"]);
        assert_eq!(list(&chris).await, ["anna", "chris"], "an admin: all");

        let delete = async |id: i64, token: &String| {
            let uri = format!("/api/v1/feed-requests/{id}");
            call(&s, "DELETE", &uri, None, Some(token)).await.0
        };
        assert_eq!(delete(request.id + 1, &anna).await, StatusCode::NOT_FOUND);
        assert_eq!(delete(request.id, &chris).await, StatusCode::NO_CONTENT);
        assert_eq!(list(&chris).await, ["chris"]);

        // One she follows, and one too many.
        s.db().break_with(&format!(
            "INSERT INTO sources (url) VALUES ('http://{addr}/rss');
             INSERT INTO subscriptions (user_id, feed_id, source)
             SELECT id, 's', 'http://{addr}/rss' FROM users WHERE name = 'anna';"
        ));
        let (status, _) = ask(&s, &format!("http://{addr}/rss"), &anna).await;
        assert_eq!(status, StatusCode::CONFLICT);
        s.db().break_with(
            "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20)
             INSERT INTO feed_requests (user_id, url, feeds, requested)
             SELECT u.id, i, '[]', 0 FROM n, users u WHERE u.name = 'chris';",
        );
        let (status, _) = ask(&s, &format!("http://{addr}/rss"), &chris).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn reads_addresses_as_typed() {
        let address = |typed: &str| web_address(typed);
        assert_eq!(
            address("example.org").as_deref(),
            Some("https://example.org/")
        );
        assert_eq!(
            address(" HTTP://Example.org/a b ").as_deref(),
            Some("http://example.org/a%20b")
        );
        for bad in ["", "file:///etc/passwd", "https://", "javascript:alert(1)"] {
            assert_eq!(address(bad), None, "{bad}");
        }
        assert_eq!(address(&"a".repeat(3000)), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn serves_artwork_resized() {
        let mut art = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(900, 900)
            .write_to(&mut art, image::ImageFormat::Png)
            .unwrap();
        let art = art.into_inner();
        let app = Router::new().route("/art.png", get(move || async move { art }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (s, _, anna) = household().await;
        let mut s = Arc::into_inner(s).unwrap();
        s.links =
            fetch::Links::unrestricted(reqwest::Client::builder().no_proxy().build().unwrap());
        s.cache_dir = std::env::temp_dir().join(format!("pressboxd-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&s.cache_dir);
        let s = Arc::new(s);
        let image = |path: &str| Some(format!("http://{addr}/{path}"));
        // The feed's, and an episode's that isn't there.
        s.write({
            let (feed, episode) = (image("art.png"), image("gone.png"));
            move |db| {
                let shared = "https://shared.example/";
                db.record_fetch(
                    shared,
                    1,
                    &crate::db::FetchResult {
                        image: feed,
                        ..Default::default()
                    },
                )?;
                let media = Some(pressbox_api::Media {
                    image: episode,
                    ..Default::default()
                });
                let item = NewItem {
                    guid: "e".into(),
                    title: "e".into(),
                    url: None,
                    author: None,
                    summary: None,
                    content: None,
                    published: Some(9),
                    media,
                };
                db.upsert_items(shared, 1, &[item])
            }
        })
        .await
        .unwrap();

        let (_, body) = call(&s, "GET", "/api/v1/feeds", None, Some(&anna)).await;
        let feeds: Vec<Feed> = serde_json::from_str(&body).unwrap();
        let feed = feeds[0].image_id.clone().unwrap();
        let (_, body) = call(&s, "GET", "/api/v1/items", None, Some(&anna)).await;
        let items: ItemPage = serde_json::from_str(&body).unwrap();
        let episode = items.items[0].media.as_ref().unwrap().image_id.clone();

        let get = async |uri: String, etag: Option<String>| {
            let mut req = Request::get(format!("/api/v1/images/{uri}"))
                .header(AUTHORIZATION, format!("Bearer {anna}"));
            if let Some(etag) = etag {
                req = req.header(IF_NONE_MATCH, etag);
            }
            let resp = router(s.clone())
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            let (parts, body) = resp.into_parts();
            (parts, body.collect().await.unwrap().to_bytes())
        };
        for (query, side) in [
            ("", 600),
            ("?size=200", 200),
            ("?size=64", 200),
            ("?size=9000", 600),
        ] {
            let (parts, body) = get(format!("{feed}{query}"), None).await;
            assert_eq!(parts.status, StatusCode::OK);
            assert_eq!(parts.headers[CONTENT_TYPE], "image/jpeg");
            assert_eq!(image::load_from_memory(&body).unwrap().width(), side);
            // Asking again with what it got: nothing to send.
            let etag = parts.headers[ETAG].to_str().unwrap().to_owned();
            let (parts, body) = get(format!("{feed}{query}"), Some(etag)).await;
            assert_eq!(parts.status, StatusCode::NOT_MODIFIED);
            assert!(body.is_empty());
        }
        let (parts, _) = get(episode.unwrap(), None).await;
        assert_eq!(parts.status, StatusCode::BAD_GATEWAY);
        for unknown in ["0123", "..%2F..%2Fetc%2Fpasswd"] {
            let (parts, _) = get(unknown.into(), None).await;
            assert_eq!(parts.status, StatusCode::NOT_FOUND);
        }
        std::fs::remove_dir_all(&s.cache_dir).unwrap();
    }

    #[tokio::test]
    async fn only_admins_list_pairings() {
        let (s, chris, anna) = household().await;
        let (_, body) = call(&s, "POST", "/api/v1/pair", Some(r#"{"name":"x"}"#), None).await;
        let p: PairStart = serde_json::from_str(&body).unwrap();
        let (status, body) = call(&s, "GET", "/api/v1/pairings", None, Some(&anna)).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":"only admins can list pairings; approve a device by its code"}"#
            )
        );
        let (status, body) = call(&s, "GET", "/api/v1/pairings", None, Some(&chris)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&p.code), "{body}");
        // Knowing the code is enough to approve it.
        let uri = format!("/api/v1/pairings/{}/approve", p.code);
        let (status, _) = call(&s, "POST", &uri, None, Some(&anna)).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn only_admins_deny_pairings() {
        let (s, chris, anna) = household().await;
        let (_, body) = call(&s, "POST", "/api/v1/pair", Some(r#"{"name":"x"}"#), None).await;
        let p: PairStart = serde_json::from_str(&body).unwrap();
        let uri = format!("/api/v1/pairings/{}", p.code);
        let (status, body) = call(&s, "DELETE", &uri, None, Some(&anna)).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":"only admins can deny pairings"}"#
            )
        );
        assert_eq!(s.pairings.count(now()), 1, "still waiting");
        let (status, _) = call(&s, "DELETE", &uri, None, Some(&chris)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(s.pairings.count(now()), 0);
    }

    #[tokio::test]
    async fn the_static_token_user_and_pairing_off() {
        let config = Config::parse(
            "token_user = \"anna\"\npairing = false\n[users.chris]\nadmin = true\n[users.anna]",
        )
        .unwrap();
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&config).unwrap();
        let mut state = AppState::new(db, Some("static".into()), 500).unwrap();
        state.token_user.clone_from(&config.token_user);
        state.pairing = config.pairing;
        let s = Arc::new(state);

        let (status, body) = call(&s, "GET", "/api/v1/me", None, Some("static")).await;
        assert_eq!(status, StatusCode::OK);
        let me: Me = serde_json::from_str(&body).unwrap();
        assert_eq!((me.user.as_str(), me.admin), ("anna", false));

        let (status, body) = call(&s, "POST", "/api/v1/pair", Some(r#"{"name":"x"}"#), None).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":"pairing is turned off on this server"}"#
            )
        );
        assert_eq!(s.pairings.count(now()), 0);
    }

    #[tokio::test]
    async fn a_device_can_revoke_its_own_token() {
        let (s, chris, anna) = household().await;
        let (status, _) = call(&s, "DELETE", "/api/v1/me", None, Some(&anna)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            call(&s, "GET", "/api/v1/me", None, Some(&anna)).await.0,
            StatusCode::UNAUTHORIZED,
            "revoked"
        );
        assert_eq!(
            call(&s, "GET", "/api/v1/me", None, Some(&chris)).await.0,
            StatusCode::OK,
            "other devices are untouched"
        );

        // The static token is not a device.
        let s = state();
        let (status, body) = call(&s, "DELETE", "/api/v1/me", None, T).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            call(&s, "GET", "/api/v1/me", None, T).await.0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn version_needs_no_token() {
        let s = Arc::new(AppState::new(Db::open_in_memory().unwrap(), None, 500).unwrap());
        let resp = router(s)
            .oneshot(Request::get("/api/v1/version").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Version = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.api, 1);
        assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
    }

    /// Serves chapters and transcripts, counting requests:
    /// `/chapters.json`, `/t.vtt`, `/bad.json` (not chapters) and 404s.
    async fn file_server() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let count = |hits: &Arc<AtomicUsize>, body: &'static str| {
            let hits = hits.clone();
            get(move || async move {
                hits.fetch_add(1, Ordering::SeqCst);
                // Long enough for requests made together to overlap.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                body
            })
        };
        let app = Router::new()
            .route(
                "/chapters.json",
                count(&hits, r#"{"chapters":[{"startTime":0,"title":"Intro"}]}"#),
            )
            .route(
                "/t.vtt",
                count(&hits, "WEBVTT\n\n00:00.000 --> 00:01.000\n<v Ann>Hi.\n"),
            )
            .route("/bad.json", count(&hits, "[]"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (addr, hits)
    }

    /// Items: 1 has media with chapters and a transcript on `addr`, 2 has
    /// none, 3 has media whose files are broken, 4 has media without any.
    fn podcast_state(addr: SocketAddr) -> Arc<AppState> {
        use pressbox_api::{Enclosure, Media, TranscriptFile};
        let mut db = Db::open_in_memory().unwrap();
        db.sync(&Config::parse("[feeds.p]\nurl = \"https://p.example/\"").unwrap())
            .unwrap();
        let media = |chapters: &str, transcript: &str| Media {
            enclosures: vec![Enclosure {
                url: "https://p.example/1.mp3".into(),
                mime: Some("audio/mpeg".into()),
                ..Enclosure::default()
            }],
            chapters: Some(format!("http://{addr}/{chapters}")),
            transcripts: vec![TranscriptFile {
                url: format!("http://{addr}/{transcript}"),
                mime: "text/vtt".into(),
                ..TranscriptFile::default()
            }],
            ..Media::default()
        };
        let item = |guid: &str, media| NewItem {
            guid: guid.into(),
            title: guid.into(),
            url: None,
            author: None,
            summary: None,
            content: None,
            published: Some(guid.parse().unwrap()),
            media,
        };
        let bare = Media {
            enclosures: media("", "").enclosures,
            ..Media::default()
        };
        db.upsert_items(
            "https://p.example/",
            0,
            &[
                item("1", Some(media("chapters.json", "t.vtt"))),
                item("2", None),
                item("3", Some(media("missing", "bad.json"))),
                item("4", Some(bare)),
            ],
        )
        .unwrap();
        let mut state = AppState::new(db, T.map(str::to_owned), 500).unwrap();
        state.http = reqwest::Client::builder().no_proxy().build().unwrap();
        state.links = fetch::Links::unrestricted(state.http.clone());
        Arc::new(state)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn podcast_items_have_media_and_positions() {
        let (addr, _) = file_server().await;
        let s = podcast_state(addr);
        let list = |query: &'static str| {
            let s = s.clone();
            async move {
                let (_, body) = call(&s, "GET", &format!("/api/v1/items?{query}"), None, T).await;
                let page: ItemPage = serde_json::from_str(&body).unwrap();
                page.items
                    .iter()
                    .map(|i| i.title.clone())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(list("media=true").await, ["4", "3", "1"]);
        assert_eq!(list("media=false").await, ["2"]);

        let (_, body) = call(&s, "GET", "/api/v1/items/1", None, T).await;
        let item: Item = serde_json::from_str(&body).unwrap();
        assert_eq!(
            item.media.unwrap().enclosures[0].url,
            "https://p.example/1.mp3"
        );
        assert!(!body.contains("position"), "0 is left out: {body}");

        let (status, _) = call(
            &s,
            "PUT",
            "/api/v1/items/1/position",
            Some(r#"{"position":95}"#),
            T,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, body) = call(&s, "GET", "/api/v1/items/1", None, T).await;
        assert_eq!(serde_json::from_str::<Item>(&body).unwrap().position, 95);
        assert_eq!(list("in_progress=true").await, ["1"]);
        assert_eq!(list("in_progress=false").await, ["4", "3", "2"]);

        // Finished: read, so no longer in progress whatever the position.
        call(
            &s,
            "PUT",
            "/api/v1/items/1/read",
            Some(r#"{"value":true}"#),
            T,
        )
        .await;
        assert!(list("in_progress=true").await.is_empty());
        assert_eq!(list("in_progress=false").await.len(), 4);

        let (status, _) = call(
            &s,
            "PUT",
            "/api/v1/items/99/position",
            Some(r#"{"position":1}"#),
            T,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_queue_keeps_episodes_in_order() {
        use pressbox_api::Queue;
        let (addr, _) = file_server().await;
        let s = podcast_state(addr);
        let queue = |method: &'static str, body: Option<&'static str>| {
            let s = s.clone();
            async move {
                let (status, body) = call(&s, method, "/api/v1/queue", body, T).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                serde_json::from_str::<Queue>(&body)
                    .unwrap()
                    .items
                    .iter()
                    .map(|i| i.title.clone())
                    .collect::<Vec<_>>()
            }
        };
        assert!(queue("GET", None).await.is_empty());

        // In the order sent; 2 has no media, 99 doesn't exist, and the
        // second 4 is a repeat: all left out.
        assert_eq!(
            queue("PUT", Some(r#"{"ids":[4,2,1,99,4,3]}"#)).await,
            ["4", "1", "3"]
        );
        assert_eq!(queue("GET", None).await, ["4", "1", "3"]);
        // Reordering and removing are sending the list wanted.
        assert_eq!(queue("PUT", Some(r#"{"ids":[3,4]}"#)).await, ["3", "4"]);

        // Finishing an episode (marking it read) takes it out.
        call(
            &s,
            "PUT",
            "/api/v1/items/3/read",
            Some(r#"{"value":true}"#),
            T,
        )
        .await;
        assert_eq!(queue("GET", None).await, ["4"]);

        let too_many = format!(r#"{{"ids":[{}]}}"#, vec!["1"; MAX_QUEUE + 1].join(","));
        let (status, _) = call(&s, "PUT", "/api/v1/queue", Some(&too_many), T).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(queue("GET", None).await, ["4"], "unchanged");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chapters_and_transcripts_are_read_and_kept() {
        use pressbox_api::{Chapters, Transcript};
        use std::sync::atomic::Ordering;
        let (addr, hits) = file_server().await;
        let s = podcast_state(addr);

        for _ in 0..2 {
            let (status, body) = call(&s, "GET", "/api/v1/items/1/chapters", None, T).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let ch: Chapters = serde_json::from_str(&body).unwrap();
            assert_eq!(ch.chapters[0].title.as_deref(), Some("Intro"));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "fetched once, then kept");
        let (status, body) = call(&s, "GET", "/api/v1/items/1/transcript", None, T).await;
        assert_eq!(status, StatusCode::OK);
        let t: Transcript = serde_json::from_str(&body).unwrap();
        assert_eq!(t.segments[0].speaker.as_deref(), Some("Ann"));

        // An old copy is fetched again.
        s.db().break_with("UPDATE media_files SET fetched = 0");
        call(&s, "GET", "/api/v1/items/1/chapters", None, T).await;
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        for (uri, status) in [
            ("/api/v1/items/2/chapters", StatusCode::NOT_FOUND),
            ("/api/v1/items/2/transcript", StatusCode::NOT_FOUND),
            ("/api/v1/items/4/chapters", StatusCode::NOT_FOUND),
            ("/api/v1/items/4/transcript", StatusCode::NOT_FOUND),
            ("/api/v1/items/99/chapters", StatusCode::NOT_FOUND),
            ("/api/v1/items/99/transcript", StatusCode::NOT_FOUND),
            ("/api/v1/items/3/chapters", StatusCode::BAD_GATEWAY),
            ("/api/v1/items/3/transcript", StatusCode::OK),
        ] {
            assert_eq!(call(&s, "GET", uri, None, T).await.0, status, "{uri}");
        }

        // A file that can't be kept is still served.
        s.db().break_with(
            "CREATE TRIGGER full BEFORE INSERT ON media_files
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        );
        let (status, _) = call(&s, "GET", "/api/v1/items/1/transcript", None, T).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_media_files_are_not_fetched_again_at_once() {
        use std::sync::atomic::Ordering;
        let (addr, hits) = file_server().await;
        let s = podcast_state(addr);
        // Item 3's chapters: a file that is there but isn't chapters.
        s.db()
            .break_with("UPDATE items SET media = replace(media, '/missing', '/bad.json')");
        for _ in 0..3 {
            let (status, _) = call(&s, "GET", "/api/v1/items/3/chapters", None, T).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "tried once");

        // Once the failure is old enough, it is tried again.
        for at in s.media_failures.lock().unwrap().values_mut() {
            *at -= crate::MEDIA_FILE_RETRY;
        }
        call(&s, "GET", "/api/v1/items/3/chapters", None, T).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // A file that can't be fetched at all is remembered too.
        s.db()
            .break_with("UPDATE items SET media = replace(media, '/bad.json', '/missing')");
        for _ in 0..2 {
            let (status, body) = call(&s, "GET", "/api/v1/items/3/chapters", None, T).await;
            assert_eq!(
                (status, body.as_str()),
                (
                    StatusCode::BAD_GATEWAY,
                    r#"{"error":"could not fetch the file"}"#
                )
            );
        }
        assert_eq!(s.media_failures.lock().unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_made_together_share_one_fetch() {
        use std::sync::atomic::Ordering;
        let (addr, hits) = file_server().await;
        let s = podcast_state(addr);
        s.db()
            .break_with("UPDATE items SET media = replace(media, '/missing', '/bad.json')");
        let together = |uri: &'static str| {
            futures::future::join_all((0..5).map(|_| call(&s, "GET", uri, None, T)))
        };
        for (status, body) in together("/api/v1/items/1/chapters").await {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.contains("Intro"), "{body}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // Waiting for a file that turns out broken doesn't fetch it again.
        for (status, _) in together("/api/v1/items/3/chapters").await {
            assert_eq!(status, StatusCode::BAD_GATEWAY);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // A request that gives up while fetching leaves it to the next.
        let uri = "/api/v1/items/1/transcript";
        let soon = std::time::Duration::from_millis(20);
        let gave_up = tokio::time::timeout(soon, call(&s, "GET", uri, None, T));
        assert!(gave_up.await.is_err());
        assert_eq!(call(&s, "GET", uri, None, T).await.0, StatusCode::OK);

        // Only the files being fetched have a lock.
        let _lock = s.media_fetch("https://p.example/other");
        assert_eq!(s.media_fetches.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unreadable_media_files_are_502() {
        let (addr, _) = file_server().await;
        let s = podcast_state(addr);
        // The transcript of item 3 is "[]" served as WebVTT, which reads as
        // no cues at all; as JSON it is unreadable.
        s.db()
            .break_with("UPDATE items SET media = replace(media, 'text/vtt', 'application/json')");
        let (status, body) = call(&s, "GET", "/api/v1/items/3/transcript", None, T).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":"could not read the file"}"#
            )
        );
    }
}
