//! Redirect policy.

/// Controls whether [`crate::Client::send`] follows redirects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// Do not follow redirects. The 3xx response is returned to the caller.
    None,
    /// Follow at most `limit` redirects.
    Limited(usize),
}

impl RedirectPolicy {
    /// A policy that never follows redirects.
    pub const fn none() -> Self {
        RedirectPolicy::None
    }

    /// A policy that follows at most `limit` redirects.
    pub const fn limited(limit: usize) -> Self {
        RedirectPolicy::Limited(limit)
    }

    pub(crate) fn limit(self) -> Option<usize> {
        match self {
            RedirectPolicy::None => None,
            RedirectPolicy::Limited(limit) => Some(limit),
        }
    }
}

impl Default for RedirectPolicy {
    fn default() -> Self {
        RedirectPolicy::Limited(10)
    }
}
