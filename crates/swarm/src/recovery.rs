//! Explicit local recovery. A preview does not even require a running daemon.
use crate::{
    flags,
    ipc::{self, Client, field},
    supervisor::session::recovery::{self, Row},
};
use serde_json::json;
use std::{ffi::OsString, io};

const USAGE: &str = "swarm restore (--last-boot [--session ID] | --session ID) [--json] [--dry-run | --apply | --dismiss] [--revision HASH] [--thread UUID] [--confirm-settings]";

pub(crate) fn help() {
    println!("swarm restore [--dry-run]    finish the latest upgrade carry");
    println!("{USAGE}");
    println!("Preview a reboot with --last-boot. Add --apply to reopen verified histories only.");
    println!("Use --session with a full Swarm ID to review one row. For review or choice,");
    println!("pass the displayed --revision with --apply and select a --thread if offered.");
    println!("--dismiss hides a stopped row from reboot recovery and keeps its history.");
}

#[derive(Default)]
struct Options<'a> {
    boot: bool,
    session: Option<&'a str>,
    json: bool,
    apply: bool,
    dismiss: bool,
    revision: Option<&'a str>,
    thread: Option<&'a str>,
    settings: bool,
}

fn parse(args: &[String]) -> Result<Options<'_>, String> {
    let mut opts = Options::default();
    let mut dry = false;
    let mut seen = std::collections::HashSet::new();
    let bools = [
        "last-boot",
        "json",
        "apply",
        "dry-run",
        "dismiss",
        "confirm-settings",
    ];
    let rest = flags::options(
        args,
        &[
            "last-boot",
            "session",
            "json",
            "apply",
            "dry-run",
            "dismiss",
            "revision",
            "thread",
            "confirm-settings",
        ],
        &bools,
        |name, value| {
            if !seen.insert(name.to_string()) {
                return Err(format!("duplicate --{name}"));
            }
            match name {
                "session" => opts.session = Some(value),
                "revision" => opts.revision = Some(value),
                "thread" => opts.thread = Some(value),
                "last-boot" => opts.boot = flags::parse_bool(name, value)?,
                "json" => opts.json = flags::parse_bool(name, value)?,
                "apply" => opts.apply = flags::parse_bool(name, value)?,
                "dry-run" => dry = flags::parse_bool(name, value)?,
                "dismiss" => opts.dismiss = flags::parse_bool(name, value)?,
                "confirm-settings" => opts.settings = flags::parse_bool(name, value)?,
                _ => unreachable!(),
            }
            Ok(())
        },
    )?;
    if !rest.is_empty()
        || !opts.boot && opts.session.is_none()
        || (dry && (opts.apply || opts.dismiss))
        || opts.dismiss && (opts.apply || opts.session.is_none())
        || (opts.settings || opts.thread.is_some() || opts.revision.is_some())
            && (!opts.apply || opts.session.is_none())
        || opts.revision.is_some_and(|r| !ipc::guarded::valid_hash(r))
        || opts.session == Some("")
        || opts.thread == Some("")
    {
        return Err(USAGE.into());
    }
    Ok(opts)
}

pub(crate) fn client() -> io::Result<Client> {
    let c = Client::dial(
        &ipc::socket_path()?,
        &["owner-launch", ipc::resume::CAP, recovery::CAP],
    )?;
    if !c.supports(recovery::CAP) || !c.supports("owner-launch") || !c.supports(ipc::resume::CAP) {
        return Err(io::Error::other(
            "Recovery requires an updated local daemon. No launch attempted.",
        ));
    }
    Ok(c)
}

fn request(row: &Row, thread: Option<&str>, settings: bool) -> io::Result<serde_json::Value> {
    let mut launch = row.launch();
    if !row.actionable() {
        return Err(io::Error::other(row.next.clone()));
    }
    if let Some(choice) = &row.choice {
        let selected = thread
            .filter(|id| choice.threads.iter().any(|s| s == id))
            .ok_or_else(|| io::Error::other("Select an offered conversation with --thread UUID"))?;
        if choice.settings != settings {
            return Err(io::Error::other(
                "Review the current Claude project settings and use --confirm-settings when required",
            ));
        }
        launch["options"]["resume_choice"] = json!(choice.answer(selected));
    } else if thread.is_some() || settings {
        return Err(io::Error::other(
            "This session does not have a pending choice",
        ));
    }
    launch["options"]["recovery_revision"] = json!(row.revision);
    Ok(launch)
}

