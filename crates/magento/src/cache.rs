use crate::Result;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Kept = Arc<dyn Any + Send + Sync>;
/// id => until when, and what the database has for it; `None`: it has nothing.
type Space = HashMap<i64, (Instant, Option<Kept>)>;

/// The memory of the application: what changes seldom (settings, stores,
/// attributes) by a key, and what belongs to a product or a category by its
/// id. The database is asked only for what is not here.
#[derive(Default)]
pub(crate) struct Cache {
    by_key: Mutex<HashMap<String, (Instant, Kept)>>,
    by_id: Mutex<HashMap<String, Space>>,
    /// How many ids are kept, in all spaces.
    kept: AtomicUsize,
}

/// More ids than this are not kept: the memory starts again.
const MOST: usize = 5_000_000;
const MOST_KEYS: usize = 20_000;

impl Cache {
    pub async fn remember<T, F>(&self, key: &str, time: Duration, make: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: Future<Output = Result<T>>,
    {
        let kept = self
            .by_key
            .lock()
            .unwrap()
            .get(key)
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, value)| value.clone());
        if let Some(value) = kept.and_then(|value| value.downcast::<T>().ok()) {
            return Ok(value);
        }
        let value = Arc::new(make.await?);
        if !time.is_zero() {
            let until = Instant::now() + time;
            let mut by_key = self.by_key.lock().unwrap();
            // addresses that visitors invent must not fill the memory
            if by_key.len() >= MOST_KEYS {
                by_key.clear();
            }
            by_key.insert(key.to_string(), (until, value.clone()));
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
        let now = Instant::now();
        let mut found = HashMap::with_capacity(ids.len());
        let mut missing = Vec::new();
        {
            let by_id = self.by_id.lock().unwrap();
            let space = by_id.get(space);
            for id in ids {
                match space
                    .and_then(|space| space.get(id))
                    .filter(|(until, _)| *until > now)
                {
                    Some((_, Some(value))) => {
                        if let Some(value) = value.downcast_ref::<T>() {
                            found.insert(*id, value.clone());
                        }
                    }
                    Some((_, None)) => {}
                    // an id that is asked twice is loaded and kept once
                    None if !missing.contains(id) => missing.push(*id),
                    None => {}
                }
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let mut loaded = load(missing.clone()).await?;
        let until = Instant::now() + time;
        if self.kept.load(Ordering::Relaxed) + missing.len() > MOST {
            self.clear();
        }
        let mut by_id = self.by_id.lock().unwrap();
        let space = by_id.entry(space.to_string()).or_default();
        for id in missing {
            let value = loaded.remove(&id);
            let kept: Option<Kept> = value.clone().map(|value| Arc::new(value) as Kept);
            if space.insert(id, (until, kept)).is_none() {
                self.kept.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(value) = value {
                found.insert(id, value);
            }
        }
        Ok(found)
    }

    /// How many ids are in the memory.
    pub fn size(&self) -> usize {
        self.kept.load(Ordering::Relaxed)
    }

    /// Forgets these ids in the spaces whose names begin with `of`.
    pub fn forget_ids(&self, of: &str, ids: &[i64]) {
        let mut gone = 0;
        for (name, space) in self.by_id.lock().unwrap().iter_mut() {
            if name.starts_with(of) {
                gone += ids.iter().filter(|id| space.remove(id).is_some()).count();
            }
        }
        self.kept.fetch_sub(gone, Ordering::Relaxed);
    }

    /// Forgets what is kept by a key: the answers of the search engine, the addresses, the settings.
    pub fn forget_keys(&self) {
        self.by_key.lock().unwrap().clear();
    }

    pub fn clear(&self) {
        self.by_key.lock().unwrap().clear();
        self.by_id.lock().unwrap().clear();
        self.kept.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn without_time_nothing_is_kept() {
        let (cache, asked) = (Cache::default(), Mutex::new(Vec::new()));
        squares(&cache, &[1, 2], &asked, 0).await;
        squares(&cache, &[1, 2], &asked, 0).await;
        assert_eq!(asked.lock().unwrap().len(), 2);
        assert_eq!(cache.size(), 0);
    }
}
