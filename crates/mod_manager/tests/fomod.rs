mod common;
mod library_support;
mod fomod_support;

use common::{FOMOD_XML, make_package};
use mod_manager::error::Error;
use mod_manager::fomod::{Choices, Environment, Fomod, Tree, matches, missing};
use mod_manager::op::{CancelToken, Op};
use std::collections::BTreeMap;
use fomod_support::*;

fn tree_matches(xml: &str, environment: &Environment, flags: &[(&str, &str)]) -> Result<bool, Error> {
    let tree = Tree::parse(xml).unwrap();
    let flags = map(flags);
    matches(&tree, Some(tree.root()), environment, &flags)
}

fn files(environment: &[(&str, &str)]) -> Environment {
    Environment::new(environment.iter().copied()).unwrap()
}

#[test]
fn all_group_cardinalities() {
    let cases: [(&str, &[&str], bool); 10] = [
        ("SelectAny", &[], true),
        ("SelectAny", &["0:0:0", "0:0:1"], true),
        ("SelectAll", &[], true),
        ("SelectExactlyOne", &[], false),
        ("SelectExactlyOne", &["0:0:0"], true),
        ("SelectExactlyOne", &["0:0:0", "0:0:1"], false),
        ("SelectAtMostOne", &[], true),
        ("SelectAtMostOne", &["0:0:0", "0:0:1"], false),
        ("SelectAtLeastOne", &[], false),
        ("SelectAtLeastOne", &["0:0:0", "0:0:1"], true),
    ];
    for (group, selection, valid) in cases {
        let engine = fomod(group_xml(group, &OPTIONAL_PAIR));
        let evaluated = evaluate(&engine, &choices(&[("0:0", selection)]), &Environment::default());
        assert_eq!(evaluated.errors.is_empty(), valid, "{group} {selection:?}");
        if group == "SelectAll" {
            assert!(evaluated.steps[0].groups[0].options.iter().all(|o| o.selected));
        }
    }
}

#[test]
fn required_notusable_and_recommended_defaults() {
    let engine = fomod(group_xml(
        "SelectAny",
        &["Required", "NotUsable", "Recommended", "CouldBeUsable"],
    ));
    let none = Environment::default();
    let selected = |c: &Choices| -> Vec<bool> {
        evaluate(&engine, c, &none).steps[0].groups[0]
            .options
            .iter()
            .map(|o| o.selected)
            .collect()
    };
    assert_eq!(selected(&Choices::new()), [true, false, true, false]);
    assert!(!evaluate(&engine, &choices(&[("0:0", &["0:0:1"])]), &none).errors.is_empty());
    assert!(selected(&choices(&[("0:0", &["0:0:3"])]))[0]);
    let forced = fomod(group_xml("SelectAll", &["Required", "NotUsable"]));
    assert!(!evaluate(&forced, &Choices::new(), &none).errors.is_empty());
}

#[test]
fn default_choices_visibility_dynamic_types_flags_and_priority() {
    let dir = tempfile::tempdir().unwrap();
    let package = open(&make_package(dir.path(), true));
    let engine = fomod(FOMOD_XML);
    let low = evaluate(&engine, &Choices::new(), &Environment::default());
    assert_eq!(low.steps.len(), 1);
    assert_eq!(low.flags, map(&[("quality", "standard")]));
    assert_eq!(
        plan(&engine, &package, &Choices::new(), &Environment::default()).unwrap()["textures/shared.txt"],
        "standard/shared.txt"
    );
    let choice = choices(&[("0:0", &["0:0:1"])]);
    let context = files(&[("FIXTURE.ESP", "Active")]);
    let high = evaluate(&engine, &choice, &context);
    assert_eq!(high.steps.len(), 2);
    assert_eq!(high.steps[1].groups[0].options[0].kind, "Required");
    let planned = plan(&engine, &package, &choice, &context).unwrap();
    assert_eq!(planned["textures/shared.txt"], "patch.txt");
    assert_eq!(planned["textures/detail.txt"], "detail.txt");
    assert_eq!(planned["readme.txt"], "readme.txt");
    assert_eq!(planned["textures/extra.txt"], "high/extra.txt");
    let back = plan(
        &engine,
        &package,
        &choices(&[("0:0", &["0:0:0"]), ("1:0", &["1:0:0"])]),
        &context,
    )
    .unwrap();
    assert!(!back.contains_key("textures/detail.txt"));
}