/// Pilot contexts are pinned to an endpoint. Never inspect an unrelated local state root.
pub(crate) fn pilot_preview(client: &Client, id: &str) -> io::Result<Row> {
    let root = ipc::state_path()?;
    if !client.supports(recovery::CAP)
        || !client.supports(ipc::resume::CAP)
        || crate::supervisor::endpoint(&root.canonicalize()?) != client.endpoint()
    {
        return Err(io::Error::other(
            "Recovery needs the matching local state directory and updated daemon",
        ));
    }
    let mut rows = recovery::scan(&root, false, Some(id))?;
    rows.pop()
        .ok_or_else(|| io::Error::other("No exact local session. Refresh the roster."))
}

pub(crate) fn pilot_request(
    client: &Client,
    id: &str,
    args: &[String],
) -> io::Result<serde_json::Value> {
    let mut flags = vec!["--session".into(), id.into(), "--apply".into()];
    flags.extend_from_slice(args);
    let opts = parse(&flags).map_err(io::Error::other)?;
    if opts.boot || opts.json || !args.is_empty() && opts.revision.is_none() {
        return Err(io::Error::other(
            "Use resume ID --revision HASH [--thread UUID] [--confirm-settings]",
        ));
    }
    let row = pilot_preview(client, id)?;
    if args.is_empty() && matches!(row.action, "review" | "choose") {
        return Err(io::Error::other(format!(
            "{} Inspect with pilot recovery {id} and include --revision HASH.",
            row.next
        )));
    }
    validate_revision(&row, opts.revision)?;
    request(&row, opts.thread, opts.settings)
}

pub(crate) fn apply(
    row: &mut Row,
    thread: Option<&str>,
    settings: bool,
    dismiss: bool,
) -> io::Result<()> {
    let launch = if dismiss {
        row.launch()
    } else {
        request(row, thread, settings)?
    };
    crate::bootstrap::ensure_daemon()?;
    let mut client = client()?;
    if row.id.split_once('/').map(|p| p.0) != Some(client.endpoint()) {
        return Err(io::Error::other(
            "Recovery requires this local state directory and daemon",
        ));
    }
    if dismiss {
        let reply = client.request_body(
            json!({"op":"recovery_dismiss","session_id":row.id,
            "revision":row.revision,"launch":launch}),
            "ok",
        )?;
        if reply["session_id"] != row.id || reply["endpoint_id"] != client.endpoint() {
            return Err(io::Error::other(
                "Uncorrelated dismissal. Refresh the preview.",
            ));
        }
        row.action = "dismissed";
        row.reason = "owner";
        row.next = "History kept. Use r to reopen manually.".into();
        return Ok(());
    }
    let id = ipc::spawn::new_id()?;
    row.operation_id = Some(id.clone());
    let receipt = ipc::resume::launch(&mut client, &id, &launch)?;
    row.action = "resumed";
    row.reason = "applied";
    row.successor = Some(field(&receipt["session"], "id").into());
    if let Some(thread) = thread {
        row.conversation = Some(thread.to_owned());
    }
    row.next = "Attach to the reopened conversation".into();
    Ok(())
}

pub(crate) fn recover(row: &mut Row, thread: Option<&str>, settings: bool, dismiss: bool) -> bool {
    match apply(row, thread, settings, dismiss) {
        Ok(()) => true,
        Err(error) => {
            if let Some(prior) = ipc::resume::existing(&error) {
                row.existing(prior);
                return !prior.pending;
            }
            (row.action, row.reason) = if ipc::resume::pending(&error) {
                ("pending", "launch_unsettled")
            } else {
                ("failed", "recovery_refused")
            };
            row.next = error.to_string();
            false
        }
    }
}

fn validate_revision(row: &Row, revision: Option<&str>) -> io::Result<()> {
    if revision.is_some_and(|expected| expected != row.revision) {
        return Err(io::Error::other(
            "Recovery evidence changed. Refresh the preview.",
        ));
    }
    if matches!(row.action, "review" | "choose") && revision.is_none() {
        return Err(io::Error::other(
            "Inspect this session first and include --revision HASH from the preview.",
        ));
    }
    Ok(())
}

fn apply_rows(rows: &mut [Row], opts: &Options<'_>) -> io::Result<u8> {
    if opts.session.is_some() && rows.len() != 1 {
        return Err(io::Error::other(
            "No exact session in this scope. Use a full local session ID.",
        ));
    }
    let already = opts.apply
        && opts.session.is_some()
        && matches!(rows[0].action, "pending" | "successor" | "running");
    if opts.apply && opts.session.is_some() && !already {
        validate_revision(&rows[0], opts.revision)?;
    }
    let mut failed = already && (opts.thread.is_some() || opts.settings);
    for row in rows {
        if opts.apply
            && (row.action == "pending"
                || matches!(row.reason, "invalid_metadata" | "incomplete_inventory"))
        {
            failed = true;
        } else if opts.dismiss
            || opts.apply && !already && (opts.session.is_some() || row.action == "resume")
        {
            failed |= !recover(row, opts.thread, opts.settings, opts.dismiss);
        }
    }
    Ok(u8::from(failed))
}

