//! Web Storage. HTML #the-storage-interface and #broadcast, Storage
//! #storage-keys and #registered-storage-endpoints (local snapshots
//! c4aab9ee4477 and 115691c51583). Recipients belong to the same storage
//! profile as the maps. Registration, mutation and queuing share one lock,
//! so changes from concurrent tabs cannot overtake one another. A listener
//! only posts to a page inbox. No script runs under the map lock.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, Weak};

use crate::site_storage::{ORIGIN_QUOTA, PROFILE_QUOTA};

pub type WebStorage = Arc<Mutex<StorageMaps>>;
type Maps = HashMap<String, HashMap<String, String>>;
type Queue = Arc<dyn Fn(u64, Arc<Change>) + Send + Sync>;

#[derive(Debug)]
pub(crate) struct Change {
    pub session: bool,
    pub key: Option<String>,
    pub old: Option<String>,
    pub new: Option<String>,
    pub url: String,
}

pub(crate) struct Writer {
    pub id: u64,
    pub url: String,
}

#[derive(Default)]
pub struct StorageMaps {
    entries: Maps,
    usage: Option<Usage>,
    next: u64,
    recipients: HashMap<String, HashMap<u64, Queue>>,
}

impl std::fmt::Debug for StorageMaps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageMaps")
            .field("buckets", &self.entries.len())
            .finish_non_exhaustive()
    }
}

// The non-Web-Storage users of the shared profile (session cloning,
// bookmark restore, IDB, caches) access the maps directly. Conservatively
// invalidate the counters for a bulk change. Never replace subscriptions.
impl Deref for StorageMaps {
    type Target = Maps;
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}
impl DerefMut for StorageMaps {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.usage = None;
        &mut self.entries
    }
}

#[derive(Default)]
struct Usage {
    buckets: HashMap<String, usize>,
    local_total: usize,
}

fn bytes(s: &str) -> usize {
    if s.is_ascii() {
        2 * s.len()
    } else {
        2 * s.encode_utf16().count()
    }
}

impl Usage {
    fn from_entries(entries: &Maps) -> Self {
        let mut usage = Self::default();
        for (name, bucket) in entries {
            if !name.starts_with("local:") && !name.starts_with("session:") {
                continue;
            }
            let size = bucket.iter().map(|(k, v)| bytes(k) + bytes(v)).sum();
            usage.change_size(name, 0, size);
        }
        usage
    }

    fn change_size(&mut self, name: &str, old: usize, new: usize) {
        if old == new {
            return;
        }
        if name.starts_with("local:") {
            self.local_total = self.local_total - old + new;
        }
        let size = self.buckets.get(name).copied().unwrap_or_default() - old + new;
        if size == 0 {
            self.buckets.remove(name);
        } else if let Some(entry) = self.buckets.get_mut(name) {
            *entry = size;
        } else {
            self.buckets.insert(name.to_owned(), size);
        }
    }
}

pub(crate) struct Subscription {
    storage: Weak<Mutex<StorageMaps>>,
    pub id: u64,
    buckets: Vec<String>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let Some(storage) = self.storage.upgrade() else {
            return;
        };
        let mut storage = storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for bucket in &self.buckets {
            if let Some(list) = storage.recipients.get_mut(bucket) {
                list.remove(&self.id);
                if list.is_empty() {
                    storage.recipients.remove(bucket);
                }
            }
        }
    }
}

impl StorageMaps {
    pub(crate) fn subscribe(
        storage: &WebStorage,
        buckets: Vec<String>,
        send: Queue,
    ) -> Subscription {
        let mut maps = storage.lock().unwrap();
        maps.next += 1;
        let id = maps.next;
        for bucket in &buckets {
            maps.recipients
                .entry(bucket.clone())
                .or_default()
                .insert(id, send.clone());
        }
        Subscription {
            storage: Arc::downgrade(storage),
            id,
            buckets,
        }
    }

