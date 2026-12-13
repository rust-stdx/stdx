//! A small path-and-method router.

use std::sync::Arc;

use small_collections::SmallVec;

use super::{
    error::{Error, response_for_status},
    handler::{BoxedHandler, BoxedMiddleware, IntoHandler, Middleware, Next},
};
use crate::{
    http_types::{HeaderValue, Method, StatusCode},
    request_context::{ParamRange, Route, Segment},
};

/// A compiled route.
#[derive(Clone)]
struct RouteEntry {
    route: Arc<Route>,
    methods: Option<SmallVec<Method, 4>>,
    handler: BoxedHandler,
}

/// A router with method and path matching.
///
/// Path patterns support `{name}` single-segment captures and a trailing
/// `*rest` capture. Patterns are matched exactly, including a trailing slash.
///
/// Cloning a router shares its compiled routes and handler objects through an
/// [`Arc`], so the same router can be cheaply reused by multiple servers.
#[derive(Clone, Default)]
pub struct Router {
    inner: Arc<RouterInner>,
}

#[derive(Clone, Default)]
struct RouterInner {
    routes: Vec<RouteEntry>,
    fallback: Option<BoxedHandler>,
    middlewares: Vec<BoxedMiddleware>,
}

impl Router {
    /// Creates an empty router.
    pub fn new() -> Self {
        Router::default()
    }

    /// Adds a route for one or more methods.
    ///
    /// An empty method list matches every method.
    pub fn route<H, I>(mut self, path: &str, methods: I, handler: H) -> Self
    where
        H: IntoHandler,
        I: IntoIterator<Item = Method>,
    {
        let methods: SmallVec<Method, 4> = methods.into_iter().collect();
        Arc::make_mut(&mut self.inner).routes.push(RouteEntry {
            route: Arc::new(compile_route(path).expect("invalid route pattern")),
            methods: (!methods.is_empty()).then_some(methods),
            handler: handler.into_handler(),
        });
        self
    }

    /// Adds a `GET` route.
    pub fn get<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::GET], handler)
    }

    /// Adds a `HEAD` route.
    pub fn head<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::HEAD], handler)
    }

    /// Adds a `POST` route.
    pub fn post<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::POST], handler)
    }

    /// Adds a `PUT` route.
    pub fn put<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::PUT], handler)
    }

    /// Adds a `PATCH` route.
    pub fn patch<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::PATCH], handler)
    }

    /// Adds a `DELETE` route.
    pub fn delete<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::DELETE], handler)
    }

    /// Adds a `QUERY` route (RFC 10008).
    pub fn query<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::QUERY], handler)
    }

    /// Adds a WebSocket route.
    ///
    /// Registers both `GET` for the HTTP/1.1 opening handshake and `CONNECT`
    /// for the RFC 8441 / RFC 9220 extended `CONNECT` handshake used by
    /// HTTP/2 and HTTP/3.
    #[cfg(feature = "websocket")]
    pub fn websocket<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [Method::GET, Method::CONNECT], handler)
    }

    /// Adds a route matching every method.
    pub fn any<H: IntoHandler>(self, path: &str, handler: H) -> Self {
        self.route(path, [], handler)
    }

    /// Merges another router under `prefix`.
    pub fn nest(mut self, prefix: &str, router: Router) -> Self {
        let other = Arc::try_unwrap(router.inner).unwrap_or_else(|shared| (*shared).clone());
        let this = Arc::make_mut(&mut self.inner);
        for entry in other.routes {
            let pattern = join_patterns(prefix, entry.route.pattern());
            let route = Arc::new(compile_route(&pattern).expect("nested route pattern is valid"));
            this.routes.push(RouteEntry {
                route,
                methods: entry.methods,
                handler: entry.handler,
            });
        }
        if let Some(fallback) = other.fallback {
            this.fallback = Some(fallback);
        }
        this.middlewares.extend(other.middlewares);
        self
    }

    /// Sets the fallback handler for unmatched paths.
    pub fn fallback<H: IntoHandler>(mut self, handler: H) -> Self {
        Arc::make_mut(&mut self.inner).fallback = Some(handler.into_handler());
        self
    }

    /// Adds around-style middleware.
    ///
    /// The first middleware added is the outermost one.
    pub fn middleware<M: Middleware>(mut self, middleware: M) -> Self {
        Arc::make_mut(&mut self.inner)
            .middlewares
            .push(BoxedMiddleware::new(middleware));
        self
    }

    fn route_handler(inner: Arc<RouterInner>) -> BoxedHandler {
        BoxedHandler::from_fn(move |mut request| {
            let path = request.uri().path();
            let mut allowed: SmallVec<String, 8> = SmallVec::new();
            let mut path_matched = false;

            for entry in &inner.routes {
                let Some(params) = match_route(&entry.route, path) else {
                    continue;
                };
                path_matched = true;
                let method_matches = entry.methods.as_ref().is_none_or(|methods| {
                    methods
                        .iter()
                        .any(|method| method.as_str() == request.method().as_str())
                });
                let head_fallback = request.method() == Method::HEAD
                    && entry
                        .methods
                        .as_ref()
                        .is_some_and(|methods| methods.contains(&Method::GET));
                if !method_matches && !head_fallback {
                    if let Some(methods) = &entry.methods {
                        for method in methods {
                            let name = method.as_str().to_owned();
                            if !allowed.contains(&name) {
                                allowed.push(name);
                            }
                        }
                    }
                    continue;
                }

                if let Some(server) = request.server.as_mut() {
                    server.route = Some(entry.route.clone());
                    server.params = params;
                }
                return entry.handler.call(request);
            }

            if path_matched && !allowed.is_empty() {
                let mut allow = String::new();
                for (index, name) in allowed.iter().enumerate() {
                    if index > 0 {
                        allow.push_str(", ");
                    }
                    allow.push_str(name);
                }
                let mut response = response_for_status(StatusCode::METHOD_NOT_ALLOWED);
                if let Ok(value) = HeaderValue::from_str(&allow) {
                    response.headers_mut().insert("allow", value);
                }
                return Box::pin(async move { Ok(response) });
            }

            if let Some(fallback) = &inner.fallback {
                return fallback.call(request);
            }
            Box::pin(async move { Ok(response_for_status(StatusCode::NOT_FOUND)) })
        })
    }
}

