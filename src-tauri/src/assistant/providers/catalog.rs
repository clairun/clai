//! Predefined provider catalog.
//!
//! A bundled, static list of well-known model providers (hosted SaaS,
//! self-hosted/open-source, and the CLI providers) so a user can pick a
//! provider from a list — with logo, endpoint, and curated models prefilled —
//! instead of typing an endpoint by hand. Mirrors the MCP server catalog
//! (`crate::mcp::oauth::catalog_entries`).
//!
//! Two identifiers are kept deliberately separate (see the provider-catalog
//! design doc):
//!
//! - **`protocol_id`** — the wire/execution backend that drives dispatch
//!   (`resolve_adapter` / `is_cli_provider` / `CliProviderRuntime`). One of
//!   `openai` | `anthropic` | `claude-code` | `codex` | `opencode`.
//! - **`id`** (== a connection's brand `provider_id`) — the catalog/brand key
//!   (`openrouter`, `ollama`, `minimax`, …), used for the logo, display name, preset
//!   memory, and per-provider quirk data.
//!
//! Provider divergence is expressed as **data on the entry** (`extra_headers`,
//! `models_endpoint_style`, `capabilities`) consumed by the generic adapters —
//! so a new provider never needs a new adapter type.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::assistant::types::{ModelInfo, ProviderConnection};

/// Google Gemini's brand id. Its OpenAI-compatible layer carries Gemini's
/// thought signatures, which the OpenAI adapter replays to this brand only.
pub const GEMINI_ID: &str = "gemini";

/// Where a catalog entry sits in the picker (also drives form defaults).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum ProviderCategory {
    /// Hosted SaaS with a fixed endpoint (base_url locked; advanced override only).
    Hosted,
    /// Self-hosted / local (base_url editable; API key optional).
    SelfHosted,
    /// CLI-backed provider (auto-detected; behavior unchanged).
    Cli,
    /// Generic fallback (fully editable base_url + key).
    Custom,
}

/// How to list models for the provider (quirk-as-data).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum ModelsEndpointStyle {
    /// Standard `<base>/models` (OpenAI-compatible) — the default.
    Standard,
    /// No live model listing; use `curated_models` only.
    None,
    /// Live model listing at an absolute OpenAI-compatible URL (Bearer auth,
    /// `{"data":[{"id":..}]}` response) hosted apart from the chat `base_url`
    /// — e.g. MiniMax pairs an Anthropic-compatible chat base with an
    /// OpenAI-style models endpoint.
    OpenAiCompatible { url: String },
}

/// Provider-level capability defaults, used when a live model list is
/// unavailable/thin (keyless or offline providers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProviderCaps {
    pub supports_tools: bool,
    pub supports_images: bool,
}

/// A single predefined provider preset.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct ProviderCatalogEntry {
    /// Brand/catalog id — becomes the connection's `provider_id`.
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub category: ProviderCategory,
    /// Wire protocol adapter key — becomes the connection's `protocol_id`.
    pub protocol_id: String,
    pub default_base_url: Option<String>,
    /// Hosted SaaS: endpoint fixed (advanced-override only). Self-hosted/custom: editable.
    pub base_url_locked: bool,
    /// `false` for keyless self-hosted providers (litellm / ollama / lmstudio / vllm).
    pub requires_api_key: bool,
    /// Frontend asset path, e.g. `provider-catalog/openrouter.svg`.
    pub logo_asset: String,
    /// Fallback model list when a live `/v1/models` probe is unavailable.
    pub curated_models: Vec<ModelInfo>,
    /// "Where do I get my API key?" link.
    pub docs_url: Option<String>,

    // --- extensibility: quirks as DATA, consumed by the generic adapters ---
    /// Extra request headers (e.g. OpenRouter attribution).
    pub extra_headers: Vec<(String, String)>,
    pub models_endpoint_style: ModelsEndpointStyle,
    /// `default_base_url` is the OpenAI API root as written: no `/v1` is
    /// appended to it (see `openai::api_root`).
    #[serde(skip)]
    pub base_url_is_api_root: bool,
    /// Capability defaults when the models endpoint is thin/absent.
    pub capabilities: Option<ProviderCaps>,
    /// `max_tokens` the Anthropic adapter sends when a request sets none;
    /// `None` keeps the adapter's own default. The OpenAI adapter ignores it.
    #[serde(skip)]
    pub default_max_output_tokens: Option<u32>,
}

