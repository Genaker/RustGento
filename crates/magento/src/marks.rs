//! Magento says what it has changed, and nobody has to ask it.
//!
//! The data of a product or a category stays in the memory of the application. For each of them one small
//! entry is kept in the Redis cache of Magento, under the tag Magento clears when it saves that product or
//! category, see [`MagentoRedisCache`]. An entry that is gone means: read this one again.

use crate::magento_redis_cache::{Entry, MagentoRedisCache};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What an id is the id of.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Of {
    Product,
    Category,
}

impl Of {
    /// The key of the mark of this product or category, and the tag of Magento that takes it away.
    fn key(self, id: i64) -> String {
        format!("{}_{id}", self.tag())
    }

    fn entry(self, id: i64) -> Entry {
        Entry {
            key: self.key(id),
            value: "1".to_string(),
            tags: vec![self.key(id)],
        }
    }

    /// How the names of its spaces in the memory begin.
    pub fn space(self) -> &'static str {
        match self {
            Of::Product => "product:",
            Of::Category => "category:",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Of::Product => "CAT_P",
            Of::Category => "CAT_C",
        }
    }
}

/// What was found about a list of ids.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Changed {
    /// These have to be read again: Magento has cleared them, or they are seen for the first time.
    pub ids: Vec<i64>,
    /// Magento has cleared something that was in the memory.
    pub by_magento: bool,
}

pub(crate) struct Marks {
    cache: MagentoRedisCache,
    /// When an id was last looked at.
    seen: Mutex<HashMap<(Of, i64), Instant>>,
    /// For this long an id is not looked at again.
    trust: Duration,
}

/// A mark lives a day; one that has run out only makes its product be read again.
const SECONDS: u64 = 86_400;
const MOST: usize = 5_000_000;

impl Marks {
    pub fn new(cache: MagentoRedisCache) -> Self {
        Marks {
            cache,
            seen: Mutex::default(),
            trust: Duration::from_secs(1),
        }
    }

    /// Looks whether Magento has cleared any of these, in one call to Redis, and marks them again.
    /// An id that was looked at during the last second is not asked about.
    pub async fn changed(&self, of: Of, ids: &[i64]) -> Changed {
        let now = Instant::now();
        let mut ask: Vec<i64> = Vec::new();
        let mut known: Vec<bool> = Vec::new();
        {
            let seen = self.seen.lock().unwrap();
            for id in ids {
                let last = seen.get(&(of, *id));
                if last.is_some_and(|last| now.duration_since(*last) < self.trust)
                    || ask.contains(id)
                {
                    continue;
                }
                ask.push(*id);
                known.push(last.is_some());
            }
        }
        if ask.is_empty() {
            return Changed::default();
        }
        let keys: Vec<String> = ask.iter().map(|id| of.key(*id)).collect();
        let there = self.cache.has(&keys).await.unwrap_or_else(|problem| {
            // what cannot be asked is not trusted
            tracing::warn!("the cache of Magento does not answer: {problem}");
            vec![false; ask.len()]
        });
        let mut changed = Changed::default();
        for (place, id) in ask.iter().enumerate() {
            if !there.get(place).copied().unwrap_or(false) {
                changed.ids.push(*id);
                changed.by_magento |= known[place];
            }
        }
        // marked before it is read: what Magento clears while it is read is read once more
        let entries: Vec<Entry> = changed.ids.iter().map(|id| of.entry(*id)).collect();
        if let Err(problem) = self.cache.write(&entries, SECONDS).await {
            tracing::warn!("the cache of Magento takes no entry: {problem}");
        }
        let mut seen = self.seen.lock().unwrap();
        if seen.len() + ask.len() > MOST {
            seen.clear();
        }
        seen.extend(ask.into_iter().map(|id| ((of, id), now)));
        changed
    }
}
