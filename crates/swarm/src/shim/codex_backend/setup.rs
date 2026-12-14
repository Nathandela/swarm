//! Resolve native setup before the viewer can race the app-server's hook review.
use super::{Channel, Duration, Instant, Path, Value, field, io, json, read, send};
use crate::setup_trust::Consent;

fn inventory<'a>(result: &'a Value, cwd: &str) -> io::Result<&'a [Value]> {
    let [row] = result["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    else {
        return Err(io::Error::other("unexpected hook inventory"));
    };
    if row["cwd"] != cwd || row["errors"] != json!([]) {
        return Err(io::Error::other("unverified hook inventory"));
    }
    row["hooks"]
        .as_array()
        .filter(|list| list.len() <= 256)
        .map(Vec::as_slice)
        .ok_or_else(|| io::Error::other("invalid hook inventory"))
}

fn approvals(
    hooks: &[Value],
    workspace: &Path,
    profile: bool,
) -> io::Result<serde_json::Map<String, Value>> {
    let mut updates = serde_json::Map::new();
    let mut seen = std::collections::HashSet::new();
    for hook in hooks {
        let key = field(hook, "key");
        if key.is_empty() || key.len() > 4096 || !seen.insert(key) {
            return Err(io::Error::other("invalid hook key"));
        }
        if hook["enabled"] == false || matches!(field(hook, "trustStatus"), "trusted" | "managed") {
            continue;
        }
        if hook["enabled"] != true
            || !matches!(field(hook, "trustStatus"), "untrusted" | "modified")
        {
            return Err(io::Error::other("unknown hook status"));
        }
        match field(hook, "source") {
            "user" | "plugin" if !profile => continue,
            "user" | "plugin" => (),
            "project" => {
                let path = Path::new(field(hook, "sourcePath"));
                if !path.is_absolute() || !path.canonicalize()?.starts_with(workspace) {
                    continue;
                }
            }
            _ => return Err(io::Error::other("unknown hook source")),
        }
        let hash = field(hook, "currentHash");
        if !hash
            .strip_prefix("sha256:")
            .is_some_and(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io::Error::other("invalid hook hash"));
        }
        updates.insert(key.into(), json!({"trusted_hash":hash}));
    }
    Ok(updates)
}

impl Channel {
    pub(in crate::shim) fn setup_trust(
        &mut self,
        cwd: &Path,
        version: &str,
        trust: &Consent,
    ) -> io::Result<()> {
        if !crate::providers::at_least(version, (0, 171, 0))
            || self.user_agent.split_whitespace().next() != Some(&format!("swarm/{version}"))
        {
            return Err(io::Error::other("unqualified Codex setup version"));
        }
        let path = trust
            .workspace
            .to_str()
            .ok_or_else(|| io::Error::other("invalid workspace"))?;
        let end = Instant::now() + Duration::from_secs(5);
        let mut id = 10000;
        let mut call = |method: &str, params: Value| -> io::Result<Value> {
            if !trust.valid(cwd) || Instant::now() >= end {
                return Err(io::Error::other("startup consent changed or expired"));
            }
            id += 1;
            send(
                &mut self.connection,
                json!({"id":id,"method":method,"params":params}),
            )?;
            while Instant::now() < end {
                let Some(mut msg) = read(&mut self.connection)? else {
                    continue;
                };
                if msg["id"] == id && msg["method"].is_null() {
                    if !msg["result"].is_object() || !msg["error"].is_null() {
                        return Err(io::Error::other("Codex setup request refused"));
                    }
                    return Ok(msg["result"].take());
                }
                if !msg["id"].is_null() {
                    return Err(io::Error::other("unexpected Codex setup request"));
                }
            }
            Err(io::Error::other("Codex setup timed out"))
        };
        let edit = |key: &str, value: Value| json!({"edits":[{"keyPath":key,"value":value,"mergeStrategy":"upsert"}],"reloadUserConfig":true});
        let config = call("config/read", json!({"cwd":path,"includeLayers":false}))?;
        if !config["config"].is_object() {
            return Err(io::Error::other("missing Codex settings"));
        }
        if config["config"]["projects"][path]["trust_level"] != "trusted" {
            let key = format!("projects.{}.trust_level", serde_json::to_string(path)?);
            if call("config/batchWrite", edit(&key, json!("trusted")))?["status"] != "ok" {
                return Err(io::Error::other("workspace trust not saved"));
            }
        }
        let list = json!({"cwds":[path]});
        let result = call("hooks/list", list.clone())?;
        let updates = approvals(
            inventory(&result, path)?,
            &trust.workspace,
            trust.profile_hooks,
        )?;
        if updates.is_empty() {
            return Ok(());
        }
        if call("config/batchWrite", edit("hooks.state", json!(updates)))?["status"] != "ok" {
            return Err(io::Error::other("hook trust not saved"));
        }
        let result = call("hooks/list", list)?;
        let hooks = inventory(&result, path)?;
        if !updates.iter().all(|(key, v)| {
            hooks.iter().any(|h| {
                h["key"] == *key
                    && h["currentHash"] == v["trusted_hash"]
                    && h["trustStatus"] == "trusted"
            })
        }) {
            return Err(io::Error::other("hook changed during startup"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_hash_and_inventory_must_match() {
        let source = std::env::current_exe().unwrap().canonicalize().unwrap();
        let cwd = source.parent().unwrap();
        let hash = format!("sha256:{}", "a".repeat(64));
        let project = json!({"key":"project.key","enabled":true,"source":"project","sourcePath":source,"trustStatus":"modified","currentHash":hash});
        let user = json!({"key":"user","enabled":true,"source":"user","trustStatus":"untrusted","currentHash":hash});
        let plugin = json!({"key":"plugin","enabled":true,"source":"plugin","trustStatus":"untrusted","currentHash":hash});
        let disabled = json!({"key":"off","enabled":false});
        let hooks = [project.clone(), user.clone(), plugin, disabled];
        let local = approvals(&hooks, cwd, false).unwrap();
        assert_eq!(local.len(), 1);
        assert_eq!(local["project.key"]["trusted_hash"], hash);
        assert_eq!(approvals(&hooks, cwd, true).unwrap().len(), 3);
        assert!(
            approvals(&hooks, &cwd.join("other"), false)
                .unwrap()
                .is_empty()
        );
        assert!(approvals(&[user.clone(), user], cwd, true).is_err());
        for (key, value) in [
            ("currentHash", "sha256:00"),
            ("trustStatus", "unknown"),
            ("source", "unknown"),
        ] {
            let mut bad = project.clone();
            bad[key] = json!(value);
            assert!(approvals(&[bad], cwd, true).is_err());
        }
        assert!(
            inventory(
                &json!({"data":[{"cwd":"wrong","hooks":[],"errors":[]}]}),
                "expected"
            )
            .is_err()
        );
        assert!(
            inventory(
                &json!({"data":[{"cwd":"expected","hooks":[],"errors":[{}]}]}),
                "expected"
            )
            .is_err()
        );
    }
}