    fn has_recipient(&self, bucket: &str, writer: u64) -> bool {
        self.recipients
            .get(bucket)
            .is_some_and(|list| list.len() > 1 || (list.len() == 1 && !list.contains_key(&writer)))
    }

    fn broadcast(
        &self,
        bucket: &str,
        writer: Writer,
        key: Option<&str>,
        old: Option<String>,
        new: Option<&str>,
    ) {
        let Some(list) = self.recipients.get(bucket) else {
            return;
        };
        if list.len() == 1 && list.contains_key(&writer.id) {
            return;
        }
        let change = Arc::new(Change {
            session: bucket.starts_with("session:"),
            key: key.map(str::to_owned),
            old,
            new: new.map(str::to_owned),
            url: writer.url,
        });
        for (&id, send) in list {
            if id != writer.id {
                send(id, change.clone());
            }
        }
    }

    pub(crate) fn set_item(
        &mut self,
        bucket: String,
        key: String,
        value: String,
        writer: Writer,
    ) -> bool {
        let existing = self.entries.get(&bucket).and_then(|map| map.get(&key));
        if existing == Some(&value) {
            return true;
        }
        let key_size = bytes(&key);
        let old_size = existing.map_or(0, |s| key_size + bytes(s));
        let new_size = key_size + bytes(&value);
        let usage = self
            .usage
            .get_or_insert_with(|| Usage::from_entries(&self.entries));
        let current = usage.buckets.get(&bucket).copied().unwrap_or_default();
        let local = bucket.starts_with("local:");
        if current - old_size + new_size > ORIGIN_QUOTA
            || (local && usage.local_total - old_size + new_size > PROFILE_QUOTA)
        {
            return false;
        }
        usage.change_size(&bucket, old_size, new_size);
        if local {
            crate::site_storage::local_mutation(&bucket, &key, Some(&value));
        }
        // Usually this is the only Window in the bucket. Move all the
        // strings straight into the map and avoid allocating event data.
        if !self.has_recipient(&bucket, writer.id) {
            self.entries.entry(bucket).or_default().insert(key, value);
            return true;
        }
        let old = self
            .entries
            .entry(bucket.clone())
            .or_default()
            .insert(key.clone(), value);
        let new = self.entries[&bucket][&key].as_str();
        self.broadcast(&bucket, writer, Some(&key), old, Some(new));
        true
    }

    pub(crate) fn remove_item(&mut self, bucket: &str, key: &str, writer: Writer) {
        let Some(old) = self.entries.get_mut(bucket).and_then(|map| map.remove(key)) else {
            return;
        };
        if let Some(usage) = &mut self.usage {
            usage.change_size(bucket, bytes(key) + bytes(&old), 0);
        }
        if bucket.starts_with("local:") {
            crate::site_storage::local_mutation(bucket, key, None);
        }
        self.broadcast(bucket, writer, Some(key), Some(old), None);
    }

    pub(crate) fn clear_items(&mut self, bucket: &str, writer: Writer) {
        if self.entries.remove(bucket).is_none_or(|map| map.is_empty()) {
            return;
        }
        if let Some(usage) = &mut self.usage
            && let Some(&old) = usage.buckets.get(bucket)
        {
            usage.change_size(bucket, old, 0);
        }
        if bucket.starts_with("local:") {
            crate::site_storage::local_clear(bucket);
        }
        self.broadcast(bucket, writer, None, None, None);
    }

