// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: AGPL-3.0-only

//! Feed and episode artwork, fetched once and kept at the sizes clients show.
//!
//! Podcasts often have artwork of 3000 pixels and several megabytes, and a
//! client showing a page of tiles would fetch all of it, each client from every
//! podcast's host. Instead they ask for `GET /api/v1/images/{id}`. An id stands
//! for a URL some feed gave, so nobody can have pressboxd fetch anything else.
//! Files are in the cache directory: they can be had again, so they are not in
//! the database or its backups.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, imageops::FilterType};

use crate::{AppState, fetch};

/// The sizes kept: the longest side, in pixels.
pub const SIZES: [u32; 2] = [200, 600];
/// The largest artwork fetched.
const MAX_FILE: usize = 15 * 1024 * 1024;
/// The longest side read. A small file can unpack to an enormous image.
const MAX_SIDE: u32 = 8000;
/// The most memory for unpacking one.
const MAX_MEMORY: u64 = 256 * 1024 * 1024;
/// Artwork is fetched again when it is older than this.
const FRESH: Duration = Duration::from_secs(30 * 86_400);
/// Files fetched longer ago than this are deleted. Being asked for renews one
/// well before.
const KEPT: Duration = Duration::from_secs(60 * 86_400);

/// The id of the artwork at `url`.
pub fn id(url: &str) -> String {
    let mut id = crate::parse::hash_fields(&[Some(url)]);
    id.truncate(32);
    id
}

/// A digest of a file, to tell whether a client's copy is current.
pub fn digest(body: &[u8]) -> String {
    use sha2::Digest;
    crate::parse::hex(&sha2::Sha256::digest(body))
}

/// A file ready to send.
pub struct Artwork {
    pub body: Vec<u8>,
    pub mime: &'static str,
}

/// Opaque artwork is kept as JPEG, and the rest as PNG.
const KINDS: [(&str, &str); 2] = [("jpg", "image/jpeg"), ("png", "image/png")];

/// The artwork `id` at `size`, from the cache or else from its `url`. `None` if
/// it can't be had, or isn't an image pressbox can read.
pub async fn artwork(
    state: &Arc<AppState>,
    id: &str,
    url: String,
    size: u32,
) -> Result<Option<Artwork>> {
    let dir = state.cache_dir.join("images");
    let name = format!("{id}-{size}");
    let kept = read(&dir, &name).await;
    if let Some((artwork, true)) = kept {
        return Ok(Some(artwork));
    }
    let old = kept.map(|(artwork, _)| artwork);
    // One request fetches it, as with chapters and transcripts.
    let lock = state.media_fetch(&url);
    let _fetching = lock.lock().await;
    if let Some((artwork, true)) = read(&dir, &name).await {
        return Ok(Some(artwork));
    }
    if state.failed_lately(&url) {
        return Ok(old);
    }
    if let Err(e) = fetch_artwork(state, &dir, id, &url).await {
        tracing::info!(url, "fetching artwork: {e:#}");
        state.record_failure(url);
        return Ok(old);
    }
    Ok(read(&dir, &name).await.map(|(artwork, _)| artwork).or(old))
}

/// A kept file, and whether it is fresh.
async fn read(dir: &Path, name: &str) -> Option<(Artwork, bool)> {
    for (extension, mime) in KINDS {
        let path = dir.join(format!("{name}.{extension}"));
        let read = tokio::task::spawn_blocking(move || {
            let fetched = path.metadata()?.modified()?;
            std::io::Result::Ok((std::fs::read(&path)?, age(fetched) < FRESH))
        });
        if let Ok(Ok((body, fresh))) = read.await {
            return Some((Artwork { body, mime }, fresh));
        }
    }
    None
}

/// How long ago `at` was; a time in the future is now.
fn age(at: SystemTime) -> Duration {
    at.elapsed().unwrap_or_default()
}

async fn fetch_artwork(state: &Arc<AppState>, dir: &Path, id: &str, url: &str) -> Result<()> {
    let body = fetch::download(&state.links, url, MAX_FILE)
        .await
        .map_err(anyhow::Error::msg)?;
    // Resizing is work for a whole core and a lot of memory, so few at a time.
    let _slot = state.artwork_slots.acquire().await?;
    let (dir, id) = (dir.to_owned(), id.to_owned());
    tokio::task::spawn_blocking(move || store(&dir, &id, &body)).await?
}

/// Writes every size of an image to `dir`.
fn store(dir: &Path, id: &str, body: &[u8]) -> Result<()> {
    let image = decode(body)?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    for size in SIZES {
        let (extension, body) = encode(&fit(&image, size))?;
        // Moved into place, so nobody reads half a file.
        let partial = dir.join(format!("{id}-{size}.partial"));
        std::fs::write(&partial, body).with_context(|| format!("writing {}", partial.display()))?;
        std::fs::rename(&partial, dir.join(format!("{id}-{size}.{extension}")))?;
        // It may have been the other kind before.
        for (other, _) in KINDS.iter().filter(|(e, _)| *e != extension) {
            let _ = std::fs::remove_file(dir.join(format!("{id}-{size}.{other}")));
        }
    }
    Ok(())
}

/// Reads an image: GIF, JPEG, PNG or WebP, whatever its server called it.
fn decode(body: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(body)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_MEMORY);
    reader.limits(limits);
    Ok(reader.decode()?)
}

/// `image` with its longest side at most `size`. Smaller ones stay as they are.
fn fit(image: &DynamicImage, size: u32) -> DynamicImage {
    if image.width().max(image.height()) <= size {
        image.clone()
    } else {
        image.resize(size, size, FilterType::CatmullRom)
    }
}

