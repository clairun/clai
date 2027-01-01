//! The HTTP client for calls to a connection's address.

use std::error::Error;

use reqwest::redirect::Policy;
use reqwest::{Client, Url};

use super::types::ProviderError;

/// `Client::new()`, except that redirects are followed only within the origin
/// (scheme, host and port) the request was first sent to: it carries the API
/// key and may carry the conversation, and the user named no other address.
/// Within that origin reqwest's default limit of 10 redirects applies.
pub(super) fn client() -> Client {
    let same_origin = Policy::custom(|attempt| {
        // `previous` starts with the address first asked.
        let asked = &attempt.previous()[0];
        if attempt.url().origin() == asked.origin() {
            Policy::default().redirect(attempt)
        } else {
            let refused = RedirectRefused::new(asked, attempt.url());
            attempt.error(refused)
        }
    });
    Client::builder()
        .redirect(same_origin)
        .build()
        .expect("the default TLS and DNS setup loads, as Client::new() expects")
}

/// The error for a request [`client`] failed to complete. A refused redirect
/// is shown without reqwest's own text, which adds the full URL.
pub(super) fn request_error(error: reqwest::Error) -> ProviderError {
    match error.source().and_then(|e| e.downcast_ref()) {
        Some(RedirectRefused(message)) => ProviderError::RedirectRefused(message.clone()),
        None => ProviderError::RequestFailed(error.to_string()),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct RedirectRefused(String);

impl RedirectRefused {
    fn new(asked: &Url, target: &Url) -> Self {
        let hosts_suffice = [asked, target]
            .iter()
            .all(|url| url.scheme() == "https" && url.port().is_none());
        let name = |url: &Url| {
            let host = url.host_str().unwrap_or_default();
            match url.port() {
                _ if hosts_suffice => host.to_string(),
                // `Url::port` is `None` for the scheme's default port.
                None => format!("{}://{host}", url.scheme()),
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
            }
        };
        Self(format!(
            "The provider at {} redirected this request to {}. CLAI blocked the redirect to \
             protect your credentials and conversation. Verify the destination before updating \
             your connection's base URL.",
            name(asked),
            name(target)
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::http::{header::LOCATION, HeaderMap, StatusCode, Uri};
    use axum::response::IntoResponse;
    use tokio::net::TcpListener;

    use super::*;
    use crate::assistant::auth::ProviderSecretStorage;
    use crate::assistant::providers::retry::{retry_transient, RetryHooks, RetryStop};
    use crate::assistant::providers::tests::connection;
    use crate::assistant::providers::{fetch_models_openai_compatible, resolve_connection_adapter};
    use crate::assistant::types::{CompletionRequest, ProviderConnection};
    use crate::assistant::usage;

    /// Path, headers and body of each request a [`provider`] received.
    type Requests = Arc<Mutex<Vec<(String, HeaderMap, String)>>>;

    /// A local provider that redirects every path under `/start` to
    /// `location` and `/to/{url}` to `{url}`, and answers 200 elsewhere.
    /// Returns its origin.
    async fn provider(location: String) -> (String, Requests) {
        let requests = Requests::default();
        let seen = requests.clone();
        let router = axum::Router::new().fallback(
            move |uri: Uri, headers: HeaderMap, body: String| async move {
                let path = uri.path().to_string();
                let target = match path.strip_prefix("/to/") {
                    Some(url) => Some(url.to_string()),
                    None => path.starts_with("/start").then_some(location),
                };
                seen.lock().unwrap().push((path, headers, body));
                match target {
                    Some(url) => {
                        (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, url)]).into_response()
                    }
                    None => StatusCode::OK.into_response(),
                }
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (origin, requests)
    }

    /// Another origin: counts the connections it gets and closes each.
    async fn other_origin() -> (SocketAddr, Arc<AtomicUsize>) {
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let socket = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        });
        (address, connections)
    }

    fn connection_at(protocol: &str, brand: &str, origin: &str) -> ProviderConnection {
        let mut connection = connection(protocol, brand, "m");
        connection.base_url = Some(format!("{origin}/start"));
        connection.secret_ref = "provider-connection::redirects".into();
        ProviderSecretStorage::set_secret(&connection.secret_ref, "test-key").unwrap();
        connection
    }

    fn chat() -> CompletionRequest {
        CompletionRequest {
            run_id: "r".into(),
            session_id: "s".into(),
            model_id: "m".into(),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
            images: Default::default(),
        }
    }

    fn refusal(from: &str, to: &str) -> String {
        format!(
            "The provider at {from} redirected this request to {to}. CLAI blocked the redirect \
             to protect your credentials and conversation. Verify the destination before updating \
             your connection's base URL."
        )
    }

    #[tokio::test]
    async fn a_chat_request_follows_a_redirect_within_its_origin() {
        for (protocol, key_header, key) in [
            ("anthropic", "x-api-key", "test-key"),
            ("openai", "authorization", "Bearer test-key"),
        ] {
            let (origin, requests) = provider("/moved".into()).await;
            let connection = connection_at(protocol, protocol, &origin);
            let adapter = resolve_connection_adapter(&connection).unwrap();
            assert!(adapter.stream_completion(&connection, chat()).await.is_ok());

            let requests = requests.lock().unwrap();
            let [(_, _, first_body), (path, headers, body)] = &requests[..] else {
                panic!("{protocol}: {requests:?}");
            };
            assert_eq!(path, "/moved");
            assert_eq!(headers[key_header], key);
            assert_eq!(body, first_body);
            assert!(body.contains(r#""model":"m""#), "{body}");
        }
    }

    #[tokio::test]
    async fn a_redirect_loop_within_the_origin_ends() {
        let (origin, requests) = provider("/start/again".into()).await;
        let sent = client().get(format!("{origin}/start")).send();
        let result = tokio::time::timeout(Duration::from_secs(10), sent).await;
        assert!(result.expect("the loop ends").unwrap_err().is_redirect());
        assert_eq!(requests.lock().unwrap().len(), 11);
    }

    #[tokio::test]
    async fn a_chat_request_redirected_to_another_origin_is_refused_once() {
        let (_tmp, pool) = crate::db::test_support::workspace_pool().await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        for protocol in ["anthropic", "openai"] {
            let (other, connections) = other_origin().await;
            let (origin, requests) =
                provider(format!("http://user:password@{other}/v1/chat?token=secret")).await;
            let connection = connection_at(protocol, protocol, &origin);
            let adapter = resolve_connection_adapter(&connection).unwrap();
            let cancel = tokio_util::sync::CancellationToken::new();
            let hooks = RetryHooks::silent(&cancel);
            let result = usage::dispatched(&pool, "s", None, "chat", &connection)
                .await
                .run(retry_transient(&hooks, || {
                    adapter.stream_completion(&connection, chat())
                }))
                .await;

            assert_eq!(connections.load(Ordering::SeqCst), 0, "{protocol}");
            let Err(RetryStop::Failed(error)) = result else {
                panic!("{protocol}: the redirect was not refused");
            };
            assert_eq!(
                error.to_string(),
                format!(
                    "provider request failed: {}",
                    refusal(&origin, &format!("http://{other}"))
                )
            );
            assert_eq!(requests.lock().unwrap().len(), 1, "{protocol}");
            usage::drain(&pool).await;
            let rows = sqlx::query_as::<_, (String, String)>(
                "DELETE FROM assistant_usage RETURNING outcome, gap",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(rows, [("error".to_owned(), "interrupted".to_owned())]);
        }
    }

    #[tokio::test]
    async fn model_lists_and_the_key_check_refuse_a_redirect_to_another_origin() {
        for call in ["anthropic", "openai", "dedicated", "key"] {
            let (other, connections) = other_origin().await;
            let (origin, requests) = provider(format!("http://{other}/v1/models")).await;
            let error = match call {
                "dedicated" => {
                    let url = format!("{origin}/start/models");
                    fetch_models_openai_compatible("minimax", &url, Some("test-key"), None)
                        .await
                        .map(drop)
                }
                "key" => {
                    let connection = connection_at("openai", "openrouter", &origin);
                    let adapter = resolve_connection_adapter(&connection).unwrap();
                    adapter.validate_connection(&connection).await
                }
                protocol => {
                    let connection = connection_at(protocol, protocol, &origin);
                    let adapter = resolve_connection_adapter(&connection).unwrap();
                    adapter.list_models(&connection).await.map(drop)
                }
            }
            .unwrap_err();

            assert_eq!(connections.load(Ordering::SeqCst), 0, "{call}");
            assert!(
                matches!(&error, ProviderError::RedirectRefused(message)
                    if *message == refusal(&origin, &format!("http://{other}"))),
                "{call}: {error}"
            );
            assert_eq!(requests.lock().unwrap().len(), 1, "{call}");
        }
    }

    /// Requests `path` from `origin`, which must end in the refusal of a
    /// redirect from there to `destination`.
    async fn assert_refused(origin: &str, path: &str, destination: &str) {
        let sent = client().get(format!("{origin}{path}")).send().await;
        let error = request_error(sent.expect_err("the redirect was followed"));
        assert!(
            matches!(&error, ProviderError::RedirectRefused(message)
                if *message == refusal(origin, destination)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_redirect_to_another_host_on_the_same_port_is_refused() {
        let (origin, requests) = provider(String::new()).await;
        let other = origin.replace("127.0.0.1", "localhost");
        assert_refused(&origin, &format!("/to/{other}/moved"), &other).await;
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_redirect_to_another_scheme_on_the_same_host_and_port_is_refused() {
        let (origin, requests) = provider(String::new()).await;
        let other = origin.replace("http://", "https://");
        assert_refused(&origin, &format!("/to/{other}/moved"), &other).await;
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_redirect_that_leaves_the_origin_after_one_within_it_is_refused() {
        let (origin, requests) = provider(String::new()).await;
        let (address, connections) = other_origin().await;
        let other = format!("http://{address}");
        assert_refused(&origin, &format!("/to//to/{other}/moved"), &other).await;
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_refusal_names_hosts_alone_only_when_both_use_https_on_its_default_port() {
        for (asked, target, from, to) in [
            (
                "https://user:password@llm.example.com/v1/messages?token=secret",
                "https://user:password@api.other.example:443/v1?token=secret#part",
                "llm.example.com",
                "api.other.example",
            ),
            (
                "http://llm.example.com/v1",
                "https://llm.example.com/v1",
                "http://llm.example.com",
                "https://llm.example.com",
            ),
            (
                "https://llm.example.com/v1",
                "https://llm.example.com:8443/v1",
                "https://llm.example.com",
                "https://llm.example.com:8443",
            ),
        ] {
            let [asked, target] = [asked, target].map(|url| Url::parse(url).unwrap());
            assert_eq!(
                RedirectRefused::new(&asked, &target).to_string(),
                refusal(from, to)
            );
        }
    }

    /// The redirect names the host, so its text must not pass for the
    /// provider saying that the conversation is too long.
    #[test]
    fn a_refusal_is_not_a_context_limit() {
        let error = ProviderError::RedirectRefused(refusal("a.example", "input_too_large"));
        assert!(!error.is_context_limit());
    }
}
