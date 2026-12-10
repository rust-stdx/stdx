use http::Method;
use json::{DecodeOwned, Encode};

pub struct Client {
    pub http_client: http::Client,
    pub api_base_url: &'static str,
    pub account_api_token: Option<String>,
}

#[derive(Clone, Debug, json::Decode, json::Encode)]
#[json(rename_all = "PascalCase")]
pub struct ApiError {
    pub error_code: i64,
    pub message: String,
}

pub struct SendRequestInput<B: Encode> {
    pub method: Method,
    pub url: String,
    pub body: B,
    pub server_token: Option<String>,
}

impl Client {
    /// Builds a client for the Postmark API.
    pub fn new(http_client: http::Client, account_api_token: Option<String>) -> Client {
        return Client {
            http_client,
            api_base_url: "https://api.postmarkapp.com",
            account_api_token,
        };
    }

    pub(crate) async fn send_request<B: Encode, R: DecodeOwned>(
        &self,
        input: SendRequestInput<B>,
    ) -> Result<R, ApiError> {
        let url = format!("{}{}", self.api_base_url, input.url);
        let mut request = http::Request::new(input.method, url)
            .map_err(|error| ApiError {
                error_code: 0,
                message: format!("postmark: invalid request URL: {error}"),
            })?
            .header("accept", "application/json")
            .header("content-type", "application/json");
        if let Some(server_api_token) = input.server_token {
            request = request.header("x-postmark-server-token", server_api_token);
        } else if let Some(account_api_token) = &self.account_api_token {
            request = request.header("x-postmark-account-token", account_api_token.as_str());
        }

        let res = self
            .http_client
            .send(request.with_body(json::to_vec(&input.body)))
            .await
            .map_err(|err| ApiError {
                error_code: 0,
                message: format!("postmark: error sending request: {err}"),
            })?;

        if res.status().as_u16() > 399 {
            let body = res.bytes().await.map_err(|err| ApiError {
                error_code: 0,
                message: format!("postmark: error reading error response: {err}"),
            })?;
            let err: ApiError = ApiError::decode_owned(&body).map_err(|err| ApiError {
                error_code: 0,
                message: format!("postmark: error parsing error response: {err}"),
            })?;
            return Err(err);
        }

        let body = res.bytes().await.map_err(|err| ApiError {
            error_code: 0,
            message: format!("postmark: error reading response: {err}"),
        })?;
        let res: R = R::decode_owned(&body).map_err(|err| ApiError {
            error_code: 0,
            message: format!("postmark: error parsing response: {err}"),
        })?;

        return Ok(res);
    }
}
