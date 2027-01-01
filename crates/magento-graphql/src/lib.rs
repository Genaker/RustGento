//! Magento's GraphQL, answered from the database.
//!
//! The names, the types and the answers are Magento's. What is not known
//! to be answered exactly as Magento does is not answered at all: the
//! request gets an error and no data, so a gateway (or this server, with
//! `MAGENTO_FALLBACK=1`) can send it to Magento and never gets half an answer.
mod http;
mod query;
mod schema;
mod server;
mod views;

pub use http::{router, Options, LEFT};
pub use query::{answer, plan, Node, Selected};
pub use schema::{Schema, SDL};
pub use server::{product_parts, GraphQL, Visitor};
pub use views::Views;

/// Why a request has no answer.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// The query is not one of Magento's schema, as far as it is here.
    #[error("{0}")]
    Invalid(String),
    /// It is not known how Magento would answer: left to Magento.
    #[error("{0}")]
    Left(String),
    /// Something went wrong inside; the text is for the log.
    #[error("{0}")]
    Internal(String),
}

impl Failure {
    pub fn left(reason: impl Into<String>) -> Self {
        Failure::Left(reason.into())
    }
}

impl From<magento::Error> for Failure {
    fn from(problem: magento::Error) -> Self {
        match problem {
            magento::Error::NotAnswered(reason) => Failure::Left(reason),
            magento::Error::SearchText => Failure::left("search text"),
            magento::Error::Database(problem) => Failure::Internal(problem.to_string()),
        }
    }
}
