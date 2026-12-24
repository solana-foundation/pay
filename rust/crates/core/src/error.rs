use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Command not found: {cmd}. Is it installed?")]
    CommandNotFound { cmd: String },

    #[error("Failed to parse 402 challenge from response: {0}")]
    InvalidChallenge(String),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("MPP payment error: {0}")]
    Mpp(String),

    #[error("x402 payment error: {0}")]
    X402(String),

    /// A stream paid for earlier cannot be had again, for the reason given.
    /// Nothing was charged; playing it means paying from the start.
    #[error("{0}")]
    ReplayGone(&'static str),

    #[error("Payment rejected: {0}")]
    PaymentRejected(String),

    /// The cluster refused a session open's transaction at simulation (for
    /// example the payer cannot fund the deposit). Sending the same open
    /// again cannot succeed, so clients must not be told to retry it. The
    /// message keeps the `Mpp` wording clients and dashboards already match.
    #[error("MPP payment error: Session open failed: {0}")]
    SessionOpenRejected(String),

    #[error("Request validation error: {0}")]
    RequestValidation(String),
}
