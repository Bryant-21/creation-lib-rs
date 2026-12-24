//! Make each clip generator share a name with the animation it plays.
//!
//! FO4 AnimationOffsets keys on name identity: every shipped section-1 row has
//! `clip_name == basename(anim_path)`. The runtime (`0x1313BE0`) finds the clip by generator name,
//! then probes a per-subgraph table keyed by clip name with the record's animation basename,
//! comparing interned pointers; the two coincide only under the invariant.
//!
//! FO76 creature graphs break it: RadHog drives `TuskSwipe_Front.hkx` from a generator called
//! `AttackMelee_TuskSwipe_Front`. In FO4 the animation probe misses, the entry is dropped from the
//! actor's attack array, `attackTime` stays 0.0, and combat's weighting filter rejects every
//! candidate, so the creature charges but never swings.
//!
//! This pass copies the animation to a sibling named after the generator and repoints
//! `hkbClipGenerator::animationName` at the copy, so the emitter's identity guard keeps the clip.
//! Copy, not rename: one animation may back several generators (RadHog drives `ChargeStrike.hkx`
//! from both `AttackMelee01` and `ChargeStrike`). Every aliased generator is covered, not only
//! combat ones, because the weapon builder emits all generators of the shared
//! `Weapon`/`Melee`/`MTBehavior` cores into section 1. The section-2 turn scan is unaffected
//! because the original file stays in place.
//!
//! # FixupReport mapping
//! `records_changed` = number of clip generators realigned.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use havok_native::hkx::read_packfile;
use havok_native::hkx::types::HkxValue;
use rayon::prelude::*;

use super::behavior_index::{clip_leaf, core_project_dir, resolve_leaf};
use super::emit::{AnimTextDataInputs, SubgraphInput};

struct Aliased {
    generator: String,
    /// Full FO4 path of the animation, e.g. `Actors\RadHog\Animations\TuskSwipe_Front.hkx`.
    source_rel: String,
}

/// Runs before AnimTextData generation so the emitter observes the repaired graphs.
pub fn align_clip_generator_names(
    inputs: &AnimTextDataInputs,
    src_meshes_root: &Path,
) -> Result<u32, String> {
    let _memos = super::hkx_cache::GenerationMemos::begin();
    align_with_current_behaviors(inputs, src_meshes_root)
}

pub(super) fn align_with_current_behaviors(
    inputs: &AnimTextDataInputs,
    src_meshes_root: &Path,
) -> Result<u32, String> {
    let mut realigned = 0u32;
    let mut seen_core: BTreeSet<String> = BTreeSet::new();
    let cores: Vec<(&SubgraphInput, PathBuf)> = inputs
        .subgraphs
        .iter()
        .filter(|subgraph| seen_core.insert(subgraph.core_behavior.to_ascii_lowercase()))
        .map(|subgraph| (subgraph, src_meshes_root.join(subgraph.core_behavior.replace('\\', "/"))))
        .collect();
    // Survey in parallel against the tree as it stands. Applying a core only writes that core and
    // creates `<generator>.hkx` copies, so a later survey can differ only if it probed a file with
    // one of those names; such a core is surveyed again in order.
    let started = Instant::now();
    let surveys: Vec<Survey> = cores
        .par_iter()
        .map(|(subgraph, core_file)| collect_aliased(core_file, subgraph, src_meshes_root))
        .collect();
    let survey_seconds = started.elapsed().as_secs_f64();
    let (mut resurveyed, mut resurvey, mut apply) = (0, Duration::ZERO, Duration::ZERO);
    let mut created: HashSet<String> = HashSet::new();
    for ((subgraph, core_file), survey) in cores.iter().zip(surveys) {
        if !source_vfs::is_file(&core_file) {
            continue;
        }
        let survey = if survey.probed.iter().any(|name| created.contains(name)) {
            let step = Instant::now();
            let survey = collect_aliased(core_file, subgraph, src_meshes_root);
            resurveyed += 1;
            resurvey += step.elapsed();
            survey
        } else {
            survey
        };
        let step = Instant::now();
        realigned += align_one_core(core_file, src_meshes_root, survey.aliased, &mut created)?;
        apply += step.elapsed();
    }
    eprintln!(
        "[animtext_align_timing] total={:.3}s survey={survey_seconds:.3}s cores={} resurvey={:.3}s resurveyed={resurveyed} apply={:.3}s realigned={realigned}",
        started.elapsed().as_secs_f64(),
        cores.len(),
        resurvey.as_secs_f64(),
        apply.as_secs_f64()
    );
    if realigned > 0 {
        super::hkx_cache::clear_derived();
    }
    Ok(realigned)
}

