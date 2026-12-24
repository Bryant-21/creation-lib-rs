use super::{Controller, PreparedInstall};
use crate::download_install::{self, DownloadReview};
use crate::error::{Error, Result};
use crate::fomod::{Environment, Fomod};
use crate::installation::{self, MergeOptions};
use crate::installer_context;
use crate::installer_preview;
use crate::library_runtime::{InstallOptions, InstallPlan};
use crate::package::{DEFAULT_LIMITS, Package};
use crate::reference_overlay::{self, OverlayInstall};
use crate::target_review::same_path;
use crate::transactions::NexusOrigin;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// `format(n, ",")`.
pub(super) fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut result = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

fn rgba(image: image::RgbImage) -> image::RgbaImage {
    image::DynamicImage::ImageRgb8(image).into_rgba8()
}

type Reviewed = (InstallPlan, Option<crate::transactions::OwnedReview>, Vec<(String, String)>, Vec<(String, String)>);

impl Controller {
    /// Everything an install review depends on; two equal values mean nothing relevant moved.
    /// Index 3 is the content root.
    pub(super) fn install_review_state(&self, root: &str) -> Value {
        let install = &self.state.install;
        let prepared = install.prepared.as_ref();
        let choices: Vec<_> = install
            .choices
            .iter()
            .map(|(group, options)| json!([group, options]))
            .collect();
        let environment = prepared.map(|p| {
            let environment = &p.environment;
            json!([
                environment.game_version,
                environment.fomm_version,
                environment.complete,
                environment.files.revision(),
                environment.extender_versions,
            ])
        });
        json!([
            prepared.map_or(0, |p| Arc::as_ptr(&p.package) as usize),
            self.state.profile_id,
            self.state.target_id,
            root,
            install.install_mode,
            choices,
            install.install_mapping,
            install.install_additions,
            install.install_repairs,
            environment,
        ])
    }

