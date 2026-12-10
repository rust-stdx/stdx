//! In-tree HTTP message types.
//!
//! This module implements the small subset of the HTTP message model used by
//! `http`: methods, status codes, versions, header names/values/maps, request
//! targets, extensions, and generic request/response messages. It is designed
//! to be strict about validation and to avoid copying header values and request
//! targets where ownership can be transferred.

mod error;
mod extensions;
pub mod header;
mod method;
pub(crate) mod request;
pub(crate) mod response;
mod status;
pub(crate) mod uri;
mod version;

pub use error::Error;
pub use extensions::Extensions;
pub use header::{HeaderMap, HeaderName, HeaderValue};
pub use method::{InvalidMethod, Method};
pub use request::Request;
pub use response::Response;
pub use status::{InvalidStatusCode, StatusCode};
pub use uri::{InvalidUri, Uri};
pub use version::Version;
