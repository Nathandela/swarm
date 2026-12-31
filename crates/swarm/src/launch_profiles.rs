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

fn endpoint(url: &str) -> bool {
    if crate::providers::claude::gateway_url(url) {
        return true;
    }
    // Accept plaintext only for an exact loopback host. Reuse the gateway
    // checks for ports and paths, including for bracketed IPv6 loopback.
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"].into_iter().any(|host| {
        rest.strip_prefix(host).is_some_and(|suffix| {
            (suffix.is_empty() || suffix.starts_with([':', '/']))
                && crate::providers::claude::gateway_url(&format!("https://localhost{suffix}"))
        })
    })
}

fn binding(root: &Path, name: &str) -> io::Result<(Value, String, String)> {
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
    if !endpoint(&settings.base_url) || !settings.auth_token_file.is_absolute() {
        return Err(io::Error::other(
            "use HTTPS or loopback and an absolute token file path",
        ));
    }
    let secret = crate::environment::private_text(&settings.auth_token_file)?;
    let token = secret.trim();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(io::Error::other("invalid profile token file"));
    }
    // A path alone does not bind the billing identity. The referenced
    // configuration is already pinned by its digest in the outer file.
    let mut proof = Sha256::new();
    proof.update(Sha256::digest(contents));
    proof.update(token);
    let hash = format!("{:x}", proof.finalize());
    Ok((
        json!({"name":name,"sha256":hash}),
        settings.base_url,
        token.to_owned(),
    ))
}

pub(crate) fn bind(environment: &[(String, String)], name: &str) -> io::Result<Value> {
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
    binding(&root, name).map(|value| value.0).map_err(|e| {
        io::Error::other(format!(
            "cannot load Claude launch profile or private token: {e}"
        ))
    })
}

pub(crate) fn verify(environment: &[(String, String)], saved: &Value) -> io::Result<()> {
    if !bind(environment, crate::ipc::field(saved, "name")).is_ok_and(|current| current == *saved) {
        return Err(crate::ipc::resume::repair(
            "launch_profile_changed",
            "Restore the original private Claude launch profile, referenced configuration and token before continuing.",
        ));
    }
    Ok(())
}

// Set credentials only on the final child, after its environment is rebuilt.
// Session records and arguments contain neither the endpoint nor the token.
pub(crate) fn apply(saved: &Value, child: &mut Command) -> io::Result<()> {
    apply_at(&root()?, saved, child)
}

fn apply_at(root: &Path, saved: &Value, child: &mut Command) -> io::Result<()> {
    let (current, base_url, token) = binding(root, crate::ipc::field(saved, "name"))?;
    if current != *saved {
        return Err(io::Error::other("launch profile changed since selection"));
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
        .env("ANTHROPIC_BASE_URL", base_url)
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
        let (saved, ..) = binding(&root, "work")?;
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
        fs::write(&key, "replaced-token")?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::write(&key, "test-token")?;
        apply_at(&root, &saved, &mut cmd)?;
        fs::write(&config, format!("{text}\n"))?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::write(&file, &text)?;
        assert!(binding(&root, "work").is_ok());
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::remove_file(file)?;
        assert!(apply_at(&root, &saved, &mut cmd).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn only_plain_https_or_loopback_endpoints_are_accepted() {
        for url in [
            "https://example.org/v1",
            "http://127.0.0.1:8000",
            "http://localhost",
            "http://[::1]:3000/api",
        ] {
            assert!(endpoint(url), "{url}");
        }
        for url in [
            "https://host:0",
            "http://127.0.0.1.example",
            "http://localhost@other",
            "http://[::1]host",
            "https://host/#secret",
            "https://host/?key=x",
            "https://host:bad",
        ] {
            assert!(!endpoint(url), "{url}");
        }
    }
}
