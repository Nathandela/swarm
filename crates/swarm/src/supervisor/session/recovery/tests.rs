use super::*;
use crate::supervisor::{manager_reservation_tests::fixture, reliable};
const FIRST: &str = "aaaaaaaa-aaaa-4444-aaaa-aaaaaaaaaaaa";
const NEXT: &str = "bbbbbbbb-bbbb-4444-bbbb-bbbbbbbbbbbb";
const THREAD: &str = "cccccccc-cccc-4444-bccc-cccccccccccc";

fn session(root: &Path, agent: &str) -> io::Result<Arc<Session>> {
    resumed(root, agent, "fixture/source")
}

fn resumed(root: &Path, agent: &str, source: &str) -> io::Result<Arc<Session>> {
    let id = runtime::random_id()?;
    let dir = root.join(&id);
    runtime::private_dir(&dir)?;
    let mut data = json!({"schema":1,"id":id,"token":runtime::random_id()?,"created_at":now(),
        "name":"fixture","cwd":root,"launch_boot":FIRST,"provider":{"name":agent,"mode":"managed"}});
    data[format!("{agent}_resume")] = json!({"resumed_from":source,
        (if agent=="codex"{"thread"}else{"conversation_id"}):THREAD});
    runtime::write_json(&dir.join("session.json"), &data)?;
    Ok(Arc::new(Session::load(dir)?))
}

fn root() -> io::Result<PathBuf> {
    let root = crate::test_temp::root().join(runtime::random_id()?);
    runtime::private_dir(&root)?;
    runtime::private_dir(&root.join("operations"))?;
    Ok(root)
}

fn record(root: &Path, s: &Session) -> io::Result<(PathBuf, Value)> {
    let id = crate::ipc::spawn::new_id()?;
    let key = Sha256::digest(&id);
    let path = root.join(format!("operations/{key:x}.json"));
    let data = json!({"operation_id":id,"schema":1,"request_hash":"a".repeat(64),
        "state":"outcome_unknown","session_id":s.id,"resume":s.resume_binding().unwrap()});
    Ok((path, data))
}

#[test]
fn last_boot_keeps_interrupted_sessions_across_late_exit_and_power_loss() -> io::Result<()> {
    let root = root()?;
    let mut index = Boots {
        schema: 1,
        boot_id: FIRST.into(),
        ..Boots::default()
    };
    let a = session(&root, "claude")?;
    let b = session(&root, "codex")?;
    let c = session(&root, "codex")?;
    let rows = [a.clone(), b.clone(), c.clone()];
    for s in &rows {
        s.transition(Phase::Running);
    }
    runtime::FAIL_WRITE.with(|slot| slot.replace(Some((root.join("boots.json"), false))));
    assert!(index.save(&root, rows.iter(), false).is_err());
    assert!(index.active.is_empty());
    index.save(&root, rows.iter(), false)?;
    assert_eq!(index.active.len(), 3);
    index.rotate(FIRST.into());
    assert!(index.prior.is_empty());
    a.transition(Phase::Lost);
    b.transition(Phase::Lost);
    c.transition(Phase::Exited);
    c.record_stop(None)?;
    runtime::write_json(
        &c.dir.join("exit.json"),
        &json!({"token":c.token,"signal":15}),
    )?;
    index.save(&root, rows.iter(), false)?;
    assert_eq!(index.lost.len(), 2);
    runtime::write_json(
        &a.dir.join("exit.json"),
        &json!({"token":a.token,"code":143,"shim_shutdown":true}),
    )?;
    index.save(&root, rows.iter(), false)?;
    index.rotate(NEXT.into());
    assert_eq!(index.prior.get(&a.id), Some(&a.incarnation()));
    assert!(!index.prior.contains_key(&c.id));
    assert_eq!(index.legacy.get(&b.id), Some(&b.incarnation()));
    index.rotate(THREAD.into());
    assert!(index.prior.is_empty());
    assert!(index.legacy.contains_key(&a.id));
    assert!(!index.legacy.contains_key(&c.id));
    fs::remove_dir_all(root)
}

#[test]
fn an_unreadable_member_survives_an_inventory_refresh_for_review() -> io::Result<()> {
    let root = root()?;
    let a = session(&root, "codex")?;
    let mut index = Boots {
        schema: 1,
        boot_id: FIRST.into(),
        ..Boots::default()
    };
    a.transition(Phase::Running);
    index.save(&root, std::iter::once(&a), true)?;
    index.save(&root, std::iter::empty(), true)?;
    assert!(index.lost.contains_key(&a.id));
    index.rotate(NEXT.into());
    assert!(index.legacy.contains_key(&a.id));
    fs::remove_dir_all(root)
}

