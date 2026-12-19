// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! Feeds' and episodes' artwork, from the server: pictures for the window, and
//! a file for the system's media controls.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use iced::widget::image::Handle;

use crate::api::Client;

/// Pictures fetched at once.
const AT_ONCE: usize = 4;
/// Pictures kept (200 pixels square, about 160 KB each).
const KEPT: usize = 300;
/// What the files for media controls are called, before the picture's id.
const COVER: &str = "cover-";

/// The pictures fetched so far, by id.
#[derive(Default)]
pub struct Artwork {
    /// `None` for one that couldn't be fetched.
    pictures: HashMap<String, Option<Handle>>,
    fetching: HashSet<String>,
}

impl Artwork {
    pub fn get(&self, id: &str) -> Option<&Handle> {
        self.pictures.get(id)?.as_ref()
    }

    /// Which to fetch now of the ones `shown`. The rest wait for their turn:
    /// this is asked again as each arrives.
    pub fn want(&mut self, shown: Vec<String>) -> Vec<String> {
        if self.pictures.len() > KEPT {
            self.pictures.retain(|id, _| shown.contains(id));
        }
        let mut now = Vec::new();
        for id in shown {
            if self.fetching.len() >= AT_ONCE {
                break;
            }
            if !self.pictures.contains_key(&id) && self.fetching.insert(id.clone()) {
                now.push(id);
            }
        }
        now
    }

    pub fn loaded(&mut self, id: String, picture: Option<Handle>) {
        self.fetching.remove(&id);
        self.pictures.insert(id, picture);
    }
}

/// Fetches and decodes a picture.
pub async fn load(client: Client, id: String) -> Option<Handle> {
    let file = client.image(id, 200).await.ok()?;
    tokio::task::spawn_blocking(move || {
        let picture = image::load_from_memory(&file).ok()?.into_rgba8();
        let (width, height) = picture.dimensions();
        Some(Handle::from_rgba(width, height, picture.into_raw()))
    })
    .await
    .ok()?
}

/// Where [`cover`] keeps its file.
pub fn covers() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("pressbox"))
}

/// A URL for an episode's artwork, for the system's media controls, which
/// can't ask the server themselves: a file in `dir`, or the `original` if the
/// server hasn't got it.
pub async fn cover(
    client: Client,
    id: String,
    original: Option<String>,
    dir: Option<PathBuf>,
) -> Option<String> {
    let saved = async {
        let id = Some(id).filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric()))?;
        save(client, &id, &dir?).await
    };
    saved.await.or(original)
}

async fn save(client: Client, id: &str, dir: &Path) -> Option<String> {
    let path = dir.join(format!("{COVER}{id}"));
    if !path.exists() {
        let file = client.image(id.to_owned(), 600).await.ok()?;
        tokio::fs::create_dir_all(dir).await.ok()?;
        // Only the one playing is of use.
        let mut old = tokio::fs::read_dir(dir).await.ok()?;
        while let Ok(Some(entry)) = old.next_entry().await {
            if entry.file_name().to_string_lossy().starts_with(COVER) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
        tokio::fs::write(&path, file).await.ok()?;
    }
    url::Url::from_file_path(path).ok().map(String::from)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use super::*;

    /// A server that sends `body` to everyone, or fails without one.
    fn server(body: Option<Vec<u8>>) -> Client {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let status = if body.is_some() { 200 } else { 502 };
                let body = body.as_deref().unwrap_or_default();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = reader
                    .get_mut()
                    .write_all(&[head.as_bytes(), body].concat());
            }
        });
        Client::new(&base, Some("t".into())).unwrap()
    }

    fn png() -> Vec<u8> {
        let mut file = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(3, 2)
            .write_to(&mut file, image::ImageFormat::Png)
            .unwrap();
        file.into_inner()
    }

    #[tokio::test]
    async fn loads_pictures() {
        let picture = load(server(Some(png())), "ab".into()).await;
        assert!(matches!(
            picture,
            Some(Handle::Rgba {
                width: 3,
                height: 2,
                ..
            })
        ));
        assert!(
            load(server(Some(b"no".to_vec())), "ab".into())
                .await
                .is_none()
        );
        assert!(load(server(None), "ab".into()).await.is_none());
    }

    #[test]
    fn fetches_a_few_at_a_time() {
        let mut artwork = Artwork::default();
        let ids = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(artwork.want(ids(9)), ["0", "1", "2", "3"]);
        assert!(artwork.want(ids(9)).is_empty());
        artwork.loaded("1".into(), Some(Handle::from_rgba(1, 1, vec![0; 4])));
        assert_eq!(artwork.want(ids(9)), ["4"]);
        assert!(artwork.get("1").is_some() && artwork.get("0").is_none());
        for id in ids(KEPT + 5) {
            artwork.loaded(id, None);
        }
        assert!(
            artwork.want(ids(3)).is_empty(),
            "failed ones aren't retried"
        );
        assert_eq!(artwork.pictures.len(), 3, "only what shows is kept");
    }

    #[tokio::test]
    async fn covers_are_files_or_the_original() {
        let dir = std::env::temp_dir().join(format!("pressbox-covers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let original = Some("https://a.example/art.jpg".to_owned());
        let get = |client: Client, id: &str| {
            cover(client, id.into(), original.clone(), Some(dir.clone()))
        };
        let client = server(Some(png()));
        for id in ["aa", "bb", "bb"] {
            let url = get(client.clone(), id).await.unwrap();
            let path = url::Url::parse(&url).unwrap().to_file_path().unwrap();
            assert_eq!(std::fs::read(path).unwrap(), png());
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "only the last");
        assert_eq!(get(server(None), "cc").await, original);
        assert_eq!(get(client.clone(), "../cc").await, original);
        assert_eq!(cover(client, "aa".into(), None, None).await, None);
        std::fs::remove_dir_all(dir).unwrap();
        let _ = covers();
    }
}
