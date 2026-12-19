//! Only ordinary personal messages can carry a mutable view or a decision.
use super::*;
use crate::ipc::field;
use std::collections::HashSet;

fn safe_text(value: &Value, limit: usize) -> bool {
    value.as_str().is_some_and(|text| {
        !text.trim().is_empty()
            && text.encode_utf16().count() <= limit
            && !text.chars().any(|c| c.is_control() && c != '\n')
            && !text.contains(['@', '<', '>'])
            && !text.contains("://")
            && !text.contains("](")
    })
}

pub(in crate::discord) fn valid_payload(payload: &Value) -> bool {
    let Some(rows) = payload["components"].as_array() else {
        return false;
    };
    let mut ids = HashSet::new();
    payload.as_object().is_some_and(|p| p.len() == 4)
        && safe_text(&payload["content"], 1900)
        && matches!(payload["flags"].as_u64(), Some(0 | 4096))
        && payload["allowed_mentions"] == json!({"parse":[]})
        && rows.len() <= 5
        && rows.iter().all(|row| {
            row["type"] == 1
                && row.as_object().is_some_and(|r| r.len() == 2)
                && row["components"].as_array().is_some_and(|buttons| {
                    (1..=5).contains(&buttons.len())
                        && buttons.iter().all(|button| {
                            let id = field(button, "custom_id");
                            button.as_object().is_some_and(|b| b.len() == 5)
                                && button["type"] == 2
                                && matches!(button["style"].as_u64(), Some(1..=4))
                                && button["disabled"].is_boolean()
                                && safe_text(&button["label"], 80)
                                && !field(button, "label").contains('\n')
                                && (1..=100).contains(&id.len())
                                && id
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(&c))
                                && ids.insert(id)
                        })
                })
        })
}

pub(in crate::discord) fn disabled_card(payload: &Value) -> bool {
    payload["flags"] == 0
        && payload["components"].as_array().is_some_and(|rows| {
            !rows.is_empty()
                && rows.iter().all(|row| {
                    row["components"].as_array().is_some_and(|buttons| {
                        buttons.iter().all(|button| button["disabled"] == true)
                    })
                })
        })
}

// Discord adds legacy component IDs and may omit disabled=false.
pub(in crate::discord) fn matches(message: &Value, payload: &Value) -> bool {
    if !valid_payload(payload)
        || message["type"] != 0
        || message["content"] != payload["content"]
        || message["flags"] != payload["flags"]
        || message["attachments"] != json!([])
        || message["embeds"] != json!([])
        || [
            "guild_id",
            "webhook_id",
            "message_reference",
            "message_snapshots",
            "poll",
            "interaction",
            "interaction_metadata",
        ]
        .iter()
        .any(|key| !message[*key].is_null())
        || ["tts", "mention_everyone"]
            .iter()
            .any(|key| message.get(*key).is_some_and(|v| v != false))
        || [
            "mentions",
            "mention_roles",
            "mention_channels",
            "sticker_items",
            "stickers",
        ]
        .iter()
        .any(|key| message.get(*key).is_some_and(|v| v != &json!([])))
    {
        return false;
    }
    let mut rows = message["components"].clone();
    let Some(components) = rows.as_array_mut().filter(|rows| rows.len() <= 5) else {
        return false;
    };
    for row in components {
        let Some(row) = row.as_object_mut() else {
            return false;
        };
        if row.get("id").is_some_and(|id| id == 0) {
            row.remove("id");
        }
        let Some(buttons) = row
            .get_mut("components")
            .and_then(Value::as_array_mut)
            .filter(|v| v.len() <= 5)
        else {
            return false;
        };
        for button in buttons {
            let Some(button) = button.as_object_mut() else {
                return false;
            };
            if button.get("id").is_some_and(|id| id == 0) {
                button.remove("id");
            }
            button.entry("disabled").or_insert(Value::Bool(false));
        }
    }
    rows == payload["components"]
}

pub(in crate::discord) fn from_bot(message: &Value, app: &str, channel: &str) -> bool {
    message["channel_id"] == channel
        && message["author"]["id"] == app
        && message["author"]["bot"] == true
        && message["author"]
            .get("system")
            .is_none_or(|system| system == false)
        && message
            .get("application_id")
            .is_none_or(|actual| actual == app)
}

impl Discord {
    pub(in crate::discord) fn post_view(&self, cfg: &Config, nonce: &str, payload: &Value) -> Post {
        if !crate::supervisor::runtime::valid_id(nonce) {
            return Post::Unconfirmed;
        }
        self.write_view(cfg, None, nonce, payload)
    }

    pub(in crate::discord) fn edit_view(&self, cfg: &Config, id: &str, payload: &Value) -> Post {
        if !snowflake(id) || (payload["flags"] != 4096 && !disabled_card(payload)) {
            return Post::Unconfirmed;
        }
        self.write_view(cfg, Some(id), "", payload)
    }

    fn write_view(&self, cfg: &Config, id: Option<&str>, nonce: &str, payload: &Value) -> Post {
        let channel = cfg.text("dm_channel_id");
        if cfg.text("mode") != "personal"
            || !snowflake(channel)
            || !snowflake(cfg.text("application_id"))
            || !valid_payload(payload)
            || self
                .authorization
                .strip_prefix("Bot ")
                .is_none_or(|token| payload.to_string().contains(token))
        {
            return Post::Unconfirmed;
        }
        if !self.message_ready() {
            return Post::RateLimited(1000);
        }
        let path = format!("/channels/{channel}/messages");
        let mut body = payload.clone();
        let request = if let Some(id) = id {
            let object = body.as_object_mut().unwrap();
            object.remove("flags");
            if disabled_card(payload) {
                object.remove("content");
            }
            self.agent.patch(self.endpoint(&format!("{path}/{id}")))
        } else {
            body["nonce"] = json!(nonce);
            body["enforce_nonce"] = json!(true);
            self.agent.post(self.endpoint(&path))
        };
        let response = request
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &self.authorization)
            .send_json(body);
        if response
            .as_ref()
            .is_ok_and(|r| !matches!(r.status().as_u16(), 200 | 429))
        {
            return Post::Unconfirmed;
        }
        let outcome = post_outcome(response);
        match &outcome {
            Post::RateLimited(ms) => self.throttle_messages(*ms),
            Post::Acknowledged(message)
                if !from_bot(message, cfg.text("application_id"), channel)
                    || !snowflake(field(message, "id"))
                    || !matches(message, payload)
                    || match id {
                        Some(id) => message["id"] != id,
                        None => message["nonce"] != nonce,
                    } =>
            {
                return Post::Unconfirmed;
            }
            _ => {}
        }
        outcome
    }
}