fn align_one_core(
    core_file: &Path,
    src_meshes_root: &Path,
    aliased: Vec<Aliased>,
    created: &mut HashSet<String>,
) -> Result<u32, String> {
    if aliased.is_empty() {
        return Ok(0);
    }

    // Copy first: a graph repointed at an animation that failed to materialize is worse than leaving
    // the clip aliased, so only generators whose copy exists get rewritten.
    let mut landed: BTreeSet<String> = BTreeSet::new();
    for clip in &aliased {
        if copy_animation_beside(src_meshes_root, &clip.source_rel, &clip.generator, created)? {
            landed.insert(clip.generator.to_ascii_lowercase());
        }
    }
    if landed.is_empty() {
        return Ok(0);
    }

    let rewrite = rewrite_animation_names(core_file, &landed)?;
    if let Some(project) = core_project_dir(src_meshes_root, core_file) {
        let characters = src_meshes_root.join(project.replace('\\', "/")).join("Characters");
        sync_character_asset_names(&characters, &rewrite)?;
    }
    Ok(rewrite.renames.len() as u32)
}

/// `hkbClipGenerator::isValid` needs the generator's `animationName` in the character's
/// `animationBundleNameData[0].assetNames` (conv_rigs and `inject_animation_names` fill it before
/// this pass). A name this pass moved off, and that no generator still plays, is replaced in place
/// by its new name; any new name still missing is appended. An empty list is left alone:
/// FO4-style characters load clips on demand and own no list.
fn sync_character_asset_names(characters_dir: &Path, rewrite: &Rewrite) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(characters_dir) else {
        return Ok(());
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("hkx"))
        {
            continue;
        }
        let Ok(data) = source_vfs::read(&path) else {
            continue;
        };
        let Ok(mut hkx) = read_packfile(&data) else {
            continue;
        };
        let mut changed = false;
        for obj in hkx.objects_mut() {
            if obj.class_name != "hkbCharacterStringData" {
                continue;
            }
            let Some(HkxValue::Array(bundles)) = obj
                .members
                .iter_mut()
                .find(|m| m.name == "animationBundleNameData")
                .map(|m| &mut m.value)
            else {
                continue;
            };
            let Some(HkxValue::Object(bundle)) = bundles.first_mut() else {
                continue;
            };
            let Some(HkxValue::Array(assets)) = bundle
                .iter_mut()
                .find(|m| m.name == "assetNames")
                .map(|m| &mut m.value)
            else {
                continue;
            };
            if assets.is_empty() {
                continue;
            }
            let names: Vec<String> = assets
                .iter()
                .map(|asset| match asset {
                    HkxValue::String { value, .. } => value.clone(),
                    _ => String::new(),
                })
                .collect();
            let synced = synced_asset_names(&names, rewrite);
            if synced != names {
                *assets = synced
                    .into_iter()
                    .map(|value| HkxValue::String { value, is_null: false })
                    .collect();
                changed = true;
            }
        }
        if changed {
            let written = std::fs::write(&path, hkx.save());
            super::hkx_cache::invalidate_behavior(&path);
            written.map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn synced_asset_names(names: &[String], rewrite: &Rewrite) -> Vec<String> {
    // Leaf comparison: conv_rigs has emitted both bare and `Animations\`-prefixed names.
    let leaf = |name: &str| {
        name.rsplit(['\\', '/'])
            .next()
            .unwrap_or(name)
            .to_ascii_lowercase()
    };
    let played: HashSet<String> = rewrite.played.iter().map(|name| leaf(name)).collect();
    let mut renamed = HashMap::with_capacity(rewrite.renames.len());
    for (old, new) in &rewrite.renames {
        renamed.entry(leaf(old)).or_insert(new);
    }
    let mut seen = HashSet::with_capacity(names.len());

    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let key = leaf(name);
        let kept = match renamed.get(&key) {
            Some(new) if !played.contains(&key) => new.as_str(),
            _ => name.as_str(),
        };
        if seen.insert(kept.replace('/', "\\").to_ascii_lowercase()) {
            out.push(kept.to_owned());
        }
    }
    for (_, new) in &rewrite.renames {
        if seen.insert(new.replace('/', "\\").to_ascii_lowercase()) {
            out.push(new.clone());
        }
    }
    out
}

