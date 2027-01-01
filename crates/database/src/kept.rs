//! The connections one request keeps between its queries.
//!
//! The pool asks a connection whether it is alive every time it is given back, which is one more
//! trip to the database after every query. A request that reads twenty things one after another
//! keeps its connection instead and gives it back once, at its end.

use sqlx::pool::PoolConnection;
use sqlx::{Database, MySql, Pool, Postgres};
use std::future::Future;
use std::sync::Mutex;

tokio::task_local! {
    static KEPT: Mutex<Kept>;
}

/// What a request holds while it runs. Dropped at its end, the connections go back to the pool.
#[derive(Default)]
pub struct Kept {
    mysql: Vec<PoolConnection<MySql>>,
    postgres: Vec<PoolConnection<Postgres>>,
}

impl Kept {
    /// Runs the work of a request; its queries reuse the connections of the ones before them.
    pub async fn during<F: Future>(work: F) -> F::Output {
        KEPT.scope(Mutex::default(), work).await
    }

    /// A connection: one this request has already used, or the pool's. Queries that run at the
    /// same time get one each.
    pub(crate) async fn take<DB: Held>(pool: &Pool<DB>) -> Result<PoolConnection<DB>, sqlx::Error> {
        let kept = KEPT.try_with(|kept| DB::list(&mut kept.lock().unwrap()).pop());
        match kept {
            Ok(Some(connection)) => Ok(connection),
            _ => pool.acquire().await,
        }
    }

    /// Keeps the connection of a query that ended well for the next one. It goes back to the pool
    /// instead when the pool has nothing left to give, so that a request never holds what another
    /// one is waiting for; and outside [`Kept::during`], where nothing is kept.
    pub(crate) fn put<DB: Held>(pool: &Pool<DB>, connection: PoolConnection<DB>) {
        let spare = pool.num_idle() > 0 || pool.size() < pool.options().get_max_connections();
        if spare {
            let _ = KEPT.try_with(|kept| DB::list(&mut kept.lock().unwrap()).push(connection));
        }
    }
}

/// A database whose connections a request can keep.
pub(crate) trait Held: Database {
    fn list(kept: &mut Kept) -> &mut Vec<PoolConnection<Self>>;
}

impl Held for MySql {
    fn list(kept: &mut Kept) -> &mut Vec<PoolConnection<Self>> {
        &mut kept.mysql
    }
}

impl Held for Postgres {
    fn list(kept: &mut Kept) -> &mut Vec<PoolConnection<Self>> {
        &mut kept.postgres
    }
}
