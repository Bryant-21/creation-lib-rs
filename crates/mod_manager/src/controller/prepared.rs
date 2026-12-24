//! A package opened for installation together with everything the reviews must stay true to.

use crate::download_install::{self, DownloadReview};
use crate::error::{Error, Result};
use crate::fomod::{Choices, Environment, Fomod};
use crate::installer_context;
use crate::library_runtime::InstallPlan;
use crate::op::Op;
use crate::package::Package;
use crate::plugin_inventory::Scope;
use crate::reference_overlay;
use crate::transactions::{NexusOrigin, OwnedReview};
use crate::trees::DataTree;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Dropping it closes the package; jobs hold the `Arc` while they read it.
#[derive(Clone)]
pub struct PreparedInstall {
    pub package: Arc<Package>,
    pub fomod: Option<Fomod>,
    pub environment: Environment,
    pub nexus: Option<NexusOrigin>,
    pub replacement_review: Option<OwnedReview>,
    pub source_tree: Option<DataTree>,
    pub metadata: Option<Value>,
    pub manual: bool,
    pub context: Option<installer_context::Context>,
    pub download_review: Option<DownloadReview>,
    pub header_image: Option<image::RgbaImage>,
    pub overlay_review: Option<reference_overlay::Review>,
}

impl PreparedInstall {
    pub fn new(package: Arc<Package>, fomod: Option<Fomod>, environment: Environment) -> Self {
        Self {
            package,
            fomod,
            environment,
            nexus: None,
            replacement_review: None,
            source_tree: None,
            metadata: None,
            manual: false,
            context: None,
            download_review: None,
            header_image: None,
            overlay_review: None,
        }
    }

    /// The FOMOD plan for `choices`, else the plain plan of the package under `root`.
    pub fn plan(
        &self,
        choices: &Choices,
        root: &str,
        repairs: &BTreeMap<String, String>,
        op: &Op,
    ) -> Result<InstallPlan> {
        match &self.fomod {
            Some(fomod) => fomod.plan(&self.package, choices, &self.environment, repairs, op),
            None => self.package.plain_plan(root, op.cancel, false),
        }
    }

    /// Fails unless the overlay, download and installer-context reviews still describe `profile`.
    pub fn validate(&self, scope: &Scope<'_>, profile: &str, op: &Op) -> Result<()> {
        if let Some(review) = &self.overlay_review {
            reference_overlay::validate(scope, profile, review, op)?;
        }
        if let Some(review) = &self.download_review {
            let view = scope.view();
            scope
                .library
                .db(|db| download_install::validate(&view, db.conn(), profile, review, op))?;
        }
        if let Some(context) = &self.context {
            if context.profile_id != profile {
                return Err(Error::invalid(
                    "Installer target profile changed. Reopen the package for this profile.",
                ));
            }
            installer_context::validate(scope, context, op)?;
        }
        Ok(())
    }
}

impl PreparedInstall {
    /// The copy a worker thread reads: everything except the browsing data the UI owns.
    pub fn for_job(&self) -> Self {
        Self {
            package: self.package.clone(),
            fomod: self.fomod.clone(),
            environment: self.environment.clone(),
            nexus: self.nexus.clone(),
            replacement_review: self.replacement_review.clone(),
            source_tree: None,
            metadata: None,
            manual: self.manual,
            context: self.context.clone(),
            download_review: self.download_review.clone(),
            header_image: None,
            overlay_review: self.overlay_review.clone(),
        }
    }
}