#[test]
fn idle_requires_consistent_proof_and_no_interaction() {
    let idle_status = json!({"Process":"running","Turn":"idle","Interaction":"none"});
    let mut proof = json!({"status":idle_status,"last_status":idle_status,"backend_available":true,
        "requests_available":true,"last_requests_verified":false});
    assert!(idle("codex", &proof));
    proof["status"]["Turn"] = json!("active");
    assert!(!idle("codex", &proof));
    assert!(!idle("claude", &proof));
    proof["backend_available"] = json!(false);
    assert!(!idle("codex", &proof));
    proof["last_requests_verified"] = json!(true);
    assert!(idle("codex", &proof));
    for (key, value) in [
        ("Interaction", json!("approval")),
        ("Attention", json!(true)),
        ("Failure", json!({})),
        ("ObservationGap", json!(true)),
        ("Process", json!("stopped")),
    ] {
        proof["last_status"] = idle_status.clone();
        proof["last_status"][key] = value;
        assert!(!idle("codex", &proof), "{key}");
    }
    proof["last_status"] = idle_status;
    proof["side_chat"] = json!(NEXT);
    assert!(!idle("codex", &proof));
}

#[test]
fn prelaunch_write_faults_never_leave_a_native_writer_reserved() -> io::Result<()> {
    let root = root()?;
    for attempt in [false, true] {
        for after_rename in [false, true] {
            let s = session(&root, "codex")?;
            let (path, mut data) = record(&root, &s)?;
            let fault = if attempt {
                s.dir.join("resume-attempt.json")
            } else {
                path.clone()
            };
            runtime::FAIL_WRITE.with(|slot| slot.replace(Some((fault, after_rename))));
            assert!(reliable::persist_launch(&path, &mut data, &s).is_err());
            assert_eq!(runtime::read_json(&path)?["state"], "failed");
            assert!(s.exit()?["error"].is_string());
            assert!(!s.owns_codex_thread(THREAD));
            assert!(s.discussion_hint(&s.view("fixture")).prelaunch_failed);
        }
    }
    fs::remove_dir_all(root)
}

#[test]
fn restart_resolves_an_exact_late_start_or_failed_attempt_without_a_status_poll() -> io::Result<()>
{
    if boot_id().is_none() {
        return Ok(());
    }
    let root = root()?;
    for agent in ["codex", "claude"] {
        for started in [false, true] {
            let s = session(&root, agent)?;
            let (path, mut data) = record(&root, &s)?;
            reliable::persist_launch(&path, &mut data, &s)?;
            let op = s.resume_operation()?.unwrap();
            assert_eq!(s.resume_outcome(&data["resume"])?, None);
            let mut wrong = data["resume"].clone();
            wrong["instance"] = json!("different");
            assert!(s.resume_outcome(&wrong).is_err());
            if started {
                runtime::write_json(
                    &s.dir.join("owner.json"),
                    &json!({"token":s.token,"pid":42,"birth":1,"boot_id":FIRST}),
                )?;
                runtime::write_json(
                    &s.dir.join("exit.json"),
                    &json!({"token":s.token,"code":143,"shim_shutdown":true}),
                )?;
                runtime::write_json(
                    &s.dir.join("observation.json"),
                    &json!({"token":s.token,
                    "conversation_id":THREAD,"claude_start":THREAD,"last_requests_verified":true}),
                )?;
            } else {
                s.settle_unregistered()?;
            }
            s.reconcile();
            let state = fixture(&root, [(s.id.clone(), s.clone())].into_iter().collect());
            state.pending_resumes.lock().unwrap().push(op.clone());
            let key = Sha256::digest(&op);
            let guard = state.operation_locks[usize::from(key[0]) % state.operation_locks.len()]
                .lock()
                .unwrap();
            reliable::settle_pending(&state);
            assert_eq!(state.pending_resumes.lock().unwrap().len(), 1);
            drop(guard);
            let saved = path.with_extension("saved");
            fs::rename(&path, &saved)?;
            fs::create_dir(&path)?;
            reliable::settle_pending(&state);
            assert_eq!(state.pending_resumes.lock().unwrap().len(), 1);
            fs::remove_dir(&path)?;
            fs::rename(saved, &path)?;
            reliable::settle_pending(&state);
            assert!(state.pending_resumes.lock().unwrap().is_empty());
            assert_eq!(
                runtime::read_json(&path)?["state"],
                if started { "applied" } else { "failed" }
            );
            assert_eq!(s.failed_resume(), !started);
            assert_eq!(
                s.discussion_hint(&s.view("fixture")).prelaunch_failed,
                !started
            );
        }
    }
    fs::remove_dir_all(root)
}

