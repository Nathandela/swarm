//! Keep boot membership separate from attempts to reopen individual sessions.
use super::*;

type Cohort = BTreeMap<String, String>;

/// The owner records membership on change, never a replay of the launch environment.
#[derive(serde::Deserialize, serde::Serialize, Default)]
pub(in crate::supervisor) struct Boots {
    pub(super) schema: u8,
    pub(super) boot_id: String,
    pub(super) active: Cohort,
    #[serde(default)]
    pub(super) lost: Cohort,
    #[serde(default)]
    pub(super) prior_boot: String,
    pub(super) prior: Cohort,
    pub(super) legacy: Cohort,
}

impl Boots {
    pub(super) fn read(root: &Path, sessions: &Sessions) -> io::Result<Self> {
        let boot = boot_id().unwrap_or_default();
        let path = root.join("boots.json");
        let saved = optional(&path)?;
        let mut index: Self = if saved.is_null() {
            Self {
                schema: 1,
                ..Self::default()
            }
        } else {
            serde_json::from_value(saved)?
        };
        if index.schema != 1 {
            return Err(io::Error::other("unsupported boot index"));
        }
        if !boot.is_empty() && boot != index.boot_id {
            index.rotate(boot);
            index.include_unindexed_boot(&path, sessions);
        }
        for cohort in [
            &mut index.active,
            &mut index.lost,
            &mut index.prior,
            &mut index.legacy,
        ] {
            cohort.retain(|id, instance| {
                runtime::valid_id(id)
                    && match sessions.get(id) {
                        Some(s) => s.incarnation() == *instance,
                        None => root.join(id).try_exists().unwrap_or(true),
                    }
            });
        }
        // A cut can land between registration and the first inventory tick.
        // Recover that narrow gap for review only, never from an older arbitrary boot.
        if providers::claude::canonical_id(&index.prior_boot) {
            for s in sessions.values() {
                if s.ordinary_native
                    && !index.prior.contains_key(&s.id)
                    && !index.legacy.contains_key(&s.id)
                    && !s.exit().is_ok_and(|exit| exit["shim_shutdown"] != true)
                    && runtime::read_json(&s.dir.join("owner.json")).is_ok_and(|owner| {
                        owner["token"] == s.token && owner["boot_id"] == index.prior_boot
                    })
                {
                    index.legacy.insert(s.id.clone(), s.incarnation());
                }
            }
        }
        Ok(index)
    }

    // An intervening older release may have run a whole boot without writing this index.
    // Time can demote an indexed cohort to review, never grant permission to reopen it.
    fn include_unindexed_boot(&mut self, index: &Path, sessions: &Sessions) {
        let old: Vec<_> = sessions
            .values()
            .filter_map(|s| {
                let owner = runtime::read_json(&s.dir.join("owner.json")).ok()?;
                let boot = owner["boot_id"].as_str()?;
                let at = OffsetDateTime::parse(&s.created, &Rfc3339).ok()?;
                (owner["token"] == s.token
                    && providers::claude::canonical_id(boot)
                    && boot != self.boot_id)
                    .then(|| (s, boot.to_owned(), at))
            })
            .collect();
        let Some((_, latest, at)) = old
            .iter()
            .filter(|(_, boot, _)| *boot != self.prior_boot)
            .max_by_key(|(_, _, at)| *at)
        else {
            return;
        };
        if !self.prior_boot.is_empty() {
            let indexed = old
                .iter()
                .filter(|(_, boot, _)| *boot == self.prior_boot)
                .map(|(_, _, at)| *at)
                .max()
                .or_else(|| {
                    Some(OffsetDateTime::from(
                        index.metadata().ok()?.modified().ok()?,
                    ))
                });
            if indexed.is_some_and(|known| known > *at) {
                return;
            }
        }
        self.legacy.append(&mut self.prior);
        for (session, boot, _) in &old {
            if boot == latest {
                self.legacy
                    .insert(session.id.clone(), session.incarnation());
            }
        }
    }

    // An unpublished reservation never reached shim startup. A damaged
    // published session must still hold the inventory, even if it is now empty.
    pub(super) fn unpublished(&self, path: &Path, id: &str) -> bool {
        ![&self.active, &self.prior, &self.lost, &self.legacy]
            .iter()
            .any(|c| c.contains_key(id))
            && runtime::check_private_dir(path).is_ok()
            && fs::read_dir(path).is_ok_and(|mut entries| {
                entries.all(|entry| {
                    entry.is_ok_and(|e| {
                        e.file_type().is_ok_and(|t| t.is_file())
                            && e.file_name()
                                .to_str()
                                .and_then(|name| name.strip_prefix(".save-"))
                                .is_some_and(runtime::valid_id)
                    })
                })
            })
    }

    pub(super) fn rotate(&mut self, boot: String) {
        if !boot.is_empty() && self.boot_id != boot {
            self.legacy.append(&mut self.prior);
            self.legacy.append(&mut self.lost);
            if providers::claude::canonical_id(&self.boot_id) {
                self.prior = std::mem::take(&mut self.active);
            } else {
                self.legacy.append(&mut self.active);
            }
            self.prior_boot = std::mem::replace(&mut self.boot_id, boot);
        }
    }

    pub(in crate::supervisor) fn start(state: &State) -> Option<Self> {
        if state.stopped_go.is_some() || boot_id().is_none() {
            return None;
        }
        let sessions = state.sessions.read().unwrap();
        match Self::read(&state.root, &sessions).and_then(|mut index| {
            index.save(&state.root, sessions.values(), true)?;
            Ok(index)
        }) {
            Ok(index) => Some(index),
            Err(error) => {
                eprintln!("daemon: reboot inventory unavailable: {error}");
                None
            }
        }
    }

    pub(in crate::supervisor) fn save<'a>(
        &mut self,
        root: &Path,
        sessions: impl Iterator<Item = &'a Arc<Session>>,
        force: bool,
    ) -> io::Result<()> {
        let mut active = Cohort::new();
        let mut lost = Cohort::new();
        let mut unseen: std::collections::BTreeSet<_> =
            self.active.keys().chain(self.lost.keys()).collect();
        for s in sessions {
            unseen.remove(&s.id);
            if s.is_live() {
                active.insert(s.id.clone(), s.incarnation());
            } else if let Some(instance) = self.active.get(&s.id).or_else(|| self.lost.get(&s.id))
                && *instance == s.incarnation()
            {
                match s.exit() {
                    Ok(exit) if exit["shim_shutdown"] == true => {
                        active.insert(s.id.clone(), instance.clone());
                    }
                    Err(_) => {
                        lost.insert(s.id.clone(), instance.clone());
                    }
                    _ => (),
                }
            }
        }
        // Hold unreadable and lost entries for review. A later valid exit can still settle them.
        for id in unseen {
            if root.join(id).try_exists().unwrap_or(true) {
                let instance = self.active.get(id).unwrap_or_else(|| &self.lost[id]);
                lost.insert(id.clone(), instance.clone());
            }
        }
        if !force && active == self.active && lost == self.lost {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.active, active);
        let previous_lost = std::mem::replace(&mut self.lost, lost);
        if let Err(error) = runtime::write_json(&root.join("boots.json"), &json!(self)) {
            self.active = previous;
            self.lost = previous_lost;
            return Err(error);
        }
        Ok(())
    }
}