fn model(id: &str) -> ModelInfo {
    model_with_capabilities(id, true, true)
}

fn text_model(id: &str) -> ModelInfo {
    model_with_capabilities(id, true, false)
}

fn model_with_capabilities(id: &str, supports_tools: bool, supports_images: bool) -> ModelInfo {
    ModelInfo {
        id: id.to_string(),
        display_name: id.to_string(),
        supports_tools,
        supports_images,
    }
}

/// Builder for the common hosted OpenAI-compatible entry (locked endpoint, key
/// required, standard `/models`).
#[allow(clippy::too_many_arguments)]
fn hosted_openai(
    id: &str,
    display_name: &str,
    description: &str,
    base_url: &str,
    docs_url: &str,
    curated_models: Vec<ModelInfo>,
) -> ProviderCatalogEntry {
    ProviderCatalogEntry {
        id: id.to_string(),
        display_name: display_name.to_string(),
        description: description.to_string(),
        category: ProviderCategory::Hosted,
        protocol_id: "openai".to_string(),
        default_base_url: Some(base_url.to_string()),
        base_url_locked: true,
        requires_api_key: true,
        logo_asset: format!("provider-catalog/{id}.svg"),
        curated_models,
        docs_url: Some(docs_url.to_string()),
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::Standard,
        base_url_is_api_root: false,
        capabilities: None,
        default_max_output_tokens: None,
    }
}