#[test]
fn a_failed_attempt_after_registration_cannot_supersede_its_source() -> io::Result<()> {
    let root = root()?;
    let s = session(&root, "claude")?;
    let (path, mut data) = record(&root, &s)?;
    reliable::persist_launch(&path, &mut data, &s)?;
    runtime::write_json(
        &s.dir.join("owner.json"),
        &json!({"token":s.token,"pid":42,"birth":1,
        "worker_pid":2147483646,"worker_birth":1,"boot_id":FIRST}),
    )?;
    runtime::write_json(&s.dir.join("exit.json"), &json!({"token":s.token,"code":1}))?;
    s.reconcile();
    let view = s.view("fixture");
    assert!(!s.discussion_hint(&view).prelaunch_failed);
    data["state"] = json!("failed");
    runtime::write_json(&path, &data)?;
    assert!(s.discussion_hint(&view).prelaunch_failed);
    let sessions = Sessions::from([(s.id.clone(), s.clone())]);
    let inventory = Inventory::new(&root, &sessions)?;
    assert_eq!(
        inventory.classify(&s, &view, &Value::Null, false)?.reason,
        "launch_failed"
    );
    fs::remove_dir_all(root)
}

#[test]
fn an_exit_write_failure_retains_the_reservation_only_until_repair() -> io::Result<()> {
    if boot_id().is_none() {
        return Ok(());
    }
    let root = root()?;
    for reboot in [false, true] {
        let s = session(&root, "codex")?;
        let (path, mut data) = record(&root, &s)?;
        let state = fixture(&root, [(s.id.clone(), s.clone())].into_iter().collect());
        state
            .pending_resumes
            .lock()
            .unwrap()
            .push(field(&data, "operation_id").into());
        runtime::FAIL_WRITE.with(|slot| slot.replace(Some((s.dir.join("exit.json"), false))));
        if reboot {
            reliable::persist_launch(&path, &mut data, &s)?;
            assert!(s.settle_unregistered().is_err());
        } else {
            reliable::persist_launch(&path, &mut data, &s)?;
            assert!(s.fail_before_spawn().is_err());
        }
        assert!(s.owns_codex_thread(THREAD));
        reliable::settle_pending(&state);
        assert_eq!(runtime::read_json(&path)?["state"], "outcome_unknown");
        assert!(s.retry_abandoned());
        assert!(!s.retry_abandoned());
        s.reconcile();
        reliable::settle_pending(&state);
        assert_eq!(runtime::read_json(&path)?["state"], "failed");
        assert!(!s.owns_codex_thread(THREAD));
        assert!(!s.dir.join("owner.json").exists());
    }
    fs::remove_dir_all(root)
}

#[test]
fn a_stop_retries_the_signal_under_continued_disk_pressure() -> io::Result<()> {
    let root = root()?;
    let s = session(&root, "claude")?;
    let pid = std::process::id();
    runtime::write_json(
        &s.dir.join("owner.json"),
        &json!({"token":s.token,"pid":pid,"birth":runtime::birth(pid)?}),
    )?;
    s.record_ready(&runtime::read_json(&s.dir.join("session.json"))?)?;
    let fail = || {
        runtime::FAIL_WRITE.with(|slot| slot.replace(Some((s.dir.join("stop-intent.json"), false))))
    };
    fail();
    assert!(s.kill().is_err());
    assert!(s.stop_recorded_or_legacy()?);
    assert!(!s.dir.join("ready.json").exists());
    let server = std::os::unix::net::UnixListener::bind(s.dir.join("p"))?;
    let listener = std::thread::spawn(move || -> io::Result<()> {
        let (mut stream, _) = server.accept()?;
        let hello = runtime::read_control(&mut stream)?;
        runtime::write_control(&mut stream, &hello)?;
        assert_eq!(
            runtime::read_control(&mut stream)?,
            json!({"type":"signal","sig":"term"})
        );
        runtime::write_control(&mut stream, &json!({"type":"ok"}))
    });
    fail();
    s.kill()?;
    listener.join().unwrap()?;
    runtime::write_json(
        &s.dir.join("stop-pending.json"),
        &json!({"schema":1,"token":"other"}),
    )?;
    assert!(!s.stop_recorded_or_legacy()?);
    fs::remove_dir_all(root)
}

