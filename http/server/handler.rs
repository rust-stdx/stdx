//! Handler and middleware traits.
//!
#![allow(clippy::result_large_err)]

//! A handler is deliberately small:
//!
//! ```ignore
//! async fn hello(_req: Request) -> Result<Response, Response> {
//!     Ok(Response::from_text("hello"))
//! }
//! ```
//!
//! Middleware receives the rest of the chain as [`Next`] and either returns a
//! response or calls `next.run(request).await`.

use std::{future::Future, pin::Pin, sync::Arc};

use crate::http_types::{Request, Response};

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An HTTP request handler.
pub trait Handler: Send + Sync + 'static {
    /// The error type. It is converted into a response.
    type Error: Into<Response>;

    /// Handles one request.
    fn handle(&self, request: Request) -> impl Future<Output = Result<Response, Self::Error>> + Send;
}

impl<F, Fut, E> Handler for F
where
    F: Fn(Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Response, E>> + Send,
    E: Into<Response> + 'static,
{
    type Error = E;

    fn handle(&self, request: Request) -> impl Future<Output = Result<Response, Self::Error>> + Send {
        (self)(request)
    }
}

/// Converts a value into a type-erased handler.
pub trait IntoHandler {
    /// Returns the boxed handler.
    fn into_handler(self) -> BoxedHandler;
}

impl<H: Handler> IntoHandler for H {
    fn into_handler(self) -> BoxedHandler {
        BoxedHandler::new(self)
    }
}

/// A type-erased handler.
#[derive(Clone)]
pub struct BoxedHandler {
    inner: Arc<dyn Fn(Request) -> BoxFuture<'static, Result<Response, Response>> + Send + Sync>,
}

impl BoxedHandler {
    /// Boxes a handler.
    pub fn new<H: Handler>(handler: H) -> Self {
        let handler = Arc::new(handler);
        BoxedHandler {
            inner: Arc::new(move |request| {
                let handler = handler.clone();
                Box::pin(async move { handler.handle(request).await.map_err(Into::into) })
            }),
        }
    }

    /// Wraps a boxed function.
    pub(crate) fn from_fn<F>(f: F) -> Self
    where
        F: Fn(Request) -> BoxFuture<'static, Result<Response, Response>> + Send + Sync + 'static,
    {
        BoxedHandler {
            inner: Arc::new(f),
        }
    }

    /// Calls the handler.
    pub fn call(&self, request: Request) -> BoxFuture<'static, Result<Response, Response>> {
        (self.inner)(request)
    }
}

impl IntoHandler for BoxedHandler {
    fn into_handler(self) -> BoxedHandler {
        self
    }
}

/// The rest of the handler chain, passed to middleware.
pub struct Next(BoxedHandler);

impl Next {
    pub(crate) fn new(handler: BoxedHandler) -> Self {
        Next(handler)
    }

    /// Runs the next handler or middleware.
    pub async fn run(self, request: Request) -> Result<Response, Response> {
        self.0.call(request).await
    }
}

/// Around-style middleware.
///
/// ```ignore
/// async fn auth(req: Request, next: Next) -> Result<Response, Response> {
///     if req.headers().get("authorization").is_none() {
///         return Err(Response::from(StatusCode::UNAUTHORIZED));
///     }
///     next.run(req).await
/// }
/// ```
pub trait Middleware: Send + Sync + 'static {
    /// The error type. It is converted into a response.
    type Error: Into<Response>;

    /// Handles one request, optionally calling `next`.
    fn handle(&self, request: Request, next: Next) -> impl Future<Output = Result<Response, Self::Error>> + Send;
}

impl<F, Fut, E> Middleware for F
where
    F: Fn(Request, Next) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Response, E>> + Send,
    E: Into<Response> + 'static,
{
    type Error = E;

    fn handle(&self, request: Request, next: Next) -> impl Future<Output = Result<Response, Self::Error>> + Send {
        (self)(request, next)
    }
}

/// A boxed middleware.
#[derive(Clone)]
pub(crate) struct BoxedMiddleware {
    inner: Arc<dyn Fn(Request, Next) -> BoxFuture<'static, Result<Response, Response>> + Send + Sync>,
}

impl BoxedMiddleware {
    pub(crate) fn new<M: Middleware>(middleware: M) -> Self {
        let middleware = Arc::new(middleware);
        BoxedMiddleware {
            inner: Arc::new(move |request, next| {
                let middleware = middleware.clone();
                Box::pin(async move { middleware.handle(request, next).await.map_err(Into::into) })
            }),
        }
    }

    pub(crate) fn call(&self, request: Request, next: Next) -> BoxFuture<'static, Result<Response, Response>> {
        (self.inner)(request, next)
    }
}
