use std::path::PathBuf;

use http::{Client as HttpClient, Method, StatusCode};
use json::{DecodeOwned, Encode};
use tokio::sync::Mutex;
use tracing::debug;

use crate::error::Error;

pub struct Client {
    socket_path: PathBuf,
    // we use the interior mutability pattern to avoid users needing to make the client mut
    // each time they want to send a request.
    // See here to learn more about the Interior Mutability Pattern
    // https://doc.rust-lang.org/book/ch15-05-interior-mutability.html
    client: Mutex<Option<HttpClient>>,
}

impl Client {
    pub fn new(socket_path: Option<&str>) -> Client {
        let socket_path = socket_path.unwrap_or("/var/run/docker.sock");
        let socket_path = PathBuf::from(socket_path);

        return Client {
            socket_path,
            client: Mutex::new(None),
        };
    }

    /// connect to the docker host.
    /// Note that you don't necessarily need to call `connect`. The client automatically connects
    /// to the Docker host on the first request if `connect` is not called before.
    pub async fn connect(&self) -> Result<(), Error> {
        if self.client.lock().await.is_some() {
            return Ok(());
        }

        let client = HttpClient::new()
            .base_url("http://docker")
            .unix_socket(&self.socket_path)
            .build()
            .map_err(|err| Error::Connecting(err.into()))?;
        debug!("connection configured");
        self.client.lock().await.replace(client);

        return Ok(());
    }

    pub(crate) async fn send_request<R: DecodeOwned, B: Encode>(
        &self,
        path: &str,
        query: Option<String>,
        body: Option<B>,
    ) -> Result<R, Error> {
        if self.client.lock().await.is_none() {
            self.connect().await?;
        }

        let path_and_query = match query {
            Some(query) => format!("{path}?{query}"),
            None => path.to_string(),
        };

        let body = body
            .map(|body_data| Ok::<_, core::convert::Infallible>(json::to_vec(&body_data)))
            .unwrap_or(Ok(Vec::new()))
            .map_err(|err| Error::Unspecified(format!("encoding body to JSON: {err}")))?;

        let request = http::Request::new(Method::GET, path_and_query)
            .map_err(|error| Error::Unspecified(format!("invalid docker request URL: {error}")))?
            .header("content-type", "application/json")
            .with_body(body);

        let client = {
            let guard = self.client.lock().await;
            guard
                .as_ref()
                .cloned()
                .ok_or_else(|| Error::Unspecified("docker client is not connected".to_string()))?
        };
        let response = client
            .send(request)
            .await
            .map_err(|err| Error::Unspecified(format!("sending request: {err}")))?;

        if response.status() != StatusCode::OK {
            return Err(Error::Unspecified(format!(
                "received not OK status code: {}",
                response.status()
            )));
        }

        let response_body = response
            .bytes()
            .await
            .map_err(|err| Error::Unspecified(format!("reading response: {err}")))?;
        let res = json::from_slice_owned(&response_body)
            .map_err(|err| Error::Unspecified(format!("parsing response: {err}")))?;

        return Ok(res);
    }
}
