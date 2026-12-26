//! The icon shown for an HTTP MCP server: `/favicon.ico` on the server's own
//! origin, else on its parent site. Each icon is fetched once and kept in one
//! file per server.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::assistant::tools::local::{fetch_public_url, WebGate};
use crate::config::{ConfigManager, McpServerTransport};

const MAX_ICON_BYTES: usize = 512 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 3;
const ASK_AGAIN_AFTER: chrono::Duration = chrono::Duration::days(7);

/// What one address gave: an image as a `data:` URL, or `None` when it
/// answered without a usable one. An error means it gave no answer to keep.
type Answer = Result<Option<String>, String>;

#[derive(Serialize, Deserialize)]
struct CachedIcon {
    origin: String,
    fetched_at: DateTime<Utc>,
    icon: Option<String>,
}

pub fn cache_dir() -> PathBuf {
    crate::paths::clai_cache_root().join("mcp-icons")
}

/// The server's icon as a `data:` URL, or `None` when it has none to show. An
/// error means that is not known yet, and a later call may find one.
pub async fn server_icon(
    cache_dir: &Path,
    config: &Mutex<ConfigManager>,
    id: &str,
) -> Result<Option<String>, String> {
    let server = config
        .lock()
        .map_err(|e| format!("Lock error: {}", e))?
        .get_mcp_server(id)
        .ok_or_else(|| format!("MCP server not found: {}", id))?;
    let Some(url) = http_url(&server.transport) else {
        return Ok(None);
    };
    // The origin leaves out any user name and password in the URL.
    let origin = url.origin().ascii_serialization();
    let file = cache_file(cache_dir, id)?;

    if let Some(icon) = read_cached(&file, &origin) {
        return Ok(icon);
    }

    let parent = parent_site(&url);
    let (icon, settled) = first_icon(
        fetch_from_origin(&origin),
        parent.as_deref().map(fetch_from_parent),
    )
    .await;
    if !settled {
        return icon
            .map(Some)
            .ok_or_else(|| "No answer for the MCP server icon".to_string());
    }

    // Under the config lock, so that a server deleted or moved to another
    // origin during the fetch does not get a file for the old one.
    let config = config.lock().map_err(|e| format!("Lock error: {}", e))?;
    let current = config
        .get_mcp_server(id)
        .and_then(|server| http_url(&server.transport));
    if current.is_some_and(|url| url.origin().ascii_serialization() == origin) {
        let cached = CachedIcon {
            origin,
            fetched_at: Utc::now(),
            icon: icon.clone(),
        };
        if let Err(error) = write_cached(&file, &cached) {
            tracing::warn!(%error, file = %file.display(), "Failed to cache MCP server icon");
        }
    }
    Ok(icon)
}

/// Deletes the icon kept for a server. Call it once the server is out of the
/// config.
pub fn remove_cached(cache_dir: &Path, id: &str) {
    let removed = cache_file(cache_dir, id).and_then(|file| match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    });
    if let Err(error) = removed {
        tracing::warn!(%error, "Failed to delete cached MCP server icon");
    }
}

fn http_url(transport: &McpServerTransport) -> Option<Url> {
    let McpServerTransport::Http { url, .. } = transport else {
        return None;
    };
    Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}

/// The registrable domain above the URL's host, by the public suffix list.
/// `None` for an IP address, a local name, a host that is itself registrable,
/// and a customer's name on shared hosting such as `user.github.io`.
fn parent_site(url: &Url) -> Option<String> {
    let host = url.domain()?.trim_end_matches('.');
    let parent = psl::domain(host.as_bytes())?;
    if !parent.suffix().is_known() || parent.as_bytes() == host.as_bytes() {
        return None;
    }
    String::from_utf8(parent.as_bytes().to_vec()).ok()
}

