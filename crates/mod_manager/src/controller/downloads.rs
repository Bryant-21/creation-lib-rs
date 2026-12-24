use super::Controller;
use crate::download_scheduler::{Identity, Scheduler, Selector};
use crate::download_transfer::TransferSource;
use crate::downloads::{DownloadJob, DownloadQueue};
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::nexus::{NexusClient, NxmLink, nexus_error, parse_nxm};
use crate::nexus_auth;
use crate::nexus_reviews::{
    Destination, DestinationFacts, ProfileFacts, TargetFacts, destination, destination_pin, destination_validate,
};
use std::path::PathBuf;

const REQUEST_LIMIT: usize = 100;
const PAUSE_STATUS: &str = "Pausing download; waiting for the current network read and owned checkpoint.";

fn identity_of(link: &NxmLink) -> Identity {
    (link.game.clone(), link.mod_id, link.file_id)
}

impl Controller {
    /// A download whose bytes are all on disk (or already finalizing) needs no network.
    pub fn download_local_recovery(job: &DownloadJob) -> bool {
        job.state == "finalizing" || (job.record.bytes > 0 && job.record.bytes == job.record.total)
    }

    pub fn transfer_active(&self, selector: &Selector<'_>) -> bool {
        self.downloads.as_ref().is_some_and(|scheduler| scheduler.has(selector))
    }

