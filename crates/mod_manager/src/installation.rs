use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::library_runtime::{InstallOptions, InstallOutcome, InstallPlan, Library};
use crate::op::Op;
use crate::package::{OWNED_LIMITS, Package, PackageIndex, installer_metadata, validate_destinations};
use crate::text::fold;
use crate::transactions::{NexusOrigin, OwnedReview};
use crate::trees::DataTree;
use rusqlite::OptionalExtension;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Applies manual edits to a destination-to-source plan: `Some(path)` relocates a destination,
/// `None` excludes it. Edits must name existing destinations (case-insensitively).
pub fn remap(
    plan: &BTreeMap<String, String>,
    changes: &BTreeMap<String, Option<String>>,
    allow_empty: bool,
    op: &Op,
) -> Result<BTreeMap<String, String>> {
    let mut base = BTreeMap::new();
    for (target, source) in plan {
        base.insert(fold(&relative_path(target, false)?), (target, source));
    }
    if base.len() != plan.len() {
        return Err(Error::invalid(
            "Installer has ambiguous case-insensitive destination paths.",
        ));
    }
    let mut edits = BTreeMap::new();
    for (target, destination) in changes {
        edits.insert(fold(&relative_path(target, false)?), destination);
    }
    if edits.len() != changes.len() || edits.keys().any(|k| !base.contains_key(k)) {
        return Err(Error::invalid(
            "Custom mapping refers to changed installer destinations. Reset mappings and review again.",
        ));
    }
    let mut result = BTreeMap::new();
    for (key, (target, source)) in base {
        op.check()?;
        let destination = match edits.get(&key) {
            Some(Some(v)) => v.as_str(),
            Some(None) => continue,
            None => target,
        };
        let destination = relative_path(destination, false)?;
        if result.insert(destination, source.clone()).is_some() {
            return Err(Error::invalid("Custom mappings collide at a destination."));
        }
    }
    if result.is_empty() && !allow_empty {
        return Err(Error::invalid(
            "Custom mapping excludes every installable file.",
        ));
    }
    validate_destinations(&result.keys().cloned().collect::<Vec<_>>())?;
    op.check()?;
    Ok(result)
}

/// A package member that can be installed: not installer metadata, not hidden or ghosted.
fn payload(name: &str, prefix: &str) -> bool {
    let logical = if !prefix.is_empty() && fold(name).starts_with(&fold(prefix)) {
        name.chars().skip(prefix.chars().count()).collect()
    } else {
        name.to_owned()
    };
    !installer_metadata(&logical)
        && !name.split('/').any(|p| {
            let p = fold(p);
            p.ends_with(".mohidden") || p.ends_with(".ghost")
        })
}

pub fn source_tree(package: &PackageIndex, op: &Op) -> Result<DataTree> {
    let mut paths = Vec::new();
    for name in package.files().into_values() {
        op.check()?;
        if payload(&name, &package.prefix) {
            paths.push(name);
        }
    }
    DataTree::new(paths, op.cancel)
}

/// Adds `destination -> package member` pairs to a plan without letting them shadow or collide.
pub fn include_sources(
    package: &PackageIndex,
    plan: &BTreeMap<String, String>,
    additions: &BTreeMap<String, String>,
    op: &Op,
) -> Result<BTreeMap<String, String>> {
    let mut result = plan.clone();
    let mut known = result.keys().map(|n| fold(n)).collect::<BTreeSet<_>>();
    let files = package.files();
    for (target, source) in additions {
        op.check()?;
        let target = relative_path(target, false)?;
        let source = relative_path(source, false)?;
        let Some(source) = files.get(&fold(&source)) else {
            return Err(Error::invalid(
                "Additional installer source is absent from the reviewed package.",
            ));
        };
        if !payload(source, &package.prefix) {
            return Err(Error::invalid(
                "Installer metadata and hidden sources cannot be added as payloads.",
            ));
        }
        if !known.insert(fold(&target)) {
            return Err(Error::invalid(
                "Additional source collides with an installer destination. Exclude or relocate that destination first.",
            ));
        }
        result.insert(target, source.clone());
    }
    if result.is_empty() {
        return Err(Error::invalid("Select at least one installable destination."));
    }
    validate_destinations(&result.keys().cloned().collect::<Vec<_>>())?;
    Ok(result)
}