    pub fn prepare_install(
        &mut self,
        path: &Path,
        replace_id: &str,
        manual: bool,
        download_review: Option<DownloadReview>,
        overlay_id: &str,
    ) -> Result<()> {
        if !overlay_id.is_empty() && !replace_id.is_empty() {
            return Err(Error::invalid(
                "Choose an owned reinstall or a referenced additive update, separately.",
            ));
        }
        self.discard_install()?;
        let captured = self.capture();
        let profile = self
            .state
            .profiles
            .iter()
            .find(|profile| profile.id == self.state.profile_id)
            .cloned();
        if download_review.is_some() && (captured.is_none() || profile.is_none()) {
            return Err(Error::invalid(
                "Choose the reviewed local profile before installing this download.",
            ));
        }
        let path: PathBuf = path.into();
        let (replace_id, overlay_id) = (replace_id.to_owned(), overlay_id.to_owned());
        let download = download_review.clone();
        self.submit(
            "Reading mod package and profile dependencies",
            false,
            move |op| {
                let scoped = captured.as_ref().zip(profile.as_ref());
                if let Some(review) = &download {
                    if std::path::absolute(&path)?.to_string_lossy() != review.path {
                        return Err(Error::invalid("Download archive differs from its destination review."));
                    }
                    let chosen = if overlay_id.is_empty() { &replace_id } else { &overlay_id };
                    download_install::destination(review, chosen, !overlay_id.is_empty())?;
                    let (captured, profile) = scoped.expect("checked before submitting");
                    let scope = captured.scope();
                    captured
                        .library
                        .db(|db| download_install::validate(&scope.view(), db.conn(), &profile.id, review, op))?;
                }
                let package = Arc::new(Package::open(&path, op.cancel, &DEFAULT_LIMITS, !manual)?);
                let fomod = if package.config_path.is_empty() {
                    None
                } else {
                    Some(Fomod::open(&package.read_config()?, "mo2", op)?)
                };
                let mut states = installer_context::States::new();
                let mut context = None;
                if let (Some(fomod), Some((captured, profile))) = (&fomod, scoped) {
                    let scope = captured.scope();
                    let (pinned, found) = installer_context::capture(&scope, &profile.id, fomod, op)?;
                    context = Some(pinned);
                    states = found;
                }
                let mut environment = Environment::new(states)?;
                environment.complete = false;
                if let Some(context) = &context {
                    let mut versions = context.versions.versions.clone();
                    environment.game_version = versions.remove("game").unwrap_or_default();
                    environment.extender_versions.extend(versions);
                }
                op.check()?;
                let replacement_review = match (&captured, replace_id.is_empty()) {
                    (Some(captured), false) => Some(captured.library.review_owned(&replace_id, op)?),
                    _ => None,
                };
                let overlay_review = if overlay_id.is_empty() {
                    None
                } else {
                    let (captured, profile) = scoped.ok_or_else(|| {
                        Error::invalid("Open a library and select a profile before reviewing a referenced update.")
                    })?;
                    Some(reference_overlay::capture(&captured.scope(), &profile.id, &overlay_id, op)?)
                };
                let mut info = match installer_preview::metadata(&package, op.cancel) {
                    Ok(info) => json!(info),
                    Err(Error::Invalid(message)) => json!({ "_error": message }),
                    Err(error) => return Err(error),
                };
                let mut header_image = None;
                if let Some(fomod) = fomod.as_ref().filter(|fomod| !fomod.decoration.image.is_empty()) {
                    match installer_preview::image(&package, &fomod.decoration.image, op.cancel) {
                        Ok(image) => header_image = Some(rgba(image)),
                        Err(Error::Invalid(message)) => info["Header artwork"] = json!(message),
                        Err(error) => return Err(error),
                    }
                }
                let mut prepared = PreparedInstall::new(package.clone(), fomod, environment);
                prepared.replacement_review = replacement_review;
                prepared.source_tree = Some(installation::source_tree(&package, op)?);
                prepared.metadata = Some(info);
                prepared.manual = manual;
                prepared.context = context;
                prepared.download_review = download;
                prepared.header_image = header_image;
                prepared.overlay_review = overlay_review;
                Ok(prepared)
            },
            move |controller, mut prepared| {
                prepared.nexus = match &download_review {
                    Some(review) => {
                        let nexus = review.metadata();
                        Some(NexusOrigin {
                            version: nexus.version.clone(),
                            game: nexus.game.clone(),
                            mod_id: nexus.mod_id as i64,
                            file_id: nexus.file_id as i64,
                        })
                    }
                    None => controller
                        .state
                        .nexus
                        .download_records
                        .iter()
                        .find(|record| {
                            std::path::absolute(&record.path)
                                .is_ok_and(|path| same_path(&path, &prepared.package.path))
                        })
                        .map(|record| NexusOrigin {
                            version: record.version.clone(),
                            game: record.game.clone(),
                            mod_id: record.mod_id,
                            file_id: record.file_id,
                        }),
                };
                controller.state.status = if prepared.manual {
                    "Manual package layout ready. Choose payload roots/variants and review destinations; FOMOD rules were skipped."
                } else {
                    "Package ready. Review the installer choices and file plan before installing."
                }
                .into();
                controller.state.install.prepared = Some(prepared);
                controller.state.install.choices.clear();
                Ok(())
            },
        )
    }