    pub(crate) fn auxiliary_bytes(&self) -> usize {
        let listener_bytes = self
            .recipients
            .iter()
            .map(|(name, list)| {
                name.capacity() + list.capacity() * std::mem::size_of::<(u64, Queue)>()
            })
            .sum::<usize>();
        let usage = self.usage.as_ref().map_or(0, |usage| {
            usage.buckets.capacity() * std::mem::size_of::<(String, usize)>()
                + usage.buckets.keys().map(String::capacity).sum::<usize>()
        });
        listener_bytes
            + usage
            + self.recipients.capacity() * std::mem::size_of::<(String, HashMap<u64, Queue>)>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_broadcast_is_per_profile_and_shed_and_only_follows_commits() {
        let storage = WebStorage::default();
        let second = WebStorage::default();
        let local = "local:https://example.test";
        let session = "session:1:https://example.test";
        let other = "session:2:https://example.test";
        let third_party = "local:https://example.test^https://top.test";
        let (tx, rx) = std::sync::mpsc::channel();
        let queue: Queue = Arc::new(move |id, c| tx.send((id, c)).unwrap());
        let sub = |profile: &WebStorage, names: &[&str]| {
            StorageMaps::subscribe(
                profile,
                names.iter().map(|s| s.to_string()).collect(),
                queue.clone(),
            )
        };
        let me = sub(&storage, &[local, session]);
        let peer = sub(&storage, &[local, session]);
        let tab = sub(&storage, &[local, other]);
        let _partition = sub(&storage, &[third_party]);
        let _second = sub(&second, &[local, session]);
        let writer = || Writer {
            id: me.id,
            url: "https://example.test/a#b".into(),
        };
        {
            let mut maps = storage.lock().unwrap();
            assert!(maps.set_item(local.into(), "key".into(), "a".into(), writer()));
            assert!(maps.set_item(local.into(), "key".into(), "a".into(), writer()));
            assert!(!maps.set_item(
                local.into(),
                "key".into(),
                "a".repeat(ORIGIN_QUOTA),
                writer()
            ));
            assert_eq!(maps[local]["key"], "a");
            assert!(maps.set_item(session.into(), "key".into(), "b".into(), writer()));
            maps.remove_item(session, "missing", writer());
            maps.remove_item(session, "key", writer());
            maps.clear_items(session, writer());
            maps.clear_items(local, writer());
            maps.clear_items(local, writer());
        }
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 6);
        let changes = |id| {
            events
                .iter()
                .filter_map(|(token, c)| {
                    (*token == id).then_some((
                        c.session,
                        c.key.as_deref(),
                        c.old.as_deref(),
                        c.new.as_deref(),
                    ))
                })
                .collect::<Vec<_>>()
        };
        let set = (false, Some("key"), None, Some("a"));
        let cleared = (false, None, None, None);
        assert_eq!(
            changes(peer.id),
            [
                set,
                (true, Some("key"), None, Some("b")),
                (true, Some("key"), Some("b"), None),
                cleared
            ]
        );
        assert_eq!(changes(tab.id), [set, cleared]);
        drop(peer);
        drop(tab);
        storage
            .lock()
            .unwrap()
            .set_item(local.into(), "key".into(), "after".into(), writer());
        assert!(rx.try_recv().is_err());
        drop(me);
    }

    #[test]
    fn storage_quota_tracks_replacements_removals_and_bulk_changes() {
        let mut maps = StorageMaps::default();
        let writer = || Writer {
            id: 0,
            url: String::new(),
        };
        let bucket = "session:4:https://example.test";
        let set = |maps: &mut StorageMaps, key: &str, v: &str| {
            maps.set_item(bucket.into(), key.into(), v.into(), writer())
        };
        let big = "x".repeat(ORIGIN_QUOTA / 2 - 3);
        assert!(set(&mut maps, "🦀", &big));
        assert!(set(&mut maps, "", "x"));
        assert!(!set(&mut maps, "", "xx"));
        maps.remove_item(bucket, "", writer());
        assert!(set(&mut maps, "x", ""));
        assert!(set(&mut maps, "🦀", "small"));
        maps.entry(bucket.into())
            .or_default()
            .insert("x".into(), big);
        assert!(!set(&mut maps, "y", "unaltered"));
        maps.clear_items(bucket, writer());
        assert!(set(&mut maps, "y", "ok"));
    }
}
