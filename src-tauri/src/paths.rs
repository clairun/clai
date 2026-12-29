use std::path::{Path, PathBuf};

/// The user's home directory: the base for `~/.clai` and any `~/...` path,
/// the home the shell filesystem policy is compiled against
/// (`EffectiveFilesystemPolicy::from_config`) and the base for `~` in
/// `fs_request_grant`. Use it instead of `providers::get_home_dir` so every
/// caller gets one answer.
pub(crate) fn real_home() -> Option<PathBuf> {
    dirs::home_dir()
}

pub fn clai_home() -> PathBuf {
    std::env::var_os("CLAI_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| real_home().map(|home| home.join(".clai")))
        .unwrap_or_else(|| PathBuf::from(".clai"))
}

/// Where shared agent definitions keep their own files, such as their
/// craft.
pub fn clai_agents_root() -> PathBuf {
    clai_home().join("agents")
}

pub fn clai_skills_root() -> PathBuf {
    clai_home().join("skills")
}

pub fn clai_cache_root() -> PathBuf {
    clai_home().join("cache")
}

pub fn clai_cache_bundled_root() -> PathBuf {
    clai_cache_root().join("bundled")
}

pub fn clai_cache_skill_sources_root() -> PathBuf {
    clai_cache_root().join("skill-sources")
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let value = path.to_string_lossy();
    if value == "~" {
        return real_home().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = real_home() {
            return home.join(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_tilde_passes_absolute_and_relative_through() {
        // Non-tilde paths are returned unchanged regardless of home.
        assert_eq!(expand_tilde(Path::new("/abs/x")), PathBuf::from("/abs/x"));
        assert_eq!(expand_tilde(Path::new("rel/x")), PathBuf::from("rel/x"));
    }

    #[test]
    fn expand_tilde_joins_under_home_when_resolvable() {
        if let Some(home) = dirs::home_dir() {
            assert_eq!(expand_tilde(Path::new("~/.clai")), home.join(".clai"));
            assert_eq!(expand_tilde(Path::new("~")), home);
        }
    }
}
