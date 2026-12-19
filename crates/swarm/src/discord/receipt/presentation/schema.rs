//! Only typed facts can select presentation or create a control. Free text has no authority.
use super::*;

pub(crate) fn schema() -> Value {
    let text = |n| json!({"type":"string","minLength":1,"maxLength":n});
    let key = json!({"type":"string","pattern":"^[a-zA-Z0-9_-]{1,48}$"});
    json!({
        "type":"object","additionalProperties":false,
        "required":["version","kind","key","headline","change"],
        "description":"Personal controls v1. No mentions, paths, links, secrets or commands. Use watch only on routine worker wakes. See swarm dispatcher-guide.",
        "properties":{
            "version":{"type":"integer","enum":[1]},
            "kind":{"enum":["answer","watch","decision","risk"]},"key":key,
            "headline":text(64),"change":text(84),"details":text(300),
            "job":key,"phase":{"enum":["running","waiting","finished"]},"material":{"type":"boolean"},
            "host":key,"resource":key,"incident":key,
            "revision":{"type":"integer","minimum":1},
            "action_kind":{"enum":["steer","paid","deletion","tool_permission"]},
            "question":text(72),"scope":text(72),"recommendation":text(64),
            "expires_in":{"type":"integer","minimum":60,"maximum":86400},
            "choices":{"type":"array","minItems":2,"maxItems":4,"uniqueItems":true,"items":text(36)},
            "count":{"type":"integer","minimum":1,"maximum":9999},
            "estimate_usd_cents":{"type":"integer","minimum":1,"maximum":999999999}
        }
    })
}

fn safe(value: &Value, max: usize) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    !s.is_empty()
        && s == s.trim()
        && s.chars().count() <= max
        && s.chars()
            .all(|ch| ch.is_alphanumeric() || " ,.?-!'’()".contains(ch))
        && s.split(' ').all(|word| {
            let word = word.trim_matches(['.', ',', '?', '!', '(', ')', '-']);
            !word.contains('.')
                && word.len() <= 32
                && !word
                    .as_bytes()
                    .windows(12)
                    .any(|digits| digits.iter().all(u8::is_ascii_digit))
                && !matches!(
                    word.to_ascii_lowercase().as_str(),
                    "password" | "credential" | "authorization" | "secret" | "token" | "bearer"
                )
        })
}

fn key(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        (1..=48).contains(&s.len())
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    })
}

pub(in crate::discord) fn valid(p: &Value) -> bool {
    let Some(fields) = p.as_object() else {
        return false;
    };
    if p["version"] != 1
        || !key(&p["key"])
        || !safe(&p["headline"], 64)
        || !safe(&p["change"], 84)
        || p.get("details").is_some_and(|s| !safe(s, 300))
    {
        return false;
    }
    let kind = field(p, "kind");
    let allowed = |k: &str| {
        matches!(
            k,
            "version" | "kind" | "key" | "headline" | "change" | "details"
        ) || match kind {
            "watch" => matches!(k, "job" | "phase" | "material"),
            "risk" => matches!(k, "host" | "resource" | "incident"),
            "decision" => matches!(
                k,
                "revision"
                    | "action_kind"
                    | "scope"
                    | "question"
                    | "recommendation"
                    | "expires_in"
                    | "choices"
                    | "count"
                    | "estimate_usd_cents"
            ),
            _ => false,
        }
    };
    if !fields.keys().all(|k| allowed(k)) {
        return false;
    }
    match kind {
        "answer" => true,
        "watch" => {
            key(&p["job"])
                && p["material"].is_boolean()
                && matches!(field(p, "phase"), "running" | "waiting" | "finished")
        }
        "risk" => ["host", "resource", "incident"]
            .into_iter()
            .all(|k| key(&p[k])),
        "decision" => {
            if !p["revision"].as_u64().is_some_and(|r| r > 0)
                || !safe(&p["scope"], 72)
                || !safe(&p["question"], 72)
                || !safe(&p["recommendation"], 64)
                || !p["expires_in"]
                    .as_u64()
                    .is_some_and(|t| (60..=86400).contains(&t))
                || p.get("count")
                    .is_some_and(|v| !v.as_u64().is_some_and(|n| (1..=9999).contains(&n)))
                || p.get("estimate_usd_cents").is_some_and(|v| {
                    p["action_kind"] != "paid"
                        || !v.as_u64().is_some_and(|n| (1..=999_999_999).contains(&n))
                })
            {
                return false;
            }
            match field(p, "action_kind") {
                "steer" => p["choices"].as_array().is_some_and(|options| {
                    (2..=4).contains(&options.len())
                        && options.iter().enumerate().all(|(n, v)| {
                            safe(v, 36)
                                && !v
                                    .as_str()
                                    .unwrap_or_default()
                                    .eq_ignore_ascii_case("Decline")
                                && !options[..n].iter().any(|prior| {
                                    prior
                                        .as_str()
                                        .unwrap_or_default()
                                        .eq_ignore_ascii_case(v.as_str().unwrap_or_default())
                                })
                        })
                }),
                "paid" | "deletion" | "tool_permission" => !fields.contains_key("choices"),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn body(p: &Value) -> String {
    let (headline, change) = (field(p, "headline"), field(p, "change"));
    if p["kind"] != "decision" {
        let mut body = format!("{headline}\n{change}");
        if let Some(detail) = p["details"].as_str() {
            body.push('\n');
            body.push_str(detail);
        }
        return body;
    }
    let scope = field(p, "scope");
    let count = p["count"]
        .as_u64()
        .map_or(String::new(), |n| format!(" · {n} items"));
    let action = field(p, "action_kind");
    if action != "steer" {
        let reason = match action {
            "paid" => {
                let estimate = p["estimate_usd_cents"]
                    .as_u64()
                    .map_or(String::new(), |cent| {
                        format!(" Estimated cost ${}.{:02}.", cent / 100, cent % 100)
                    });
                format!("Paid work{count} · No verified spending cap.{estimate}")
            }
            "deletion" => format!("Deletion{count} · Data could be lost."),
            _ => "Tool permission · Review in the original session.".to_owned(),
        };
        return format!(
            "{reason}\n{scope}\nManual review only. This message cannot grant permission."
        );
    }
    let mut text = format!(
        "{}\n{scope}{count}\nSuggested option · {}",
        field(p, "question"),
        field(p, "recommendation")
    );
    for (i, option) in p["choices"].as_array().into_iter().flatten().enumerate() {
        text.push_str(&format!(
            "\n{}. {}",
            i + 1,
            option.as_str().unwrap_or_default()
        ));
    }
    text.push_str("\nTap an option or reply with choice 1, choice 2, etc.");
    text
}