/// The first icon found, and whether the result may be kept: not when an
/// address asked on the way gave no answer, as it may have an icon later.
async fn first_icon(
    own: impl Future<Output = Answer>,
    parent: Option<impl Future<Output = Answer>>,
) -> (Option<String>, bool) {
    let own = own.await;
    let (Ok(None) | Err(_), Some(parent)) = (&own, parent) else {
        let settled = own.is_ok();
        return (own.unwrap_or_default(), settled);
    };
    let parent = parent.await;
    let settled = own.is_ok() && parent.is_ok();
    (parent.unwrap_or_default(), settled)
}

/// Asks the MCP server's own origin, which may be a private address as the
/// server itself may be. Only redirects within that origin are followed: the
/// user named no other site, and another one may be a private address.
async fn fetch_from_origin(origin: &str) -> Answer {
    within_time_limit(async {
        let same_origin = reqwest::redirect::Policy::custom(|attempt| {
            // `previous` starts with the address first asked.
            let previous = attempt.previous();
            let stays = attempt.url().origin() == previous[0].origin();
            if stays && previous.len() <= MAX_REDIRECTS {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });
        let client = reqwest::Client::builder()
            .redirect(same_origin)
            .referer(false)
            .build()
            .map_err(|e| e.to_string())?;
        let response = client
            .get(format!("{origin}/favicon.ico"))
            .header("User-Agent", "CLAI/1.0")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        read_icon(response).await
    })
    .await
}

/// Asks the parent site, which the user never named: public addresses only.
async fn fetch_from_parent(parent: &str) -> Answer {
    within_time_limit(async {
        let url =
            Url::parse(&format!("https://{parent}/favicon.ico")).map_err(|e| e.to_string())?;
        let timeout_ms = TIME_LIMIT.as_millis() as u64;
        read_icon(fetch_public_url(url, timeout_ms, WebGate::AnyHost).await?).await
    })
    .await
}

async fn within_time_limit(fetch: impl Future<Output = Answer>) -> Answer {
    let answer = tokio::time::timeout(TIME_LIMIT, fetch)
        .await
        .unwrap_or_else(|_| Err("timed out".to_string()));
    if let Err(error) = &answer {
        tracing::debug!(%error, "No answer for an MCP server icon");
    }
    answer
}

async fn read_icon(mut response: reqwest::Response) -> Answer {
    let status = response.status();
    if status.is_server_error() {
        return Err(format!("HTTP {status}"));
    }
    if !status.is_success() {
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_ICON_BYTES {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(image_type(&body).map(|mime| {
        let data = base64::engine::general_purpose::STANDARD.encode(&body);
        format!("data:{mime};base64,{data}")
    }))
}

/// The image type by its first bytes, whatever the site claims. SVG is left
/// out on purpose: it is markup from an untrusted site.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', ..] => Some("image/png"),
        [0, 0, 1, 0, ..] => Some("image/x-icon"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

fn cache_file(cache_dir: &Path, id: &str) -> Result<PathBuf, String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if id.is_empty() || !id.chars().all(plain) {
        return Err(format!("MCP server id cannot name a file: {id}"));
    }
    Ok(cache_dir.join(format!("{id}.json")))
}

/// What the file says for this origin; `None` when the icon must be fetched.
fn read_cached(file: &Path, origin: &str) -> Option<Option<String>> {
    let cached: CachedIcon = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let current = cached.origin == origin
        && (cached.icon.is_some() || Utc::now() - cached.fetched_at < ASK_AGAIN_AFTER);
    current.then_some(cached.icon)
}

fn write_cached(file: &Path, cached: &CachedIcon) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, serde_json::to_vec(cached)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{McpEnvVar, McpServerConfig};
    use axum::body::Bytes;
    use axum::http::{header, HeaderMap, StatusCode, Uri};
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";
    const PNG_URL: &str = "data:image/png;base64,iVBORw0KGgpyZXN0";

    /// A local site that keeps the headers it was sent.
    struct Site {
        origin: String,
        requests: Arc<Mutex<Vec<HeaderMap>>>,
        /// Replies wait for a permit; there are plenty unless a test takes them.
        replies: Arc<Semaphore>,
    }

    impl Site {
        /// Gives every request the same reply.
        async fn start(status: u16, body: impl Into<Bytes>) -> Self {
            let body = body.into();
            Self::serve(move |_| (status, "/icon.png".into(), body.clone())).await
        }

        /// Has its icon at `/icon.png` and redirects `/favicon.ico`.
        async fn redirecting_to(location: String) -> Self {
            Self::serve(move |path| match path {
                "/icon.png" => (200, String::new(), PNG.into()),
                _ => (302, location.clone(), Bytes::new()),
            })
            .await
        }

        /// `reply` gives the status, the Location header and the body for a path.
        async fn serve(
            reply: impl Fn(&str) -> (u16, String, Bytes) + Clone + Send + Sync + 'static,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Semaphore::new(100));
            let (seen, permits) = (requests.clone(), replies.clone());
            let handler = move |uri: Uri, headers: HeaderMap| async move {
                seen.lock().unwrap().push(headers);
                permits.acquire().await.unwrap().forget();
                let (status, location, body) = reply(uri.path());
                // Only a redirect status makes the client look at Location.
                let location = [(header::LOCATION, location)];
                (StatusCode::from_u16(status).unwrap(), location, body)
            };
            let router = axum::Router::new().fallback(handler);
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self {
                origin,
                requests,
                replies,
            }
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    /// A config with one server, `srv`, and an empty icon cache.
    struct Fixture {
        dir: tempfile::TempDir,
        config: Mutex<ConfigManager>,
    }

    impl Fixture {
        fn new(transport: McpServerTransport) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut server = McpServerConfig::new("Server".into(), transport);
            server.id = "srv".into();
            let config = crate::AppConfig {
                mcp_servers: vec![server],
                ..Default::default()
            };
            let manager = ConfigManager::new_for_tests(config, dir.path().join("config.json"));
            Self {
                dir,
                config: Mutex::new(manager),
            }
        }

        fn http(origin: &str) -> Self {
            Self::new(http(&format!("{origin}/mcp")))
        }

        async fn icon(&self) -> Option<String> {
            server_icon(self.dir.path(), &self.config, "srv")
                .await
                .unwrap()
        }

        fn move_to(&self, origin: &str) {
            self.config
                .lock()
                .unwrap()
                .update_mcp_server("srv", |server| server.transport = http(origin))
                .unwrap();
        }

        /// Makes `change` while the icon is on its way from `site`.
        async fn change_during_fetch(&self, site: &Site, change: impl FnOnce()) {
            let asked_before = site.request_count();
            site.replies.forget_permits(usize::MAX);
            let change = async {
                while site.request_count() == asked_before {
                    tokio::task::yield_now().await;
                }
                change();
                site.replies.add_permits(1);
            };
            tokio::join!(self.icon(), change);
        }

        fn file(&self) -> PathBuf {
            self.dir.path().join("srv.json")
        }
    }

    fn http(url: &str) -> McpServerTransport {
        McpServerTransport::Http {
            url: url.into(),
            headers: vec![],
        }
    }

    #[test]
    fn the_parent_site_is_the_registrable_domain_above_the_host() {
        for (host, parent) in [
            ("mcp.cloudflare.com", Some("cloudflare.com")),
            ("a.b.cloudflare.com:8443", Some("cloudflare.com")),
            ("mcp.foo.co.uk", Some("foo.co.uk")),
            ("mcp.foo.co.uk.", Some("foo.co.uk")),
            ("foo.co.uk", None),
            ("foo.co.uk.", None),
            ("co.uk", None),
            ("user.github.io", None),
            ("x.workers.dev", None),
            ("192.168.1.5", None),
            ("[::1]", None),
            ("localhost", None),
            ("nas", None),
            ("mcp.nas.local", None),
            ("mcp.x.internal", None),
        ] {
            let url = Url::parse(&format!("https://{host}/mcp")).unwrap();
            assert_eq!(parent_site(&url).as_deref(), parent, "{host}");
        }
    }

    #[test]
    fn an_image_is_known_by_its_first_bytes() {
        let cases: [(&[u8], Option<&str>); 10] = [
            (PNG, Some("image/png")),
            (b"\0\0\x01\0\x01\0", Some("image/x-icon")),
            (b"\xFF\xD8\xFF\xE0", Some("image/jpeg")),
            (b"GIF87a", Some("image/gif")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF\x01\x02\x03\x04WEBPVP8 ", Some("image/webp")),
            (b"RIFF\x01\x02\x03\x04WAVE", None),
            (b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>", None),
            (b"<!doctype html>", None),
            (b"", None),
        ];
        for (bytes, mime) in cases {
            assert_eq!(image_type(bytes), mime, "{bytes:?}");
        }
    }

    #[tokio::test]
    async fn the_parent_is_asked_only_without_an_own_icon_and_a_missing_answer_is_not_kept() {
        let icon = |name: &str| Ok(Some(name.to_string()));
        let none = || Ok(None);
        let down = || Err("down".to_string());
        for (own, parent, expected) in [
            (none(), Some(icon("parent")), (Some("parent"), true)),
            (none(), Some(none()), (None, true)),
            (none(), Some(down()), (None, false)),
            (none(), None, (None, true)),
            (down(), Some(icon("parent")), (Some("parent"), false)),
            (down(), Some(none()), (None, false)),
            (down(), None, (None, false)),
        ] {
            let case = format!("{own:?} {parent:?}");
            let (icon, settled) =
                first_icon(async { own }, parent.map(|parent| async { parent })).await;
            assert_eq!((icon.as_deref(), settled), expected, "{case}");
        }

        let not_asked = async { panic!("the parent was asked") };
        assert_eq!(
            first_icon(async { icon("own") }, Some(not_asked)).await,
            (Some("own".to_string()), true)
        );
    }

    #[tokio::test]
    async fn a_found_icon_is_fetched_once_and_without_credentials() {
        let site = Site::start(200, PNG).await;
        let url = site.origin.replace("http://", "http://user:password@");
        let fixture = Fixture::new(McpServerTransport::Http {
            url: format!("{url}/mcp?key=secret"),
            headers: vec![McpEnvVar {
                key: "X-Api-Key".into(),
                value: Some("secret".into()),
                secret_ref: None,
                secret: false,
            }],
        });

        assert_eq!(fixture.icon().await.as_deref(), Some(PNG_URL));
        assert_eq!(fixture.icon().await.as_deref(), Some(PNG_URL));

        let requests = site.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let mut sent: Vec<_> = requests[0].keys().map(|name| name.as_str()).collect();
        sent.sort_unstable();
        assert_eq!(sent, ["accept", "accept-encoding", "host", "user-agent"]);
    }

    #[tokio::test]
    async fn an_answer_without_a_usable_image_is_kept_for_a_week() {
        let mut too_big = PNG.to_vec();
        too_big.resize(MAX_ICON_BYTES + 1, 0);
        for (status, body) in [
            (404, PNG.to_vec()),
            (200, b"<!doctype html>".to_vec()),
            (200, too_big),
        ] {
            let site = Site::start(status, body).await;
            let fixture = Fixture::http(&site.origin);
            assert_eq!(fixture.icon().await, None, "{status}");
            assert_eq!(fixture.icon().await, None, "{status}");
            assert_eq!(site.request_count(), 1, "{status}");

            let mut cached: CachedIcon =
                serde_json::from_slice(&std::fs::read(fixture.file()).unwrap()).unwrap();
            cached.fetched_at -= ASK_AGAIN_AFTER;
            write_cached(&fixture.file(), &cached).unwrap();
            assert_eq!(fixture.icon().await, None, "{status}");
            assert_eq!(site.request_count(), 2, "{status}");
        }
    }

    #[tokio::test]
    async fn an_icon_of_exactly_the_size_limit_is_accepted() {
        let mut body = PNG.to_vec();
        body.resize(MAX_ICON_BYTES, 0);
        let site = Site::start(200, body).await;
        assert!(Fixture::http(&site.origin).icon().await.is_some());
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_reached_leaves_no_file() {
        let failing = Site::start(503, PNG).await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);

        for origin in [&failing.origin, &closed] {
            let fixture = Fixture::http(origin);
            let icon = server_icon(fixture.dir.path(), &fixture.config, "srv").await;
            assert!(icon.is_err(), "{origin}: {icon:?}");
            assert!(!fixture.file().exists(), "{origin}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_that_never_answers_is_given_up() {
        let answer = within_time_limit(std::future::pending()).await;
        assert_eq!(answer, Err("timed out".to_string()));
    }

    #[tokio::test]
    async fn a_new_origin_is_fetched_again() {
        let old = Site::start(404, "").await;
        let new = Site::start(200, PNG).await;
        let fixture = Fixture::http(&old.origin);
        assert_eq!(fixture.icon().await, None);

        fixture.move_to(&new.origin);
        assert_eq!(fixture.icon().await.as_deref(), Some(PNG_URL));
        assert_eq!(fixture.icon().await.as_deref(), Some(PNG_URL));
        assert_eq!((old.request_count(), new.request_count()), (1, 1));
    }

    #[tokio::test]
    async fn a_redirect_is_followed_only_within_the_origin() {
        let site = Site::redirecting_to("/icon.png".into()).await;
        let fixture = Fixture::http(&site.origin);
        assert_eq!(fixture.icon().await.as_deref(), Some(PNG_URL));
        let sent = site.requests.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert!(!sent[1].contains_key(header::REFERER));

        let other = Site::start(200, PNG).await;
        let site = Site::redirecting_to(format!("{}/icon.png", other.origin)).await;
        let fixture = Fixture::http(&site.origin);
        assert_eq!(fixture.icon().await, None);
        assert_eq!((site.request_count(), other.request_count()), (1, 0));
        assert!(fixture.file().exists());
    }

    #[tokio::test]
    async fn endless_redirects_are_given_up() {
        let site = Site::redirecting_to("/again".into()).await;
        assert_eq!(Fixture::http(&site.origin).icon().await, None);
        assert_eq!(site.request_count(), 1 + MAX_REDIRECTS);
    }

    #[tokio::test]
    async fn an_origin_left_during_the_fetch_gets_no_file() {
        let site = Site::start(200, PNG).await;
        let fixture = Fixture::http(&site.origin);
        fixture
            .change_during_fetch(&site, || fixture.move_to("http://127.0.0.1:9"))
            .await;
        assert!(!fixture.file().exists());
    }

    #[tokio::test]
    async fn a_deleted_server_keeps_no_file() {
        let site = Site::start(200, PNG).await;
        let fixture = Fixture::http(&site.origin);
        fixture.icon().await;
        assert!(fixture.file().exists());
        remove_cached(fixture.dir.path(), "srv");
        assert!(!fixture.file().exists());

        let delete = || {
            let removed = fixture.config.lock().unwrap().remove_mcp_server("srv");
            assert!(removed.unwrap());
            remove_cached(fixture.dir.path(), "srv");
        };
        fixture.change_during_fetch(&site, delete).await;
        assert!(!fixture.file().exists());
    }

    #[tokio::test]
    async fn a_command_started_server_has_no_icon() {
        let fixture = Fixture::new(McpServerTransport::Stdio {
            command: "uvx".into(),
            args: vec![],
            env: vec![],
        });
        assert_eq!(fixture.icon().await, None);
        assert!(!fixture.file().exists());
    }

    #[tokio::test]
    async fn the_parent_site_is_never_a_private_address() {
        let site = Site::start(200, PNG).await;
        let host = site.origin.strip_prefix("http://").unwrap();
        let error = fetch_from_parent(host).await.unwrap_err();
        assert!(error.contains("private/local"), "{error}");
        assert_eq!(site.request_count(), 0);
    }

    #[test]
    fn a_server_id_cannot_lead_out_of_the_cache() {
        let dir = Path::new("cache");
        assert_eq!(cache_file(dir, "a-1_B"), Ok(dir.join("a-1_B.json")));
        for id in ["", "..", "../config", "a/b", "a\\b", "C:x"] {
            assert!(cache_file(dir, id).is_err(), "{id}");
        }
    }
}
