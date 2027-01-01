use crate::{Result, Tags};
use moka::sync::Cache as Moka;
use moka::Expiry;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Kept = Arc<dyn Any + Send + Sync>;

/// What is kept, and for how long; `None`: the database has nothing for this id.
#[derive(Clone)]
struct Entry {
    value: Option<Kept>,
    time: Duration,
    /// The tags of Magento that the value was made of: an answer that uses the value has them too.
    tags: Arc<[String]>,
}

/// Every entry lives for its own time.
struct Lives;

impl<K> Expiry<K, Entry> for Lives {
    fn expire_after_create(&self, _: &K, entry: &Entry, _: Instant) -> Option<Duration> {
        Some(entry.time)
    }

    fn expire_after_update(
        &self,
        _: &K,
        entry: &Entry,
        _: Instant,
        _: Option<Duration>,
    ) -> Option<Duration> {
        Some(entry.time)
    }
}

/// The memory of the application, on the cache library `moka`: what changes seldom (settings, stores,
/// attributes) by a key, and what belongs to a product or a category by its id. The database is asked
/// only for what is not here. The library ends what is too old and keeps the memory within its size.
pub(crate) struct Cache {
    by_key: Moka<String, Entry>,
    /// (the kind of data and all that it depends on, id)
    by_id: Moka<(Arc<str>, i64), Entry>,
}

/// More ids than this are not kept: the library drops what was used least.
const MOST: u64 = 5_000_000;
/// Addresses that visitors invent must not fill the memory.
const MOST_KEYS: u64 = 20_000;

impl Default for Cache {
    fn default() -> Self {
        Cache {
            by_key: Moka::builder()
                .max_capacity(MOST_KEYS)
                .expire_after(Lives)
                .build(),
            by_id: Moka::builder()
                .max_capacity(MOST)
                .expire_after(Lives)
                .build(),
        }
    }
}

impl Cache {
    pub async fn remember<T, F>(&self, key: &str, time: Duration, make: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: Future<Output = Result<T>>,
    {
        if let Some(entry) = self.by_key.get(key) {
            if let Some(value) = entry.value.and_then(|value| value.downcast::<T>().ok()) {
                // the menu from the memory is made of the same categories as the menu from the database
                entry.tags.iter().for_each(|tag| Tags::add(tag.clone()));
                return Ok(value);
            }
        }
        // on the heap: what is made may itself remember things, and the stack is not for that
        let (value, tags) = Tags::of(Box::pin(make)).await;
        let value = Arc::new(value?);
        tags.iter().for_each(|tag| Tags::add(tag.clone()));
        if !time.is_zero() {
            let entry = Entry {
                value: Some(value.clone()),
                time,
                tags: tags.into(),
            };
            self.by_key.insert(key.to_string(), entry);
        }
        Ok(value)
    }

    /// id => what `load` gives for it, from the memory where it is there.
    /// `load` gets only the ids that are not kept, all in one call, and
    /// answers for those it knows; the others are kept as unknown.
    /// `space`: a name for this kind of data and all that it depends on,
    /// as the store and the customer group.
    pub async fn by_ids<T, F, L>(
        &self,
        space: &str,
        ids: &[i64],
        time: Duration,
        load: L,
    ) -> Result<HashMap<i64, T>>
    where
        T: Clone + Send + Sync + 'static,
        L: FnOnce(Vec<i64>) -> F,
        F: Future<Output = Result<HashMap<i64, T>>>,
    {
        if time.is_zero() {
            return load(ids.to_vec()).await;
        }
        let space: Arc<str> = Arc::from(space);
        let mut found = HashMap::with_capacity(ids.len());
        let mut missing = Vec::new();
        for id in ids {
            match self.by_id.get(&(space.clone(), *id)) {
                Some(entry) => {
                    let value = entry
                        .value
                        .as_ref()
                        .and_then(|value| value.downcast_ref::<T>());
                    if let Some(value) = value {
                        found.insert(*id, value.clone());
                    }
                }
                // an id that is asked twice is loaded and kept once
                None if !missing.contains(id) => missing.push(*id),
                None => {}
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let mut loaded = load(missing.clone()).await?;
        for id in missing {
            let value = loaded.remove(&id);
            let entry = Entry {
                value: value.clone().map(|value| Arc::new(value) as Kept),
                time,
                tags: Arc::default(),
            };
            self.by_id.insert((space.clone(), id), entry);
            if let Some(value) = value {
                found.insert(id, value);
            }
        }
        Ok(found)
    }

    /// How many ids are in the memory.
    pub fn size(&self) -> usize {
        self.by_id.run_pending_tasks();
        self.by_id.entry_count() as usize
    }

    pub fn clear(&self) {
        self.by_key.invalidate_all();
        self.by_id.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    async fn squares(
        cache: &Cache,
        ids: &[i64],
        asked: &Mutex<Vec<Vec<i64>>>,
        time: u64,
    ) -> HashMap<i64, i64> {
        let load = |ids: Vec<i64>| async move {
            asked.lock().unwrap().push(ids.clone());
            // 3 is not in the database
            Ok(ids
                .into_iter()
                .filter(|id| *id != 3)
                .map(|id| (id, id * id))
                .collect())
        };
        cache
            .by_ids("squares", ids, Duration::from_secs(time), load)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_what_is_not_kept_is_loaded() {
        let (cache, asked) = (Cache::default(), Mutex::new(Vec::new()));
        assert_eq!(
            squares(&cache, &[1, 2, 3], &asked, 60).await,
            HashMap::from([(1, 1), (2, 4)])
        );
        assert_eq!(
            squares(&cache, &[2, 3, 4], &asked, 60).await,
            HashMap::from([(2, 4), (4, 16)])
        );
        assert_eq!(squares(&cache, &[1, 2, 3, 4], &asked, 60).await.len(), 3);
        assert_eq!(
            *asked.lock().unwrap(),
            [vec![1, 2, 3], vec![4]],
            "3 is unknown, and is not asked again"
        );
        assert_eq!(cache.size(), 4);

        let twice = squares(&cache, &[5, 6, 5], &asked, 60).await;
        assert_eq!(twice, HashMap::from([(5, 25), (6, 36)]));
        let again = squares(&cache, &[5], &asked, 60).await;
        assert_eq!(again, HashMap::from([(5, 25)]), "asked twice, kept once");
        assert_eq!(asked.lock().unwrap().last().unwrap(), &[5, 6]);

        cache.clear();
        squares(&cache, &[1], &asked, 60).await;
        assert_eq!(
            asked.lock().unwrap().len(),
            4,
            "after a change the database is asked again"
        );
    }

    #[tokio::test]
    async fn what_is_remembered_keeps_the_tags_it_was_made_of() {
        let cache = Cache::default();
        let menu = || async {
            let made = async {
                Tags::add("CAT_C_5".into());
                Ok("the menu")
            };
            cache
                .remember("menu", Duration::from_secs(60), made)
                .await
                .unwrap()
        };
        for time in ["from the database", "from the memory"] {
            let (_, tags) = Tags::of(menu()).await;
            assert_eq!(tags, ["CAT_C_5"], "{time}");
        }
    }

    #[tokio::test]
    async fn without_time_nothing_is_kept() {
        let (cache, asked) = (Cache::default(), Mutex::new(Vec::new()));
        squares(&cache, &[1, 2], &asked, 0).await;
        squares(&cache, &[1, 2], &asked, 0).await;
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert_eq!(cache.size(), 0);
    }
}