impl IntoHandler for Router {
    fn into_handler(self) -> BoxedHandler {
        let middlewares = self.inner.middlewares.clone();
        let mut handler = Router::route_handler(self.inner);
        for middleware in middlewares.into_iter().rev() {
            let inner = handler;
            handler = BoxedHandler::from_fn(move |request| {
                let next = Next::new(inner.clone());
                middleware.call(request, next)
            });
        }
        handler
    }
}

fn join_patterns(prefix: &str, pattern: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    if pattern == "/" {
        format!("{prefix}/")
    } else {
        format!("{prefix}{pattern}")
    }
}

fn compile_route(pattern: &str) -> Result<Route, Error> {
    if !pattern.starts_with('/') {
        return Err(Error::BadRequest("route pattern must start with '/'".into()));
    }
    let mut segments = Vec::new();
    let mut param_names = Vec::new();
    let trimmed = pattern.strip_prefix('/').unwrap_or(pattern);
    if !trimmed.is_empty() {
        for (index, part) in trimmed.split('/').enumerate() {
            if let Some(name) = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                if name.is_empty() || name.starts_with('*') {
                    return Err(Error::BadRequest("invalid route parameter".into()));
                }
                let index = u16::try_from(param_names.len())
                    .map_err(|_| Error::BadRequest("too many route parameters".into()))?;
                param_names.push(name.into());
                segments.push(Segment::Param(index));
            } else if let Some(name) = part.strip_prefix('*') {
                if name.is_empty() || index + 1 != trimmed.split('/').count() {
                    return Err(Error::BadRequest("invalid trailing route capture".into()));
                }
                let index = u16::try_from(param_names.len())
                    .map_err(|_| Error::BadRequest("too many route parameters".into()))?;
                param_names.push(name.into());
                segments.push(Segment::Rest(index));
            } else {
                segments.push(Segment::Static(part.into()));
            }
        }
    }
    Ok(Route {
        pattern: pattern.into(),
        segments,
        param_names,
    })
}

fn match_route(route: &Route, path: &str) -> Option<SmallVec<ParamRange, 4>> {
    if route.segments.is_empty() {
        return (path == "/").then(SmallVec::new);
    }
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    if trimmed.is_empty() {
        return None;
    }
    let parts: SmallVec<&str, 8> = trimmed.split('/').collect();
    let mut params = SmallVec::new();
    let mut part_index = 0usize;
    for (segment_index, segment) in route.segments.iter().enumerate() {
        match segment {
            Segment::Static(expected) => {
                let actual = *parts.get(part_index)?;
                if actual != expected.as_ref() {
                    return None;
                }
                part_index += 1;
            }
            Segment::Param(name_index) => {
                let actual = *parts.get(part_index)?;
                if actual.is_empty() {
                    return None;
                }
                let (start, end) = segment_range(path, &parts, part_index)?;
                params.push(ParamRange {
                    index: *name_index,
                    start,
                    end,
                });
                part_index += 1;
            }
            Segment::Rest(name_index) => {
                if segment_index + 1 != route.segments.len() {
                    return None;
                }
                let start = if part_index == parts.len() {
                    path.len() as u32
                } else {
                    part_offset(path, &parts, part_index)?
                };
                params.push(ParamRange {
                    index: *name_index,
                    start,
                    end: path.len() as u32,
                });
                part_index = parts.len();
            }
        }
    }
    (part_index == parts.len()).then_some(params)
}

fn segment_range(path: &str, parts: &[&str], index: usize) -> Option<(u32, u32)> {
    let start = part_offset(path, parts, index)?;
    Some((start, start + parts[index].len() as u32))
}

fn part_offset(_path: &str, parts: &[&str], index: usize) -> Option<u32> {
    let mut offset = 1usize;
    for (current, part) in parts.iter().enumerate() {
        if current == index {
            return u32::try_from(offset).ok();
        }
        offset += part.len() + 1;
    }
    None
}
