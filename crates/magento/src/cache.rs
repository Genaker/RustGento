use crate::Result;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Kept = Arc<dyn Any + Send + Sync>;

/// What changes seldom (settings, stores, attributes) is read once in a while.
#[derive(Default)]
pub(crate) struct Cache(Mutex<HashMap<String, (Instant, Kept)>>);

impl Cache {
    pub async fn remember<T, F>(&self, key: &str, time: Duration, make: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: Future<Output = Result<T>>,
    {
        let kept = self
            .0
            .lock()
            .unwrap()
            .get(key)
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, value)| value.clone());
        if let Some(value) = kept.and_then(|value| value.downcast::<T>().ok()) {
            return Ok(value);
        }
        let value = Arc::new(make.await?);
        self.0
            .lock()
            .unwrap()
            .insert(key.to_string(), (Instant::now() + time, value.clone()));
        Ok(value)
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}