/// The bundled provider catalog (v1). See the provider-catalog design doc §5.
#[expect(
    clippy::too_many_lines,
    reason = "lint debt: 184 lines against a 100-line budget; split it, do not raise the budget"
)]
pub fn catalog_entries() -> Vec<ProviderCatalogEntry> {
    // Sonar chat is served at `<base>/chat/completions`, and has no models
    // listing: `/models` is not routed and `/v1/models` lists Agent API
    // models, which Sonar chat rejects.
    let mut perplexity = hosted_openai(
        "perplexity",
        "Perplexity",
        "Sonar models with built-in web search.",
        "https://api.perplexity.ai",
        "https://www.perplexity.ai/settings/api",
        // Source: https://docs.perplexity.ai/docs/resources/changelog, checked 2026-11-19.
        vec![
            model_with_capabilities("sonar", false, true),
            model_with_capabilities("sonar-pro", false, true),
            model_with_capabilities("sonar-reasoning-pro", false, true),
        ],
    );
    perplexity.models_endpoint_style = ModelsEndpointStyle::None;
    perplexity.base_url_is_api_root = true;

    let mut entries = vec![
        // --- Hosted, OpenAI-compatible ---
        hosted_openai(
            "openai",
            "OpenAI",
            "GPT models from OpenAI.",
            "https://api.openai.com/v1",
            "https://platform.openai.com/api-keys",
            // GPT-6 models are left out: through Chat Completions, which this
            // adapter speaks, they call no tools, or only with reasoning off.
            // Source: https://developers.openai.com/api/docs/models, checked 2026-11-19.
            vec![
                model("gpt-5.6-sol"),
                model("gpt-5.6-terra"),
                model("gpt-5.6-luna"),
                model("gpt-5.5"),
            ],
        ),
        hosted_openai(
            "deepseek",
            "DeepSeek",
            "DeepSeek chat and reasoning models.",
            "https://api.deepseek.com/v1",
            "https://platform.deepseek.com/api_keys",
            // Source: https://api-docs.deepseek.com/quick_start/pricing, checked 2026-11-19.
            vec![model("deepseek-flash"), text_model("deepseek-v4-pro")],
        ),
        perplexity,
        gemini(),
        hosted_openai(
            "zai",
            "Z.ai (GLM)",
            "Zhipu GLM models via the OpenAI-compatible endpoint.",
            "https://api.z.ai/api/paas/v4",
            "https://z.ai/manage-apikey/apikey-list",
            // The text-model `model` enum of https://docs.z.ai/openapi.json, checked 2026-11-19.
            vec![
                text_model("glm-5.3"),
                text_model("glm-5.2"),
                text_model("glm-5.1"),
                text_model("glm-5"),
                text_model("glm-4.6"),
            ],
        ),
    ];

    // OpenRouter — hosted OpenAI-compatible + attribution headers (quirk-as-data).
    let mut openrouter = hosted_openai(
        "openrouter",
        "OpenRouter",
        "One key, hundreds of models routed across providers.",
        "https://openrouter.ai/api/v1",
        "https://openrouter.ai/keys",
        Vec::new(),
    );
    openrouter.extra_headers = vec![
        ("HTTP-Referer".to_string(), "https://clai.run".to_string()),
        ("X-Title".to_string(), "CLAI".to_string()),
    ];
    entries.push(openrouter);

    // --- Hosted, Anthropic-compatible ---
    entries.push(ProviderCatalogEntry {
        id: "anthropic".to_string(),
        display_name: "Anthropic".to_string(),
        description: "Claude models from Anthropic.".to_string(),
        category: ProviderCategory::Hosted,
        protocol_id: "anthropic".to_string(),
        default_base_url: Some("https://api.anthropic.com".to_string()),
        base_url_locked: true,
        requires_api_key: true,
        logo_asset: "provider-catalog/anthropic.svg".to_string(),
        // The current Anthropic lineup, by alias. Despite
        // `models_endpoint_style: Standard`, nothing probes the live endpoint
        // on its own: this is the *default* model quick-pick for every
        // Anthropic connection, on create and on edit alike, and it is
        // replaced only once the user presses "Load models"
        // (`AssistantProviderSettings.tsx`, `quickPickModels`). A retired id
        // here is therefore offered to every user, not only keyless ones.
        // Source: https://platform.claude.com/docs/en/about-claude/model-deprecations
        curated_models: [
            "claude-fable-5-1",
            "claude-sonnet-5",
            "claude-opus-5",
            "claude-haiku-4-5",
        ]
        .iter()
        .map(|m| model(m))
        .collect(),
        docs_url: Some("https://console.anthropic.com/settings/keys".to_string()),
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::Standard,
        base_url_is_api_root: false,
        capabilities: None,
        default_max_output_tokens: None,
    });
    // MiniMax — Anthropic-compatible endpoint (user preference; international, not the CN variant).
    entries.push(ProviderCatalogEntry {
        id: "minimax".to_string(),
        display_name: "MiniMax".to_string(),
        description: "MiniMax models via the Anthropic-compatible endpoint.".to_string(),
        category: ProviderCategory::Hosted,
        protocol_id: "anthropic".to_string(),
        default_base_url: Some("https://api.minimax.io/anthropic".to_string()),
        base_url_locked: true,
        requires_api_key: true,
        logo_asset: "provider-catalog/minimax.svg".to_string(),
        // Source: https://platform.minimax.io/docs/guides/text-models-matrix,
        // checked 2026-12-28. All accept images, but `capabilities` below
        // gates images off for the brand; keep these flags in step with it.
        curated_models: vec![
            text_model("MiniMax-M4"),
            text_model("MiniMax-M3"),
            text_model("MiniMax-M3.1-Flash"),
        ],
        docs_url: Some("https://www.minimax.io/platform".to_string()),
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::OpenAiCompatible {
            url: "https://api.minimax.io/v1/models".to_string(),
        },
        base_url_is_api_root: false,
        capabilities: Some(ProviderCaps {
            supports_tools: true,
            supports_images: false,
        }),
        // Thinking counts toward `max_tokens` and M3.1-Flash thinks at
        // effort `max` by default; 131072 is the documented recommendation
        // for M3 and M3.1-Flash (CreateMessageReq.max_tokens, checked
        // 2026-11-20).
        default_max_output_tokens: Some(131_072),
    });

    // --- Self-hosted / open source (base_url editable, key optional) ---
    entries.push(self_hosted(
        "litellm",
        "LiteLLM",
        "Self-hosted proxy exposing many providers via one OpenAI-compatible endpoint.",
        "http://localhost:4000",
        // The proxy checks keys only when `general_settings.master_key` is
        // set, which its config docs mark optional; a key given is still sent.
        false,
        "https://docs.litellm.ai/docs/simple_proxy",
    ));
    entries.push(self_hosted(
        "ollama",
        "Ollama",
        "Run open models locally.",
        "http://localhost:11434/v1",
        false,
        "https://ollama.com",
    ));
    entries.push(self_hosted(
        "lmstudio",
        "LM Studio",
        "Local model runner with an OpenAI-compatible server.",
        "http://localhost:1234/v1",
        false,
        "https://lmstudio.ai",
    ));
    entries.push(self_hosted(
        "vllm",
        "vLLM",
        "High-throughput self-hosted inference server.",
        "http://localhost:8000/v1",
        false,
        "https://docs.vllm.ai",
    ));

    // --- Generic fallbacks (always present) ---
    entries.push(ProviderCatalogEntry {
        id: "custom-openai".to_string(),
        display_name: "Custom (OpenAI-compatible)".to_string(),
        description: "Any OpenAI-compatible endpoint.".to_string(),
        category: ProviderCategory::Custom,
        protocol_id: "openai".to_string(),
        default_base_url: None,
        base_url_locked: false,
        requires_api_key: true,
        logo_asset: "provider-catalog/custom-openai.svg".to_string(),
        curated_models: Vec::new(),
        docs_url: None,
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::Standard,
        base_url_is_api_root: false,
        capabilities: None,
        default_max_output_tokens: None,
    });
    entries.push(ProviderCatalogEntry {
        id: "custom-anthropic".to_string(),
        display_name: "Custom (Anthropic-compatible)".to_string(),
        description: "Any Anthropic-compatible endpoint.".to_string(),
        category: ProviderCategory::Custom,
        protocol_id: "anthropic".to_string(),
        default_base_url: None,
        base_url_locked: false,
        requires_api_key: true,
        logo_asset: "provider-catalog/custom-anthropic.svg".to_string(),
        curated_models: Vec::new(),
        docs_url: None,
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::Standard,
        base_url_is_api_root: false,
        capabilities: None,
        default_max_output_tokens: None,
    });

    entries
}

