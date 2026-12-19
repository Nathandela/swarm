//! The registered global command and its Gateway option validator share one definition.
use crate::discord::config::{Config, snowflake};
use serde_json::{Value, json};
use std::{sync::LazyLock, time::Instant};

#[derive(Clone, PartialEq, Eq)]
pub(in crate::discord) enum Command {
    Status,
    Agents {
        page: u8,
    },
    Queue {
        page: u8,
    },
    Pending {
        page: u8,
    },
    Recover,
    Cancel {
        code: String,
    },
    Spawn {
        cli: String,
        prompt: String,
        name: Option<String>,
    },
    Watch {
        mode: String,
        code: String,
    },
    Voice {
        agent: String,
    },
    Hangup,
    Button {
        message_id: String,
        custom_id: String,
    },
}

// No token, private transport data or Debug rendering of the owner's prompt.
#[derive(Clone)]
pub(in crate::discord) struct Event {
    pub(in crate::discord) id: u64,
    pub(in crate::discord) epoch: u64,
    pub(in crate::discord) sequence: u64,
    pub(in crate::discord) generation: String,
    pub(in crate::discord) received_at: Instant,
    pub(in crate::discord) command: Command,
}

const MAX_PROMPT_CHARS: usize = 1_500;
const MAX_NAME: usize = 40;
const MAX_CODE: usize = 64;

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    let page = json!({"type":4,"name":"page","description":"Page number, starting at 1",
        "min_value":1,"max_value":100});
    let code = |description: &str| {
        json!({"type":3,"name":"code","description":description,
        "required":true,"min_length":1,"max_length":MAX_CODE})
    };
    let choice = |name: &str, description: &str, values: &[&str]| {
        let choices: Vec<_> = values.iter().map(|v| json!({"name":v,"value":v})).collect();
        json!({"type":3,"name":name,"description":description,"required":true,"choices":choices})
    };
    json!({"name":"swarm","type":1,"description":"Manage Swarm in this private conversation",
    "integration_types":[0],"contexts":[1],"options":[
        {"name":"status","type":1,"description":"Check the connection, dispatcher and voice call"},
        {"name":"agents","type":1,"description":"List your agents and their last observed state","options":[page]},
        {"name":"queue","type":1,"description":"See waiting messages and cancellation codes","options":[page]},
        {"name":"cancel","type":1,"description":"Cancel one waiting message","options":[code("Item code from /swarm queue")]},
        {"name":"pending","type":1,"description":"Find decisions that need your attention","options":[page]},
        {"name":"recover","type":1,"description":"Check what is holding work and how to recover"},
        {"name":"spawn","type":1,"description":"Start a new agent in the authorized project","options":[
            choice("cli","Agent to start",&["codex","claude","agy","hermes","opencode"]),
            {"type":3,"name":"prompt","description":"Task for the agent","required":true,"min_length":1,"max_length":MAX_PROMPT_CHARS},
            {"type":3,"name":"name","description":"Short display name","min_length":1,"max_length":MAX_NAME}]},
        {"name":"watch","type":1,"description":"Change updates or show details for a watch","options":[
            choice("mode","Update preference or action",&["changes","hourly","stop","details"]),
            code("Current watch code")]},
        {"name":"voice","type":1,"description":"Start a private Discord voice discussion","options":[
            choice("agent","Agent to talk to",&["codex","claude"])]},
        {"name":"hangup","type":1,"description":"End the current voice call or pending start"}
    ]})
});

pub(in crate::discord) fn definition() -> Value {
    SCHEMA.clone()
}

pub(crate) fn valid_name(text: &str) -> bool {
    (1..=MAX_NAME).contains(&text.len())
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" _-".contains(&b))
}

