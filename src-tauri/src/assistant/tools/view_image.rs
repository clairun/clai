//! `view_image`: shows the model a picture file the agent may read.
//!
//! The tool stores a copy and returns a reference to it in `image`, never the
//! picture itself. Each connection type then delivers that copy in the form
//! its model accepts, and [`split_picture`] turns the result into what the
//! conversation keeps.

use std::io;
use std::path::Path;
use std::process::Stdio;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use super::local::filesystem_policy;
use super::ToolExecutionContext;
use crate::assistant::engine::AssistantDeps;
use crate::assistant::types::ContentPart;
use crate::assistant::{display, image_store, providers, repository};
use crate::config::ShellAccessMode;
use crate::providers::{get_host_command, is_flatpak};

pub const VIEW_IMAGE: &str = "view_image";

/// Encoded, this stays under the lowest documented provider limit: 5 MB of
/// base64 per picture on Amazon Bedrock.
const MAX_BYTES: u64 = 3_500_000;
/// The Claude API rejects a picture with a longer side.
const MAX_SIDE_PX: u32 = 8000;

const MODEL_CANNOT_SEE: &str = "This model cannot see images, so nothing was read or sent. Use another way to check the file, or ask the user to switch model.";

#[derive(Debug, Deserialize)]
pub struct ViewImageParams {
    path: String,
}

pub async fn execute(
    deps: &AssistantDeps,
    context: &ToolExecutionContext,
    params: ViewImageParams,
) -> Result<Value, String> {
    if matches!(
        context.run_context.execution.shell.mode,
        ShellAccessMode::Off
    ) {
        return Err("Shell access is disabled for this agent".to_string());
    }

    let run = repository::get_run(&deps.pool, &context.run_id).await?;
    let connection = run.and_then(|run| deps.provider_connection(&run.connection_id));
    if !connection.is_some_and(|connection| providers::connection_supports_images(&connection)) {
        return Err(MODEL_CANNOT_SEE.to_string());
    }

    let path = params.path;
    let file = filesystem_policy(context)?
        .authorize_read(&path)
        .map_err(|error| {
            format!("{error}. To ask the user for access, call `fs_request_grant`.")
        })?;
    let bytes = read_picture_file(&file)
        .await
        .map_err(|error| format!("{path} {error}"))?;
    let (media_type, width, height) = picture_header(&bytes).ok_or_else(|| {
        format!("{path} is not a PNG, JPEG, GIF or WebP picture, judging by its content.")
    })?;
    if width.max(height) > MAX_SIDE_PX {
        return Err(format!(
            "{path} is {width}x{height} px; the limit is {MAX_SIDE_PX} px per side. Scale it down with the shell first."
        ));
    }

    let stored = image_store::store_image(
        &context.run_context.workspace_root,
        &bytes,
        media_type,
        Some(path.clone()),
    )?;
    Ok(json!({
        "path": path,
        "mediaType": media_type,
        "width": width,
        "height": height,
        "bytes": bytes.len(),
        "image": ContentPart::Image {
            id: stored.id,
            path: stored.path,
            media_type: stored.media_type,
            filename: stored.filename,
            width: Some(width),
            height: Some(height),
        },
    }))
}

/// The bytes of a regular file within [`MAX_BYTES`]. Errors read after the
/// file's name.
async fn read_picture_file(file: &Path) -> Result<Vec<u8>, String> {
    // Read where `authorize_read` resolved the path: under Flatpak that is the
    // host, where the same path can name another file than in the app.
    let read = if is_flatpak() {
        read_on_host(file).await
    } else {
        read_in_app(file).await
    };
    let (size, bytes) = read.map_err(|error| format!("could not be read: {error}"))?;
    if size > MAX_BYTES {
        return Err(format!(
            "is {size} bytes; the limit is {MAX_BYTES} bytes. Scale it down with the shell first."
        ));
    }
    Ok(bytes)
}

/// The size of a regular file and its first [`MAX_BYTES`] bytes.
async fn read_in_app(file: &Path) -> io::Result<(u64, Vec<u8>)> {
    // Checked before opening: opening a pipe would wait for a writer.
    let metadata = tokio::fs::metadata(file).await?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    tokio::fs::File::open(file)
        .await?
        .take(MAX_BYTES)
        .read_to_end(&mut bytes)
        .await?;
    Ok((metadata.len(), bytes))
}

