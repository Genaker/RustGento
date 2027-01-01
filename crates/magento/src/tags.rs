//! The tags of Magento that an answer is made of: the products and categories it has read. A whole answer
//! is kept in Magento's cache under them, and Magento takes it away when it saves one of those.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Mutex;

tokio::task_local! {
    static TAGS: Mutex<BTreeSet<String>>;
}

pub struct Tags;

impl Tags {
    /// Runs the work of a request and gives the tags of what it has read (`CAT_P_12`, `CAT_C_5`).
    pub async fn of<F: Future>(work: F) -> (F::Output, Vec<String>) {
        TAGS.scope(Mutex::default(), async {
            let done = work.await;
            let tags = TAGS.with(|tags| std::mem::take(&mut *tags.lock().unwrap()));
            (done, tags.into_iter().collect())
        })
        .await
    }

    /// Outside of [`Tags::of`] nothing is noted.
    pub(crate) fn add(tag: String) {
        let _ = TAGS.try_with(|tags| tags.lock().unwrap().insert(tag));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_tags_of_one_request() {
        Tags::add("CAT_P_1".into());
        let work = async {
            Tags::add("CAT_P_12".into());
            Tags::add("CAT_C_5".into());
            Tags::add("CAT_P_12".into());
            7
        };
        assert_eq!(
            Tags::of(work).await,
            (7, vec!["CAT_C_5".to_string(), "CAT_P_12".to_string()])
        );
    }
}