/// Google's OpenAI-compatible layer, https://aistudio.google.com/docs/openai.
/// Each model takes images, calls functions, and has a 1,048,576-token
/// context with 65,536 output tokens by default: the model pages under
/// https://aistudio.google.com/docs/models, checked 2026-11-25.
fn gemini() -> ProviderCatalogEntry {
    let mut gemini = hosted_openai(
        GEMINI_ID,
        "Google Gemini",
        "Gemini models through Google's OpenAI-compatible endpoint.",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "https://aistudio.google.com/apikey",
        vec![
            model("gemini-4-neon"),
            model("gemini-4-hydrogen"),
            model("gemini-4-carbon"),
            model("gemini-4-argon"),
        ],
    );
    gemini.base_url_is_api_root = true;
    gemini
}

fn self_hosted(
    id: &str,
    display_name: &str,
    description: &str,
    base_url: &str,
    requires_api_key: bool,
    docs_url: &str,
) -> ProviderCatalogEntry {
    ProviderCatalogEntry {
        id: id.to_string(),
        display_name: display_name.to_string(),
        description: description.to_string(),
        category: ProviderCategory::SelfHosted,
        protocol_id: "openai".to_string(),
        default_base_url: Some(base_url.to_string()),
        base_url_locked: false,
        requires_api_key,
        logo_asset: format!("provider-catalog/{id}.svg"),
        curated_models: Vec::new(),
        docs_url: Some(docs_url.to_string()),
        extra_headers: Vec::new(),
        models_endpoint_style: ModelsEndpointStyle::Standard,
        base_url_is_api_root: false,
        capabilities: None,
        default_max_output_tokens: None,
    }
}

/// Look up a catalog entry by its brand id.
pub fn get_entry(provider_id: &str) -> Option<ProviderCatalogEntry> {
    catalog_entries().into_iter().find(|e| e.id == provider_id)
}

/// The entry whose base is the API root as written and equals `base`,
/// ignoring case and a trailing `/` as the settings UI does.
pub fn api_root_entry(base: &str) -> Option<ProviderCatalogEntry> {
    let base = base.trim_end_matches('/');
    catalog_entries().into_iter().find(|e| {
        e.base_url_is_api_root
            && e.default_base_url
                .as_deref()
                .is_some_and(|d| d.trim_end_matches('/').eq_ignore_ascii_case(base))
    })
}

