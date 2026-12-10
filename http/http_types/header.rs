//! HTTP header names, values, and maps.

mod map;
mod name;
mod value;

pub use map::{GetAll, GetAllIter, HeaderMap, Iter, Keys, MAX_HEADER_FIELDS, MaxSizeReached, Values};
pub use name::{AsHeaderName, HeaderName, IntoHeaderName, InvalidHeaderName};
pub use value::{HeaderValue, InvalidHeaderValue};

/// `accept`.
pub const ACCEPT: HeaderName = HeaderName::from_static("accept");
/// `accept-encoding`.
pub const ACCEPT_ENCODING: HeaderName = HeaderName::from_static("accept-encoding");
/// `accept-language`.
pub const ACCEPT_LANGUAGE: HeaderName = HeaderName::from_static("accept-language");
/// `accept-query`.
pub const ACCEPT_QUERY: HeaderName = HeaderName::from_static("accept-query");
/// `allow`.
pub const ALLOW: HeaderName = HeaderName::from_static("allow");
/// `alt-svc`.
pub const ALT_SVC: HeaderName = HeaderName::from_static("alt-svc");
/// `authorization`.
pub const AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
/// `cache-control`.
pub const CACHE_CONTROL: HeaderName = HeaderName::from_static("cache-control");
/// `connection`.
pub const CONNECTION: HeaderName = HeaderName::from_static("connection");
/// `content-encoding`.
pub const CONTENT_ENCODING: HeaderName = HeaderName::from_static("content-encoding");
/// `content-length`.
pub const CONTENT_LENGTH: HeaderName = HeaderName::from_static("content-length");
/// `content-security-policy`.
pub const CONTENT_SECURITY_POLICY: HeaderName = HeaderName::from_static("content-security-policy");
/// `content-type`.
pub const CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
/// `cookie`.
pub const COOKIE: HeaderName = HeaderName::from_static("cookie");
/// `date`.
pub const DATE: HeaderName = HeaderName::from_static("date");
/// `etag`.
pub const ETAG: HeaderName = HeaderName::from_static("etag");
/// `expect`.
pub const EXPECT: HeaderName = HeaderName::from_static("expect");
/// `host`.
pub const HOST: HeaderName = HeaderName::from_static("host");
/// `if-match`.
pub const IF_MATCH: HeaderName = HeaderName::from_static("if-match");
/// `if-modified-since`.
pub const IF_MODIFIED_SINCE: HeaderName = HeaderName::from_static("if-modified-since");
/// `if-none-match`.
pub const IF_NONE_MATCH: HeaderName = HeaderName::from_static("if-none-match");
/// `if-range`.
pub const IF_RANGE: HeaderName = HeaderName::from_static("if-range");
/// `if-unmodified-since`.
pub const IF_UNMODIFIED_SINCE: HeaderName = HeaderName::from_static("if-unmodified-since");
/// `location`.
pub const LOCATION: HeaderName = HeaderName::from_static("location");
/// `origin`.
pub const ORIGIN: HeaderName = HeaderName::from_static("origin");
/// `proxy-authorization`.
pub const PROXY_AUTHORIZATION: HeaderName = HeaderName::from_static("proxy-authorization");
/// `range`.
pub const RANGE: HeaderName = HeaderName::from_static("range");
/// `referer`.
pub const REFERER: HeaderName = HeaderName::from_static("referer");
/// `referrer-policy`.
pub const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
/// `sec-websocket-accept`.
pub const SEC_WEBSOCKET_ACCEPT: HeaderName = HeaderName::from_static("sec-websocket-accept");
/// `sec-websocket-extensions`.
pub const SEC_WEBSOCKET_EXTENSIONS: HeaderName = HeaderName::from_static("sec-websocket-extensions");
/// `sec-websocket-key`.
pub const SEC_WEBSOCKET_KEY: HeaderName = HeaderName::from_static("sec-websocket-key");
/// `sec-websocket-protocol`.
pub const SEC_WEBSOCKET_PROTOCOL: HeaderName = HeaderName::from_static("sec-websocket-protocol");
/// `sec-websocket-version`.
pub const SEC_WEBSOCKET_VERSION: HeaderName = HeaderName::from_static("sec-websocket-version");
/// `server`.
pub const SERVER: HeaderName = HeaderName::from_static("server");
/// `set-cookie`.
pub const SET_COOKIE: HeaderName = HeaderName::from_static("set-cookie");
/// `te`.
pub const TE: HeaderName = HeaderName::from_static("te");
/// `trailer`.
pub const TRAILER: HeaderName = HeaderName::from_static("trailer");
/// `transfer-encoding`.
pub const TRANSFER_ENCODING: HeaderName = HeaderName::from_static("transfer-encoding");
/// `upgrade`.
pub const UPGRADE: HeaderName = HeaderName::from_static("upgrade");
/// `user-agent`.
pub const USER_AGENT: HeaderName = HeaderName::from_static("user-agent");
/// `vary`.
pub const VARY: HeaderName = HeaderName::from_static("vary");
/// `permissions-policy`.
pub const PERMISSIONS_POLICY: HeaderName = HeaderName::from_static("permissions-policy");
/// `strict-transport-security`.
pub const STRICT_TRANSPORT_SECURITY: HeaderName = HeaderName::from_static("strict-transport-security");
/// `x-content-type-options`.
pub const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
/// `x-frame-options`.
pub const X_FRAME_OPTIONS: HeaderName = HeaderName::from_static("x-frame-options");
