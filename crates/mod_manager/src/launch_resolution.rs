use crate::error::{Error, Result};
use crate::executables::{
    Executable, definition, game_binary, launch_local_path, require_x64_tool,
    resolve as resolve_path,
};
use crate::f4se_setup;
use crate::instances::validate_root;
use crate::library_runtime::Library;
use crate::op::Op;
use crate::pe_metadata::pe_machine;
use crate::reference_sources::within;
use crate::target_review::{self, TargetRequest, same_path};
use crate::target_settings::{Target, targets};
use crate::text::fold;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub target_id: String,
    pub game_root: String,
    pub executable: Executable,
}

fn same(first: &str, second: &Path) -> Result<bool> {
    Ok(same_path(&resolve_path(Path::new(first))?, &resolve_path(second)?))
}

fn resolution(
    executable: &Executable,
    target: &Target,
    game: &str,
    working: bool,
) -> Resolution {
    let mut executable = executable.clone();
    // A tool keeps its own definition; only the game itself takes the target's launcher identity.
    let tool = !game_binary(Path::new(&executable.binary));
    if !tool {
        executable.id = target.executable().id;
    }
    if working && !tool && executable.working_directory.is_empty() {
        executable.working_directory = target.working_directory.clone();
    }
    Resolution {
        target_id: target.id.clone(),
        game_root: game.into(),
        executable,
    }
}

/// The target for `executable`: its explicit association, a managed target whose staged loader
/// it is, or an unmanaged target of the loader's own installation (created when none exists).
/// A tool (any other executable) runs against the selected target, else an unmanaged target of
/// `instance_game` (the instance's MO2 `gamepath`).
pub fn resolve(
    library: &Library,
    executable: &Executable,
    selected_target: &str,
    instance_game: &str,
    op: &Op,
) -> Result<Resolution> {
    op.check()?;
    let executable = definition(executable.clone())?;
    let binary = launch_local_path(&executable.binary, "Executable", false)?;
    let all = library.db(|db| targets(db.conn()))?;
    if !game_binary(&binary) {
        require_x64_tool(&binary)?;
        if let Some(target) = all.iter().find(|target| target.id == selected_target) {
            return Ok(resolution(&executable, target, &target.game_root, false));
        }
        if instance_game.trim().is_empty() {
            return Err(Error::invalid(
                "Tools run against the instance's game folder; set the instance game path or select a launch target first.",
            ));
        }
        return unmanaged(library, &executable, &all, Path::new(instance_game), None, selected_target, op);
    }
    let mut associated = all
        .iter()
        .find(|target| target.executable().id == executable.id);
    if associated.is_none() {
        for target in &all {
            if target.managed() && same(&target.binary, &binary)? {
                associated = Some(target);
                break;
            }
        }
    }
    if let Some(target) = associated
        && target.managed()
    {
        if !same(&target.binary, &binary)? {
            return Err(Error::invalid(
                "The staged loader differs from its explicit launch target association.",
            ));
        }
        validate_root("fo4", Path::new(&target.game_root), library.root())?;
        return Ok(resolution(&executable, target, &target.game_root, true));
    }
    if within(&resolve_path(&binary)?, &resolve_path(library.root())?) {
        return Err(Error::invalid(
            "A manager-staged loader requires its registered target association; choose that target.",
        ));
    }
    unmanaged(
        library,
        &executable,
        &all,
        binary.parent().unwrap_or(Path::new("")),
        Some(&binary),
        selected_target,
        op,
    )
}

/// An unmanaged target of `game_source`, created when none exists. `loader` is the game
/// executable being launched; a tool passes `None` and a new target gets the default launcher.
fn unmanaged(
    library: &Library,
    executable: &Executable,
    all: &[Target],
    game_source: &Path,
    loader: Option<&Path>,
    selected_target: &str,
    op: &Op,
) -> Result<Resolution> {
    let (_, game) = validate_root("fo4", game_source, library.root())?;
    let fallout = game.join("Fallout4.exe");
    for path in loader.into_iter().chain([fallout.as_path()]) {
        if pe_machine(path)? != 0x8664 {
            return Err(Error::invalid(
                "The selected loader's installation must contain x64 Fallout4.exe and Data.",
            ));
        }
    }
    let candidates: Vec<_> = all
        .iter()
        .filter(|target| !target.managed() && same(&target.game_root, &game).unwrap_or(false))
        .collect();
    let chosen = candidates
        .iter()
        .find(|target| target.id == selected_target)
        .or(candidates.first())
        .map(|target| (*target).clone());
    let target = match chosen {
        Some(target) => target,
        None => {
            let stem: String = format!(
                "Fallout 4 — {}",
                game.file_name().unwrap_or_default().to_string_lossy()
            )
            .chars()
            .take(180)
            .collect();
            let names: BTreeSet<_> = all.iter().map(|target| fold(&target.name)).collect();
            let mut name = stem.clone();
            let mut suffix = 2;
            while names.contains(&fold(&name)) {
                name = format!("{stem} ({suffix})");
                suffix += 1;
            }
            let game_text = game.to_string_lossy().into_owned();
            let plan = target_review::review(
                library,
                &TargetRequest {
                    name,
                    game_root: game_text.clone(),
                    binary: loader
                        .map(|path| path.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    working_directory: game_text,
                    ..Default::default()
                },
                op,
            )?;
            let f4se = loader.is_some_and(|path| {
                fold(&path.file_name().unwrap_or_default().to_string_lossy()) == "f4se_loader.exe"
            });
            if f4se {
                f4se_setup::validate_launch(&plan.target, op, None)?;
            }
            target_review::apply(library, &plan, op)?;
            plan.target
        }
    };
    op.check()?;
    Ok(resolution(
        executable,
        &target,
        &game.to_string_lossy(),
        false,
    ))
}
