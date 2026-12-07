//! Deadline helpers shared by the client, connector, and pool.

use std::{future::Future, time::Duration};

use tokio::time::Instant;

use crate::error::{Error, TimeoutPhase};

/// Deadlines computed for one request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadlines {
    /// Absolute deadline for the whole request.
    pub total: Option<Instant>,
    /// Maximum time to wait for a pooled connection or HTTP/2 stream slot.
    pub acquire: Option<Duration>,
    /// Maximum time to wait for response headers after the body is exhausted.
    pub headers: Option<Duration>,
    /// Maximum time to wait for the protocol encoder to accept the request.
    pub write: Option<Duration>,
    /// Maximum idle time between response body chunks.
    pub read: Option<Duration>,
}

impl Deadlines {
    pub(crate) fn phase(&self, duration: Option<Duration>) -> Option<Instant> {
        min_deadline(deadline_after(duration), self.total)
    }
}

/// The largest timeout we accept. Clamping avoids overflowing `Instant` for
/// absurd caller-provided durations such as `Duration::MAX`.
const MAX_TIMEOUT: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

pub(crate) fn deadline_after(duration: Option<Duration>) -> Option<Instant> {
    duration.map(|duration| Instant::now() + duration.min(MAX_TIMEOUT))
}

pub(crate) fn min_deadline(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(crate) async fn at<F>(deadline: Option<Instant>, phase: TimeoutPhase, future: F) -> Result<F::Output, Error>
where
    F: Future,
{
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| Error::Timeout {
                phase,
            }),
        None => Ok(future.await),
    }
}