#[test]
fn nested_file_flag_and_version_dependencies() {
    let xml = r#"<dependencies operator="Or"><fileDependency file="Missing.esp" state="Active"/><dependencies><flagDependency flag="x" value="yes"/><gameDependency version="1.2.0"/><fommDependency version="0.13"/><fileDependency file="Disabled.esp" state="Inactive"/></dependencies></dependencies>"#;
    let environment = |game: &str, fomm: &str, file: &str| Environment {
        game_version: game.into(),
        fomm_version: fomm.into(),
        ..files(&[(file, "Inactive")])
    };
    let flags = [("x", "yes")];
    assert!(tree_matches(xml, &environment("1.2", "0.14", "disabled.ESP"), &flags).unwrap());
    assert!(!tree_matches(xml, &environment("1.1", "0.14", "disabled.esp"), &flags).unwrap());
    let unversioned = files(&[("Disabled.esp", "Inactive")]);
    assert!(message(tree_matches(xml, &unversioned, &flags)).contains("explicit version"));
}

#[test]
fn dependency_unknowns_only_block_undecidable_expressions() {
    let unknown = r#"<fileDependency file="Unknown.esp" state="Active"/>"#;
    let known_true = r#"<flagDependency flag="known" value="yes"/>"#;
    let known_false = r#"<flagDependency flag="known" value="no"/>"#;
    let environment = Environment {
        complete: false,
        ..Environment::default()
    };
    let flags = [("known", "yes")];
    for (first, second) in [(unknown, known_true), (known_true, unknown)] {
        let xml = format!(r#"<dependencies operator="Or">{first}{second}</dependencies>"#);
        assert!(tree_matches(&xml, &environment, &flags).unwrap());
    }
    for (first, second) in [(unknown, known_false), (known_false, unknown)] {
        let xml = format!("<dependencies>{first}{second}</dependencies>");
        assert!(!tree_matches(&xml, &environment, &flags).unwrap());
    }
    let xml = format!("<dependencies>{unknown}{known_true}</dependencies>");
    assert!(message(tree_matches(&xml, &environment, &flags)).contains("unknown"));
}

#[test]
fn always_install_and_install_if_usable() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("package");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("file0.txt"), "always").unwrap();
    std::fs::write(folder.join("file1.txt"), "usable").unwrap();
    let package = open(&folder);
    let data = group_xml("SelectAny", &["NotUsable", "Optional"])
        .replace(r#"source="file0.txt""#, r#"source="file0.txt" alwaysInstall="true""#)
        .replace(r#"source="file1.txt""#, r#"source="file1.txt" installIfUsable="1""#);
    let empty = choices(&[("0:0", &[])]);
    let environment = Environment::default();
    let planned = plan(&fomod(&data), &package, &empty, &environment).unwrap();
    assert_eq!(keys(&planned), ["file0.txt", "file1.txt"].into());
    let not_usable = data.replace(r#"name="Optional""#, r#"name="NotUsable""#);
    let planned = plan(&fomod(&not_usable), &package, &empty, &environment).unwrap();
    assert_eq!(keys(&planned), ["file0.txt"].into());
}

#[test]
fn nested_package_root_case_insensitive_source_and_file_rename() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("package");
    std::fs::create_dir_all(folder.join("Wrapper/fomod")).unwrap();
    std::fs::create_dir_all(folder.join("Wrapper/Sources")).unwrap();
    std::fs::write(folder.join("Wrapper/Sources/A.txt"), "payload").unwrap();
    let data = br#"<config><moduleName>Name</moduleName><requiredInstallFiles><file source="sources/a.TXT" destination="Renamed.txt"/></requiredInstallFiles></config>"#;
    std::fs::write(folder.join("Wrapper/fomod/ModuleConfig.xml"), data).unwrap();
    let package = open(&folder);
    let planned = plan(&fomod(data), &package, &Choices::new(), &Environment::default()).unwrap();
    assert_eq!(planned, map(&[("Renamed.txt", "Wrapper/Sources/A.txt")]));
}

#[test]
fn invalid_and_unsupported_configs_fail_closed() {
    let cases: [(&str, &str); 10] = [
        (r#"<!DOCTYPE config [<!ENTITY x "evil">]><config><moduleName>&x;</moduleName></config>"#, "DTD"),
        ("<config><moduleName>Name</moduleName><script/></config>", "Unexpected"),
        (r#"<config><moduleName>Name</moduleName><moduleDependencies><arbitraryDependency version="1"/></moduleDependencies></config>"#, "Unexpected"),
        (r#"<config><moduleName>Name</moduleName><requiredInstallFiles><file source="../outside"/></requiredInstallFiles></config>"#, "Unsafe"),
        (r#"<config><moduleName>Name</moduleName><requiredInstallFiles><file source="a" priority="bad"/></requiredInstallFiles></config>"#, "integer"),
        (r#"<config><moduleName>Name</moduleName><requiredInstallFiles><file source="a" alwaysInstall="yes"/></requiredInstallFiles></config>"#, "boolean"),
        ("<config><moduleName>Name</moduleName><moduleName>Duplicate</moduleName></config>", "one"),
        (r#"<config><moduleName>Name</moduleName><moduleDependencies operator="X"/></config>"#, "operator"),
        ("<config><moduleName>Name</moduleName><unknown/></config>", "Unexpected"),
        ("<config", "Invalid"),
    ];
    for (data, expected) in cases {
        let error = message(Fomod::new(data.as_bytes(), "schema"));
        assert!(error.contains(expected), "{data}: {error}");
    }
}

#[test]
fn failed_module_dependency_and_missing_selected_source() {
    let data = br#"<config><moduleName>Name</moduleName><moduleDependencies><fileDependency file="Required.esp" state="Active"/></moduleDependencies></config>"#;
    let error = message(fomod(data).evaluate(&Choices::new(), &Environment::default(), &Op::none()));
    assert!(error.contains("not satisfied"));
    let dir = tempfile::tempdir().unwrap();
    let package = open(&make_package(dir.path(), true));
    let data = br#"<config><moduleName>Name</moduleName><requiredInstallFiles><file source="missing" destination="target"/></requiredInstallFiles></config>"#;
    let error = message(plan(&fomod(data), &package, &Choices::new(), &Environment::default()));
    assert!(error.contains("missing"));
}

#[test]
fn versioned_declarative_file_defaults_and_explicit_root() {
    for version in 1..=5 {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("package");
        std::fs::create_dir_all(folder.join("Wrapper/fomod")).unwrap();
        std::fs::create_dir_all(folder.join("Wrapper/Textures")).unwrap();
        std::fs::write(folder.join("Wrapper/Textures/A.txt"), "payload").unwrap();
        let data = format!(r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ModConfig{version}.0.xsd"><moduleName>Fixture</moduleName><requiredInstallFiles><file source="Textures/A.txt"/><folder source="Textures" destination=""/></requiredInstallFiles></config>"#);
        std::fs::write(folder.join("Wrapper/fomod/ModuleConfig.xml"), &data).unwrap();
        let package = open(&folder);
        let engine = fomod(&data);
        assert_eq!(engine.version, version);
        let all = plan(&engine, &package, &Choices::new(), &Environment::default()).unwrap();
        assert_eq!(
            all,
            map(&[
                ("Textures/A.txt", "Wrapper/Textures/A.txt"),
                ("A.txt", "Wrapper/Textures/A.txt")
            ])
        );
        let omitted = data.replace(
            r#"<file source="Textures/A.txt"/><folder source="Textures" destination=""/>"#,
            r#"<folder source="Textures"/>"#,
        );
        let planned = plan(&fomod(&omitted), &package, &Choices::new(), &Environment::default()).unwrap();
        assert_eq!(planned, map(&[("Textures/A.txt", "Wrapper/Textures/A.txt")]));
    }
}

#[test]
fn legacy_single_page_dependencies_dynamic_types_flags_and_order() {
    for version in 1..=3 {
        let module_tag = if version == 1 { "moduleDependancies" } else { "moduleDependencies" };
        let file_tag = if version == 1 { "fileDependancy" } else { "fileDependency" };
        let game_tag = if version == 1 { "falloutDependancy" } else { "falloutDependency" };
        let dependency_tag = if version == 1 { "dependancies" } else { "dependencies" };
        let item_tag = if version == 1 { "dependancy" } else { "fileDependency" };
        let type_tag = if version == 1 { "dependancyType" } else { "dependencyType" };
        let state = if version == 3 { r#" state="Active""# } else { "" };
        let module_file = format!(r#"<{file_tag} file="Fixture.esp"{state}/>"#);
        let flags = if version >= 2 { r#"<conditionFlags><flag name="choice">yes</flag></conditionFlags>"# } else { "" };
        let conditional = if version >= 2 { r#"<conditionalFileInstalls><patterns><pattern><dependencies><flagDependency flag="choice" value="yes"/></dependencies><files><file source="extra.txt"/></files></pattern></patterns></conditionalFileInstalls>"# } else { "" };
        let options = format!(r#"<plugin name="Zeta"><description>Fixture</description><files><file source="z.txt"/></files><typeDescriptor><{type_tag}><defaultType name="NotUsable"/><patterns><pattern><{dependency_tag}><{item_tag} file="Fixture.esp" state="Active"/></{dependency_tag}><type name="Recommended"/></pattern></patterns></{type_tag}></typeDescriptor>{flags}</plugin><plugin name="Alpha"><description>Fixture</description><files><file source="a.txt"/></files><typeDescriptor><type name="Optional"/></typeDescriptor></plugin>"#);
        let group = format!(r#"<group name="B" type="SelectAny"><plugins>{options}</plugins></group><group name="A" type="SelectAny"><plugins><plugin name="Only"><description>Fixture</description><files/><typeDescriptor><type name="Optional"/></typeDescriptor></plugin></plugins></group>"#);
        let data = format!(r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ModConfig{version}.0.xsd"><moduleName>Old fixture</moduleName><{module_tag}>{module_file}<{game_tag} version="1.2"/></{module_tag}><optionalFileGroups>{group}</optionalFileGroups>{conditional}</config>"#);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("package");
        std::fs::create_dir(&folder).unwrap();
        for name in ["a.txt", "z.txt", "extra.txt"] {
            std::fs::write(folder.join(name), name).unwrap();
        }
        let package = open(&folder);
        let engine = fomod(&data);
        let environment = Environment {
            game_version: "1.3".into(),
            ..files(&[("Fixture.esp", "Active")])
        };
        let evaluation = evaluate(&engine, &Choices::new(), &environment);
        assert_eq!(evaluation.steps.len(), 1);
        let names: Vec<_> = evaluation.steps[0].groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, if version == 3 { ["A", "B"] } else { ["B", "A"] });
        let group_view = evaluation.steps[0].groups.iter().find(|g| g.name == "B").unwrap();
        let option_names: Vec<_> = group_view.options.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(option_names, ["Alpha", "Zeta"]);
        assert!(group_view.options[1].selected && group_view.options[1].kind == "Recommended");
        let planned = plan(&engine, &package, &Choices::new(), &environment).unwrap();
        let expected: &[&str] = if version >= 2 { &["z.txt", "extra.txt"] } else { &["z.txt"] };
        assert_eq!(keys(&planned), expected.iter().copied().collect());
    }
}

#[test]
fn legacy_invalid_extensions_and_script_execution_are_rejected() {
    let error = message(Fomod::new(br#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ModConfig1.0.xsd"><moduleName>Fixture</moduleName><conditionalFileInstalls/></config>"#, "schema"));
    assert!(error.contains("FOMOD 1.0"));
    assert!(Fomod::new(br#"<config><moduleName>Fixture</moduleName><moduleDependencies><script command="run"/></moduleDependencies></config>"#, "schema").is_err());
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("scripted");
    std::fs::create_dir_all(folder.join("fomod")).unwrap();
    std::fs::write(folder.join("fomod/script.cs"), "fixture code must never execute").unwrap();
    let error = message(mod_manager::package::Package::open(
        &folder,
        &CancelToken::new(),
        &mod_manager::package::DEFAULT_LIMITS,
        true,
    ));
    assert!(error.contains("Executable"));
}

#[test]
fn same_page_flags_recompute_dynamic_types_and_unknown_branches() {
    for version in 2..=5 {
        let first = r#"<plugin name="A toggle"><files><file source="a.txt"/></files><conditionFlags><flag name="feature">on</flag></conditionFlags><typeDescriptor><type name="Recommended"/></typeDescriptor></plugin>"#;
        let second = r#"<plugin name="B patch"><files><file source="b.txt"/></files><typeDescriptor><dependencyType><defaultType name="NotUsable"/><patterns><pattern><dependencies operator="Or"><fileDependency file="Unknown.esp" state="Active"/><flagDependency flag="feature" value="on"/></dependencies><type name="Required"/></pattern></patterns></dependencyType></typeDescriptor></plugin>"#;
        let groups = format!(r#"<optionalFileGroups><group name="Options" type="SelectAny"><plugins>{first}{second}</plugins></group></optionalFileGroups>"#);
        let options = if version < 4 { groups } else { format!(r#"<installSteps><installStep name="Step">{groups}</installStep></installSteps>"#) };
        let data = format!(r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ModConfig{version}.0.xsd"><moduleName>Fixture</moduleName><requiredInstallFiles><file source="base.txt"/></requiredInstallFiles>{options}</config>"#);
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("package");
        std::fs::create_dir(&folder).unwrap();
        for name in ["base.txt", "a.txt", "b.txt"] {
            std::fs::write(folder.join(name), name).unwrap();
        }
        let package = open(&folder);
        let engine = fomod(&data);
        let mut environment = Environment {
            complete: false,
            ..Environment::default()
        };
        let planned = plan(&engine, &package, &Choices::new(), &environment).unwrap();
        assert_eq!(keys(&planned), ["base.txt", "a.txt", "b.txt"].into());
        environment.files.set("unknown.esp", "Missing").unwrap();
        let empty = choices(&[("0:0", &[])]);
        let planned = plan(&engine, &package, &empty, &environment).unwrap();
        assert_eq!(keys(&planned), ["base.txt"].into());
        assert_eq!(evaluate(&engine, &empty, &environment).steps[0].groups[0].options[1].kind, "NotUsable");
    }
}

#[test]
fn cyclic_same_page_type_flags_fail_explicitly() {
    let data = br#"<config><moduleName>Cycle</moduleName><installSteps><installStep name="Step"><optionalFileGroups><group name="Group" type="SelectAny"><plugins><plugin name="Oscillating"><conditionFlags><flag name="self">on</flag></conditionFlags><typeDescriptor><dependencyType><defaultType name="Required"/><patterns><pattern><dependencies><flagDependency flag="self" value="on"/></dependencies><type name="NotUsable"/></pattern></patterns></dependencyType></typeDescriptor></plugin></plugins></group></optionalFileGroups></installStep></installSteps></config>"#;
    let error = message(fomod(data).evaluate(&Choices::new(), &Environment::default(), &Op::none()));
    assert!(error.contains("cyclic"));
}

fn utf16_bytes(text: &str, big_endian: bool, bom: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if bom {
        out.extend(if big_endian { [0xfe, 0xff] } else { [0xff, 0xfe] });
    }
    for unit in text.encode_utf16() {
        out.extend(if big_endian { unit.to_be_bytes() } else { unit.to_le_bytes() });
    }
    out
}

#[test]
fn empty_source_none_sentinel_never_copies_unselected_payload_or_metadata() {
    for tag in ["file", "folder"] {
        for wrapper in ["", "wrapper/"] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("package");
            std::fs::create_dir_all(folder.join(wrapper).join("fomod")).unwrap();
            std::fs::write(folder.join(wrapper).join("base.txt"), "base").unwrap();
            std::fs::write(folder.join(wrapper).join("unselected.txt"), "must not be selected").unwrap();
            let data = format!(r#"<config><moduleName>None sentinel</moduleName><requiredInstallFiles><file source="base.txt"/><{tag} source="" destination=""/></requiredInstallFiles></config>"#);
            std::fs::write(folder.join(wrapper).join("fomod/ModuleConfig.xml"), &data).unwrap();
            let package = open(&folder);
            let planned = plan(&fomod(&data), &package, &Choices::new(), &Environment::default()).unwrap();
            assert_eq!(planned, map(&[("base.txt", &format!("{wrapper}base.txt"))]), "{tag} {wrapper}");
        }
    }
}

#[test]
fn equal_priority_uses_xml_rule_order_even_when_display_is_sorted() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("package");
    std::fs::create_dir(&folder).unwrap();
    for source in ["a.txt", "b.txt"] {
        std::fs::write(folder.join(source), source).unwrap();
    }
    let plugins: String = [("B", "b.txt"), ("A", "a.txt")]
        .iter()
        .map(|(name, source)| format!(r#"<plugin name="{name}"><files><file source="{source}" destination="shared.txt"/></files><typeDescriptor><type name="Required"/></typeDescriptor></plugin>"#))
        .collect();
    let data = format!(r#"<config><moduleName>Order</moduleName><installSteps><installStep name="Step"><optionalFileGroups><group name="Group" type="SelectAny"><plugins>{plugins}</plugins></group></optionalFileGroups></installStep></installSteps></config>"#);
    let engine = fomod(&data);
    let evaluation = evaluate(&engine, &Choices::new(), &Environment::default());
    let names: Vec<_> = evaluation.steps[0].groups[0].options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["A", "B"]);
    let package = open(&folder);
    let planned = plan(&engine, &package, &Choices::new(), &Environment::default()).unwrap();
    assert_eq!(planned, map(&[("shared.txt", "a.txt")]));
}

#[test]
fn cancellation_during_fixed_point_evaluation_does_not_wait_for_full_pass() {
    let engine = fomod(group_xml("SelectAny", &["Required"; 100]));
    let cancel = CancelToken::new();
    let counter = std::sync::atomic::AtomicUsize::new(0);
    struct Count<'a>(&'a CancelToken, &'a std::sync::atomic::AtomicUsize);
    impl mod_manager::op::Checkpoint for Count<'_> {
        fn hit(&self, name: &str) -> mod_manager::error::Result<()> {
            if name == "fomod.plugin" {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.0.cancel();
            }
            Ok(())
        }
    }
    let checkpoint = Count(&cancel, &counter);
    let op = library_support::op(&cancel, &checkpoint);
    let error = engine
        .evaluate(&Choices::new(), &Environment::default(), &op)
        .err()
        .expect("cancelled");
    assert!(error.is_cancelled());
    assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn legacy_normalization_preserves_original_xml_tie_order() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("package");
    std::fs::create_dir(&folder).unwrap();
    for source in ["a.txt", "b.txt"] {
        std::fs::write(folder.join(source), source).unwrap();
    }
    let data = br#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="XmlScript3.0.xsd"><moduleName>Legacy</moduleName><optionalFileGroups><group name="Group" type="SelectAny"><plugins><plugin name="Option"><files><file source="a.txt" destination="shared.txt"/></files><typeDescriptor><type name="Required"/></typeDescriptor></plugin></plugins></group></optionalFileGroups><conditionalFileInstalls><patterns><pattern><dependencies><flagDependency flag="unset" value=""/></dependencies><files><file source="b.txt" destination="shared.txt"/></files></pattern></patterns></conditionalFileInstalls></config>"#;
    let package = open(&folder);
    let planned = plan(&fomod(data), &package, &Choices::new(), &Environment::default()).unwrap();
    assert_eq!(planned, map(&[("shared.txt", "b.txt")]));
}

fn flags_xml(order: &str, second_step: bool) -> String {
    let options: String = [("alpha", "first"), ("Zulu", "second")]
        .iter()
        .map(|(name, value)| format!(r#"<plugin name="{name}"><files><file source="{name}.txt"/></files><conditionFlags><flag name="shared"> {value} </flag></conditionFlags><typeDescriptor><type name="Required"/></typeDescriptor></plugin>"#))
        .collect();
    let next = if second_step {
        r#"<installStep name="Next"><optionalFileGroups><group name="Later" type="SelectAny"><plugins><plugin name="Latest"><conditionFlags><flag name="shared">latest</flag></conditionFlags><typeDescriptor><type name="Required"/></typeDescriptor></plugin></plugins></group></optionalFileGroups></installStep>"#
    } else {
        ""
    };
    format!(r#"<config><moduleName>Flag choices</moduleName><installSteps order="Explicit"><installStep name="First"><optionalFileGroups><group name="Shared" type="SelectAny"><plugins order="{order}">{options}</plugins></group></optionalFileGroups></installStep>{next}</installSteps></config>"#)
}

#[test]
fn mo2_first_displayed_duplicate_flag_is_trimmed_and_the_newest_visible_step_overrides_it() {
    for (order, expected) in [("Explicit", "first"), ("Ascending", "second"), ("Descending", "first")] {
        let xml = flags_xml(order, false);
        let flags = evaluate(&mo2(&xml), &Choices::new(), &Environment::default()).flags;
        assert_eq!(flags, map(&[("shared", expected)]), "{order}");
        let schema = evaluate(&fomod(&xml), &Choices::new(), &Environment::default()).flags;
        assert!([" first ", " second "].contains(&schema["shared"].as_str()));
    }
    let flags = evaluate(&mo2(flags_xml("Explicit", true)), &Choices::new(), &Environment::default()).flags;
    assert_eq!(flags, map(&[("shared", "latest")]));
}

#[test]
fn mo2_select_all_forces_notusable_without_resolving_dynamic_dependencies() {
    let dir = tempfile::tempdir().unwrap();
    let data = group_xml("SelectAll", &["Required", "NotUsable"]);
    assert!(open(dir.path()).files().is_empty());
    std::fs::write(dir.path().join("file0.txt"), "zero").unwrap();
    std::fs::write(dir.path().join("file1.txt"), "one").unwrap();
    let engine = mo2(&data);
    let package = open(dir.path());
    let planned = plan(&engine, &package, &Choices::new(), &Environment::default()).unwrap();
    assert_eq!(planned, map(&[("file0.txt", "file0.txt"), ("file1.txt", "file1.txt")]));
    let dynamic = data.replace(
        r#"<type name="NotUsable"/>"#,
        r#"<dependencyType><defaultType name="NotUsable"/><patterns><pattern><dependencies><fileDependency file="Unknown.esp" state="Active"/></dependencies><type name="Optional"/></pattern></patterns></dependencyType>"#,
    );
    let incomplete = Environment {
        complete: false,
        ..Environment::default()
    };
    let view = evaluate(&mo2(&dynamic), &Choices::new(), &incomplete);
    assert!(view.errors.is_empty() && view.steps[0].groups[0].options.iter().all(|o| o.selected));
    assert!(!evaluate(&fomod(&data), &Choices::new(), &Environment::default()).errors.is_empty());
}

fn selected(f: &Fomod) -> Vec<bool> {
    evaluate(f, &Choices::new(), &Environment::default()).steps[0].groups[0]
        .options
        .iter()
        .map(|o| o.selected)
        .collect()
}

#[test]
fn mo2_group_defaults_force_single_choice_prefer_optional_and_take_the_last_recommended_radio() {
    let xml = group_xml("SelectAtMostOne", &["Recommended", "Recommended"]);
    assert_eq!(selected(&mo2(&xml)), [false, true]);
    assert_eq!(selected(&fomod(&xml)), [true, false]);
    let xml = group_xml("SelectExactlyOne", &["CouldBeUsable", "Optional"]);
    assert_eq!(selected(&mo2(&xml)), [false, true]);
    for group in ["SelectAtLeastOne", "SelectExactlyOne"] {
        let view = evaluate(&mo2(group_xml(group, &["NotUsable"])), &Choices::new(), &Environment::default());
        assert!(view.errors.is_empty() && view.steps[0].groups[0].kind == "SelectAll");
        assert!(view.steps[0].groups[0].options[0].selected);
    }
}

fn encode(text: &str, codec: &str) -> Vec<u8> {
    match codec {
        "latin-1" => text.chars().map(|c| u8::try_from(u32::from(c)).unwrap()).collect(),
        "utf-16-le" => utf16_bytes(text, false, false),
        _ => utf16_bytes(text, true, false),
    }
}

#[test]
fn legacy_decoding_requires_explicit_compatibility_and_displays_notice() {
    for (codec, header) in [("latin-1", "iso-8859-1"), ("utf-16-le", "utf-16"), ("utf-16-be", "utf-16")] {
        let text = format!(r#"<?xml version="1.0" encoding="{header}"?><config><moduleName>Copyright © fixture</moduleName></config>"#);
        let data = encode(&text, codec);
        let engine = Fomod::new(&data, "mo2").unwrap();
        assert_eq!(engine.name, "Copyright © fixture");
        assert!(!engine.notices.is_empty(), "{codec}");
        assert!(Fomod::new(&data, "schema").is_err(), "{codec}");
    }
}

#[test]
fn encoding_policy_never_permits_dtd_or_entities() {
    let text = r#"<!DOCTYPE config [<!ENTITY payload "never">]><config><moduleName>&payload;</moduleName></config>"#;
    for mode in ["mo2", "schema"] {
        for data in [text.as_bytes().to_vec(), utf16_bytes(text, false, true)] {
            assert!(message(Fomod::new(&data, mode)).contains("DTD and entity"), "{mode}");
        }
    }
}

#[test]
fn unknown_policy_and_oversized_legacy_configuration_fail_closed() {
    assert!(message(Fomod::new(b"<config/>", "unknown")).contains("compatibility policy"));
    assert!(message(Fomod::new(&vec![b'a'; 2 * 1024 * 1024 + 1], "mo2")).contains("2 MiB"));
}

#[test]
fn legacy_encoded_source_name_plans_the_exact_ordinary_fixture_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("©.txt"), "generated copyright fixture").unwrap();
    let text = r#"<config><moduleName>Legacy</moduleName><requiredInstallFiles><file source="©.txt" destination="result.txt"/></requiredInstallFiles></config>"#;
    let package = open(dir.path());
    let engine = Fomod::new(&encode(text, "latin-1"), "mo2").unwrap();
    assert_eq!(engine.encoding, "Latin-1");
    let planned = plan(&engine, &package, &Choices::new(), &Environment::default()).unwrap();
    assert_eq!(planned, map(&[("result.txt", "©.txt")]));
}

#[test]
fn title_position_and_rgb_argb_values() {
    for position in ["Left", "Right", "RightOfImage"] {
        for (colour, rgba) in [
            ("FF8040", [1.0, 128.0 / 255.0, 64.0 / 255.0, 1.0]),
            ("80FF8040", [1.0, 128.0 / 255.0, 64.0 / 255.0, 128.0 / 255.0]),
        ] {
            let engine = fomod(format!(r#"<config><moduleName position="{position}" colour="{colour}">Fixture</moduleName></config>"#));
            assert_eq!(engine.decoration.position, position);
            assert_eq!(engine.decoration.colour, Some(rgba));
        }
    }
}

#[test]
fn invalid_declarations_fail_before_installer_payload_review() {
    let cases = [
        (r#"position="Centre""#, ""),
        (r#"colour="red""#, ""),
        (r#"colour="12345""#, ""),
        ("", r#"<moduleImage height="NaN"/>"#),
        ("", r#"<moduleImage path="../escape"/>"#),
    ];
    for (title, image) in cases {
        let xml = format!("<config><moduleName {title}>Fixture</moduleName>{image}</config>");
        assert!(Fomod::new(xml.as_bytes(), "schema").is_err(), "{xml}");
    }
}

fn repair_package(directory: &std::path::Path, conflict: bool) -> std::path::PathBuf {
    std::fs::create_dir_all(directory.join("fomod")).unwrap();
    std::fs::write(directory.join("replacement.txt"), "generated replacement").unwrap();
    std::fs::create_dir_all(directory.join("alternative")).unwrap();
    std::fs::write(directory.join("alternative/file.txt"), "generated folder replacement").unwrap();
    let options = if conflict {
        let plugins: String = ["First", "Second"]
            .iter()
            .map(|name| format!(r#"<plugin name="{name}"><typeDescriptor><type name="Required"/></typeDescriptor></plugin>"#))
            .collect();
        format!(r#"<installSteps><installStep name="Conflict"><optionalFileGroups><group name="Required radio" type="SelectExactlyOne"><plugins>{plugins}</plugins></group></optionalFileGroups></installStep></installSteps>"#)
    } else {
        String::new()
    };
    let xml = format!(r#"<config><moduleName>Repair fixture</moduleName><requiredInstallFiles><file source="missing.txt" destination="textures/"/><folder source="missing-folder" destination="meshes"/></requiredInstallFiles>{options}</config>"#);
    std::fs::write(directory.join("fomod/ModuleConfig.xml"), xml).unwrap();
    directory.to_path_buf()
}

fn read_all(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    library_support::digest(root)
        .into_iter()
        .map(|(k, v)| (k, v.into_bytes()))
        .collect()
}

#[test]
fn file_folder_repair_keeps_destinations_and_source_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let root = repair_package(&dir.path().join("package"), false);
    let before = read_all(&root);
    let package = open(&root);
    let engine = Fomod::new(&package.read_config().unwrap(), "schema").unwrap();
    let evaluation = engine.evaluate(&Choices::new(), &Environment::default(), &Op::none()).unwrap();
    let issues = missing(&package, &evaluation, &Op::none()).unwrap();
    let sources: std::collections::BTreeSet<_> = issues.iter().map(|i| i.source.as_str()).collect();
    assert_eq!(sources, ["missing.txt", "missing-folder"].into());
    let repairs = map(&[("missing.txt", "replacement.txt"), ("missing-folder", "alternative")]);
    let planned = engine
        .plan(&package, &Choices::new(), &Environment::default(), &repairs, &Op::none())
        .unwrap();
    assert_eq!(
        planned,
        map(&[("textures/missing.txt", "replacement.txt"), ("meshes/file.txt", "alternative/file.txt")])
    );
    package
        .validate_sources(&planned.values().cloned().collect::<Vec<_>>(), &CancelToken::new())
        .unwrap();
    drop(package);
    assert_eq!(read_all(&root), before);
}

#[test]
fn invalid_or_stale_rebindings_are_rejected() {
    for (original, replacement) in [
        ("missing.txt", "../outside"),
        ("missing.txt", "fomod/ModuleConfig.xml"),
        ("missing.txt", "alternative"),
        ("missing-folder", "replacement.txt"),
        ("missing.txt", "not-there.txt"),
        ("available.txt", "replacement.txt"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let package = open(&repair_package(&dir.path().join("package"), false));
        let engine = Fomod::new(&package.read_config().unwrap(), "schema").unwrap();
        let repairs = map(&[(original, replacement)]);
        let result = engine.plan(&package, &Choices::new(), &Environment::default(), &repairs, &Op::none());
        assert!(matches!(result, Err(Error::Invalid(_))), "{original} -> {replacement}");
    }
}

#[test]
fn required_radio_conflict_blocks_next_and_plan_without_dropping_requirements() {
    let dir = tempfile::tempdir().unwrap();
    let package = open(&repair_package(&dir.path().join("package"), true));
    let engine = Fomod::new(&package.read_config().unwrap(), "schema").unwrap();
    let evaluation = engine.evaluate(&Choices::new(), &Environment::default(), &Op::none()).unwrap();
    assert_eq!(evaluation.steps[0].groups[0].options.iter().filter(|o| o.selected).count(), 2);
    assert!(!evaluation.can_advance(0));
    let repairs = map(&[("missing.txt", "replacement.txt"), ("missing-folder", "alternative")]);
    let error = message(engine.plan(&package, &Choices::new(), &Environment::default(), &repairs, &Op::none()));
    assert!(error.contains("SelectExactlyOne"));
}