struct Rewrite {
    /// `(old animationName, new animationName)` per realigned generator.
    renames: Vec<(String, String)>,
    played: Vec<String>,
}

#[derive(Default)]
struct Survey {
    aliased: Vec<Aliased>,
    /// Lowercase file stems whose existence decided this survey.
    probed: Vec<String>,
}

fn collect_aliased(
    core_file: &Path,
    subgraph: &SubgraphInput,
    src_meshes_root: &Path,
) -> Survey {
    let mut survey = Survey::default();
    if let Some(stem) = core_file.file_stem() {
        survey.probed.push(stem.to_string_lossy().to_ascii_lowercase());
    }
    let Some(hkx) = super::hkx_cache::behavior_packfile(core_file) else {
        return survey;
    };
    let core_project = core_project_dir(src_meshes_root, core_file);

    for obj in hkx.objects() {
        if obj.class_name != "hkbClipGenerator" {
            continue;
        }
        let (Some(name), Some(animation)) = (
            string_member(obj.members.as_slice(), "name"),
            string_member(obj.members.as_slice(), "animationName"),
        ) else {
            continue;
        };
        if animation.is_empty() {
            continue;
        }
        let leaf = clip_leaf(&animation);
        let base = leaf.rsplit(['\\', '/']).next().unwrap_or(&leaf);
        if base.eq_ignore_ascii_case(&name) {
            continue;
        }
        if base.eq_ignore_ascii_case("idle") {
            continue; // dynamic placeholder: its animation is injected at runtime
        }
        survey.probed.push(base.to_ascii_lowercase());
        let source_rel = resolve_leaf(
            src_meshes_root,
            &subgraph.sapt_chain,
            &leaf,
            core_project.as_deref(),
        );
        if !source_vfs::is_file(&src_meshes_root
            .join(source_rel.replace('\\', "/")))
        {
            continue; // unresolvable on disk
        }
        survey.aliased.push(Aliased {
            generator: name,
            source_rel,
        });
    }
    survey
}

/// Copies `source_rel` to a sibling named `generator`. Returns whether the target now holds this
/// animation, i.e. whether the caller may repoint the generator at it.
fn copy_animation_beside(
    src_meshes_root: &Path,
    source_rel: &str,
    generator: &str,
    created: &mut HashSet<String>,
) -> Result<bool, String> {
    let source = src_meshes_root.join(source_rel.replace('\\', "/"));
    let Some(dir) = source.parent() else {
        return Ok(false);
    };
    let target: PathBuf = dir.join(format!("{generator}.hkx"));
    if source_vfs::is_file(&target) {
        // An existing target counts as aligned only if it holds the same animation. Otherwise repointing
        // would swap the generator's motion (5 generators named `Idle` play `posea_idle1` beside an
        // unrelated `Idle.hkx`); a dropped row is the lesser harm.
        let same = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0)
            == std::fs::metadata(&source)
                .map(|m| m.len())
                .unwrap_or(u64::MAX)
            && source_vfs::read(&target).ok() == source_vfs::read(&source).ok();
        return Ok(same);
    }
    let copied = source_vfs::copy(&source, &target);
    super::hkx_cache::invalidate_behavior(&target);
    copied.map_err(|error| {
        format!(
            "failed to align attack clip {} to {}: {error}",
            source.display(),
            target.display()
        )
    })?;
    created.insert(generator.to_ascii_lowercase());
    Ok(true)
}