fn encode(image: &DynamicImage) -> Result<(&'static str, Vec<u8>)> {
    let transparent =
        image.color().has_alpha() && image.to_rgba8().pixels().any(|p| p.0[3] != u8::MAX);
    let mut body = Cursor::new(Vec::new());
    if transparent {
        DynamicImage::from(image.to_rgba8()).write_to(&mut body, ImageFormat::Png)?;
        return Ok(("png", body.into_inner()));
    }
    let jpeg = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut body, 85);
    image.to_rgb8().write_with_encoder(jpeg)?;
    Ok(("jpg", body.into_inner()))
}

/// Deletes files nobody has asked for in a long time, once a day.
pub async fn tidy(cache_dir: PathBuf) {
    let dir = cache_dir.join("images");
    loop {
        let dir = dir.clone();
        let tidied = tokio::task::spawn_blocking(move || remove_old(&dir)).await;
        if let Ok(n @ 1..) = tidied {
            tracing::info!("removed {n} old artwork files from the cache");
        }
        tokio::time::sleep(Duration::from_secs(86_400)).await;
    }
}

/// Deletes the files in `dir` older than [`KEPT`], and says how many.
fn remove_old(dir: &Path) -> usize {
    let Ok(files) = std::fs::read_dir(dir) else {
        return 0; // Nothing cached yet.
    };
    files
        .filter_map(|f| f.ok().map(|f| f.path()))
        .filter(|path| {
            path.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| age(at) > KEPT)
                && std::fs::remove_file(path).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    use super::*;

    fn png(image: impl Into<DynamicImage>) -> Vec<u8> {
        let mut body = Cursor::new(Vec::new());
        image.into().write_to(&mut body, ImageFormat::Png).unwrap();
        body.into_inner()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pressboxd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn keeps_each_size() {
        let dir = temp_dir("artwork-sizes");
        let side = |file: &str| {
            let image = image::open(dir.join(file)).unwrap();
            (image.width(), image.height())
        };
        let wide = png(RgbImage::from_pixel(1200, 800, Rgb([200, 30, 30])));
        store(&dir, "wide", &wide).unwrap();
        assert_eq!(side("wide-200.jpg"), (200, 133));
        assert_eq!(side("wide-600.jpg"), (600, 400));

        // Never made larger, and transparency is kept where there is some.
        let logo = png(RgbaImage::from_pixel(300, 300, Rgba([1, 2, 3, 0])));
        store(&dir, "logo", &logo).unwrap();
        assert_eq!(side("logo-200.png"), (200, 200));
        assert_eq!(side("logo-600.png"), (300, 300));

        // Replaced by one without any: one file for each size.
        let opaque = png(RgbaImage::from_pixel(300, 300, Rgba([1, 2, 3, 255])));
        store(&dir, "logo", &opaque).unwrap();
        assert!(dir.join("logo-600.jpg").exists() && !dir.join("logo-600.png").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_what_it_cant_or_shouldnt_read() {
        assert!(decode(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_err());
        assert!(decode(b"").is_err());
        let enormous = png(RgbImage::new(MAX_SIDE + 1, 1));
        assert!(decode(&enormous).is_err());
    }

    #[test]
    fn forgets_old_files() {
        let dir = temp_dir("artwork-old");
        assert_eq!(remove_old(&dir), 0);
        store(&dir, "a", &png(RgbImage::new(2, 2))).unwrap();
        let old = std::fs::File::options()
            .write(true)
            .open(dir.join("a-200.jpg"))
            .unwrap();
        old.set_modified(SystemTime::now() - KEPT - Duration::from_secs(60))
            .unwrap();
        assert_eq!(remove_old(&dir), 1);
        assert!(dir.join("a-600.jpg").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetches_once_and_renews() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Router, http::StatusCode, routing::get};

        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let app = Router::new().route(
            "/art",
            get(move || async move {
                // The first time only.
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(png(RgbImage::new(700, 700)))
                } else {
                    Err(StatusCode::NOT_FOUND)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let db = crate::db::Db::open_in_memory().unwrap();
        let mut state = AppState::new(db, None, 100).unwrap();
        state.links =
            fetch::Links::unrestricted(reqwest::Client::builder().no_proxy().build().unwrap());
        state.cache_dir = temp_dir("artwork-fetch");
        let state = Arc::new(state);
        let url = format!("http://{addr}/art");
        let get = |size| artwork(&state, "x", url.clone(), size);

        // Asked for at once, in both sizes: one fetch.
        let (small, large) = tokio::join!(get(200), get(600));
        assert_eq!(small.unwrap().unwrap().mime, "image/jpeg");
        let large = large.unwrap().unwrap().body;
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Grown old, it is fetched again; the old one will do if that fails,
        // and it isn't tried again at once.
        let path = state.cache_dir.join("images/x-600.jpg");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - FRESH).unwrap();
        for _ in 0..2 {
            assert_eq!(get(600).await.unwrap().unwrap().body, large);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        // Never had, and failing.
        let other = artwork(&state, "y", format!("http://{addr}/none"), 200).await;
        assert!(other.unwrap().is_none());

        let tidying =
            tokio::time::timeout(Duration::from_millis(100), tidy(state.cache_dir.clone()));
        assert!(tidying.await.is_err(), "it goes on every day");
        std::fs::remove_dir_all(&state.cache_dir).unwrap();
    }
}
