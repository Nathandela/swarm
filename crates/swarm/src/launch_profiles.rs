//! Optional per-provider profiles for interactive launches.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const CAP: &str = "launch-profile-v2";
pub(crate) const DEFAULT: &str = "default";

fn root() -> io::Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".config/swarm"))
        .ok_or_else(|| io::Error::other("profile requires an absolute home directory"))
}

fn valid(name: &str) -> bool {
    name != DEFAULT
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn discover(root: &Path, provider: &str) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(root.join("profiles").join(provider))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let file = entry.file_name();
            let name = file.to_str()?.strip_suffix(".toml")?;
            valid(name).then(|| name.to_owned())
        })
        .collect();
    names.sort();
    if !names.is_empty() {
        names.insert(0, DEFAULT.to_owned());
    }
    names
}

pub(crate) fn choices(provider: &str) -> Vec<String> {
    root()
        .map(|root| discover(&root, provider))
        .unwrap_or_default()
}

#[derive(serde::Deserialize)]
struct Profile {
    config: Option<Reference>,
    claude: Option<Claude>,
}

#[derive(serde::Deserialize)]
struct Reference {
    path: PathBuf,
    sha256: String,
}

#[derive(serde::Deserialize)]
struct Claude {
    base_url: String,
    auth_token_file: PathBuf,
}

fn parse(text: &str) -> io::Result<Profile> {
    toml::from_str(text).map_err(|_| io::Error::other("invalid profile TOML"))
}

fn binding(root: &Path, name: &str) -> io::Result<(Value, Claude)> {
    if !valid(name) {
        return Err(io::Error::other("invalid launch profile name"));
    }
    let path = root.join("profiles/claude").join(format!("{name}.toml"));
    let contents = crate::environment::private_text(&path)?;
    let mut profile = parse(&contents)?;
    if let Some(reference) = profile.config {
        if profile.claude.is_some() || !reference.path.is_absolute() {
            return Err(io::Error::other(
                "expected a single absolute profile reference",
            ));
        }
        let target = crate::environment::private_text(&reference.path)?;
        if format!("{:x}", Sha256::digest(&target)) != reference.sha256 {
            return Err(io::Error::other("referenced configuration changed"));
        }
        profile = parse(&target)?;
        if profile.config.is_some() {
            return Err(io::Error::other(
                "nested profile references are unsupported",
            ));
        }
    }
    let settings = profile
        .claude
        .ok_or_else(|| io::Error::other("missing Claude profile settings"))?;
    let uri = settings
        .base_url
        .parse::<ureq::http::Uri>()
        .map_err(|_| io::Error::other("invalid profile endpoint"))?;
    let local = matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(uri.scheme_str() == Some("https") || local && uri.scheme_str() == Some("http"))
        || uri.host().is_none()
        || uri.authority().is_some_and(|a| a.as_str().contains('@'))
        || uri.query().is_some()
        || !settings.auth_token_file.is_absolute()
    {
        return Err(io::Error::other(
            "use HTTPS or loopback and an absolute token file path",
        ));
    }
    let hash = format!("{:x}", Sha256::digest(contents));
    Ok((json!({"name":name,"sha256":hash}), settings))
}

pub(crate) fn bind(
    provider: &str,
    environment: &[(String, String)],
    name: &str,
) -> io::Result<Value> {
    if provider != "claude" {
        return Err(io::Error::other("launch profiles require Claude"));
    }
    let root = root()?;
    if environment
        .iter()
        .rev()
        .find(|(key, _)| key == "HOME")
        .is_none_or(|(_, home)| Path::new(home).join(".config/swarm") != root)
    {
        return Err(io::Error::other(
            "profile requires the supervisor's home directory",
        ));
    }
    Ok(binding(&root, name)?.0)
}

// Set credentials only on the final child, after its environment is rebuilt.
// Session records and arguments contain neither the endpoint nor the token.
pub(crate) fn apply(saved: &Value, child: &mut Command) -> io::Result<()> {
    apply_at(&root()?, saved, child)
}

fn apply_at(root: &Path, saved: &Value, child: &mut Command) -> io::Result<()> {
    let (current, settings) = binding(root, crate::ipc::field(saved, "name"))?;
    if current != *saved {
        return Err(io::Error::other("launch profile changed since selection"));
    }
    let token = crate::environment::private_text(&settings.auth_token_file)?;
    let token = token.trim();
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(io::Error::other("invalid profile token file"));
    }
    for key in [
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        child.env_remove(key);
    }
    child
        .env("ANTHROPIC_BASE_URL", settings.base_url)
        .env("ANTHROPIC_AUTH_TOKEN", token);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn profiles_are_local_sorted_and_bound_to_the_selected_file() -> io::Result<()> {
        let root = crate::test_temp::root().join(crate::supervisor::runtime::random_id()?);
        let dir = root.join("profiles/claude");
        assert!(discover(&root, "claude").is_empty());
        fs::create_dir_all(&dir)?;
        for name in [
            "work.toml",
            "default.toml",
            "alpha.toml",
            ".hidden.toml",
            "x.json",
        ] {
            fs::write(dir.join(name), "mode = 1")?;
        }
        symlink("work.toml", dir.join("linked.toml"))?;
        assert_eq!(discover(&root, "claude"), ["default", "alpha", "work"]);
        assert!(discover(&root, "codex").is_empty());
        for name in ["../work", "default", "", "linked", "/tmp/x", "a/b"] {
            assert!(binding(&root, name).is_err());
        }
        let file = dir.join("work.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        let key = root.join("token");
        fs::write(&key, "test-token\n")?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        let config = root.join("client.toml");
        let text = format!(
            "[claude]\nbase_url = 'https://example.test/api'\nauth_token_file = '{}'\n",
            key.display()
        );
        fs::write(&config, &text)?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        fs::write(
            &file,
            format!(
                "config = {{path = '{}', sha256 = '{:x}'}}\n",
                config.display(),
                Sha256::digest(&text)
            ),
        )?;
        let (saved, _) = binding(&root, "work")?;
        assert!(!saved.to_string().contains("test-token"));
        let mut cmd = Command::new("claude");
        cmd.env("ANTHROPIC_API_KEY", "old");
        apply_at(&root, &saved, &mut cmd)?;
        assert!(cmd.get_args().next().is_none());
        let env = cmd.get_envs().collect::<std::collections::HashMap<_, _>>();
        assert_eq!(env[std::ffi::OsStr::new("ANTHROPIC_API_KEY")], None);
        assert_eq!(
            env[std::ffi::OsStr::new("ANTHROPIC_AUTH_TOKEN")].unwrap(),
            "test-token"
        );
        assert_eq!(
            env[std::ffi::OsStr::new("ANTHROPIC_BASE_URL")].unwrap(),
            "https://example.test/api"
        );
        fs::write(&key, " ")?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::write(&key, "test-token")?;
        fs::write(&config, format!("{text}\n"))?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::write(&file, &text)?;
        assert!(binding(&root, "work").is_ok());
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::remove_file(file)?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::remove_dir_all(root)
    }
}