/// Points each named generator's `animationName` at its own copy, keeping the directory prefix and
/// extension spelling already in the graph.
fn rewrite_animation_names(
    core_file: &Path,
    generators: &BTreeSet<String>,
) -> Result<Rewrite, String> {
    let mut hkx = match super::hkx_cache::cached_behavior(core_file) {
        Some(parsed) => (*parsed).clone(),
        None => {
            let data = source_vfs::read(core_file).map_err(|e| format!("{}: {e}", core_file.display()))?;
            read_packfile(&data).map_err(|e| format!("{}: {e}", core_file.display()))?
        }
    };

    let mut rewrite = Rewrite {
        renames: Vec::new(),
        played: Vec::new(),
    };
    for obj in hkx.objects_mut() {
        if obj.class_name != "hkbClipGenerator" {
            continue;
        }
        let Some(name) = string_member(obj.members.as_slice(), "name") else {
            continue;
        };
        let realign = generators.contains(&name.to_ascii_lowercase());
        for member in &mut obj.members {
            if member.name != "animationName" {
                continue;
            }
            if let HkxValue::String { value, .. } = &mut member.value {
                if realign {
                    let replaced = rename_leaf(value, &name);
                    if replaced != *value {
                        let old = std::mem::replace(value, replaced);
                        rewrite.renames.push((old, value.clone()));
                    }
                }
                if !value.is_empty() {
                    rewrite.played.push(value.clone());
                }
            }
        }
    }

    if !rewrite.renames.is_empty() {
        super::hkx_cache::write_behavior(core_file, hkx.save())?;
    }
    Ok(rewrite)
}

/// `Animations\TuskSwipe_Front.hkt` + `AttackMelee_TuskSwipe_Front`
/// -> `Animations\AttackMelee_TuskSwipe_Front.hkt`.
fn rename_leaf(animation_name: &str, generator: &str) -> String {
    let norm = animation_name.replace('/', "\\");
    let (dir, file) = match norm.rfind('\\') {
        Some(slash) => (&norm[..=slash], &norm[slash + 1..]),
        None => ("", norm.as_str()),
    };
    let ext = file.rfind('.').map(|dot| &file[dot..]).unwrap_or("");
    format!("{dir}{generator}{ext}")
}