fn execute(args: &[OsString], opts: Options<'_>) -> io::Result<u8> {
    let _lease = if opts.apply || opts.dismiss {
        crate::admit_writer(args)?
    } else {
        None
    };
    // An interrupted launch may be the only row. Give the owner a chance to
    // settle it before deciding whether there is anything left to apply.
    if opts.apply {
        crate::bootstrap::ensure_daemon()?;
    }
    let root = ipc::state_path()?;
    let mut rows = recovery::scan(&root, opts.boot, opts.session)?;
    let status = apply_rows(&mut rows, &opts)?;
    let mut counts = std::collections::BTreeMap::new();
    for row in &rows {
        *counts.entry(row.action).or_insert(0usize) += 1;
    }
    if opts.json {
        let output = json!({"schema":1,"scope":if opts.boot{"last-boot"}else{"session"},"dry_run":!opts.apply&&!opts.dismiss,
            "counts":counts,"sessions":rows});
        println!("{}", ipc::escape_json(output.to_string()));
    } else {
        if rows.is_empty() {
            println!("No retained sessions from a previous boot.");
        }
        for row in rows {
            println!(
                "{:<11} {}  {} {:?}  {}",
                row.action,
                row.id,
                row.agent,
                row.name,
                row.next.escape_default()
            );
            if !opts.apply && !opts.dismiss && row.actionable() {
                println!("            --revision {}", row.revision);
            }
            if let Some(choice) = row.choice {
                println!("            checkout {:?}", choice.directory);
                for (index, thread) in choice.threads.iter().enumerate() {
                    println!(
                        "            --thread {thread}{}  ({}modified {})",
                        if choice.settings {
                            " --confirm-settings"
                        } else {
                            ""
                        },
                        if choice.has_original && index == 0 {
                            "original, "
                        } else {
                            ""
                        },
                        choice.modified(index),
                    );
                }
            }
            if let Some(id) = row.successor {
                println!("            {id}");
            }
        }
        if !opts.apply && !opts.dismiss {
            println!(
                "Preview only. Add --apply to reopen verified sessions. Use --session ID for one session."
            );
        }
    }
    Ok(status)
}

pub(crate) fn run(args: &[OsString]) -> u8 {
    let Some(values) = args[1..]
        .iter()
        .map(|arg| arg.to_str().map(String::from))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("{USAGE}");
        return 2;
    };
    let opts = match parse(&values) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    execute(args, opts).unwrap_or_else(|error| {
        eprintln!("swarm restore: {error}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn choices_and_review_require_the_exact_preview() {
        let mut row = Row::new(&json!({}));
        row.revision = "a".repeat(64);
        for action in ["review", "choose", "resume"] {
            row.action = action;
            assert_eq!(validate_revision(&row, None).is_ok(), action == "resume");
            assert!(validate_revision(&row, Some(&"b".repeat(64))).is_err());
            assert!(validate_revision(&row, Some(&row.revision)).is_ok());
        }
    }

    #[test]
    fn a_repeated_bulk_apply_cannot_report_an_unsettled_operation_as_success() {
        let mut rows = [Row::new(&json!({})), Row::new(&json!({}))];
        rows[0].action = "pending";
        rows[1].action = "successor";
        let mut opts = Options {
            boot: true,
            ..Default::default()
        };
        assert_eq!(apply_rows(&mut rows, &opts).unwrap(), 0);
        opts.apply = true;
        assert_eq!(apply_rows(&mut rows, &opts).unwrap(), 1);
        assert_eq!(rows[0].action, "pending");
        rows[0].action = "held";
        rows[0].reason = "incomplete_inventory";
        assert_eq!(apply_rows(&mut rows, &opts).unwrap(), 1);
        rows[0].action = "successor";
        rows[0].reason = "superseded";
        assert_eq!(apply_rows(&mut rows, &opts).unwrap(), 0);
    }

    #[test]
    fn only_explicit_and_scoped_actions_may_mutate_state() {
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        for text in [
            "--last-boot",
            "--last-boot --dry-run --json",
            "--session e/a",
        ] {
            let a = args(text);
            let opts = parse(&a).unwrap();
            assert!(!opts.apply && !opts.dismiss);
        }
        for text in [
            "--apply",
            "--last-boot --apply --dry-run",
            "--last-boot --dismiss",
            "--last-boot --thread id --apply",
            "--session a --apply --dismiss",
            "--session a --session b --apply",
            "--last-boot --confirm-settings --apply",
            "--last-boot --revision abc --apply",
            "--session a --revision bad --apply",
        ] {
            assert!(parse(&args(text)).is_err(), "{text}");
        }
    }
}
