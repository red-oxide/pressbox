// SPDX-FileCopyrightText: 2026 Chris Palmer <chris@red-oxide.org>
// SPDX-License-Identifier: GPL-3.0-only

//! Bringing a client's lists up to date with what `GET /api/v1/changes` says.

use crate::{Changes, Item};

impl Changes {
    /// Whether feeds' unread counts may differ from before: an item is new,
    /// gone, or was read or unread. `known` are the items the client has, as
    /// they were. (Its own changes come back to it too, and then nothing
    /// differs.)
    pub fn counts_changed<'a>(&self, known: impl Iterator<Item = &'a Item> + Clone) -> bool {
        !self.removed.is_empty()
            || self.items.iter().any(|new| {
                known
                    .clone()
                    .find(|i| i.id == new.id)
                    .is_none_or(|i| i.read != new.read)
            })
    }

    /// Updates a list, which is newest first. Items it has stay where they
    /// are, even when they no longer belong (one read elsewhere, in a list of
    /// unread items), so nothing moves under the user until they reload. New
    /// ones that belong are put in their place, unless that is on a page that
    /// isn't loaded yet (`whole` is false).
    pub fn apply(&self, list: &mut Vec<Item>, whole: bool, belongs: impl Fn(&Item) -> bool) {
        list.retain(|i| !self.removed.contains(&i.id));
        for new in &self.items {
            if self.removed.contains(&new.id) {
                continue;
            }
            if let Some(old) = list.iter_mut().find(|i| i.id == new.id) {
                new.update(old);
                continue;
            }
            if !belongs(new) {
                continue;
            }
            let key = |i: &Item| (i.published, i.id);
            let at = list.partition_point(|i| key(i) > key(new));
            if at < list.len() || whole {
                list.insert(at, new.clone());
            }
        }
    }

    /// Updates Up Next. `None` if it has an episode that is neither in these
    /// changes nor in `known`, so it has to be fetched.
    pub fn apply_queue<'a>(
        &self,
        queue: &[Item],
        known: impl Iterator<Item = &'a Item> + Clone,
    ) -> Option<Vec<Item>> {
        let mut updated = queue.to_vec();
        self.apply(&mut updated, false, |_| false);
        let Some(ids) = &self.queue else {
            return Some(updated);
        };
        ids.iter()
            .map(|id| {
                let here = self.items.iter().chain(&updated).find(|i| i.id == *id);
                here.or_else(|| known.clone().find(|i| i.id == *id))
                    .cloned()
            })
            .collect()
    }
}

impl Item {
    /// Makes `old` this item as it is now, keeping its full text, which lists
    /// and changes leave out.
    pub fn update(&self, old: &mut Self) {
        let content = old.content.take();
        *old = self.clone();
        old.content = old.content.take().or(content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, read: bool) -> Item {
        Item {
            id,
            feed_id: "a".into(),
            title: format!("item {id}"),
            url: None,
            author: None,
            summary: None,
            content: None,
            published: id * 10,
            read,
            starred: false,
            media: None,
            position: 0,
        }
    }

    fn ids(items: &[Item]) -> Vec<i64> {
        items.iter().map(|i| i.id).collect()
    }

    #[test]
    fn lists_keep_their_order() {
        let mut list = vec![item(7, false), item(5, false), item(3, false)];
        list[1].content = Some("text".into());
        let changes = Changes {
            items: vec![
                item(8, false),
                item(6, false),
                item(5, true),
                item(4, true),
                item(1, false),
            ],
            removed: vec![3, 99],
            ..Changes::default()
        };
        assert!(changes.counts_changed(list.iter()));
        let mut part = list.clone();
        changes.apply(&mut part, false, |i| !i.read);
        assert_eq!(ids(&part), [8, 7, 6, 5], "1 is on a later page");
        assert!(part[3].read, "read elsewhere, but stays");
        assert_eq!(part[3].content.as_deref(), Some("text"));
        changes.apply(&mut list, true, |i| !i.read);
        assert_eq!(ids(&list), [8, 7, 6, 5, 1]);

        // What the client did itself comes back, and changes nothing.
        let echo = Changes {
            items: vec![item(5, true)],
            ..Changes::default()
        };
        assert!(!echo.counts_changed(list.iter()));
    }

    #[test]
    fn up_next_follows() {
        let queue = [item(1, false), item(2, false)];
        let list = [item(3, false)];
        let mut moved = item(2, false);
        moved.position = 60;
        let mut changes = Changes {
            items: vec![moved],
            ..Changes::default()
        };
        let same = changes.apply_queue(&queue, list.iter()).unwrap();
        assert_eq!((ids(&same), same[1].position), (vec![1, 2], 60));
        changes.queue = Some(vec![3, 2]);
        let new = changes.apply_queue(&queue, list.iter()).unwrap();
        assert_eq!((ids(&new), new[1].position), (vec![3, 2], 60));
        changes.queue = Some(vec![4]);
        assert_eq!(changes.apply_queue(&queue, list.iter()), None);
    }
}