fn string_member(members: &[havok_native::hkx::HkxMember], name: &str) -> Option<String> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::String { value, .. } => Some(value.clone()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synced_names_preserve_first_leaf_match_played_aliases_and_append_order() {
        let names = ["Animations/Walk.hkx", r"SHARED\WALK.HKX", "Old/Attack.hkx",
            r"Other\IDLE.hkx", "unique.hkx", "UNIQUE.HKX", "Ä.hkx", "ä.hkx", "", "folder/"]
            .map(str::to_owned);
        let rewrite = Rewrite {
            renames: [
                ("first/walk.HKX", "Animations/Run.hkx"),
                (r"second\walk.hkx", "Animations/Sprint.hkx"),
                ("attack.hkx", "Animations/Strike.hkx"),
                ("idle.hkx", "Animations/IdleNew.hkx"),
                ("missing.hkx", r"animations\RUN.HKX"),
                ("empty/", "EMPTY.hkx"),
            ].map(|(old, new)| (old.to_owned(), new.to_owned())).into(),
            played: vec!["other/ATTACK.HKX".into()],
        };
        assert_eq!(synced_asset_names(&names, &rewrite), [
            "Animations/Run.hkx", "Old/Attack.hkx", "Animations/IdleNew.hkx", "unique.hkx",
            "Ä.hkx", "ä.hkx", "EMPTY.hkx", "Animations/Sprint.hkx", "Animations/Strike.hkx",
        ]);
    }

    /// conv_rigs lists the clips' original paths in the character; after alignment every generator's
    /// animationName must be listed there or `hkbClipGenerator::isValid` fails and the creature
    /// T-poses. A moved-off name no generator plays is replaced, not kept.
    #[test]
    fn realigned_generators_are_listed_in_the_character_asset_names() {
        let packfile = |objects: &str| {
            havok_native::api::havok_xml_to_hkx(&format!(
                "<?xml version=\"1.0\" encoding=\"ascii\"?>\n<hkpackfile classversion=\"11\" contentsversion=\"hk_2014.1.0-r1\" toplevelobject=\"#0090\">\n<hksection name=\"__data__\">\n\
<hkobject name=\"#0090\" class=\"hkRootLevelContainer\" signature=\"0x2772c11e\"><hkparam name=\"namedVariants\" numelements=\"0\"/></hkobject>\n{objects}</hksection>\n</hkpackfile>\n"
            ))
            .unwrap()
        };
        let generator = |id: &str, name: &str, animation: &str| {
            format!("<hkobject name=\"{id}\" class=\"hkbClipGenerator\" signature=\"0xd4cc9f6\"><hkparam name=\"variableBindingSet\">null</hkparam><hkparam name=\"userData\">0</hkparam><hkparam name=\"name\">{name}</hkparam><hkparam name=\"animationBundleName\"/><hkparam name=\"animationName\">{animation}</hkparam><hkparam name=\"triggers\">null</hkparam><hkparam name=\"userPartitionMask\">0</hkparam><hkparam name=\"cropStartAmountLocalTime\">0.0</hkparam><hkparam name=\"cropEndAmountLocalTime\">0.0</hkparam><hkparam name=\"startTime\">0.0</hkparam><hkparam name=\"playbackSpeed\">1.0</hkparam><hkparam name=\"enforcedDuration\">0.0</hkparam><hkparam name=\"userControlledTimeFraction\">0.0</hkparam><hkparam name=\"animationBindingIndex\">-1</hkparam><hkparam name=\"mode\">MODE_LOOPING</hkparam><hkparam name=\"flags\">0</hkparam></hkobject>\n")
        };
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("Actors/Troll");
        for sub in ["Behaviors", "Animations", "Characters"] {
            std::fs::create_dir_all(project.join(sub)).unwrap();
        }
        std::fs::write(project.join("Animations/clip_idle_hkx.hkx"), b"idle").unwrap();
        std::fs::write(project.join("Animations/clip_attack_hkx.hkx"), b"attack").unwrap();
        std::fs::write(project.join("Animations/Walk.hkx"), b"walk").unwrap();
        // An unrelated Taunt.hkx blocks Taunt's realignment, so it keeps playing the old clip.
        std::fs::write(project.join("Animations/Taunt.hkx"), b"other").unwrap();
        let core = project.join("Behaviors/SkyrimCoreBehavior.hkx");
        std::fs::write(
            &core,
            packfile(&format!(
                "{}{}{}{}",
                generator("#0100", "Idle1", r"Animations\clip_idle_hkx.hkx"),
                generator("#0101", "MeleeAttack1", r"Animations\clip_attack_hkx.hkx"),
                generator("#0102", "Walk", r"Animations\Walk.hkx"),
                generator("#0103", "Taunt", r"Animations\clip_attack_hkx.hkx"),
            )),
        )
        .unwrap();
        let character = project.join("Characters/SkyrimCharacter.hkx");
        std::fs::write(
            &character,
            packfile(
                "<hkobject name=\"#0091\" class=\"hkbCharacterStringData\" signature=\"0xb9d8a52\"><hkparam name=\"skinNames\" numelements=\"0\"/><hkparam name=\"boneAttachmentNames\" numelements=\"0\"/>\
<hkparam name=\"animationBundleNameData\" numelements=\"1\"><hkobject><hkparam name=\"bundleName\"/><hkparam name=\"assetNames\" numelements=\"3\"><hkcstring>clip_idle_hkx.hkx</hkcstring><hkcstring>Animations\\clip_attack_hkx.hkx</hkcstring><hkcstring>Animations\\Walk.hkx</hkcstring></hkparam></hkobject></hkparam>\
<hkparam name=\"animationBundleFilenameData\" numelements=\"0\"/><hkparam name=\"characterPropertyNames\" numelements=\"0\"/><hkparam name=\"retargetingSkeletonMapperFilenames\" numelements=\"0\"/><hkparam name=\"lodNames\" numelements=\"0\"/><hkparam name=\"mirroredSyncPointSubstringsA\" numelements=\"0\"/><hkparam name=\"mirroredSyncPointSubstringsB\" numelements=\"0\"/>\
<hkparam name=\"name\">TrollCharacter</hkparam><hkparam name=\"rigName\">CharacterAssets\\Skeleton.hkx</hkparam><hkparam name=\"ragdollName\"/><hkparam name=\"behaviorFilename\">Behaviors\\SkyrimRootBehavior.hkx</hkparam><hkparam name=\"luaScriptOnCharacterActivated\"/><hkparam name=\"luaScriptOnCharacterDeactivated\"/><hkparam name=\"luaFiles\" numelements=\"0\"/></hkobject>\n",
            ),
        )
        .unwrap();
        let inputs = AnimTextDataInputs {
            subgraphs: vec![SubgraphInput {
                core_behavior: r"Actors\Troll\Behaviors\SkyrimCoreBehavior.hkx".to_string(),
                sapt_chain: vec![r"Actors\Troll".to_string()],
                race_dir: None,
            }],
            ..Default::default()
        };

        let unaligned = std::fs::read(&core).unwrap();
        assert_eq!(align_with_current_behaviors(&inputs, dir.path()).unwrap(), 2);

        let core_hkx = read_packfile(&source_vfs::read(&core).unwrap()).unwrap();
        let cached = super::super::hkx_cache::behavior_packfile(&core).unwrap();
        assert_eq!(cached.objects(), core_hkx.objects());
        assert_eq!(cached.source_bytes(), core_hkx.source_bytes());
        assert_eq!(cached.array_sources(), core_hkx.array_sources());
        assert!(!cached.is_dirty());
        assert_eq!(align_with_current_behaviors(&inputs, dir.path()).unwrap(), 0);
        std::fs::write(&core, unaligned).unwrap();
        assert_eq!(align_clip_generator_names(&inputs, dir.path()).unwrap(), 2);
        assert_eq!(std::fs::read(&core).unwrap(), core_hkx.source_bytes());
        let animations: Vec<String> = core_hkx
            .objects()
            .iter()
            .filter(|obj| obj.class_name == "hkbClipGenerator")
            .filter_map(|obj| string_member(&obj.members, "animationName"))
            .collect();
        assert_eq!(
            animations,
            [
                r"Animations\Idle1.hkx",
                r"Animations\MeleeAttack1.hkx",
                r"Animations\Walk.hkx",
                r"Animations\clip_attack_hkx.hkx",
            ]
        );
        let character_hkx = read_packfile(&source_vfs::read(&character).unwrap()).unwrap();
        let string_data = character_hkx
            .objects()
            .iter()
            .find(|obj| obj.class_name == "hkbCharacterStringData")
            .unwrap();
        let Some(HkxValue::Array(bundles)) = string_data
            .members
            .iter()
            .find(|m| m.name == "animationBundleNameData")
            .map(|m| &m.value)
        else {
            panic!("no animationBundleNameData");
        };
        let Some(HkxValue::Object(bundle)) = bundles.first() else {
            panic!("no bundle");
        };
        let Some(HkxValue::Array(assets)) =
            bundle.iter().find(|m| m.name == "assetNames").map(|m| &m.value)
        else {
            panic!("no assetNames");
        };
        let asset_names: Vec<&str> = assets
            .iter()
            .filter_map(|asset| match asset {
                HkxValue::String { value, .. } => Some(value.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            asset_names,
            [
                r"Animations\Idle1.hkx",
                r"Animations\clip_attack_hkx.hkx",
                r"Animations\Walk.hkx",
                r"Animations\MeleeAttack1.hkx",
            ]
        );
        assert!(animations.iter().all(|animation| asset_names.contains(&animation.as_str())));
    }

    #[test]
    fn copy_animation_beside_only_aligns_matching_or_absent_targets() {
        let cases: [(&str, &[u8], &str, Option<&[u8]>, bool); 4] = [
            ("TuskSwipe_Front", b"source", "AttackMelee_TuskSwipe_Front", None, true),
            (
                "TuskSwipe_Front",
                b"source",
                "AttackMelee_TuskSwipe_Front",
                Some(b"source"),
                true,
            ),
            (
                "posea_idle1",
                b"the generator's real animation",
                "Idle",
                Some(b"a completely different animation"),
                false,
            ),
            ("walkfwd", b"AAAA", "WalkForward", Some(b"BBBB"), false),
        ];
        for (source, source_bytes, target, existing, aligned) in cases {
            let dir = tempfile::tempdir().unwrap();
            let anims = dir.path().join("Actors/X/Animations");
            std::fs::create_dir_all(&anims).unwrap();
            std::fs::write(anims.join(format!("{source}.hkx")), source_bytes).unwrap();
            let target_path = anims.join(format!("{target}.hkx"));
            if let Some(bytes) = existing {
                std::fs::write(&target_path, bytes).unwrap();
            }

            let mut created = HashSet::new();
            let made = copy_animation_beside(
                dir.path(),
                &format!(r"Actors\X\Animations\{source}.hkx"),
                target,
                &mut created,
            )
            .unwrap();

            assert_eq!(made, aligned, "{source} -> {target}");
            assert_eq!(created.contains(&target.to_ascii_lowercase()), existing.is_none());
            let expected = if aligned { source_bytes } else { existing.unwrap() };
            assert_eq!(source_vfs::read(&target_path).unwrap(), expected);
        }
    }
}
