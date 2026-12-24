//! Owned additive updates over a referenced mod: the referenced provider is never copied or
//! mutated, the owned patch sits right above it and follows its enabled state.

use crate::encoding;
use crate::error::{Error, Result};
use crate::library::{self, ModRow};
use crate::library_runtime::{InstallOutcome, InstallPlan};
use crate::op::Op;
use crate::package::{OWNED_LIMITS, Package};
use crate::plugin_inventory::Scope;
use crate::transactions::{NexusOrigin, OwnedInstall};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub library_id: String,
    pub profile_id: String,
    pub target_id: String,
    pub base_id: String,
    pub name: String,
    pub source: String,
    pub token: String,
}

pub struct OverlayInstall<'a> {
    pub nexus: Option<NexusOrigin>,
    pub enabled: bool,
    /// Extra check run inside the install transaction, after the review is re-validated.
    pub validation: Option<&'a (dyn Fn() -> Result<()> + Sync)>,
}

/// The stored overlay associations (`overlay_id`, `profile_id`, `target_id`, `base_id`, `source`).
pub fn records(connection: &Connection) -> Result<Vec<Value>> {
    library::overlays(connection)
}

/// `rows` with each overlay following its referenced mod, but only in the profile and target
/// it was installed for.
pub fn effective(
    rows: &[ModRow],
    connection: &Connection,
    profile: &str,
    target: &str,
) -> Result<Vec<ModRow>> {
    let values = rows
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::invalid(format!("Invalid mod rows: {e}")))?;
    let enabled = library::effective(&values, &records(connection)?, profile, target);
    Ok(rows
        .iter()
        .zip(enabled)
        .map(|(row, enabled)| ModRow {
            enabled,
            ..row.clone()
        })
        .collect())
}

const UNAVAILABLE: &str = "An additive update requires an available referenced mod in this profile.";

/// Pins the referenced mod, its place and enabled state in the profile, and its current files.
pub fn capture(scope: &Scope, profile: &str, base_id: &str, op: &Op) -> Result<Review> {
    let snapshot = scope.snapshot(profile, false)?;
    let row = snapshot
        .rows
        .into_iter()
        .find(|row| row.id == base_id)
        .ok_or_else(|| Error::invalid(UNAVAILABLE))?;
    if !matches!(row.kind.as_str(), "external" | "reference") || row.source.is_empty() {
        return Err(Error::invalid(UNAVAILABLE));
    }
    op.check()?;
    let package = Package::open(
        std::path::Path::new(&row.source),
        op.cancel,
        &OWNED_LIMITS,
        false,
    )?;
    let signatures = package
        .signatures()
        .into_iter()
        .map(|(key, (size, modified))| json!([key, [size, modified as i64]]))
        .collect::<Vec<_>>();
    let token = encoding::digest(
        &json!([row.id, row.source, row.priority, row.enabled, signatures]),
        true,
        false,
    );
    Ok(Review {
        library_id: scope.view().library_id().to_owned(),
        profile_id: profile.to_owned(),
        target_id: scope.target_id(),
        base_id: row.id,
        name: row.name,
        source: row.source,
        token,
    })
}

pub fn validate(scope: &Scope, profile: &str, review: &Review, op: &Op) -> Result<()> {
    if capture(scope, profile, &review.base_id, op)? != *review {
        return Err(Error::invalid(
            "Referenced update provider or profile changed. Reopen and review the additive update.",
        ));
    }
    Ok(())
}

fn attach(
    review: &Review,
    transaction: &rusqlite::Transaction<'_>,
    mod_id: &str,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO reference_overlays VALUES (?,?,?,?,?)",
        params![
            mod_id,
            review.profile_id,
            review.target_id,
            review.base_id,
            review.source
        ],
    )?;
    let notes = format!(
        "Additive update above {}. Keeps unmatched source files. Follows the reference's enabled state only in the profile and target used for installation. Review this patch's priority after reorganizing mods.",
        review.name
    );
    transaction.execute("UPDATE mods SET notes=? WHERE id=?", params![notes, mod_id])?;
    let mut order = transaction
        .prepare(
            "SELECT mod_id FROM entries WHERE profile_id=? AND mod_id!=? ORDER BY priority,mod_id",
        )?
        .query_map(params![review.profile_id, mod_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let position = order
        .iter()
        .position(|id| *id == review.base_id)
        .ok_or_else(|| {
            Error::invalid("Referenced update provider was removed before publication.")
        })?;
    order.insert(position + 1, mod_id.to_owned());
    for (index, id) in order.iter().enumerate() {
        transaction.execute(
            "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
            params![index as i64, review.profile_id, id],
        )?;
    }
    Ok(())
}

/// Installs `package` as an owned mod placed above the referenced mod, re-validating the review
/// inside the install transaction.
pub fn install(
    scope: &Scope,
    review: &Review,
    package: &Package,
    plan: &InstallPlan,
    name: &str,
    options: &OverlayInstall<'_>,
    op: &Op,
) -> Result<InstallOutcome> {
    scope.library.runtime_write_guard()?;
    let targeted = scope.target.as_ref().map(|state| scope.library.target_scope(state));
    let library = targeted.as_ref().unwrap_or(scope.library);
    let before_commit = || -> Result<()> {
        validate(scope, &review.profile_id, review, op)?;
        if let Some(extra) = options.validation {
            extra()?;
        }
        Ok(())
    };
    let own = review.clone();
    let record = move |transaction: &rusqlite::Transaction<'_>, mod_id: &str| {
        attach(&own, transaction, mod_id)
    };
    let mut owned = OwnedInstall::new(name, &review.profile_id);
    owned.enabled = options.enabled;
    owned.nexus = options.nexus.clone();
    owned.validate_before_commit = Some(&before_commit);
    owned.attach_metadata = Some(&record);
    library.owned().install(Some(package), plan, &owned, op)
}

impl Default for OverlayInstall<'_> {
    fn default() -> Self {
        Self {
            nexus: None,
            enabled: true,
            validation: None,
        }
    }
}
