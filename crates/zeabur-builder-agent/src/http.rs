//! The HTTP client Rig sends model requests through: [`zeabur_builder_http`], as the rest of
//! Builder uses. Rig's bundled client would add reqwest and `webpki-root-certs`, which the
//! dependency policy bans.

use bytes::Bytes;
use futures_util::StreamExt as _;
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use rig_core::http_client::{
    BoxError, BoxedStream, Error, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    Result, StreamingResponse,
};

/// The largest response body read whole: a model reply or an error.
const MAX_BODY: usize = 16 << 20;

/// Why a client could not be built or a request failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClientError {
    #[error(transparent)]
    Setup(#[from] zeabur_builder_http::ClientError),
    #[error("{0}")]
    Request(#[from] http::Error),
    #[error("{0}")]
    Send(#[from] hyper_util::client::legacy::Error),
    #[error("{0}")]
    Body(#[from] Error),
}

/// A request body and its media type.
#[derive(Debug)]
pub(crate) struct Body {
    pub(crate) content_type: &'static str,
    pub(crate) bytes: Vec<u8>,
}

impl Body {
    /// `value` as JSON.
    pub(crate) fn json(value: &impl serde::Serialize) -> Self {
        Self {
            content_type: "application/json",
            // A token request holds only strings, so serialization cannot fail.
            bytes: serde_json::to_vec(value).unwrap_or_default(),
        }
    }

    /// `fields` as `application/x-www-form-urlencoded`, in order.
    pub(crate) fn form<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            content_type: "application/x-www-form-urlencoded",
            bytes: form_urlencoded::Serializer::new(String::new())
                .extend_pairs(fields)
                .finish()
                .into_bytes(),
        }
    }
}

/// An HTTPS client for model APIs.
#[derive(Debug, Clone)]
pub(crate) struct HyperClient {
    client: zeabur_builder_http::HttpClient,
}

impl HyperClient {
    /// A client that trusts the system's CA bundle.
    pub(crate) fn new() -> std::result::Result<Self, ClientError> {
        Ok(Self {
            client: zeabur_builder_http::client(zeabur_builder_http::connector(), None)?,
        })
    }

    /// Posts `body` to `url` and returns the status and the reply, whatever the status.
    pub(crate) async fn post(
        &self,
        url: &str,
        body: Body,
    ) -> std::result::Result<(http::StatusCode, Bytes), ClientError> {
        let req = Request::post(url)
            .header(http::header::CONTENT_TYPE, body.content_type)
            .body(Full::new(Bytes::from(body.bytes)))?;
        let response = self.client.request(req).await?;
        let status = response.status();
        let reply = read(response.into_body()).await?;
        Ok((status, reply))
    }

    /// Sends `req` and returns the response, or the error a non-success status makes.
    async fn exchange(&self, req: Request<Full<Bytes>>) -> Result<Response<hyper::body::Incoming>> {
        let response = self.client.request(req).await.map_err(Error::transient)?;
        if response.status().is_success() {
            return Ok(response);
        }
        let (parts, body) = response.into_parts();
        let body = read(body).await?;
        Err(Error::non_success_with_details(
            parts.status,
            parts.headers,
            String::from_utf8_lossy(&body).into_owned(),
        ))
    }
}

/// Reads a whole body, at most [`MAX_BODY`] bytes.
async fn read(body: hyper::body::Incoming) -> Result<Bytes> {
    Ok(Limited::new(body, MAX_BODY)
        .collect()
        .await
        .map_err(body_error)?
        .to_bytes())
}

/// A body that is too long fails the same way again; any other body error is the connection's.
fn body_error(error: BoxError) -> Error {
    if error.is::<LengthLimitError>() {
        Error::permanent(error)
    } else {
        Error::transient(error)
    }
}

impl HttpClientExt for HyperClient {
    fn send(
        &self,
        req: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        let client = self.clone();
        let req = req.map(Full::new);
        async move {
            let (parts, body) = client.exchange(req).await?.into_parts();
            let body: LazyBody = Box::pin(read(body));
            Ok(Response::from_parts(parts, body))
        }
    }

    fn send_multipart(
        &self,
        req: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        let (mut parts, form) = req.into_parts();
        let (boundary, body) = form.encode();
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let req = http::HeaderValue::try_from(content_type)
            .map(|value| {
                parts.headers.insert(http::header::CONTENT_TYPE, value);
                Request::from_parts(parts, body)
            })
            .map_err(|e| Error::from(http::Error::from(e)));
        let client = self.clone();
        async move { client.send(req?).await }
    }

    fn send_streaming(
        &self,
        req: Request<Bytes>,
    ) -> impl Future<Output = Result<StreamingResponse>> + Send {
        let client = self.clone();
        let req = req.map(Full::new);
        async move {
            let (parts, body) = client.exchange(req).await?.into_parts();
            let stream: BoxedStream = Box::pin(
                body.into_data_stream()
                    .map(|chunk| chunk.map_err(Error::transient)),
            );
            Ok(Response::from_parts(parts, stream))
        }
    }
}
