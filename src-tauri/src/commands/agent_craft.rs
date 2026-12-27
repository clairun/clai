//! Core methods for the settings UI to view and edit a shared agent definition's
//! craft. Archived definitions keep theirs.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::agent_craft::{self, AgentCraftFile};
use crate::core::methods::Core;
use crate::AppState;

/// The craft directory of a definition in the library.
fn craft_dir(state: &AppState, definition_id: &str) -> Result<PathBuf, String> {
    let app = state
        .config_manager
        .lock()
        .map_err(|e| format!("Lock error: {e}"))?
        .get();
    let library = app.agent_definitions.iter().map(|d| d.id.as_str());
    library_craft_dir(&crate::paths::clai_agents_root(), library, definition_id)
}

fn library_craft_dir<'a>(
    agents_root: &Path,
    mut library: impl Iterator<Item = &'a str>,
    definition_id: &str,
) -> Result<PathBuf, String> {
    let dir = agent_craft::craft_dir(agents_root, definition_id)?;
    if library.any(|id| id == definition_id) {
        Ok(dir)
    } else {
        Err(format!("Agent definition not found: {definition_id}"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListFiles {
    definition_id: String,
}

pub fn list(core: Core, params: ListFiles) -> Result<Vec<AgentCraftFile>, String> {
    agent_craft::list(&craft_dir(&core.state, &params.definition_id)?)
}

/// The file to read or delete.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneFile {
    definition_id: String,
    path: String,
}

pub fn read(core: Core, params: OneFile) -> Result<String, String> {
    agent_craft::read(
        &craft_dir(&core.state, &params.definition_id)?,
        &params.path,
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteFile {
    definition_id: String,
    path: String,
    content: String,
}

pub fn write(core: Core, params: WriteFile) -> Result<(), String> {
    let dir = craft_dir(&core.state, &params.definition_id)?;
    agent_craft::ensure_craft_dir(&dir)?;
    agent_craft::write(&dir, &params.path, &params.content)
}

pub fn delete(core: Core, params: OneFile) -> Result<(), String> {
    agent_craft::delete(
        &craft_dir(&core.state, &params.definition_id)?,
        &params.path,
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::assistant::host_tests::TestHost;
    use crate::commands::path_grants::approval_destination_tests::Fixture;
    use crate::core::methods::tests::call;

    #[test]
    fn only_valid_ids_in_the_library_have_a_craft_dir() {
        let root = Path::new("agents");
        let library = ["8d3bb9d1-a92a", "../escape"];
        assert_eq!(
            library_craft_dir(root, library.into_iter(), "8d3bb9d1-a92a"),
            Ok(root.join("8d3bb9d1-a92a").join("craft"))
        );
        assert_eq!(
            library_craft_dir(root, library.into_iter(), "unknown"),
            Err("Agent definition not found: unknown".to_string())
        );
        // Being in the library does not make an id safe.
        assert!(library_craft_dir(root, library.into_iter(), "../escape")
            .unwrap_err()
            .starts_with("Invalid agent definition id"));
    }

    /// The library does not have the agent, so no call reaches the craft
    /// directory, which is in the user's real `CLAI_HOME`.
    #[tokio::test]
    async fn the_window_reaches_the_craft_by_method_name() {
        let core = Core {
            state: Fixture::new().state,
            host: TestHost::without_user(),
        };
        for (method, params) in [
            ("agent_craft_list", json!({ "definitionId": "unknown" })),
            (
                "agent_craft_read",
                json!({ "definitionId": "unknown", "path": "a.md" }),
            ),
            (
                "agent_craft_write",
                json!({ "definitionId": "unknown", "path": "a.md", "content": "" }),
            ),
            (
                "agent_craft_delete",
                json!({ "definitionId": "unknown", "path": "a.md" }),
            ),
        ] {
            assert_eq!(
                call(&core, method, params).await,
                Err(json!("Agent definition not found: unknown")),
                "{method}"
            );
        }
    }
}
