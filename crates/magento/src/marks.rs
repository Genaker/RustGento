//! Magento says what it has changed, and nobody has to ask it.
//!
//! The data of a product or a category stays in the memory of the application. In the Redis cache of Magento
//! one small entry is written for each of them, the way Magento writes its own and under the tag Magento
//! clears when it saves that product or category (`CAT_P_12`, `CAT_C_5`). Magento then deletes the entry
//! with its own; an entry that is gone means: read this one again. Magento needs no module and no Varnish
//! for it, only the same Redis, the same database of it and the `id_prefix` of app/etc/env.php.

use redis::aio::ConnectionManager;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// What an id is the id of.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Of {
    Product,
    Category,
}

impl Of {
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
    redis: ConnectionManager,
    prefix: String,
    /// The format of older versions of Magento (`zc:k:`); the new one is that of Symfony.
    zend: bool,
    /// When an id was last looked at.
    seen: Mutex<HashMap<(Of, i64), Instant>>,
    /// For this long an id is not looked at again.
    trust: Duration,
}

/// A mark lives a day; one that has run out only makes its product be read again.
const SECONDS: u64 = 86_400;
/// The list of the tags of an entry lives longer than the entry, as in Magento.
const LONGER: u64 = 3_600;
/// The tags that every entry of Magento has: it looks for them next to the tag it clears.
const OF_MAGENTO: [&str; 2] = ["MAGE", "FPC"];
const MOST: usize = 5_000_000;

impl Marks {
    /// `url`: `redis://host:6379/0`, the Redis and the database of it that Magento's cache uses.
    pub async fn connect(url: &str, prefix: &str, format: &str) -> Result<Self, String> {
        let client = redis::Client::open(url).map_err(|problem| problem.to_string())?;
        let redis = ConnectionManager::new(client)
            .await
            .map_err(|problem| problem.to_string())?;
        Ok(Marks {
            redis,
            prefix: prefix.to_string(),
            zend: format == "zend",
            seen: Mutex::default(),
            trust: Duration::from_secs(1),
        })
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
        let mut redis = self.redis.clone();
        let mut pipe = redis::pipe();
        for id in &ask {
            pipe.cmd("EXISTS").arg(self.name(of, *id));
        }
        let there: Vec<bool> = match pipe.query_async(&mut redis).await {
            Ok(there) => there,
            Err(problem) => {
                // what cannot be asked is not trusted
                tracing::warn!("the cache of Magento does not answer: {problem}");
                vec![false; ask.len()]
            }
        };
        let mut changed = Changed::default();
        for (place, id) in ask.iter().enumerate() {
            if !there.get(place).copied().unwrap_or(false) {
                changed.ids.push(*id);
                changed.by_magento |= known[place];
            }
        }
        // marked before it is read: what Magento clears while it is read is read once more
        if let Err(problem) = self.mark(of, &changed.ids).await {
            tracing::warn!("the cache of Magento takes no entry: {problem}");
        }
        let mut seen = self.seen.lock().unwrap();
        if seen.len() + ask.len() > MOST {
            seen.clear();
        }
        seen.extend(ask.into_iter().map(|id| ((of, id), now)));
        changed
    }

    async fn mark(&self, of: Of, ids: &[i64]) -> redis::RedisResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let mut pipe = redis::pipe();
        for id in ids {
            let entry = self.id(of, *id);
            let bare: Vec<String> = std::iter::once(format!("{}_{id}", of.tag()))
                .chain(OF_MAGENTO.iter().map(|tag| tag.to_string()))
                .collect();
            let tags: Vec<String> = bare
                .iter()
                .map(|tag| format!("{}{tag}", self.prefix))
                .collect();
            let name = self.name(of, *id);
            if self.zend {
                // the id and the tags have the prefix in them
                let fields = [
                    ("d", "1".to_string()),
                    ("t", tags.join(",")),
                    ("m", time.to_string()),
                    ("i", "0".to_string()),
                ];
                pipe.cmd("HSET").arg(&name).arg(&fields).ignore();
                pipe.cmd("EXPIRE").arg(&name).arg(SECONDS).ignore();
                pipe.cmd("SADD").arg("zc:tags").arg(&tags).ignore();
                for tag in &tags {
                    pipe.cmd("SADD")
                        .arg(format!("zc:ti:{tag}"))
                        .arg(format!("{}{entry}", self.prefix))
                        .ignore();
                }
            } else {
                pipe.cmd("SETEX").arg(&name).arg(SECONDS).arg("1").ignore();
                for tag in &tags {
                    pipe.cmd("SADD")
                        .arg(format!("cache:tags:{tag}"))
                        .arg(&entry)
                        .ignore();
                }
                // with this Magento takes a deleted entry out of the lists of its other tags
                let lists = format!("cache:id_tags:{}{entry}", self.prefix);
                pipe.cmd("SADD").arg(&lists).arg(&bare).ignore();
                pipe.cmd("EXPIRE")
                    .arg(&lists)
                    .arg(SECONDS + LONGER)
                    .ignore();
            }
        }
        pipe.query_async(&mut self.redis.clone()).await
    }

    /// As Magento makes an id.
    fn id(&self, of: Of, id: i64) -> String {
        format!("RUSTGENTO_{}_{id}", of.tag())
    }

    /// The name of the entry in Redis.
    fn name(&self, of: Of, id: i64) -> String {
        let entry = self.id(of, id);
        match self.zend {
            true => format!("zc:k:{}{entry}", self.prefix),
            false => format!("{}:{entry}", self.prefix),
        }
    }
}
