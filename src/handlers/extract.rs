//! The extractors of the handlers. A request that one of them refuses never
//! reaches its handler, and axum's own answer it in plain text, some with a
//! status that no operation declares, such as 415 or 422 (issue #118). These
//! answer an [`ErrorResponse`](super::models::ErrorResponse) with a declared
//! one.

use axum::body::Bytes;
use axum::extract::{self, FromRequest, FromRequestParts, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use super::models::{HandlerError, error_response};

/// A parameter of the path, all of them ids of a repository. One that is not
/// UTF-8 is no repository's: `404`, as for any other unknown id.
pub struct Path<T>(pub T);

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = HandlerError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, HandlerError> {
        match extract::Path::from_request_parts(parts, state).await {
            Ok(extract::Path(value)) => Ok(Self(value)),
            Err(refusal) => {
                let status = match refusal.status() {
                    StatusCode::BAD_REQUEST => StatusCode::NOT_FOUND,
                    ours => ours,
                };
                Err(error_response(status, refusal.body_text()).into())
            }
        }
    }
}

/// The parameters of the query string: `400` when a value is not of the type
/// of its parameter, or a parameter comes twice.
pub struct Query<T>(pub T);

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = HandlerError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, HandlerError> {
        extract::Query::try_from_uri(&parts.uri)
            .map(|extract::Query(params)| Self(params))
            .map_err(|refusal| error_response(StatusCode::BAD_REQUEST, refusal.body_text()).into())
    }
}

/// A request body in JSON: `400` when it is not JSON, does not say so in its
/// `Content-Type`, does not fit `T` or is larger than the route allows.
pub struct JsonBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = HandlerError;

    async fn from_request(request: Request, state: &S) -> Result<Self, HandlerError> {
        axum::Json::from_request(request, state)
            .await
            .map(|axum::Json(body)| Self(body))
            .map_err(|refusal| error_response(StatusCode::BAD_REQUEST, refusal.body_text()).into())
    }
}

/// A request body as it came: `413` when it is larger than the route allows,
/// `400` when it breaks off.
pub struct RawBody(pub Bytes);

impl<S> FromRequest<S> for RawBody
where
    S: Send + Sync,
{
    type Rejection = HandlerError;

    async fn from_request(request: Request, state: &S) -> Result<Self, HandlerError> {
        Bytes::from_request(request, state)
            .await
            .map(Self)
            .map_err(|refusal| error_response(refusal.status(), refusal.body_text()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::header;
    use axum::routing::{get, post};
    use tower::ServiceExt;

    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Params {
        limit: usize,
        name: String,
    }

    async fn tell(params: Params) -> String {
        format!("{} {}", params.name, params.limit)
    }

    fn app() -> Router {
        Router::new()
            .route("/repos/{id}", get(|Path(id): Path<String>| async { id }))
            .route("/query", get(|Query(p): Query<Params>| tell(p)))
            .route("/json", post(|JsonBody(p): JsonBody<Params>| tell(p)))
            .route("/raw", post(|RawBody(body): RawBody| async { body }))
            .layer(axum::extract::DefaultBodyLimit::max(64))
    }

    /// The status, the media type and the body of the answer to `request`.
    async fn answer(request: Request) -> (StatusCode, Option<String>, String) {
        let response = app().oneshot(request).await.unwrap();
        let media_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_owned());
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (
            status,
            media_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    /// Checks that `request` is answered `status`, with an `ErrorResponse`
    /// whose text has `reason`.
    async fn assert_refused(request: Request, status: StatusCode, reason: &str) {
        let what = format!("{} {}", request.method(), request.uri());
        let (got, media_type, body) = answer(request).await;
        assert_eq!(got, status, "{what}: {body}");
        assert_eq!(media_type.as_deref(), Some("application/json"), "{what}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let error = json["error"].as_str().unwrap();
        assert!(error.contains(reason), "{what}: {error}");
    }

    fn get_request(uri: &str) -> Request {
        Request::get(uri).body(Body::empty()).unwrap()
    }

    fn post_request(uri: &str, content_type: &str, body: impl Into<Body>) -> Request {
        Request::post(uri)
            .header(header::CONTENT_TYPE, content_type)
            .body(body.into())
            .unwrap()
    }

    #[tokio::test]
    async fn what_fits_reaches_the_handler() {
        for (request, body) in [
            (get_request("/repos/a%20b"), "a b"),
            (get_request("/query?limit=3&name=n"), "n 3"),
            (
                post_request("/json", "application/json", r#"{"name": "n"}"#),
                "n 0",
            ),
            (post_request("/raw", "text/plain", "anything"), "anything"),
        ] {
            let what = request.uri().to_string();
            let (status, _, got) = answer(request).await;
            assert_eq!((status, got.as_str()), (StatusCode::OK, body), "{what}");
        }
    }

    #[tokio::test]
    async fn an_id_that_is_not_utf8_is_not_found() {
        assert_refused(
            get_request("/repos/%FF"),
            StatusCode::NOT_FOUND,
            "Invalid UTF-8",
        )
        .await;
    }

    #[tokio::test]
    async fn a_query_that_does_not_fit_is_a_400() {
        for (uri, reason) in [
            ("/query?limit=x", "invalid digit"),
            ("/query?limit=-1", "invalid digit"),
            ("/query?name=a&name=b", "duplicate field `name`"),
        ] {
            assert_refused(get_request(uri), StatusCode::BAD_REQUEST, reason).await;
        }
    }

    #[tokio::test]
    async fn a_body_that_is_not_the_json_expected_is_a_400() {
        let json = "application/json";
        for (content_type, body, reason) in [
            (json, r#"{"limit": "x"}"#.to_owned(), "invalid type"),
            (json, "{bad".to_owned(), "as JSON"),
            ("text/plain", "{}".to_owned(), "Content-Type"),
            (json, " ".repeat(65), "length limit"),
        ] {
            let request = post_request("/json", content_type, body);
            assert_refused(request, StatusCode::BAD_REQUEST, reason).await;
        }
    }

    #[tokio::test]
    async fn a_raw_body_over_the_limit_is_a_413() {
        let request = post_request("/raw", "text/plain", " ".repeat(65));
        assert_refused(request, StatusCode::PAYLOAD_TOO_LARGE, "length limit").await;
    }

    #[tokio::test]
    async fn a_raw_body_that_breaks_off_is_a_400() {
        let broken = futures_util::stream::iter([
            Ok(Bytes::from_static(b"half")),
            Err(std::io::Error::other("connection reset")),
        ]);
        let request = post_request("/raw", "text/plain", Body::from_stream(broken));
        assert_refused(request, StatusCode::BAD_REQUEST, "connection reset").await;
    }
}