#[test]
fn a_power_cut_before_first_inventory_tick_is_manual_only() -> io::Result<()> {
    if boot_id().is_none() {
        return Ok(());
    }
    let root = root()?;
    let mut older = session(&root, "codex")?;
    Arc::get_mut(&mut older).unwrap().created = "2023-01-01T00:00:00Z".into();
    let interrupted = session(&root, "codex")?;
    let sessions = Sessions::from([
        (interrupted.id.clone(), interrupted.clone()),
        (older.id.clone(), older.clone()),
    ]);
    for (s, boot) in [(&interrupted, FIRST), (&older, NEXT)] {
        runtime::write_json(
            &s.dir.join("owner.json"),
            &json!({"token":s.token,"boot_id":boot,"pid":55,"birth":3}),
        )?;
    }
    let before = Boots {
        schema: 1,
        boot_id: FIRST.into(),
        ..Boots::default()
    };
    runtime::write_json(&root.join("boots.json"), &json!(before))?;
    let after = Boots::read(&root, &sessions)?;
    assert!(after.prior.is_empty());
    assert_eq!(
        after.legacy,
        BTreeMap::from([(interrupted.id.clone(), interrupted.incarnation())])
    );
    assert_eq!(runtime::read_json(&root.join("boots.json"))?, json!(before));
    runtime::write_json(
        &interrupted.dir.join("exit.json"),
        &json!({"token":interrupted.token,"code":143,"shim_shutdown":true}),
    )?;
    assert_eq!(Boots::read(&root, &sessions)?.legacy, after.legacy);
    fs::remove_dir_all(root)
}

#[test]
fn an_intervening_legacy_boot_keeps_both_cohorts_for_review_only() -> io::Result<()> {
    if boot_id().is_none() {
        return Ok(());
    }
    let root = root()?;
    let mut first = session(&root, "codex")?;
    Arc::get_mut(&mut first).unwrap().created = "2023-01-01T00:00:00Z".into();
    let later = session(&root, "claude")?;
    let sessions = Sessions::from([
        (first.id.clone(), first.clone()),
        (later.id.clone(), later.clone()),
    ]);
    for (s, boot) in [(&first, FIRST), (&later, NEXT)] {
        runtime::write_json(
            &s.dir.join("owner.json"),
            &json!({"token":s.token,"boot_id":boot,"pid":55,"birth":3}),
        )?;
    }
    let before = Boots {
        schema: 1,
        boot_id: FIRST.into(),
        active: BTreeMap::from([(first.id.clone(), first.incarnation())]),
        ..Boots::default()
    };
    runtime::write_json(&root.join("boots.json"), &json!(before))?;
    let mut after = Boots::read(&root, &sessions)?;
    assert!(after.prior.is_empty());
    assert_eq!(after.legacy.len(), 2);
    assert!(after.legacy.contains_key(&first.id) && after.legacy.contains_key(&later.id));
    after.save(&root, sessions.values(), true)?;
    assert_eq!(Boots::read(&root, &sessions)?.legacy, after.legacy);
    fs::remove_dir_all(root)
}

#[test]
fn only_the_same_request_can_claim_an_existing_operation() -> io::Result<()> {
    let root = root()?;
    let s = session(&root, "codex")?;
    let (path, mut data) = record(&root, &s)?;
    reliable::persist_launch(&path, &mut data, &s)?;
    let hash = "a".repeat(64);
    let attempt = || s.previous_attempt("fixture/source", Some(&hash));
    let prior = attempt().unwrap();
    assert!(prior.pending);
    assert_eq!(prior.operation_id, data["operation_id"]);
    assert!(
        s.previous_attempt("fixture/source", Some(&"b".repeat(64)))
            .is_none()
    );
    assert!(s.previous_attempt("fixture/another", None).is_none());
    data["state"] = json!("applied");
    runtime::write_json(&path, &data)?;
    assert!(attempt().is_none());
    s.transition(Phase::Running);
    assert!(!attempt().unwrap().pending);
    data["resume"]["instance"] = json!("stale");
    runtime::write_json(&path, &data)?;
    assert!(attempt().is_none() && s.attempt().is_err());
    fs::remove_dir_all(root)
}

