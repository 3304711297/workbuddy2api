use thiserror::Error;

/// Protocol validation or translation errors surfaced with HTTP-compatible semantics.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("{message}")]
    Validation {
        param: Option<String>,
        message: String,
    },

    #[error("Previous response with id '{response_id}' was not found.")]
    PreviousResponseNotFound { response_id: String },

    #[error("upstream in-band error (HTTP {status}): {raw}")]
    UpstreamInBand { status: u16, raw: String },
}