    pub fn review_install(&mut self, root: &str) -> Result<()> {
        let Some(prepared) = self.state.install.prepared.as_ref().map(PreparedInstall::for_job) else {
            return Err(Error::invalid("Prepare a package first."));
        };
        let Some(captured) = self.capture() else {
            return Err(Error::invalid("Prepare a package and open a library first."));
        };
        let profile = self.state.profile_id.clone();
        let install = &self.state.install;
        let (choices, mapping, additions, repairs, mode) = (
            install.choices.clone(),
            install.install_mapping.clone(),
            install.install_additions.clone(),
            install.install_repairs.clone(),
            install.install_mode.clone(),
        );
        let state = self.install_review_state(root);
        let watch = Arc::new(Mutex::new(state.clone()));
        let (frozen, worker_watch, root_text) = (state.clone(), watch.clone(), root.to_owned());
        self.state.install.install_plan = None;
        self.submit(
            "Building installer file plan and owned-content review",
            false,
            move |op| -> Result<Reviewed> {
                let scope = captured.scope();
                prepared.validate(&scope, &profile, op)?;
                let base = prepared.plan(&choices, &root_text, &repairs, op)?;
                let mapped = installation::remap(&base, &mapping, !additions.is_empty(), op)?;
                let plan = installation::include_sources(&prepared.package, &mapped, &additions, op)?;
                prepared
                    .package
                    .validate_sources(&plan.values().cloned().collect::<Vec<_>>(), op.cancel)?;
                if *worker_watch.lock().unwrap_or_else(PoisonError::into_inner) != frozen {
                    return Err(Error::invalid(
                        "Installer configuration changed during file review. Review again.",
                    ));
                }
                let review = match &prepared.replacement_review {
                    Some(replacement) => Some(captured.library.review_owned(&replacement.mod_id, op)?),
                    None => None,
                };
                let pairs = match (&review, mode.as_str()) {
                    (Some(review), "merge") => {
                        installation::merge_preview(&captured.library, review, &prepared.package, &plan, op)?
                    }
                    _ => plan.clone().into_iter().collect(),
                };
                Ok((plan, review, base.into_iter().collect(), pairs))
            },
            move |controller, (plan, review, base, pairs)| {
                let install = &mut controller.state.install;
                if let Some(prepared) = &mut install.prepared {
                    prepared.replacement_review = review;
                }
                install.install_review_plan = Some(plan.clone());
                install.install_plan = Some(plan);
                install.install_review_state = Some(state);
                install.install_base_pairs = base;
                controller.state.status =
                    format!("Reviewed {} destination files. Ready to install.", grouped(pairs.len()));
                controller.state.install.install_pairs = pairs;
                Ok(())
            },
        )?;
        self.install_watch = Some((watch, root.to_owned()));
        Ok(())
    }

