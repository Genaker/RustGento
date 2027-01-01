use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// Why a page cannot be shown. The shop shows it in its own frame.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Problem {
    #[error("not found")]
    NotFound,
    /// Magento said no, and why, in words for the visitor.
    #[error("{message}")]
    Refused { message: String, category: String },
    /// No answer of Magento. A change may have been made or not.
    #[error("Magento did not answer: {0}")]
    Down(String),
    /// The library does not know how Magento would answer, or something broke.
    #[error("{0}")]
    NotAnswered(String),
}

impl Problem {
    pub fn refused(message: impl Into<String>) -> Self {
        Problem::Refused {
            message: message.into(),
            category: "graphql-input".into(),
        }
    }

    pub fn is_login(&self) -> bool {
        matches!(self, Problem::Refused { category, .. } if category == "graphql-authorization" || category == "graphql-authentication")
    }

    /// The cart is ordered, or is not this visitor's any more.
    pub fn is_gone(&self) -> bool {
        self.is_login()
            || matches!(self, Problem::Refused { category, .. } if category == "graphql-no-such-entity")
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Problem::NotFound => StatusCode::NOT_FOUND,
            Problem::Refused { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Problem::Down(_) | Problem::NotAnswered(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

impl From<magento::Error> for Problem {
    fn from(problem: magento::Error) -> Self {
        Problem::NotAnswered(problem.to_string())
    }
}

/// The page itself is made by the frame of the shop, which finds the problem in the response.
impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let mut response = self.status().into_response();
        response.extensions_mut().insert(self);
        response
    }
}

pub type Done<T = Response> = Result<T, Problem>;