    pub fn destination(&self) -> Destination {
        let state = &self.state;
        let profile = state.profiles.iter().find(|p| p.id == state.profile_id);
        destination(&DestinationFacts {
            library: self
                .library
                .as_ref()
                .map(|library| (library.id().to_owned(), library.root().to_string_lossy().into_owned())),
            profile: profile.map(|profile| ProfileFacts {
                id: profile.id.clone(),
                name: profile.name.clone(),
                game: profile.files["_modbox_game"].as_str().unwrap_or("").to_owned(),
            }),
            target: state.targets.iter().find(|t| t.id == state.target_id).map(|target| TargetFacts {
                id: target.id.clone(),
                name: target.name.clone(),
                game_root: target.game_root.clone(),
            }),
            configured_game_name: state.instance_configuration["game"]["gamename"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        })
    }

    pub fn accept_nxm(&mut self, raw: &str, expected: Option<&Destination>) -> Result<NxmLink> {
        self.accept_nxm_link(parse_nxm(raw)?, expected)
    }

    /// Remembers a browser request until the user chooses to download it; `expected` pins it
    /// to a destination the user reviewed.
    pub fn accept_nxm_link(&mut self, link: NxmLink, expected: Option<&Destination>) -> Result<NxmLink> {
        link.check_expiry(self.times().wall)?;
        let game = self.state.nexus.nexus_game.clone();
        if link.game != game {
            return Err(nexus_error(format!(
                "Nexus game mismatch: this link is for {}; the selected library game is {game}.",
                link.game
            )));
        }
        let identity = identity_of(&link);
        let pending = &self.state.nexus.pending_links;
        let duplicate = pending.contains_key(&identity);
        if !duplicate && pending.len() >= REQUEST_LIMIT {
            return Err(nexus_error(
                "The download request queue is full. Remove or download an existing request first.",
            ));
        }
        let current = self.destination();
        if let Some(expected) = expected {
            destination_validate(&current, expected)?;
        }
        let binding = current.ready.then(|| destination_pin(&current));
        let previous = self.state.nexus.pending_destinations.get(&identity).cloned().flatten();
        if duplicate && self.transfer_active(&Selector::Identity(&identity)) && previous != binding {
            return Err(nexus_error(
                "This file has an active transfer for another destination. Pause it before routing a new request.",
            ));
        }
        self.state.status = format!(
            "{} Nexus request: {}. Connect and choose Download to continue.",
            if duplicate { "Refreshed" } else { "Received" },
            link.label()
        );
        self.state.nexus.pending_destinations.insert(identity.clone(), binding);
        self.state.nexus.pending_links.insert(identity, link.clone());
        Ok(link)
    }

    fn nexus_changed(&mut self) {
        self.client_epoch += 1;
        self.updates.states.clear();
        self.updates.status_revision += 1;
    }

    /// Connects with `api_key`, or the saved key when empty; `remember` saves a validated key.
    pub fn connect_nexus(&mut self, api_key: &str, remember: bool) -> Result<()> {
        self.assert_transfer_idle()?;
        let key = api_key.to_owned();
        let (store, factory) = (self.credentials.clone(), self.nexus_factory.clone());
        self.startup_auth_checked = true;
        self.submit(
            "Connecting to Nexus",
            false,
            move |op| nexus_auth::authenticate(&key, remember, &*store, &*factory, op.cancel),
            |controller, client| {
                if let Some(previous) = &mut controller.state.nexus.nexus_client {
                    previous.forget();
                }
                controller.state.status = format!(
                    "Connected to Nexus as {}.",
                    client.user.as_ref().map_or("", |user| user.name.as_str())
                );
                controller.state.nexus.nexus_client = Some(client);
                controller.nexus_changed();
                Ok(())
            },
        )
    }

    pub fn disconnect_nexus(&mut self) -> Result<()> {
        self.assert_transfer_idle()?;
        if self.busy() {
            return Err(Error::invalid(
                "Wait for or cancel the current operation before disconnecting.",
            ));
        }
        self.credentials.delete()?;
        self.startup_auth_checked = true;
        if let Some(client) = &mut self.state.nexus.nexus_client {
            client.forget();
        }
        self.state.nexus.nexus_client = None;
        self.nexus_changed();
        self.state.status = "Disconnected from Nexus; saved and session credentials removed.".into();
        Ok(())
    }

    /// Downloads a pending browser request: one at a time here, or in the background when more
    /// than one slot is configured.
    pub fn download_nxm(&mut self, identity: &Identity) -> Result<()> {
        let Some(link) = self.state.nexus.pending_links.get(identity).cloned() else {
            return Err(nexus_error("This download request is no longer pending."));
        };
        if let Some(binding) = self.state.nexus.pending_destinations.get(identity).cloned().flatten()
            && binding != destination_pin(&self.destination())
        {
            return Err(nexus_error(
                "The request belongs to another library/profile/target. Return to that destination or explicitly review a fresh route.",
            ));
        }
        let (Some(library), Some(client)) = (
            self.library.clone(),
            self.state.nexus.nexus_client.as_ref().map(NexusClient::for_transfer),
        ) else {
            return Err(nexus_error("Open a library and connect a Nexus account for this session first."));
        };
        if link.game != self.state.nexus.nexus_game {
            return Err(nexus_error("Nexus game changed; select the matching game before downloading."));
        }
        if self.state.nexus.download_slots > 1 {
            return self.schedule_download(Some(client), Some(link), "");
        }
        let observer = self.download_observer();
        let key = identity.clone();
        self.submit(
            "Downloading Nexus archive",
            false,
            move |op| {
                let mut client = client;
                let queue = DownloadQueue::new(&library).with_observer(Some(&*observer));
                let result = queue.enqueue(&link, op).and_then(|id| queue.run(&id, Some(&client as &dyn TransferSource), Some(&link), op));
                client.forget();
                result
            },
            move |controller, path| controller.download_ready(&key, path),
        )?;
        self.cancel_status = PAUSE_STATUS.into();
        Ok(())
    }

    fn download_ready(&mut self, identity: &Identity, path: PathBuf) -> Result<()> {
        self.state.nexus.pending_links.remove(identity);
        self.refresh()?;
        self.state.status = format!(
            "Nexus archive ready: {}. Review it with Install before adding it to a profile.",
            path.display()
        );
        Ok(())
    }

    /// Resumes a queued download; a fully received one finishes offline.
    pub fn resume_download(&mut self, identifier: &str) -> Result<()> {
        let Some(library) = self.library.clone() else {
            return Err(nexus_error("Open this download's manager library first."));
        };
        let job = DownloadQueue::new(&library).get(identifier)?;
        let local = Self::download_local_recovery(&job);
        let client = self.state.nexus.nexus_client.as_ref().map(NexusClient::for_transfer);
        if !local && client.is_none() {
            return Err(nexus_error(
                "Connect a Nexus account for this session before resuming a network transfer.",
            ));
        }
        if !local && job.game != self.state.nexus.nexus_game {
            return Err(nexus_error("Select the queued download's game before resuming."));
        }
        let identity: Identity = (job.game.clone(), job.mod_id, job.file_id);
        let link = self.state.nexus.pending_links.get(&identity).cloned();
        if self.state.nexus.download_slots > 1 {
            return self.schedule_download(client.filter(|_| !local), link, identifier);
        }
        let observer = self.download_observer();
        let id = identifier.to_owned();
        self.submit(
            "Resuming owned download",
            false,
            move |op| {
                let mut client = client;
                let queue = DownloadQueue::new(&library).with_observer(Some(&*observer));
                let result = queue.run(
                    &id,
                    client.as_ref().map(|c| c as &dyn TransferSource),
                    link.as_ref(),
                    op,
                );
                if let Some(client) = &mut client {
                    client.forget();
                }
                result
            },
            move |controller, path| controller.download_ready(&identity, path),
        )?;
        self.cancel_status = PAUSE_STATUS.into();
        Ok(())
    }

    pub fn remove_download_job(&mut self, id: &str) -> Result<()> {
        if self.transfer_active(&Selector::Id(id)) {
            return Err(Error::invalid(
                "Pause this transfer and wait for its checkpoint before removing it.",
            ));
        }
        let Some(library) = self.library.clone().filter(|_| !self.busy() && !self.runtime_active()) else {
            return Err(Error::invalid(
                "Wait for the current operation/runtime before removing a queued download.",
            ));
        };
        let queue = DownloadQueue::new(&library);
        queue.remove(id)?;
        self.state.nexus.download_jobs = queue.records()?;
        self.state.status =
            "Removed queued/history metadata and any owned partial. Completed archives were retained.".into();
        Ok(())
    }

    pub fn set_download_slots(&mut self, slots: usize) -> Result<()> {
        self.assert_transfer_idle()?;
        if !(1..=8).contains(&slots) {
            return Err(Error::invalid("Choose between one and eight simultaneous downloads."));
        }
        if let Some(scheduler) = self.downloads.take() {
            scheduler.close();
        }
        self.state.nexus.download_slots = slots;
        Ok(())
    }

    /// Queues a background transfer of `link` (or the queued job `identifier`).
    pub fn schedule_download(
        &mut self,
        client: Option<NexusClient>,
        link: Option<NxmLink>,
        identifier: &str,
    ) -> Result<()> {
        let Some(library) = self.library.clone().filter(|_| !self.busy() && !self.runtime_active()) else {
            return Err(Error::invalid(
                "Wait for the current operation/runtime before scheduling a transfer.",
            ));
        };
        if self.downloads.as_ref().is_some_and(|s| s.library().root() != library.root()) {
            self.downloads.take().inspect(Scheduler::close);
        }
        if self.downloads.is_none() {
            let scheduler = self.new_scheduler(library)?;
            self.downloads = Some(scheduler);
        }
        let scheduler = self.downloads.as_ref().expect("created above");
        scheduler.add(client.as_ref(), link.as_ref(), identifier)?;
        self.state.status = "Background transfer queued. Completed archives require installer review.".into();
        self.state.error.clear();
        Ok(())
    }

    fn new_scheduler(&self, library: Library) -> Result<Scheduler> {
        Scheduler::new(library, self.state.nexus.download_slots, Some(self.download_observer()))
    }

    pub fn pause_download(&mut self, selector: &Selector<'_>) {
        if let Some(scheduler) = &self.downloads {
            scheduler.pause(selector);
            self.state.status =
                "Pausing background transfer; waiting for its network read and owned checkpoint.".into();
        }
    }
}