    pub fn install(&mut self, name: &str, root: &str) -> Result<()> {
        let install = &self.state.install;
        let (Some(prepared), Some(_)) = (install.prepared.as_ref().map(PreparedInstall::for_job), &self.library) else {
            return Err(Error::invalid("Prepare a package and open a library first."));
        };
        let Some(plan) = install.install_plan.clone() else {
            return Err(Error::invalid("Review the file plan after changing installer choices."));
        };
        let reviewed = install.install_review_state.clone();
        let root = match (&reviewed, root.is_empty()) {
            (Some(state), true) => state[3].as_str().unwrap_or("").to_owned(),
            _ => root.to_owned(),
        };
        if reviewed.as_ref() != Some(&self.install_review_state(&root))
            || install.install_review_plan.as_ref() != Some(&plan)
        {
            self.state.install.install_plan = None;
            return Err(Error::invalid(
                "Installer choices, environment, source repairs or destination edits changed after review. Review the files again.",
            ));
        }
        let reviewed = reviewed.expect("compared equal above");
        let captured = self.capture().expect("a library is open");
        let profile = self.state.profile_id.clone();
        let (enabled, mode) = (install.enable_on_install, install.install_mode.clone());
        let label = match (&prepared.replacement_review, mode.as_str()) {
            (Some(_), "merge") => "Merging into owned mod with recoverable backup",
            (Some(_), _) => "Reinstalling owned mod with recoverable backup",
            (None, _) => "Installing mod",
        };
        let watch = Arc::new(Mutex::new(reviewed.clone()));
        let worker_watch = watch.clone();
        let label_name = name.to_owned();
        let name = name.to_owned();
        self.submit(
            label,
            false,
            move |op| {
                let scope = captured.scope();
                prepared.validate(&scope, &profile, op)?;
                let validation = || -> Result<()> {
                    if *worker_watch.lock().unwrap_or_else(PoisonError::into_inner) != reviewed {
                        return Err(Error::invalid(
                            "Installer configuration changed during staging. Review again; no owned destination was published.",
                        ));
                    }
                    prepared.validate(&scope, &profile, op)
                };
                validation()?;
                let nexus = prepared.nexus.clone();
                if let Some(review) = &prepared.replacement_review {
                    if mode == "merge" {
                        let options = MergeOptions {
                            nexus,
                            validate_before_commit: Some(&validation),
                        };
                        return installation::merge(&captured.library, review, &prepared.package, &plan, &options, op);
                    }
                    let options = InstallOptions {
                        nexus,
                        validate_before_commit: Some(&validation),
                        ..InstallOptions::default()
                    };
                    return captured.library.reinstall(review, &prepared.package, &plan, &options, op);
                }
                if let Some(overlay) = &prepared.overlay_review {
                    let options = OverlayInstall {
                        nexus,
                        enabled,
                        validation: Some(&validation),
                    };
                    return reference_overlay::install(&scope, overlay, &prepared.package, &plan, &name, &options, op);
                }
                let options = InstallOptions {
                    enabled,
                    nexus,
                    validate_before_commit: Some(&validation),
                    ..InstallOptions::default()
                };
                captured.library.install(&prepared.package, &plan, &name, &profile, &options, op)
            },
            move |controller, mod_id| {
                controller.state.selected_id = mod_id;
                controller.discard_install()?;
                controller.refresh()?;
                controller.state.reviews.export_preview = None;
                controller.state.status = format!("Installed {label_name} into your library.");
                Ok(())
            },
        )?;
        self.install_watch = Some((watch, root));
        Ok(())
    }

    pub fn change_fomod_policy(&mut self, compatibility: &str) -> Result<()> {
        let Some(prepared) = self.state.install.prepared.as_ref().filter(|p| p.fomod.is_some()) else {
            return Err(Error::invalid("Prepare a declarative FOMOD package first."));
        };
        let package = prepared.package.clone();
        let compatibility = compatibility.to_owned();
        self.submit(
            "Reparsing installer compatibility",
            false,
            move |op| {
                op.check()?;
                let fomod = Fomod::open(&package.read_config()?, &compatibility, op)?;
                op.check()?;
                Ok(fomod)
            },
            |controller, fomod| {
                let install = &mut controller.state.install;
                if let Some(prepared) = &mut install.prepared {
                    prepared.fomod = Some(fomod);
                }
                install.choices.clear();
                install.install_mapping.clear();
                install.install_additions.clear();
                install.install_repairs.clear();
                install.install_review_state = None;
                install.install_plan = None;
                install.install_pairs.clear();
                install.install_base_pairs.clear();
                install.install_addition_pairs.clear();
                controller.state.status = "Changed installer compatibility. Choices and destination edits reset; review the new file plan.".into();
                Ok(())
            },
        )
    }

    pub fn preview_installer_image(&mut self, source: &str) -> Result<()> {
        let Some(prepared) = &self.state.install.prepared else {
            return Err(Error::invalid("Prepare an installer package first."));
        };
        let package = prepared.package.clone();
        let (reading, shown) = (source.to_owned(), source.to_owned());
        self.submit(
            "Decoding installer artwork",
            false,
            move |op| installer_preview::image(&package, &reading, op.cancel).map(rgba),
            move |controller, image| {
                controller.state.install.installer_image = Some(image);
                controller.state.install.installer_image_source = shown;
                controller.state.status = "Decoded bounded installer artwork. File choices are unchanged.".into();
                Ok(())
            },
        )
    }
}