#[test]
fn startup_and_a_delayed_shim_compete_for_the_same_one_time_claim() -> io::Result<()> {
    let root = root()?;
    for started in [false, true] {
        let s = session(&root, "codex")?;
        let meta = s.dir.join("session.json");
        let mut data = runtime::read_json(&meta)?;
        data["launch_boot"] = json!(boot_id());
        runtime::write_json(&meta, &data)?;
        let claimed = s.dir.join("claimed");
        if started {
            runtime::write_atomic(&claimed, |_| Ok(()))?;
        } else {
            runtime::FAIL_WRITE.with(|slot| slot.replace(Some((s.dir.join("exit.json"), false))));
            assert!(s.settle_unregistered().is_err());
        }
        let restored = Session::load(s.dir.clone())?;
        restored.settle_unregistered()?;
        assert_eq!(
            fs::File::create_new(claimed).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(restored.has_verified_exit(), !started);
        assert_eq!(restored.owns_codex_thread(THREAD), started);
    }
    fs::remove_dir_all(root)
}

#[test]
fn upgrade_and_owner_stops_always_leave_owner_intent() -> io::Result<()> {
    let root = root()?;
    for exit in [false, true] {
        let s = session(&root, "codex")?;
        s.record_stop(Some("old"))?;
        s.record_stop(Some("current"))?;
        assert_eq!(
            runtime::read_json(&s.dir.join("stop-intent.json"))?["carry"],
            "current"
        );
        assert!(!s.stop_recorded_or_legacy()?);
        if exit {
            runtime::write_json(
                &s.dir.join("exit.json"),
                &json!({"token":s.token,"code":143}),
            )?;
        }
        // Without a shim, only the receipt can succeed.
        let _ = s.kill();
        let _ = s.stop(Some("next"));
        assert_eq!(
            runtime::read_json(&s.dir.join("stop-intent.json"))?["reason"],
            "owner"
        );
    }
    fs::remove_dir_all(root)
}

#[test]
fn the_source_keeps_stop_intent_even_after_a_failed_successor() -> io::Result<()> {
    let root = root()?;
    let s = session(&root, "codex")?;
    let sessions = Sessions::from([(s.id.clone(), s.clone())]);
    let inventory = Inventory::new(&root, &sessions)?;
    assert!(inventory.stopped_successors("fixture/source")?.is_empty());
    runtime::write_json(
        &s.dir.join("exit.json"),
        &json!({"token":s.token,"code":143,"shim_shutdown":true}),
    )?;
    s.kill()?;
    assert_eq!(
        inventory.stopped_successors("fixture/source")?,
        [s.incarnation()]
    );
    assert!(
        inventory
            .stopped_successors("fixture/unrelated")?
            .is_empty()
    );
    fs::remove_dir_all(root)
}

#[test]
fn a_preview_reloads_on_publication_and_deletion_but_retains_damaged_records() -> io::Result<()> {
    let root = root()?;
    let stable = session(&root, "claude")?;
    let changing = session(&root, "codex")?;
    for removed in [false, true] {
        let mut first = true;
        let (rows, broken) = load_sessions(&root, |dir| {
            if dir == changing.dir && first {
                first = false;
                if removed {
                    fs::remove_dir_all(dir)?;
                }
                return Err(io::ErrorKind::NotFound.into());
            }
            Session::load(dir)
        })?;
        assert!(broken.is_empty() && rows.contains_key(&stable.id));
        assert_eq!(rows.contains_key(&changing.id), !removed);
    }
    fs::write(stable.dir.join("session.json"), b"broken")?;
    let (rows, broken) = load_sessions(&root, Session::load)?;
    assert!(rows.is_empty());
    assert_eq!(broken, std::slice::from_ref(&stable.id));
    fs::remove_dir_all(root)
}

#[test]
fn empty_unpublished_names_are_inert_but_claims_and_indexed_names_are_not() -> io::Result<()> {
    let root = root()?;
    let id = runtime::random_id()?;
    let path = root.join(&id);
    runtime::private_dir(&path)?;
    let mut boots = Boots::default();
    assert!(boots.unpublished(&path, &id));
    runtime::write_atomic(&path.join(format!(".save-{id}")), |_| Ok(()))?;
    assert!(boots.unpublished(&path, &id));
    boots.active.insert(id.clone(), "known".into());
    assert!(!boots.unpublished(&path, &id));
    boots.active.clear();
    runtime::write_atomic(&path.join("claimed"), |_| Ok(()))?;
    assert!(!boots.unpublished(&path, &id));
    fs::remove_dir_all(root)
}

#[test]
fn a_carry_cannot_override_a_reboot_stop_dismissal_or_later_attempt() -> io::Result<()> {
    let root = root()?;
    let s = session(&root, "codex")?;
    let id = format!("fixture/{}", s.id);
    let owner = s.dir.join("owner.json");
    let stop = runtime::random_id()?;
    let hold = |intent| carry::hold(&s.dir, &id, intent, &Value::Null);
    if boot_id().is_some() {
        runtime::write_json(&owner, &json!({"token":s.token,"boot_id":FIRST}))?;
        assert!(hold(None)?.unwrap().contains(&format!("--session {id}")));
    }
    runtime::write_json(&owner, &json!({"token":s.token,"boot_id":boot_id()}))?;
    assert_eq!(hold(None)?, None);
    assert!(
        carry::hold(&s.dir, &id, None, &json!({"superseded_by":"fixture/later"}))?
            .unwrap()
            .contains("fixture/later")
    );
    runtime::write_json(&s.dir.join("exit.json"), &json!({"token":s.token,"code":0}))?;
    assert!(hold(None)?.is_some());
    assert!(hold(Some(&stop))?.is_some());
    s.record_stop(Some(&stop))?;
    let wrong = runtime::random_id()?;
    assert!(hold(Some(&wrong))?.is_some());
    assert_eq!(hold(Some(&stop))?, None);
    s.kill()?;
    assert!(hold(Some(&stop))?.is_some());
    fs::remove_file(s.dir.join("stop-intent.json"))?;
    s.record_stop(Some(&stop))?;
    s.record_intent("recovery-dismissed.json", "owner", None)?;
    assert!(hold(Some(&stop))?.is_some());
    fs::remove_dir_all(root)
}

#[test]
fn deletion_settles_a_disconnected_launch_before_removing_its_proof() -> io::Result<()> {
    use crate::supervisor::removal;
    let root = root()?;
    runtime::private_dir(&root.join("deleted"))?;
    let prior = session(&root, "codex")?;
    let s = resumed(&root, "codex", &format!("fixture/{}", prior.id))?;
    let (path, mut data) = record(&root, &s)?;
    reliable::persist_launch(&path, &mut data, &s)?;
    s.fail_before_spawn()?;
    let state = fixture(
        &root,
        Sessions::from([(prior.id.clone(), prior.clone()), (s.id.clone(), s.clone())]),
    );
    let delete = || removal::delete(&state, &json!({"session_id":format!("fixture/{}",s.id)}));
    let op = s.resume_operation()?.unwrap();
    let key = Sha256::digest(&op);
    let busy = state.operation_locks[usize::from(key[0]) % state.operation_locks.len()]
        .lock()
        .unwrap();
    assert!(crate::ipc::resume::pending(&delete().unwrap_err()));
    assert!(s.dir.is_dir());
    drop(busy);
    runtime::FAIL_WRITE.with(|f| f.replace(Some((path.clone(), false))));
    assert!(delete().is_err() && s.dir.is_dir());
    assert_eq!(runtime::read_json(&path)?["state"], "outcome_unknown");
    delete()?;
    assert_eq!(runtime::read_json(&path)?["state"], "failed");
    assert!(removal::completed(&root, &s.id)?);
    delete()?;
    assert!(!prior.dir.join("recovery-dismissed.json").exists());
    fs::remove_dir_all(root)
}

#[test]
fn retiring_a_successor_requires_readiness_or_an_owner_stop() -> io::Result<()> {
    let root = root()?;
    for (started, stopped) in [(false, false), (true, false), (false, true)] {
        let prior = session(&root, "claude")?;
        let s = resumed(&root, "claude", &format!("fixture/{}", prior.id))?;
        let (path, mut data) = record(&root, &s)?;
        reliable::persist_launch(&path, &mut data, &s)?;
        runtime::write_json(&s.dir.join("exit.json"), &json!({"token":s.token,"code":1}))?;
        data["state"] = json!(if started { "applied" } else { "failed" });
        runtime::write_json(&path, &data)?;
        if stopped {
            s.record_stop(None)?;
        }
        let sessions =
            Sessions::from([(prior.id.clone(), prior.clone()), (s.id.clone(), s.clone())]);
        s.retire_predecessors("fixture", &sessions)?;
        let dismissal = optional(&prior.dir.join("recovery-dismissed.json"))?;
        assert_eq!(
            dismissal["reason"] == "successor_deleted",
            started || stopped
        );
    }
    fs::remove_dir_all(root)
}
