use super::Controller;
use crate::error::{Error, Result};
use crate::f4se_root_setup;
use crate::f4se_setup::{self, Acquire};
use crate::nexus::NexusClient;
use crate::payload::NexusSource;
use crate::target_review::{self, TargetRequest};
use std::path::Path;

impl Controller {
    pub fn review_target(&mut self, name: &str, game_root: &str, identifier: &str) -> Result<()> {
        let Some(library) = self.library.clone() else {
            return Err(Error::invalid("Open a manager library first."));
        };
        self.state.reviews.target_review = None;
        self.state.reviews.root_setup_review = None;
        let request = TargetRequest {
            name: name.into(),
            game_root: game_root.into(),
            identifier: identifier.into(),
            ..TargetRequest::default()
        };
        self.submit(
            "Inspecting FO4 folder",
            false,
            move |op| target_review::review(&library, &request, op),
            |controller, review| {
                controller.state.reviews.target_review = Some(review);
                controller.state.status = "FO4 folder reviewed. Its exact build and F4SE findings are ready.".into();
                Ok(())
            },
        )
    }

    pub fn apply_target(&mut self, automatic: bool, archive: &str, nxm: &str) -> Result<()> {
        self.assert_transfer_idle()?;
        let (Some(plan), Some(library)) = (self.state.reviews.target_review.clone(), self.library.clone()) else {
            return Err(Error::invalid("Review the FO4 folder first."));
        };
        let (archive, nxm) = (archive.to_owned(), nxm.to_owned());
        let worker_plan = plan.clone();
        self.submit(
            "Saving reviewed launch target",
            false,
            move |op| target_review::apply(&library, &worker_plan, op),
            move |controller, target_id| {
                controller.state.reviews.target_review = None;
                controller.context_target = None;
                controller.state.target_id = target_id;
                controller.refresh()?;
                controller.state.status = "Launch target saved.".into();
                if automatic && plan.target.f4se["state"] != "ready" {
                    controller.prepare_target_f4se(&archive, &nxm)?;
                }
                Ok(())
            },
        )
    }

    pub fn prepare_target_f4se(&mut self, archive: &str, nxm: &str) -> Result<()> {
        self.assert_transfer_idle()?;
        let target_id = self.state.target_id.clone();
        let Some(library) = self.library.clone().filter(|_| !target_id.is_empty()) else {
            return Err(Error::invalid("Select a launch target first."));
        };
        let mut client = self.state.nexus.nexus_client.as_ref().map(NexusClient::for_transfer);
        let (archive, nxm) = (archive.to_owned(), nxm.to_owned());
        self.submit(
            "Preparing matching F4SE",
            false,
            move |op| {
                let acquire = Acquire {
                    archive: (!archive.is_empty()).then(|| Path::new(&archive)),
                    client: client.as_ref().map(|client| client as &dyn NexusSource),
                    nxm: &nxm,
                    opener: None,
                };
                let result = f4se_setup::prepare(&library, &target_id, &acquire, op);
                if let Some(client) = &mut client {
                    client.forget();
                }
                result.map(drop)
            },
            |controller, ()| {
                controller.context_target = None;
                controller.refresh()?;
                controller.state.status =
                    "Matching F4SE prepared in target-owned storage. Run opens a native launch review.".into();
                Ok(())
            },
        )
    }

    pub fn review_target_root_setup(&mut self, restore: bool) -> Result<()> {
        self.assert_transfer_idle()?;
        let target_id = self.state.target_id.clone();
        let Some(library) = self.library.clone().filter(|_| !target_id.is_empty()) else {
            return Err(Error::invalid("Select a FO4 launch target first."));
        };
        self.state.reviews.root_setup_review = None;
        self.state.reviews.target_review = None;
        self.submit(
            if restore {
                "Reviewing game-root F4SE restore"
            } else {
                "Reviewing game-root F4SE setup"
            },
            false,
            move |op| {
                if restore {
                    f4se_root_setup::review_restore(&library, &target_id, "", &f4se_root_setup::system_processes, op)
                } else {
                    f4se_root_setup::review(&library, &target_id, &f4se_root_setup::system_processes, op)
                }
            },
            move |controller, review| {
                controller.state.reviews.root_setup_review = Some(review);
                controller.state.status = if restore {
                    "Game-root restore reviewed."
                } else {
                    "Game-root F4SE bootstrap setup reviewed. No files have been replaced."
                }
                .into();
                Ok(())
            },
        )
    }

    pub fn apply_target_root_setup(&mut self, accept_root_writes: bool) -> Result<()> {
        self.assert_transfer_idle()?;
        let (Some(plan), Some(library)) = (self.state.reviews.root_setup_review.clone(), self.library.clone()) else {
            return Err(Error::invalid("Review this target's root setup/restore first."));
        };
        if plan.target_id != self.state.target_id {
            return Err(Error::invalid("Review this target's root setup/restore first."));
        }
        let restore = plan.restore;
        self.submit(
            if restore {
                "Restoring game-root F4SE"
            } else {
                "Applying reviewed game-root F4SE"
            },
            false,
            move |op| {
                let processes = &f4se_root_setup::system_processes;
                if restore {
                    f4se_root_setup::restore(&library, &plan, accept_root_writes, processes, op)
                } else {
                    f4se_root_setup::apply(&library, &plan, accept_root_writes, processes, op)
                }
                .map(drop)
            },
            move |controller, ()| {
                controller.state.reviews.root_setup_review = None;
                controller.discard_install()?;
                controller.context_target = None;
                controller.refresh()?;
                controller.state.status = if restore {
                    "Root originals restored; private runtime remains available."
                } else {
                    "F4SE bootstrap uses recoverable game-root placement. Run still requires a separate launch review."
                }
                .into();
                Ok(())
            },
        )
    }
}
