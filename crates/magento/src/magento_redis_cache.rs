//! Entries in the Redis cache of Magento that Magento itself takes away.
//!
//! Redis knows nothing of tags. Magento keeps them there as lists: for every tag, the ids of the entries
//! that have it. To clear a tag, Magento reads its list and deletes the entries that are in it. So an entry
//! of ours is written the way Magento writes its own, and its id is added to the lists of Magento's tags
//! (`CAT_P_12` for product 12). When Magento saves that product it deletes our entry with its own: it does
//! not know of us, needs no module and no Varnish, and nobody has to ask it whether something has changed.
//!
//! Magento never reads these entries, it only deletes them. They have to be in the same Redis, the same
//! database of it and under the `id_prefix` of Magento's app/etc/env.php.
//!
//! This is the only place that knows how Magento's cache looks in Redis. It has two formats: that of
//! Symfony in new versions of Magento, and that of Zend (`zc:k:`) in 2.4.8 and older.

use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct MagentoRedisCache {
    redis: ConnectionManager,
    /// `id_prefix` of Magento's cache.
    prefix: String,
    zend: bool,
}

/// An entry to write: its key, its value, and the tags of Magento that take it away (`CAT_P_12`).
pub(crate) struct Entry {
    pub key: String,
    pub value: String,
    pub tags: Vec<String>,
}

/// The list of the tags of an entry lives longer than the entry, as in Magento.
const LONGER: u64 = 3_600;
/// The tags that every entry of Magento has: it looks for them next to the tag it clears.
const OF_MAGENTO: [&str; 2] = ["MAGE", "FPC"];
/// Our entries among Magento's.
const OWN: &str = "RUSTGENTO_";

impl MagentoRedisCache {
    /// `url`: `redis://host:6379/0`, the Redis and the database of it that Magento's cache uses;
    /// `format`: `symfony` or `zend`.
    pub async fn connect(url: &str, prefix: &str, format: &str) -> Result<Self, String> {
        let client = redis::Client::open(url).map_err(|problem| problem.to_string())?;
        // a Redis that hangs must not hold the pages: the answer is then made from the database
        let soon = ConnectionManagerConfig::new()
            .set_response_timeout(Duration::from_millis(300))
            .set_connection_timeout(Duration::from_secs(1))
            .set_number_of_retries(1);
        let redis = ConnectionManager::new_with_config(client, soon).await;
        Ok(MagentoRedisCache {
            redis: redis.map_err(|problem| problem.to_string())?,
            prefix: prefix.to_string(),
            zend: format == "zend",
        })
    }

    /// Writes the entries, each under its tags, for `seconds`; one call to Redis for all of them.
    pub async fn write(&self, entries: &[Entry], seconds: u64) -> redis::RedisResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |time| time.as_secs());
        let mut pipe = redis::pipe();
        for entry in entries {
            let id = self.id(&entry.key);
            let name = self.name(&entry.key);
            let bare: Vec<&str> = entry
                .tags
                .iter()
                .map(String::as_str)
                .chain(OF_MAGENTO)
                .collect();
            let tags: Vec<String> = bare
                .iter()
                .map(|tag| format!("{}{tag}", self.prefix))
                .collect();
            if self.zend {
                // the id and the tags have the prefix in them
                let fields = [
                    ("d", entry.value.clone()),
                    ("t", tags.join(",")),
                    ("m", now.to_string()),
                    ("i", "0".to_string()),
                ];
                pipe.cmd("HSET").arg(&name).arg(&fields).ignore();
                pipe.cmd("EXPIRE").arg(&name).arg(seconds).ignore();
                pipe.cmd("SADD").arg("zc:tags").arg(&tags).ignore();
                for tag in &tags {
                    let list = format!("zc:ti:{tag}");
                    pipe.cmd("SADD")
                        .arg(list)
                        .arg(format!("{}{id}", self.prefix))
                        .ignore();
                }
            } else {
                pipe.cmd("SETEX")
                    .arg(&name)
                    .arg(seconds)
                    .arg(&entry.value)
                    .ignore();
                for tag in &tags {
                    pipe.cmd("SADD")
                        .arg(format!("cache:tags:{tag}"))
                        .arg(&id)
                        .ignore();
                }
                // with this Magento takes a deleted entry out of the lists of its other tags
                let lists = format!("cache:id_tags:{}{id}", self.prefix);
                pipe.cmd("SADD").arg(&lists).arg(&bare).ignore();
                pipe.cmd("EXPIRE")
                    .arg(&lists)
                    .arg(seconds + LONGER)
                    .ignore();
            }
        }
        pipe.query_async(&mut self.redis.clone()).await
    }

    /// For each key the value of its entry; `None`: Magento has cleared it, or it was never written.
    /// One call to Redis for all of them.
    pub async fn read(&self, keys: &[String]) -> redis::RedisResult<Vec<Option<String>>> {
        let started = std::time::Instant::now();
        let mut pipe = redis::pipe();
        for key in keys {
            match self.zend {
                true => pipe.cmd("HGET").arg(self.name(key)).arg("d"),
                false => pipe.cmd("GET").arg(self.name(key)),
            };
        }
        let found = pipe.query_async(&mut self.redis.clone()).await;
        crate::Meter::add("cache", &format!("{} entries", keys.len()), started);
        found
    }

    /// As Magento makes an id.
    fn id(&self, key: &str) -> String {
        let plain = |sign: char| {
            if sign.is_ascii_alphanumeric() {
                sign
            } else {
                '_'
            }
        };
        format!(
            "{OWN}{}",
            key.to_uppercase().chars().map(plain).collect::<String>()
        )
    }

    /// The name of the entry in Redis.
    fn name(&self, key: &str) -> String {
        let id = self.id(key);
        match self.zend {
            true => format!("zc:k:{}{id}", self.prefix),
            false => format!("{}:{id}", self.prefix),
        }
    }
}