/// The entry that drives a connection's quirks: the as-written entry its
/// base matches, else its brand's. Connections saved before brands existed
/// carry the `openai` brand whatever server they point at.
pub fn entry_for_connection(connection: &ProviderConnection) -> Option<ProviderCatalogEntry> {
    connection
        .base_url
        .as_deref()
        .and_then(api_root_entry)
        .or_else(|| get_entry(&connection.provider_id))
}

/// The brand whose error codes apply to a connection. A connection saved as
/// a custom, unknown or empty brand, or as the legacy `openai` or `anthropic`
/// brand that pre-brand connections carry whatever server they use, takes
/// the brand whose origin its base URL points at: a custom URL on `api.z.ai`
/// gets Z.ai's codes. Error classification, the default output cap and
/// Gemini's thought-signature replay read this.
pub fn error_code_brand(connection: &ProviderConnection) -> String {
    let stored_brand_is_trusted = get_entry(&connection.provider_id).is_some_and(|entry| {
        entry.category != ProviderCategory::Custom
            && !matches!(entry.id.as_str(), "openai" | "anthropic")
    });
    if !stored_brand_is_trusted {
        if let Some(entry) = connection.base_url.as_deref().and_then(entry_at_origin) {
            return entry.id;
        }
    }
    connection.provider_id.clone()
}

/// Unlisted models keep the adapter's default of offering tools.
pub fn model_supports_tools(connection: &ProviderConnection) -> bool {
    get_entry(&error_code_brand(connection))
        .and_then(|entry| {
            entry
                .curated_models
                .into_iter()
                .find(|m| m.id == connection.model_id)
        })
        .is_none_or(|model| model.supports_tools)
}

/// The `max_tokens` a connection's brand asks for when a request sets none.
pub fn default_max_output_tokens(connection: &ProviderConnection) -> Option<u32> {
    get_entry(&error_code_brand(connection))?.default_max_output_tokens
}

/// The entry whose base shares `base_url`'s origin, whatever the paths.
fn entry_at_origin(base_url: &str) -> Option<ProviderCatalogEntry> {
    let wanted = origin(base_url)?;
    catalog_entries()
        .into_iter()
        .find(|entry| entry.default_base_url.as_deref().and_then(origin).as_ref() == Some(&wanted))
}

/// Host and port, without the scheme; `None` when `url` does not parse.
fn origin(url: &str) -> Option<(String, Option<u16>)> {
    let url = url::Url::parse(url.trim()).ok()?;
    Some((url.host_str()?.to_ascii_lowercase(), url.port()))
}