/// [`read_in_app`] for a file of the host, from inside Flatpak.
async fn read_on_host(file: &Path) -> io::Result<(u64, Vec<u8>)> {
    // Prints the size on a line of its own, then the bytes.
    const SCRIPT: &str = r#"[ -f "$1" ] || { echo "not a regular file" >&2; exit 1; }
stat -c %s "$1" && head -c "$2" "$1""#;
    let output = tokio::process::Command::from(get_host_command("sh"))
        .args(["-c", SCRIPT, "sh"])
        .arg(file)
        .arg(MAX_BYTES.to_string())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(reason.trim().to_string()));
    }
    let mut answer = output.stdout.splitn(2, |byte| *byte == b'\n');
    let size = answer
        .next()
        .and_then(|line| std::str::from_utf8(line).ok()?.parse().ok());
    match (size, answer.next()) {
        (Some(size), Some(bytes)) => Ok((size, bytes.to_vec())),
        _ => Err(io::Error::other("invalid answer from the host")),
    }
}

/// The media type, width and height a picture file declares, or `None` when
/// it is not one of the four formats or ends before its size.
fn picture_header(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let (media_type, (width, height)) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", png_size(bytes)?)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        ("image/jpeg", jpeg_size(bytes)?)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", (le(bytes, 6, 2)?, le(bytes, 8, 2)?))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        ("image/webp", webp_size(bytes)?)
    } else {
        return None;
    };
    (width > 0 && height > 0).then_some((media_type, width, height))
}

fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    (bytes.get(12..16)? == b"IHDR").then_some(())?;
    Some((be(bytes, 16, 4)?, be(bytes, 20, 4)?))
}

/// Walks the segments to the frame header, which holds the size.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        match *bytes.get(at + 1)? {
            // Padding before a marker.
            0xff => at += 1,
            // Frame headers; C4, C8 and CC in their range are other segments.
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                return Some((be(bytes, at + 7, 2)?, be(bytes, at + 5, 2)?));
            }
            // Picture data or the end, with no frame header before it.
            0xd9 | 0xda => return None,
            _ => at += 2 + usize::try_from(be(bytes, at + 2, 2)?).ok()?,
        }
    }
}

fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8 " => Some((le(bytes, 26, 2)? & 0x3fff, le(bytes, 28, 2)? & 0x3fff)),
        b"VP8L" => {
            let packed = le(bytes, 21, 4)?;
            Some(((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((le(bytes, 24, 3)? + 1, le(bytes, 27, 3)? + 1)),
        _ => None,
    }
}

/// The big-endian number in `len` (at most 4) bytes at `at`.
fn be(bytes: &[u8], at: usize, len: usize) -> Option<u32> {
    let field = bytes.get(at..at + len)?;
    Some(field.iter().fold(0, |n, byte| n << 8 | u32::from(*byte)))
}

/// The little-endian number in `len` (at most 4) bytes at `at`.
fn le(bytes: &[u8], at: usize, len: usize) -> Option<u32> {
    let field = bytes.get(at..at + len)?;
    Some(
        field
            .iter()
            .rev()
            .fold(0, |n, byte| n << 8 | u32::from(*byte)),
    )
}

/// Splits a `view_image` result into its text and the reference to the stored
/// picture. The result is the tool's own answer or a CLI's echo of the MCP
/// one, a list of blocks that also holds the encoded picture, which is
/// dropped.
pub(crate) fn split_picture(result: Value) -> (Value, Option<ContentPart>) {
    let Some(mut answer) = display::payload_object(&result) else {
        let Value::Array(mut blocks) = result else {
            return (result, None);
        };
        blocks.retain(|block| block["type"] == "text");
        return (Value::Array(blocks), None);
    };
    let picture = answer
        .remove("image")
        .and_then(|image| serde_json::from_value(image).ok())
        // Only a copy in the image store: the echo of a CLI is not trusted
        // to name another file.
        .filter(|part| {
            matches!(part, ContentPart::Image { path, .. } if image_store::is_store_relative_path(path))
        });
    (Value::Object(answer), picture)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::assistant::repository::CreateRunParams;
    use crate::assistant::run_context::RunContext;
    use crate::assistant::types::{ProviderConnection, RunStatus, RunTrigger};
    use crate::{AppConfig, AppState, ConfigManager, WorkspaceIndex};
    use std::sync::Arc;

    /// The start of a PNG file, up to its size.
    pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    fn webp(chunk: &[u8]) -> Vec<u8> {
        [b"RIFF\0\0\0\0WEBP", chunk].concat()
    }

    #[test]
    fn the_header_gives_the_type_and_size_of_each_format() {
        // An application segment, padding, then a progressive frame header.
        let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xff\xc2\0\x11\x08\x01\xe0\x02\x80";
        for (file, expected) in [
            (png(640, 480), "image/png"),
            (jpeg.to_vec(), "image/jpeg"),
            (b"GIF89a\x80\x02\xe0\x01".to_vec(), "image/gif"),
            (
                webp(b"VP8 \0\0\0\0\0\0\0\x9d\x01\x2a\x80\x02\xe0\x01"),
                "image/webp",
            ),
            (webp(b"VP8L\0\0\0\0\x2f\x7f\xc2\x77\0"), "image/webp"),
            (
                webp(b"VP8X\0\0\0\0\0\0\0\0\x7f\x02\0\xdf\x01\0"),
                "image/webp",
            ),
        ] {
            assert_eq!(picture_header(&file), Some((expected, 640, 480)));
            for cut in 0..file.len() {
                assert_eq!(
                    picture_header(&file[..cut]),
                    None,
                    "{expected} cut at {cut}"
                );
            }
        }
    }

    #[test]
    fn other_content_has_no_header() {
        for file in [
            b"just text".to_vec(),
            b"<svg width=\"10\" height=\"10\"/>".to_vec(),
            png(0, 480),
            // A JPEG whose picture data starts before any frame header.
            b"\xff\xd8\xff\xda\0\x02\0\0\0\0\0\0".to_vec(),
        ] {
            assert_eq!(picture_header(&file), None);
        }
    }

    #[test]
    fn a_result_without_a_reference_still_loses_its_encoded_picture() {
        let text = json!({ "type": "text", "text": "shortened by the CLI" });
        let echoed = json!([text, { "type": "image", "data": "QUJD", "mimeType": "image/png" }]);
        let (stored, picture) = split_picture(echoed);
        assert_eq!(stored, json!([text]));
        assert!(picture.is_none());
    }

    #[test]
    fn a_reference_to_a_file_outside_the_image_store_is_not_kept() {
        let echoed = json!({
            "path": "shot.png",
            "image": { "type": "image", "id": "x", "path": "notes/secret.png", "media_type": "image/png" },
        });
        let (stored, picture) = split_picture(echoed);
        assert_eq!(stored, json!({ "path": "shot.png" }));
        assert!(picture.is_none());
    }

    pub(crate) fn connection(provider: &str) -> ProviderConnection {
        serde_json::from_value(json!({
            "id": "conn", "name": "test", "protocolId": provider, "providerId": provider,
            "authMode": "developer_api_key", "secretRef": "", "modelId": "m",
            "enabled": true, "createdAt": 0, "updatedAt": 0,
        }))
        .unwrap()
    }

    /// A run of `provider` in a workspace of its own.
    pub(crate) struct Fixture {
        pub(crate) workspace: tempfile::TempDir,
        pub(crate) deps: AssistantDeps,
        pub(crate) context: ToolExecutionContext,
    }

    impl Fixture {
        pub(crate) async fn new(provider: &str) -> Self {
            let (workspace, pool) = crate::db::test_support::workspace_pool().await;
            let session = repository::create_session(&pool, Default::default())
                .await
                .unwrap();
            let run = repository::create_run(
                &pool,
                CreateRunParams {
                    session_id: session.id.clone(),
                    status: RunStatus::Running,
                    trigger: RunTrigger::UserMessage,
                    connection_id: "conn".into(),
                    protocol_id: provider.into(),
                    model_id: "m".into(),
                    error: None,
                },
            )
            .await
            .unwrap();
            let config = AppConfig {
                provider_connections: vec![connection(provider)],
                ..AppConfig::default()
            };
            let config = ConfigManager::new_for_tests(config, Default::default());
            let mut run_context = RunContext {
                workspace_root: workspace.path().to_path_buf(),
                ..RunContext::default()
            };
            run_context.execution.shell.mode = ShellAccessMode::Restricted;
            Self {
                deps: AssistantDeps {
                    workspace_id: "ws".into(),
                    pool,
                    state: AppState::new(config, WorkspaceIndex::default()),
                    host: TestHost::without_user(),
                },
                context: ToolExecutionContext {
                    session_id: session.id,
                    run_id: run.id,
                    tool_call_id: None,
                    cancel_token: Default::default(),
                    run_context: Arc::new(run_context),
                    had_warnings: Default::default(),
                    session_grants: Default::default(),
                    run_removed_ask_first: Default::default(),
                    run_network: Default::default(),
                },
                workspace,
            }
        }

        pub(crate) fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.workspace.path().join(name), bytes).unwrap();
        }

        pub(crate) async fn view(&self, path: &str) -> Result<Value, String> {
            let params = json!({ "path": path });
            crate::assistant::tools::execute_tool(&self.deps, &self.context, VIEW_IMAGE, params)
                .await
        }

        /// The error for `path`, checking that nothing was copied.
        async fn refusal(&self, path: &str) -> String {
            let error = self.view(path).await.unwrap_err();
            let store = self.workspace.path().join(image_store::IMAGE_STORE_SUBDIR);
            assert!(!store.exists(), "{path} left a copy");
            error
        }
    }

    #[tokio::test]
    async fn a_view_describes_the_file_and_references_its_copy() {
        let fixture = Fixture::new("anthropic").await;
        // The extension is not trusted.
        fixture.write("shot.jpg", &png(640, 480));
        let (answer, picture) = split_picture(fixture.view("shot.jpg").await.unwrap());
        assert_eq!(
            answer,
            json!({ "path": "shot.jpg", "mediaType": "image/png",
                    "width": 640, "height": 480, "bytes": 24 })
        );

        fixture.write("shot.jpg", b"overwritten by the next try");
        let Some(ContentPart::Image {
            path, media_type, ..
        }) = picture
        else {
            panic!("no picture: {picture:?}");
        };
        assert_eq!(media_type, "image/png");
        let copy = image_store::resolve_store_path(fixture.workspace.path(), &path).unwrap();
        assert_eq!(std::fs::read(copy).unwrap(), png(640, 480));
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_shown_is_refused_with_its_own_values() {
        let fixture = Fixture::new("anthropic").await;
        fixture.write("notes.png", b"just text");
        fixture.write("wide.png", &png(8001, 10));
        let mut heavy = png(10, 10);
        heavy.resize(3_500_001, 0);
        fixture.write("heavy.png", &heavy);

        for (path, parts) in [
            ("notes.png", vec!["not a PNG, JPEG, GIF or WebP"]),
            ("wide.png", vec!["8001x10 px", "8000 px"]),
            ("heavy.png", vec!["3500001 bytes", "3500000 bytes"]),
            (".", vec!["not a regular file"]),
            ("missing.png", vec!["could not be read"]),
        ] {
            let error = fixture.refusal(path).await;
            for part in parts {
                assert!(error.contains(part), "{path}: {error}");
            }
        }
    }

    /// Outside Flatpak the host is this system, so both ways must agree.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_file_reads_the_same_through_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a \"b\" $c.png");
        let limit = usize::try_from(MAX_BYTES).unwrap();
        // Bytes that are neither text nor free of line ends.
        for len in [0, 1, limit, limit + 1] {
            let content: Vec<u8> = b"\n\xff\0".iter().copied().cycle().take(len).collect();
            std::fs::write(&file, &content).unwrap();
            let (size, bytes) = read_on_host(&file).await.unwrap();
            assert_eq!(size, len as u64);
            assert!(bytes == content[..len.min(limit)], "{len} bytes");
            assert!(read_in_app(&file).await.unwrap() == (size, bytes));
        }
        for unreadable in [dir.path(), Path::new("/dev/zero")] {
            let error = read_on_host(unreadable).await.unwrap_err().to_string();
            assert_eq!(error, "not a regular file");
        }
    }

    #[tokio::test]
    async fn a_model_that_cannot_see_gets_no_picture() {
        let fixture = Fixture::new("opencode").await;
        fixture.write("shot.png", &png(640, 480));
        assert_eq!(fixture.refusal("shot.png").await, MODEL_CANNOT_SEE);
    }

    #[tokio::test]
    async fn an_agent_without_a_shell_is_refused() {
        let mut fixture = Fixture::new("anthropic").await;
        fixture.write("shot.png", &png(640, 480));
        fixture.context.run_context = Arc::new(RunContext {
            workspace_root: fixture.workspace.path().to_path_buf(),
            ..RunContext::default()
        });
        let error = fixture.refusal("shot.png").await;
        assert_eq!(error, "Shell access is disabled for this agent");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_out_of_the_workspace_needs_a_grant_on_its_target() {
        use crate::config::{FilesystemPathAccess, FilesystemPathGrant};
        let fixture = Fixture::new("anthropic").await;
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret.png");
        std::fs::write(&target, png(640, 480)).unwrap();
        let link = fixture.workspace.path().join("link.png");
        std::os::unix::fs::symlink(&target, link).unwrap();

        let error = fixture.refusal("link.png").await;
        assert!(error.contains("outside the agent's allowed filesystem grants"));
        assert!(error.contains("`fs_request_grant`"), "{error}");

        let granted = |path: &Path| FilesystemPathGrant {
            path: path.display().to_string(),
            access: FilesystemPathAccess::ReadOnly,
            origin: None,
        };
        fixture.context.add_session_grant(granted(outside.path()));
        assert!(fixture.view("link.png").await.is_ok());
    }
}
