//! Typed summary-call failures.
//!
//! Upstream's `_classify_summary_failure` reads the HTTP status carried by the exception
//! (`_exc_status_code`) and the exception type (`JSONDecodeError`, transport and certificate
//! verdicts of `classify_api_error`) before it looks at message text. Provider adapters return a
//! `ModelFailure` inside their `AdapterError` so the compaction guard can do the same.

use std::error::Error;
use std::fmt;

use hermes_contracts::TokenUsage;

/// What went wrong with a model call, independent of the message text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The provider answered with a non-success HTTP status (see `ModelFailure::status`).
    Http,
    /// The request or the response body timed out.
    Timeout,
    /// The connection failed or closed prematurely.
    Connection,
    /// The TLS certificate chain was rejected (`FailoverReason.ssl_cert_verification`).
    Certificate,
    /// A successful response whose body was not valid JSON (`JSONDecodeError`).
    InvalidJson,
    /// A successful response without usable content.
    Empty,
    /// A successful response that refuses the summary request.
    Refusal,
    /// Generation stopped on the output-token cap: the summary is partial.
    Truncated,
    /// No auxiliary provider could be resolved.
    NoProvider,
}

/// A model-call failure with the typed class, HTTP status and, when a response was received,
/// the usage that response reported (upstream records usage as soon as the response validates).
#[derive(Clone, Debug)]
pub struct ModelFailure {
    pub kind: FailureKind,
    pub status: Option<u16>,
    pub message: String,
    pub usage: Option<TokenUsage>,
    /// Bounded provider error body captured from a non-success HTTP response (classifier input).
    pub body: Option<String>,
    /// Classifier-relevant response headers (retry/reset hints), names lowercased.
    pub headers: Vec<(String, String)>,
}

impl ModelFailure {
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            message: message.into(),
            usage: None,
            body: None,
            headers: Vec::new(),
        }
    }

    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            ..Self::new(FailureKind::Http, message)
        }
    }

    #[must_use]
    pub fn with_usage(mut self, usage: Option<TokenUsage>) -> Self {
        self.usage = usage;
        self
    }

    /// Attach the bounded provider error body/headers for classifier verdicts.
    #[must_use]
    pub fn with_error_response(
        mut self,
        body: Option<String>,
        headers: Vec<(String, String)>,
    ) -> Self {
        self.body = body;
        self.headers = headers;
        self
    }
}

impl fmt::Display for ModelFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for ModelFailure {}

/// A failed summary call as the guard sees it: the error text plus, when the adapter typed it,
/// the class and status.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummaryFailure {
    pub text: String,
    pub kind: Option<FailureKind>,
    pub status: Option<u16>,
}

impl SummaryFailure {
    pub fn from_error(error: &(dyn Error + 'static)) -> Self {
        match error.downcast_ref::<ModelFailure>() {
            Some(failure) => Self {
                text: failure.message.clone(),
                kind: Some(failure.kind),
                status: failure.status,
            },
            None => Self::from(error.to_string()),
        }
    }

    pub fn is_typed(&self) -> bool {
        self.kind.is_some()
    }

    /// Upstream returns before the main-model retry for a genuine "no provider" failure.
    pub fn is_no_provider(&self) -> bool {
        self.kind == Some(FailureKind::NoProvider) || {
            let text = self.text.to_lowercase();
            text.contains("no llm provider configured")
                || text.contains("cannot summarize for context compaction")
        }
    }
}

impl From<&SummaryFailure> for SummaryFailure {
    fn from(failure: &SummaryFailure) -> Self {
        failure.clone()
    }
}

impl From<String> for SummaryFailure {
    fn from(text: String) -> Self {
        Self {
            text,
            kind: None,
            status: None,
        }
    }
}

impl From<&str> for SummaryFailure {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<&String> for SummaryFailure {
    fn from(text: &String) -> Self {
        text.clone().into()
    }
}

/// The usage a failed call reported, when the adapter attached it.
pub fn failure_usage(error: &(dyn Error + 'static)) -> Option<TokenUsage> {
    error.downcast_ref::<ModelFailure>()?.usage
}