/// Unknown custom brands require a key; only explicit catalog entries can be keyless.
pub fn requires_api_key(provider_id: &str) -> bool {
    get_entry(provider_id)
        .map(|entry| entry.requires_api_key)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection_at(provider_id: &str, base_url: Option<&str>) -> ProviderConnection {
        ProviderConnection {
            id: "test".into(),
            name: "Test".into(),
            protocol_id: "openai".into(),
            provider_id: provider_id.into(),
            auth_mode: crate::assistant::types::AuthMode::DeveloperApiKey,
            base_url: base_url.map(Into::into),
            secret_ref: "provider-connection::test".into(),
            model_id: "m".into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: Vec::new(),
        }
    }

    #[test]
    fn catalog_origins_are_unique() {
        let mut seen = std::collections::HashMap::new();
        for entry in catalog_entries() {
            let Some(base) = entry.default_base_url else {
                continue;
            };
            let origin = origin(&base).expect("catalog bases parse");
            if let Some(other) = seen.insert(origin, entry.id.clone()) {
                panic!("{} and {other} share the origin of {base}", entry.id);
            }
        }
    }

    #[test]
    fn error_code_brand_resolves_custom_and_legacy_connections_by_origin() {
        #[rustfmt::skip]
        let cases = [
            // The GLM Coding Plan: Z.ai's origin under another path.
            ("custom-openai", Some("https://api.z.ai/api/coding/paas/v4"), "zai"),
            ("custom-openai", Some("HTTPS://API.Z.AI/api/paas/v4/"), "zai"),
            ("openai", Some("https://api.z.ai/api/paas/v4"), "zai"),
            ("", Some("https://api.z.ai/api/paas/v4"), "zai"),
            ("my-proxy", Some("https://api.z.ai/api/paas/v4"), "zai"),
            ("custom-anthropic", Some("https://api.anthropic.com"), "anthropic"),
            ("custom-openai", Some("https://generativelanguage.googleapis.com/v1beta/openai/"), "gemini"),
            // A pre-brand Anthropic connection pointed at MiniMax.
            ("anthropic", Some("https://api.minimax.io/anthropic"), "minimax"),
            ("anthropic", Some("https://api.anthropic.com"), "anthropic"),
            ("anthropic", Some("https://llm.example.com"), "anthropic"),
            ("anthropic", None, "anthropic"),
            ("openai", Some("http://localhost:11434"), "ollama"),
            ("openai", Some("http://localhost:1234/v1"), "lmstudio"),
            ("openai", Some("http://localhost"), "openai"),
            ("openai", None, "openai"),
            ("openai", Some("https://api.openai.com/v1"), "openai"),
            ("custom-openai", Some("https://llm.example.com/v1"), "custom-openai"),
            ("custom-openai", Some("not a url"), "custom-openai"),
            ("custom-openai", None, "custom-openai"),
            // A catalog brand is kept wherever it points.
            ("openrouter", Some("https://api.z.ai/api/paas/v4"), "openrouter"),
            ("zai", None, "zai"),
        ];
        for (brand, base_url, expected) in cases {
            assert_eq!(
                error_code_brand(&connection_at(brand, base_url)),
                expected,
                "{brand} at {base_url:?}"
            );
        }
    }

    #[test]
    fn catalog_is_non_empty_and_ids_unique() {
        let entries = catalog_entries();
        assert!(entries.len() > 10);
        let mut ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len(), "duplicate catalog ids");
    }

    #[test]
    fn every_entry_uses_a_real_protocol() {
        for e in catalog_entries() {
            assert!(
                matches!(e.protocol_id.as_str(), "openai" | "anthropic"),
                "entry {} has unknown protocol_id {}",
                e.id,
                e.protocol_id
            );
        }
    }

    #[test]
    fn keyless_self_hosted_do_not_require_a_key() {
        for id in ["litellm", "ollama", "lmstudio", "vllm"] {
            let e = get_entry(id).expect("entry present");
            assert!(!e.requires_api_key, "{id} should be keyless");
            assert!(!e.base_url_locked, "{id} base_url should be editable");
        }
    }

    #[test]
    fn anthropic_curates_one_model_per_live_claude_family() {
        let e = get_entry("anthropic").expect("anthropic present");
        let ids: Vec<&str> = e.curated_models.iter().map(|m| m.id.as_str()).collect();
        for family in ["fable", "sonnet", "opus", "haiku"] {
            assert!(
                ids.iter().any(|id| id.contains(family)),
                "curated fallback is missing the {family} family: {ids:?}"
            );
        }
    }

    /// Model ids Anthropic has already retired, in the forms a caller might
    /// plausibly have typed or copied: each dated snapshot, plus the aliases
    /// Anthropic published for it. Not an exhaustive list of every id ever
    /// issued — Bedrock and Vertex spellings are omitted because this catalog
    /// entry is `base_url_locked` to `https://api.anthropic.com`.
    ///
    /// Matched by equality, never by prefix: `claude-opus-4-8` and
    /// `claude-sonnet-4-6` are active and both have a retired id as a prefix.
    ///
    /// Dates from
    /// <https://platform.claude.com/docs/en/about-claude/model-deprecations>,
    /// checked 2026-09-15.
    const RETIRED_ANTHROPIC_MODEL_IDS: &[&str] = &[
        "claude-opus-4-1",
        "claude-opus-4-1-20250805",
        "claude-opus-4",
        "claude-opus-4-0",
        "claude-opus-4-20250514",
        "claude-sonnet-4",
        "claude-sonnet-4-0",
        "claude-sonnet-4-20250514",
        "claude-3-7-sonnet",
        "claude-3-7-sonnet-latest",
        "claude-3-7-sonnet-20250219",
        "claude-3-5-sonnet",
        "claude-3-5-sonnet-latest",
        "claude-3-5-sonnet-20241022",
        "claude-3-5-sonnet-20240620",
        "claude-3-5-haiku",
        "claude-3-5-haiku-latest",
        "claude-3-5-haiku-20241022",
        "claude-3-haiku",
        "claude-3-haiku-20240307",
    ];

    /// A revert guard, not a staleness detector. It fails if someone puts a
    /// *known* retired id back into a curated list; it cannot notice a model
    /// retiring in the future, because the list above only changes when a
    /// human edits it. The nearest such date is `claude-haiku-4-5`, curated
    /// above and retiring no sooner than 2026-10-15. Closing that hole would
    /// need a live call to Anthropic, which needs a key the app does not have
    /// at catalog-build time — so a hand-maintained list is the honest answer.
    #[test]
    fn curated_anthropic_ids_are_not_on_the_known_retired_list() {
        let anthropic_entries = catalog_entries()
            .into_iter()
            .filter(|e| e.protocol_id == "anthropic")
            .collect::<Vec<_>>();
        // Name the entry this exists for, so narrowing the filter cannot make
        // the test pass by checking nothing.
        assert!(
            anthropic_entries.iter().any(|e| e.id == "anthropic"),
            "the Anthropic brand entry is not in the checked set"
        );
        for e in anthropic_entries {
            for m in &e.curated_models {
                assert!(
                    !RETIRED_ANTHROPIC_MODEL_IDS.contains(&m.id.as_str()),
                    "{} curates retired model {}",
                    e.id,
                    m.id
                );
            }
        }
    }

    /// A revert guard like the Anthropic one above: ids each vendor retired,
    /// or never published, that were once curated here.
    #[test]
    fn curated_ids_are_not_known_dead_ids() {
        const DEAD: &[(&str, &str)] = &[
            ("openai", "o4-mini"),
            ("openai", "gpt-5.1-mini"),
            ("deepseek", "deepseek-chat"),
            ("deepseek", "deepseek-reasoner"),
            ("perplexity", "sonar-reasoning"),
            ("zai", "glm-4.5-air"),
            ("minimax", "MiniMax-M2"),
        ];
        for (brand, dead) in DEAD {
            let e = get_entry(brand).expect("brand present");
            assert!(
                e.curated_models.iter().all(|m| m.id != *dead),
                "{brand} curates dead model {dead}"
            );
        }
    }

    #[test]
    fn openrouter_carries_attribution_headers() {
        let e = get_entry("openrouter").expect("openrouter present");
        assert!(e.extra_headers.iter().any(|(k, _)| k == "HTTP-Referer"));
        assert!(e.extra_headers.iter().any(|(k, _)| k == "X-Title"));
    }

    #[test]
    fn minimax_lists_models_from_dedicated_openai_style_endpoint() {
        let e = get_entry("minimax").expect("minimax present");
        assert!(matches!(
            e.models_endpoint_style,
            ModelsEndpointStyle::OpenAiCompatible { ref url }
                if url == "https://api.minimax.io/v1/models"
        ));
        assert!(e
            .capabilities
            .as_ref()
            .is_some_and(|caps| !caps.supports_images));
        assert!(e.curated_models.iter().all(|m| !m.supports_images));
    }

    #[test]
    fn unknown_brands_default_to_requiring_a_key() {
        assert!(requires_api_key("groq"));
        assert!(requires_api_key("definitely-not-a-provider"));
        assert!(!requires_api_key("ollama"));
    }

    #[test]
    fn get_entry_returns_none_for_unknown_brand() {
        assert!(get_entry("definitely-not-a-provider").is_none());
        assert!(get_entry("openai").is_some());
    }

    #[test]
    fn hosted_endpoints_are_locked() {
        let e = get_entry("openai").expect("openai present");
        assert!(e.base_url_locked);
        assert!(e.requires_api_key);
    }

    #[test]
    fn long_tail_hosted_providers_are_not_bundled() {
        for id in [
            "cerebras",
            "fireworks",
            "groq",
            "mistral",
            "together",
            "xai",
        ] {
            assert!(get_entry(id).is_none(), "{id} should not be in the catalog");
        }
    }
}