pub(crate) fn valid_prompt(text: &str) -> bool {
    let start = text.trim_start();
    text.len() <= 4096
        && text.chars().count() <= MAX_PROMPT_CHARS
        && !start.is_empty()
        && !start.starts_with(['-', '/'])
        && !text.chars().any(|c| {
            c.is_control() && !matches!(c, '\n' | '\t')
                || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
}

fn valid_argument(spec: &Value, argument: &Value) -> bool {
    if argument.as_object().is_none_or(|fields| fields.len() != 3)
        || argument["type"] != spec["type"]
    {
        return false;
    }
    let value = &argument["value"];
    if spec["type"] == 4 {
        return value.as_u64().is_some_and(|n| {
            (spec["min_value"].as_u64().unwrap()..=spec["max_value"].as_u64().unwrap()).contains(&n)
        });
    }
    let Some(text) = value.as_str().filter(|s| s.len() <= 4096) else {
        return false;
    };
    if let Some(choices) = spec["choices"].as_array() {
        return choices.iter().any(|choice| choice["value"] == text);
    }
    match spec["name"].as_str() {
        Some("name") => valid_name(text),
        Some("code") => {
            (1..=MAX_CODE).contains(&text.len())
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        }
        Some("prompt") => valid_prompt(text),
        _ => false,
    }
}

fn options(data: &Value) -> Option<&[Value]> {
    match data.get("options") {
        Some(value) => value.as_array().map(Vec::as_slice),
        None => Some(&[]),
    }
}

fn slash(command_id: &str, data: &Value) -> Option<Command> {
    if data["id"] != command_id
        || data["type"] != SCHEMA["type"]
        || data["name"] != SCHEMA["name"]
        || !data["guild_id"].is_null()
        || !data["target_id"].is_null()
    {
        return None;
    }
    let [sub] = options(data)? else { return None };
    let name = sub["name"].as_str()?;
    let spec = options(&SCHEMA)?.iter().find(|s| s["name"] == name)?;
    if sub["type"] != spec["type"]
        || sub
            .as_object()?
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "type" | "options"))
    {
        return None;
    }
    let args = options(sub)?;
    let declarations = options(spec)?;
    if args.len() > declarations.len() {
        return None;
    }
    let find = |key: &str| args.iter().find(|arg| arg["name"] == key);
    let mut matched = 0;
    for decl in declarations {
        match find(decl["name"].as_str()?) {
            Some(arg) if valid_argument(decl, arg) => matched += 1,
            None if decl["required"] != true => (),
            _ => return None,
        }
    }
    // Matching each declaration once rejects both duplicate arguments and undeclared options.
    if matched != args.len() {
        return None;
    }
    let text = |key: &str| find(key)?["value"].as_str().map(str::to_owned);
    let page = find("page")
        .and_then(|arg| arg["value"].as_u64())
        .unwrap_or(1) as u8;
    Some(match name {
        "status" => Command::Status,
        "agents" => Command::Agents { page },
        "queue" => Command::Queue { page },
        "pending" => Command::Pending { page },
        "recover" => Command::Recover,
        "cancel" => Command::Cancel {
            code: text("code")?,
        },
        "spawn" => Command::Spawn {
            cli: text("cli")?,
            prompt: text("prompt")?,
            name: text("name"),
        },
        "watch" => Command::Watch {
            mode: text("mode")?,
            code: text("code")?,
        },
        "voice" => Command::Voice {
            agent: text("agent")?,
        },
        "hangup" => Command::Hangup,
        _ => return None,
    })
}

// The action owner must also match the durable bot receipt and re-read the live source.
fn button(d: &Value) -> Option<Command> {
    let message = &d["message"];
    let data = &d["data"];
    let id = message["id"].as_str().filter(|id| snowflake(id))?;
    let custom = data["custom_id"].as_str()?;
    if data["component_type"] != 2
        || data
            .as_object()?
            .keys()
            .any(|key| !matches!(key.as_str(), "component_type" | "custom_id" | "id"))
        || data.get("id").is_some_and(|v| !v.is_u64())
        || !(1..=100).contains(&custom.len())
        || !custom
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        || message["channel_id"] != d["channel_id"]
        || message["type"] != 0
        || message["flags"].as_u64()? & 64 != 0
        || !message["guild_id"].is_null()
        || !message["webhook_id"].is_null()
        || message["author"]["id"] != d["application_id"]
        || message["author"]["bot"] != true
    {
        return None;
    }
    let rows = message["components"].as_array()?;
    if rows.len() > 5 {
        return None;
    }
    let mut present = false;
    for row in rows {
        let buttons = row["components"].as_array()?;
        if row["type"] != 1 || buttons.len() > 5 {
            return None;
        }
        for component in buttons.iter().filter(|c| c["custom_id"] == custom) {
            if present
                || component["type"] != 2
                || !matches!(component["style"].as_u64(), Some(1..=4))
                || component.get("disabled").is_some_and(|v| v != false)
                || data.get("id").is_some_and(|id| *id != component["id"])
            {
                return None;
            }
            present = true;
        }
    }
    present.then(|| Command::Button {
        message_id: id.into(),
        custom_id: custom.into(),
    })
}

