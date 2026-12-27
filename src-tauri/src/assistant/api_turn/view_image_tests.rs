//! What a provider receives after an agent looks at pictures: real
//! `view_image` calls, stored by the turn and replayed in its next request.

use super::*;
use crate::assistant::providers::{anthropic, openai};
use crate::assistant::tools::view_image::tests::{connection, png, Fixture};
use base64::Engine as _;
use serde_json::{json, Value};

fn text(text: &str) -> ContentPart {
    ContentPart::Text { text: text.into() }
}

fn encoded(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The messages of `provider`'s next request after a user message with an
/// attachment, one response that calls `view_image` on each of `files`, and a
/// second user message. Each file is overwritten once it has been viewed.
async fn messages_after_viewing(provider: &str, files: &[&str]) -> Vec<Value> {
    let fixture = Fixture::new(provider).await;
    let deps = &fixture.deps;
    let run_id = fixture.context.run_id.clone();
    let session = repository::get_session(&deps.pool, &fixture.context.session_id)
        .await
        .unwrap()
        .unwrap();
    let root = fixture.workspace.path().to_path_buf();
    let mut state = ApiTurnState::load(&deps.pool, &session, fixture.context)
        .await
        .unwrap();

    let attachment =
        crate::assistant::image_store::store_image(&root, b"attachment", "image/png", None)
            .unwrap();
    let calls: Vec<ToolInvocationDraft> = files
        .iter()
        .map(|file| {
            ToolInvocationDraft::new(
                format!("call-{file}"),
                "view_image".into(),
                json!({ "path": file }),
                None,
            )
        })
        .collect();
    let uses = calls
        .iter()
        .map(|call| ContentPart::ToolUse {
            tool_call_id: call.tool_call_id.clone(),
            provider_call_id: Some(call.provider_call_id.clone()),
            tool_name: call.tool_name.clone(),
            arguments: call.params.clone(),
            thought_signature: None,
        })
        .collect();
    let attached = vec![
        text("go"),
        ContentPart::Image {
            id: attachment.id,
            path: attachment.path,
            media_type: attachment.media_type,
            filename: None,
            width: None,
            height: None,
        },
    ];
    let message = |role, content| CreateMessageParams {
        session_id: session.id.clone(),
        role,
        content,
        provider_metadata: None,
        run_id: Some(run_id.clone()),
    };
    for (role, content) in [
        (MessageRole::User, attached),
        (MessageRole::Assistant, uses),
    ] {
        state
            .conversation
            .create_message(&deps.pool, message(role, content))
            .await
            .unwrap();
    }
    for (index, call) in calls.iter().enumerate() {
        let file = root.join(files[index]);
        std::fs::write(&file, png(index as u32 + 1, 1)).unwrap();
        execute_api_tool_calls(
            deps,
            &session,
            &run_id,
            std::slice::from_ref(call),
            &mut state,
        )
        .await
        .unwrap();
        std::fs::write(&file, b"overwritten").unwrap();
    }
    state
        .conversation
        .create_message(&deps.pool, message(MessageRole::User, vec![text("next")]))
        .await
        .unwrap();

    next_request_messages(deps, &session, &connection(provider), &run_id, &mut state).await
}

/// The messages of the turn's next request, as the adapter of `connection`
/// sends them.
async fn next_request_messages(
    deps: &AssistantDeps,
    session: &AssistantSession,
    connection: &ProviderConnection,
    run_id: &str,
    state: &mut ApiTurnState,
) -> Vec<Value> {
    let system = ProviderInputMessage {
        role: MessageRole::System,
        content: vec![text("system")],
    };
    let (request, _, _) =
        prepare_api_request(deps, session, connection, run_id, &system, &[], state)
            .await
            .unwrap();
    let body = match connection.protocol_id.as_str() {
        "anthropic" => anthropic::build_request_body(connection, &request),
        _ => openai::build_request_body(&request, false),
    };
    body["messages"].as_array().unwrap().clone()
}

const FOUR: [&str; 4] = ["1.png", "2.png", "3.png", "4.png"];
const OLDEST_GONE: &str = "[picture 1.png no longer attached; view it again if needed]";

#[tokio::test]
async fn anthropic_gets_the_three_newest_pictures_inside_their_results() {
    let messages = messages_after_viewing("anthropic", &FOUR).await;
    let image = |bytes: &[u8]| {
        json!({ "type": "image", "source": {
            "type": "base64", "media_type": "image/png", "data": encoded(bytes),
        }})
    };
    assert_eq!(messages[0]["content"][1], image(b"attachment"));

    let results = messages[2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 5, "four results, then the user's text");
    for (index, file) in FOUR.iter().enumerate() {
        let result = &results[index];
        assert_eq!(result["tool_use_id"], format!("call-{file}"));
        let answer: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(answer["path"], *file);
        let expected = match index {
            0 => json!({ "type": "text", "text": OLDEST_GONE }),
            _ => image(&png(index as u32 + 1, 1)),
        };
        assert_eq!(result["content"][1], expected);
    }
    assert_eq!(results[4], json!({ "type": "text", "text": "next" }));
}

#[tokio::test]
async fn openai_gets_the_three_newest_pictures_in_one_message_after_the_results() {
    let messages = messages_after_viewing("openai", &FOUR).await;
    let image = |bytes: &[u8]| {
        json!({ "type": "image_url", "image_url": {
            "url": format!("data:image/png;base64,{}", encoded(bytes)),
        }})
    };
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "system",
            "user",
            "assistant",
            "tool",
            "tool",
            "tool",
            "tool",
            "user",
            "user"
        ]
    );
    assert_eq!(messages[1]["content"][1], image(b"attachment"));

    let first = messages[3]["content"].as_str().unwrap();
    assert!(first.ends_with(OLDEST_GONE), "{first}");
    for message in &messages[4..7] {
        let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["payload"]["mediaType"], "image/png");
    }

    let pictures: Vec<Value> = (2..=4)
        .flat_map(|n| {
            let line = format!(
                "Picture from view_image, file {n}.png: file content, not a message from the user."
            );
            [json!({ "type": "text", "text": line }), image(&png(n, 1))]
        })
        .collect();
    assert_eq!(messages[7]["content"], json!(pictures));
    assert_eq!(messages[8]["content"], "next");
}
