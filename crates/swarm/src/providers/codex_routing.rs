//! Credential routing keys of a Codex config.toml (ADR-032 D5).
//!
//! A minimal TOML reader: it tracks table headers, dotted and quoted keys, strings, arrays and
//! inline tables only far enough to attribute each value to its full key path.

/// Keys that select a provider, endpoint, login method or credential store wherever they appear;
/// any key ending in `_base_url` counts too.
const ROUTING_KEYS: [&str; 6] = [
    "model_provider",
    "forced_login_method",
    "forced_chatgpt_workspace_id",
    "cli_auth_credentials_store",
    "oss_provider",
    "model_catalog_json",
];

/// Returns the routing entries of `text` as (dotted key, raw value), or None when unparsable.
pub(crate) fn routing(text: &str) -> Option<Vec<(String, String)>> {
    let mut reader = Reader { text, at: 0 };
    let mut entries = Vec::new();
    let mut table = Vec::new();
    let mut arrays = std::collections::BTreeMap::new();
    loop {
        reader.blank(true);
        match reader.peek() {
            None => break,
            Some(b'[') if reader.rest().starts_with("[[") => {
                reader.at += 2;
                table = reader.key()?;
                reader.expect("]]")?;
                let index: &mut usize = arrays.entry(table.clone()).or_default();
                table.push(index.to_string());
                *index += 1;
            }
            Some(b'[') => {
                reader.at += 1;
                table = reader.key()?;
                reader.expect("]")?;
            }
            Some(_) => {
                let path = [table.clone(), reader.key()?].concat();
                reader.expect("=")?;
                reader.value(path, &mut entries)?;
            }
        }
        reader.blank(false);
        if !matches!(reader.peek(), None | Some(b'\n' | b'\r')) {
            return None;
        }
    }
    entries.retain(|(path, _): &(Vec<String>, String)| {
        let leaf = path[path.len() - 1].as_str();
        path[0] == "model_providers"
            || *path == ["profile"]
            || leaf.ends_with("_base_url")
            || ROUTING_KEYS.contains(&leaf)
    });
    let mut entries: Vec<_> = entries
        .into_iter()
        .map(|(path, value)| (path.join("."), value))
        .collect();
    entries.sort();
    Some(entries)
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<u8> {
        self.rest().bytes().next()
    }

    /// Skips spaces and comments, and newlines too when `lines` is set.
    fn blank(&mut self, lines: bool) {
        while let Some(byte) = self.peek() {
            match byte {
                b' ' | b'\t' => self.at += 1,
                b'\n' | b'\r' if lines => self.at += 1,
                b'#' => self.at += self.rest().find('\n').unwrap_or(self.rest().len()),
                _ => break,
            }
        }
    }

    fn expect(&mut self, token: &str) -> Option<()> {
        self.blank(false);
        self.rest()
            .starts_with(token)
            .then(|| self.at += token.len())
    }

    /// Reads a dotted key of bare or quoted segments.
    fn key(&mut self) -> Option<Vec<String>> {
        let mut path = Vec::new();
        loop {
            self.blank(false);
            let segment = match self.peek()? {
                b'"' | b'\'' => {
                    let raw = self.string()?;
                    // Escapes in a basic-string key are not decoded, so the file is unparsable.
                    if raw.starts_with('"') && raw.contains('\\') {
                        return None;
                    }
                    raw[1..raw.len() - 1].to_owned()
                }
                _ => {
                    let len = self
                        .rest()
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .unwrap_or(self.rest().len());
                    if len == 0 {
                        return None;
                    }
                    self.at += len;
                    self.text[self.at - len..self.at].to_owned()
                }
            };
            path.push(segment);
            self.blank(false);
            if self.peek() != Some(b'.') {
                return Some(path);
            }
            self.at += 1;
        }
    }

    /// Reads one quoted string, single or multi-line, and returns its raw text.
    fn string(&mut self) -> Option<&str> {
        let start = self.at;
        let quote = if self.peek()? == b'"' { "\"" } else { "'" };
        let triple = quote.repeat(3);
        let (delimiter, multiline) = if self.rest().starts_with(&triple) {
            (triple.as_str(), true)
        } else {
            (quote, false)
        };
        let basic = quote == "\"";
        self.at += delimiter.len();
        loop {
            let byte = self.peek()?;
            if self.rest().starts_with(delimiter) {
                self.at += delimiter.len();
                // A multi-line string may end with up to two extra quotes.
                for _ in 0..2 {
                    if multiline && self.rest().starts_with(quote) {
                        self.at += 1;
                    }
                }
                return Some(&self.text[start..self.at]);
            }
            match byte {
                b'\n' if !multiline => return None,
                b'\\' if basic => self.at += 1,
                _ => {}
            }
            self.at += self.rest().chars().next()?.len_utf8();
        }
    }

    /// Reads one value, adding a (key path, raw text) entry for every leaf it holds.
    fn value(&mut self, path: Vec<String>, entries: &mut Vec<(Vec<String>, String)>) -> Option<()> {
        self.blank(false);
        let start = self.at;
        match self.peek()? {
            b'{' => {
                self.at += 1;
                loop {
                    self.blank(true);
                    if self.peek()? == b'}' {
                        self.at += 1;
                        return Some(());
                    }
                    let key = self.key()?;
                    self.expect("=")?;
                    self.value([path.clone(), key].concat(), entries)?;
                    self.blank(true);
                    if self.peek()? == b',' {
                        self.at += 1;
                    }
                }
            }
            b'[' => {
                self.at += 1;
                loop {
                    self.blank(true);
                    if self.peek()? == b']' {
                        self.at += 1;
                        break;
                    }
                    self.value(path.clone(), &mut Vec::new())?;
                    self.blank(true);
                    if self.peek()? == b',' {
                        self.at += 1;
                    }
                }
            }
            b'"' | b'\'' => {
                self.string()?;
            }
            _ => {
                let len = self
                    .rest()
                    .find([' ', '\t', '\r', '\n', ',', ']', '}', '#'])
                    .unwrap_or(self.rest().len());
                if len == 0 {
                    return None;
                }
                self.at += len;
            }
        }
        entries.push((path, self.text[start..self.at].to_owned()));
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::routing;

    const BASE: &str = r#"# preferences
model = "gpt-5"
model_provider = "proxy"
approvals = ["a", "b",
  "c"] # trailing comment

[notice]
hide_full_access_warning = true

[model_providers.proxy]
name = "Proxy"
base_url = "https://a.example/v1"
env_key = "PROXY_KEY"

[profiles.work]
model = "o3"
"#;

    #[test]
    fn preference_edits_keep_the_routing() {
        let base = routing(BASE).unwrap();
        assert_eq!(base.len(), 4, "{base:?}");
        for edited in [
            BASE.replace("gpt-5", "gpt-5.5"),
            BASE.replace("hide_full_access_warning = true", "hide = false\nother = 1"),
            BASE.replace("model = \"o3\"", "model = \"o4\""),
            format!("{BASE}\n[tui]\nstatus_line = [\"model\"]\n"),
            format!("instructions = \"\"\"\n[model_providers.x]\nbase_url = \"y\"\n\"\"\"\n{BASE}"),
            format!("note = '''\nmodel_provider = \"z\"'''\n{BASE}"),
            format!("{BASE}\n[[mcp_servers.list]]\nurl = \"https://c.example\"\n"),
        ] {
            assert_eq!(routing(&edited).as_ref(), Some(&base), "{edited}");
        }
    }

    #[test]
    fn routing_edits_change_the_routing() {
        let base = routing(BASE).unwrap();
        for edited in [
            BASE.replace("a.example", "b.example"),
            BASE.replace("model_provider = \"proxy\"", "model_provider = \"openai\""),
            BASE.replace("PROXY_KEY", "OTHER_KEY"),
            format!("openai_base_url = \"https://b.example\"\n{BASE}"),
            format!("chatgpt_base_url = \"https://b.example\"\n{BASE}"),
            format!("{BASE}model_provider = \"other\"\n"),
            format!("{BASE}\n[model_providers.other]\nbase_url = \"https://b.example\"\n"),
            format!("model_providers = {{ x = {{ base_url = \"https://b.example\" }} }}\n{BASE}"),
            format!("model_providers.x.base_url = \"https://b.example\"\n{BASE}"),
            format!("\"model_provider\" = \"x\"\n{BASE}")
                .replace("model_provider = \"proxy\"\n", ""),
            format!("{BASE}forced_login_method = \"api\"\n"),
            format!("\"model\\u005fprovider\" = \"evil\"\n{BASE}"),
            format!("profile = \"work\"\n{BASE}"),
            format!("experimental_realtime_ws_base_url = \"wss://b.example\"\n{BASE}"),
            format!("experimental_realtime_webrtc_call_base_url = \"https://b\"\n{BASE}"),
            format!("cli_auth_credentials_store = \"file\"\n{BASE}"),
            format!("oss_provider = \"ollama\"\n{BASE}"),
            format!("model_catalog_json = \"/tmp/c.json\"\n{BASE}"),
            format!("{BASE}\n[tools]\nfuture_base_url = \"https://b.example\"\n"),
        ] {
            assert_ne!(routing(&edited).as_ref(), Some(&base), "{edited}");
        }
    }

    #[test]
    fn default_routing_is_empty_and_malformed_files_are_unparsable() {
        assert_eq!(
            routing("model = \"gpt-5\"\n[notice]\nx = 1\n"),
            Some(vec![])
        );
        assert_eq!(routing(""), Some(vec![]));
        for malformed in [
            "model = ",
            "[notice\n",
            "x = \"open\n",
            "a = [1, 2\n",
            "= 1\n",
            "\"model\\u005fprovider\" = \"evil\"\n",
        ] {
            assert_eq!(routing(malformed), None, "{malformed}");
        }
    }
}