/// The union of an owned mod's current files and an incoming plan as one virtual package.
/// Incoming destinations replace existing ones; everything else of the existing mod is kept.
/// Returns the package and its destination-to-member plan.
pub fn combine(
    existing: &Arc<Package>,
    incoming: &Arc<Package>,
    plan: &InstallPlan,
    op: &Op,
) -> Result<(Package, InstallPlan)> {
    validate_destinations(&plan.keys().cloned().collect::<Vec<_>>())?;
    let kept: InstallPlan = existing
        .files()
        .into_values()
        .map(|name| (name.clone(), name))
        .collect();
    let mut merged = BTreeMap::new();
    let mut members = BTreeMap::new();
    for (part, label, package, mapping) in [
        (0, "existing", existing, &kept),
        (1, "incoming", incoming, plan),
    ] {
        let sizes = package.sizes();
        for (target, source) in mapping {
            op.check()?;
            let key = format!("{label}/{source}");
            let size = *sizes.get(&fold(source)).ok_or_else(|| {
                Error::invalid(format!("Installer source is missing: {source}"))
            })?;
            merged.insert(fold(target), (target.clone(), key.clone()));
            members.insert(key, (part, source.clone(), size));
        }
    }
    let total: u128 = merged
        .values()
        .map(|(_, key)| u128::from(members[key].2))
        .sum();
    if merged.len() > OWNED_LIMITS.files || total > u128::from(OWNED_LIMITS.total_bytes) {
        return Err(Error::invalid(
            "Merged payload exceeds the owned-mod file/byte limits.",
        ));
    }
    let combined_plan: InstallPlan = merged.into_values().collect();
    validate_destinations(&combined_plan.keys().cloned().collect::<Vec<_>>())?;
    Ok((
        Package::combined([existing.clone(), incoming.clone()], members, op.cancel),
        combined_plan,
    ))
}

#[derive(Default)]
pub struct MergeOptions<'a> {
    /// Origin to record; defaults to the mod's current one.
    pub nexus: Option<NexusOrigin>,
    pub validate_before_commit: Option<&'a (dyn Fn() -> Result<()> + Sync)>,
}

/// The files a merge would leave, as `(destination, combined member)`, without touching anything.
pub fn merge_preview(
    library: &Library,
    review: &OwnedReview,
    incoming: &Arc<Package>,
    plan: &InstallPlan,
    op: &Op,
) -> Result<Vec<(String, String)>> {
    let source = library.root().join("mods").join(&review.mod_id);
    let existing = Arc::new(Package::open(&source, op.cancel, &OWNED_LIMITS, false)?);
    let (_, combined) = combine(&existing, incoming, plan, op)?;
    op.check()?;
    Ok(combined.into_iter().collect())
}

/// Replaces matching files of an owned mod with an incoming package's, keeping the rest, as one
/// recoverable reinstall.
pub fn merge(
    library: &Library,
    review: &OwnedReview,
    incoming: &Arc<Package>,
    plan: &InstallPlan,
    options: &MergeOptions<'_>,
    op: &Op,
) -> Result<InstallOutcome> {
    let expected = library.root().join("mods").join(&review.mod_id);
    library.runtime_write_guard()?;
    let row = library.db(|db| {
        Ok(db
            .conn()
            .query_row(
                "SELECT source,version,nexus_game,nexus_mod_id,nexus_file_id FROM mods WHERE id=? AND kind='owned'",
                [&review.mod_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        NexusOrigin {
                            version: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            game: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            mod_id: row.get::<_, Option<i64>>(3)?.unwrap_or_default(),
                            file_id: row.get::<_, Option<i64>>(4)?.unwrap_or_default(),
                        },
                    ))
                },
            )
            .optional()?)
    })?;
    let Some((source, stored)) = row else {
        return Err(Error::invalid("Merge requires an existing manager-owned mod."));
    };
    if std::path::absolute(&source)? != std::path::absolute(&expected)? {
        return Err(Error::invalid(
            "Merge target is outside its manager-owned mod directory.",
        ));
    }
    let existing = Arc::new(Package::open(
        std::path::Path::new(&source),
        op.cancel,
        &OWNED_LIMITS,
        false,
    )?);
    let (combined, combined_plan) = combine(&existing, incoming, plan, op)?;
    let destinations = combined_plan.keys().map(|n| fold(n)).collect::<BTreeSet<_>>();
    if existing
        .directories
        .iter()
        .any(|directory| destinations.contains(&fold(directory)))
    {
        return Err(Error::invalid(
            "Merged file conflicts with an existing directory. Review a Replace install instead.",
        ));
    }
    op.check()?;
    library.reinstall(
        review,
        &combined,
        &combined_plan,
        &InstallOptions {
            enabled: true,
            nexus: Some(options.nexus.clone().unwrap_or(stored)),
            restore_directories: existing.directories.iter().cloned().collect(),
            validate_before_commit: options.validate_before_commit,
        },
        op,
    )
}