pub(in crate::discord) fn parse(
    cfg: &Config,
    command_id: &str,
    generation: &str,
    epoch: u64,
    frame: &Value,
    received_at: Instant,
) -> Option<Event> {
    let d = &frame["d"];
    let user = &d["user"];
    let sequence = frame["s"].as_u64()?;
    if !cfg.enabled()
        || cfg.text("mode") != "personal"
        || generation.is_empty()
        || !snowflake(command_id)
        || frame["op"] != 0
        || frame["t"] != "INTERACTION_CREATE"
        || d["application_id"] != cfg.text("application_id")
        || d["context"] != 1
        || d["channel"]["type"] != 1
        || d["channel_id"] != cfg.text("dm_channel_id")
        || d["channel"]["id"] != d["channel_id"]
        || !d["guild_id"].is_null()
        || !d["channel"]["guild_id"].is_null()
        || !d["member"].is_null()
        || !d["webhook_id"].is_null()
        || d["authorizing_integration_owners"].as_object()?.len() != 1
        || d["authorizing_integration_owners"]["0"] != "0"
        || user["id"] != cfg.text("owner_id")
        || ["bot", "system"]
            .iter()
            .any(|k| user.get(*k).is_some_and(|v| v != false))
    {
        return None;
    }
    let id = d["id"].as_str().filter(|id| snowflake(id))?.parse().ok()?;
    let command = match d["type"].as_u64()? {
        2 if d["message"].is_null() => slash(command_id, &d["data"])?,
        3 => button(d)?,
        _ => return None,
    };
    Some(Event {
        id,
        epoch,
        sequence,
        generation: generation.into(),
        received_at,
        command,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::discord::controls) fn cfg() -> Config {
        Config(
            json!({"mode":"personal","enabled":true,"application_id":"200",
            "owner_id":"300","dm_channel_id":"400","installation_id":"local"}),
        )
    }

    pub(in crate::discord::controls) fn frame(id: u64, verb: &str, args: Value) -> Value {
        json!({"op":0,"s":9,"t":"INTERACTION_CREATE","d":{
            "version":1,"id":id.to_string(),"application_id":"200","type":2,"token":"PRIVATE_fixture",
            "context":1,"channel_id":"400","channel":{"id":"400","type":1},
            "user":{"id":"300"},"authorizing_integration_owners":{"0":"0"},
            "data":{"type":1,"id":"500","name":"swarm","options":[{"type":1,"name":verb,"options":args}]}
        }})
    }

    fn parsed(frame: &Value) -> Option<Command> {
        parse(&cfg(), "500", "generation", 7, frame, Instant::now()).map(|event| event.command)
    }

    fn text_arg(key: &str, value: &str) -> Value {
        json!({"name":key,"type":3,"value":value})
    }

    #[test]
    fn registration_and_parser_agree_on_every_verb_and_static_choice() {
        let definition = definition();
        assert_eq!(definition["integration_types"], json!([0]));
        assert_eq!(definition["contexts"], json!([1]));
        let commands = options(&definition).unwrap();
        assert_eq!(commands.len(), 10);
        for command in commands {
            let verb = command["name"].as_str().unwrap();
            let declared = options(command).unwrap();
            let args: Vec<_> = declared
                .iter()
                .map(|spec| {
                    let key = spec["name"].as_str().unwrap();
                    if key == "page" {
                        return json!({"name":"page","type":4,"value":100});
                    }
                    text_arg(key, spec["choices"][0]["value"].as_str().unwrap_or("abc"))
                })
                .collect();
            let valid = frame(100, verb, json!(args));
            assert!(parsed(&valid).is_some(), "{verb}");
            for (i, spec) in declared.iter().enumerate() {
                let mut omitted = args.clone();
                omitted.remove(i);
                assert_eq!(
                    parsed(&frame(100, verb, json!(omitted))).is_none(),
                    spec["required"] == true
                );
                for choice in spec["choices"].as_array().into_iter().flatten() {
                    let mut other = valid.clone();
                    other["d"]["data"]["options"][0]["options"][i]["value"] =
                        choice["value"].clone();
                    assert!(parsed(&other).is_some());
                }
            }
        }
        let mut without_options = frame(101, "status", json!([]));
        without_options["d"]["data"]["options"][0]
            .as_object_mut()
            .unwrap()
            .shift_remove("options");
        assert!(matches!(parsed(&without_options), Some(Command::Status)));
        let spawn = frame(
            102,
            "spawn",
            json!([
                text_arg("prompt", "Hello\nworld!"),
                text_arg("cli", "claude")
            ]),
        );
        assert!(
            matches!(parsed(&spawn),Some(Command::Spawn{cli,prompt,name:None}) if cli=="claude" && prompt=="Hello\nworld!")
        );
        assert!(matches!(
            parsed(&frame(103, "queue", json!([]))),
            Some(Command::Queue { page: 1 })
        ));
    }

    #[test]
    fn exact_scope_and_option_shape_reject_forged_or_confusing_events() {
        let valid = frame(
            1,
            "spawn",
            json!([text_arg("cli", "codex"), text_arg("prompt", "task")]),
        );
        for (path, field) in [
            ("/application_id", json!("201")),
            ("/id", json!("01")),
            ("/user/id", json!("301")),
            ("/channel/id", json!("401")),
            ("/channel_id", json!("401")),
            ("/channel/type", json!(3)),
            ("/context", json!(0)),
            ("/context", json!(2)),
            ("/type", json!(5)),
            ("/data/name", json!("other")),
            ("/data/id", json!("501")),
            ("/data/type", json!(2)),
            ("/data/options/0/type", json!(2)),
            ("/authorizing_integration_owners", json!({"1":"300"})),
            (
                "/authorizing_integration_owners",
                json!({"0":"0","1":"300"}),
            ),
            ("/authorizing_integration_owners", json!({"0":"123"})),
            ("/data/options/0/options/0/value", json!("codex --force")),
            (
                "/data/options/0/options/1",
                json!({"name":"prompt","value":"task","type":3,"focused":true}),
            ),
            (
                "/data/options/0/options/1",
                json!({"name":"prompt","options":[],"type":1}),
            ),
        ] {
            let mut bad = valid.clone();
            *bad["d"].pointer_mut(path).unwrap() = field;
            assert!(parsed(&bad).is_none(), "{path}");
        }
        for (key, value) in [
            ("member", json!({})),
            ("guild_id", json!("1")),
            ("webhook_id", json!("1")),
            ("user", json!({"id":"300","bot":true})),
            ("user", json!({"id":"300","system":true})),
        ] {
            let mut bad = valid.clone();
            bad["d"][key] = value;
            assert!(parsed(&bad).is_none());
        }
        for arg in [
            text_arg("prompt", "second"),
            text_arg("path", "/tmp"),
            text_arg("name", "-bad"),
        ] {
            let mut bad = valid.clone();
            bad["d"]["data"]["options"][0]["options"]
                .as_array_mut()
                .unwrap()
                .push(arg);
            assert!(parsed(&bad).is_none());
        }
        for page in [json!(0), json!(101), json!(1.5), json!("1"), json!(-1)] {
            assert!(
                parsed(&frame(
                    1,
                    "agents",
                    json!([{"name":"page","type":4,"value":page}])
                ))
                .is_none()
            );
        }
        assert!(parsed(&frame(1, "voice", json!([text_arg("agent", "agy")]))).is_none());
        assert!(parsed(&frame(1, "cancel", json!([text_arg("code", "../id")]))).is_none());
    }

    #[test]
    fn spawn_text_remains_literal_with_bounded_names_scalars_and_bytes() {
        assert!(valid_prompt("One <two>\n\tthree"));
        assert!(valid_prompt(&"é".repeat(1500)));
        assert!(valid_prompt(&"🍏".repeat(1024)));
        assert!(!valid_prompt(&"🍏".repeat(1025)));
        assert!(!valid_prompt(&"a".repeat(1501)));
        for text in [
            "",
            " \n\t",
            " \n --resume",
            "\t/voice",
            "a\r",
            "b\0",
            "\u{202e}a",
            "\u{2066}x",
            "\u{feff}--option",
        ] {
            assert!(!valid_prompt(text));
        }
        assert!(valid_name("42 task_A-B"));
        assert!(valid_name(&"a".repeat(40)));
        assert!(!valid_name(&"a".repeat(41)));
        for text in ["", "_agent", "-rf", " task", "only\na", "é", "@everyone"] {
            assert!(!valid_name(text));
        }
    }

    #[test]
    fn buttons_require_an_enabled_unique_control_on_an_ordinary_private_bot_message() {
        let mut valid = frame(10, "status", json!([]));
        let d = &mut valid["d"];
        d["type"] = json!(3);
        d["data"] = json!({"id":1,"component_type":2,"custom_id":"abc"});
        d["message"] = json!({"id":"8","type":0,"channel_id":"400","author":{"id":"200","bot":true},
            "flags":4096,"components":[{"type":1,"components":[{"id":1,"type":2,"style":2,
                "custom_id":"abc","disabled":false}]}]});
        assert!(
            matches!(parsed(&valid),Some(Command::Button{message_id,custom_id}) if message_id=="8" && custom_id=="abc")
        );
        for (path, value) in [
            ("/data/id", json!(9)),
            ("/data/component_type", json!(3)),
            ("/data/custom_id", json!("x".repeat(101))),
            ("/message/author/id", json!("300")),
            ("/message/author/bot", json!(false)),
            ("/message/flags", json!(64)),
            ("/message/channel_id", json!("401")),
            ("/message/components/0/components/0/disabled", json!(true)),
            (
                "/message/components/0/components/0/custom_id",
                json!("changed"),
            ),
        ] {
            let mut bad = valid.clone();
            *bad["d"].pointer_mut(path).unwrap() = value;
            assert!(parsed(&bad).is_none(), "{path}");
        }
        let buttons = valid["d"]["message"]["components"][0]["components"]
            .as_array_mut()
            .unwrap();
        buttons.push(buttons[0].clone());
        assert!(parsed(&valid).is_none());
    }
}
