#![allow(dead_code)]

use mod_manager::error::{Error, Result};
use mod_manager::fomod::{Choices, Environment, Evaluation, Fomod};
use mod_manager::op::{CancelToken, Op};
use mod_manager::package::{DEFAULT_LIMITS, Package};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn open(path: &Path) -> Package {
    Package::open(path, &CancelToken::new(), &DEFAULT_LIMITS, true).unwrap()
}

pub fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

pub fn fomod(xml: impl AsRef<[u8]>) -> Fomod {
    Fomod::new(xml.as_ref(), "schema").unwrap()
}

pub fn mo2(xml: impl AsRef<[u8]>) -> Fomod {
    Fomod::new(xml.as_ref(), "mo2").unwrap()
}

pub fn choices(items: &[(&str, &[&str])]) -> Choices {
    items
        .iter()
        .map(|(group, ids)| (group.to_string(), ids.iter().map(|s| s.to_string()).collect()))
        .collect()
}

pub fn evaluate(f: &Fomod, selected: &Choices, environment: &Environment) -> Evaluation {
    f.evaluate(selected, environment, &Op::none()).unwrap()
}

pub fn plan(
    f: &Fomod,
    package: &Package,
    selected: &Choices,
    environment: &Environment,
) -> Result<BTreeMap<String, String>> {
    f.plan(package, selected, environment, &BTreeMap::new(), &Op::none())
}

pub fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

pub fn keys(plan: &BTreeMap<String, String>) -> BTreeSet<&str> {
    plan.keys().map(String::as_str).collect()
}

/// Two options `file0.txt`/`file1.txt` of the given types in one group of `kind`.
pub fn group_xml(kind: &str, types: &[&str]) -> String {
    let options: String = types
        .iter()
        .enumerate()
        .map(|(i, kind)| format!(r#"<plugin name="Option {i}"><files><file source="file{i}.txt" destination="file{i}.txt"/></files><typeDescriptor><type name="{kind}"/></typeDescriptor></plugin>"#))
        .collect();
    format!(
        r#"<config><moduleName>Groups</moduleName><installSteps order="Explicit"><installStep name="Step"><optionalFileGroups order="Explicit"><group name="Group" type="{kind}"><plugins order="Explicit">{options}</plugins></group></optionalFileGroups></installStep></installSteps></config>"#
    )
}

pub const OPTIONAL_PAIR: [&str; 2] = ["Optional", "Optional"];

pub const NMM_REVISION: &str = "b6d77fc52cf9dc82c909399313ba562c938a8af2";
pub const MO2_REVISION: &str = "24f07cf7af5273efe52daa90c631a49e7e847c74";

pub struct Case {
    pub name: String,
    pub version: u32,
    pub xml: String,
    pub xsd_valid: bool,
    pub mo2_plan: Option<BTreeMap<String, String>>,
    pub schema_plan: Option<BTreeMap<String, String>>,
    pub exception: &'static str,
}

fn config(version: u32, content: &str) -> String {
    format!(
        r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:noNamespaceSchemaLocation="ModConfig{version}.0.xsd"><moduleName>Generated reference fixture</moduleName>{content}</config>"#
    )
}

fn plugin(name: &str, source: &str, kind: &str, flags: &str) -> String {
    format!(
        r#"<plugin name="{name}"><description>Original inert fixture</description><files><file source="{source}" destination="shared.txt"/></files>{flags}<typeDescriptor><type name="{kind}"/></typeDescriptor></plugin>"#
    )
}

fn groups(version: u32, kind: &str, options: &str) -> String {
    let order = if version >= 3 { r#" order="Explicit""# } else { "" };
    let mut content = format!(
        r#"<optionalFileGroups><group name="Generated group" type="{kind}"><plugins{order}>{options}</plugins></group></optionalFileGroups>"#
    );
    if version >= 4 {
        content = format!(
            r#"<installSteps order="Explicit"><installStep name="Generated step">{content}</installStep></installSteps>"#
        );
    }
    content
}

fn plan_of(pairs: &[(&str, &str)]) -> Option<BTreeMap<String, String>> {
    Some(map(pairs))
}

pub fn cases() -> Vec<Case> {
    let mut result = Vec::new();
    let mut add = |name: String,
                   version: u32,
                   xml: String,
                   xsd_valid: bool,
                   mo2_plan: Option<BTreeMap<String, String>>,
                   schema_plan: Option<BTreeMap<String, String>>,
                   exception: &'static str| {
        result.push(Case {
            name,
            version,
            xml,
            xsd_valid,
            mo2_plan,
            schema_plan,
            exception,
        })
    };
    for version in 1..=5 {
        let base = r#"<requiredInstallFiles><file source="a.txt" destination="result.txt"/></requiredInstallFiles>"#;
        add(
            format!("v{version}-required"),
            version,
            config(version, base),
            true,
            plan_of(&[("result.txt", "a.txt")]),
            plan_of(&[("result.txt", "a.txt")]),
            "",
        );
        let priority = r#"<requiredInstallFiles><file source="a.txt" destination="shared.txt" priority="-5"/><file source="b.txt" destination="shared.txt" priority="6"/></requiredInstallFiles>"#;
        add(
            format!("v{version}-priority"),
            version,
            config(version, priority),
            true,
            plan_of(&[("shared.txt", "b.txt")]),
            plan_of(&[("shared.txt", "b.txt")]),
            "",
        );
        let tie = groups(
            version,
            "SelectAll",
            &(plugin("B", "b.txt", "Optional", "") + &plugin("A", "a.txt", "Optional", "")),
        );
        add(
            format!("v{version}-document-tie"),
            version,
            config(version, &tie),
            true,
            plan_of(&[("shared.txt", "a.txt")]),
            plan_of(&[("shared.txt", "a.txt")]),
            "",
        );
        for group in [
            "SelectAny",
            "SelectAll",
            "SelectExactlyOne",
            "SelectAtLeastOne",
            "SelectAtMostOne",
        ] {
            let payload = base.replace("result.txt", "baseline.txt")
                + &groups(
                    version,
                    group,
                    &(plugin("A", "a.txt", "Optional", "")
                        + &plugin("B", "b.txt", "Optional", "")),
                );
            let selected: &[(&str, &str)] = match group {
                "SelectAll" => &[("shared.txt", "b.txt")],
                "SelectExactlyOne" | "SelectAtLeastOne" => &[("shared.txt", "a.txt")],
                _ => &[],
            };
            let mut expected = map(&[("baseline.txt", "a.txt")]);
            expected.extend(map(selected));
            add(
                format!("v{version}-{group}"),
                version,
                config(version, &payload),
                true,
                Some(expected.clone()),
                Some(expected),
                "",
            );
        }
        let invalid = groups(
            version,
            "UnsupportedGroup",
            &plugin("A", "a.txt", "Optional", ""),
        );
        add(
            format!("v{version}-invalid-enum"),
            version,
            config(version, &invalid),
            false,
            None,
            None,
            "",
        );
        add(
            format!("v{version}-invalid-priority"),
            version,
            config(
                version,
                &base.replace(
                    r#"destination="result.txt""#,
                    r#"destination="result.txt" priority="NaN""#,
                ),
            ),
            false,
            None,
            None,
            "",
        );
        add(
            format!("v{version}-path-guard"),
            version,
            config(
                version,
                &base.replace(r#"destination="result.txt""#, r#"destination="../escape.txt""#),
            ),
            true,
            None,
            None,
            "Manager Windows path guard is stricter than XSD strings",
        );
        add(
            format!("v{version}-missing-source"),
            version,
            config(version, &base.replace(r#"source="a.txt""#, r#"source="absent.txt""#)),
            true,
            None,
            None,
            "Missing payload is an explicit manager error; XSD does not inspect files",
        );
    }
    for version in 2..=5 {
        let forced = groups(
            version,
            "SelectAll",
            &(plugin("A", "a.txt", "NotUsable", "") + &plugin("B", "b.txt", "Optional", "")),
        );
        add(
            format!("v{version}-forced-unusable"),
            version,
            config(version, &forced),
            true,
            plan_of(&[("shared.txt", "b.txt")]),
            None,
            "MO2 forces SelectAll before dynamic availability; schema policy rejects unavailable choices",
        );
        let recommended = groups(
            version,
            "SelectAtMostOne",
            &(plugin("A", "a.txt", "Recommended", "")
                + &plugin("B", "b.txt", "Recommended", "")),
        );
        add(
            format!("v{version}-last-recommended"),
            version,
            config(version, &recommended),
            true,
            plan_of(&[("shared.txt", "b.txt")]),
            plan_of(&[("shared.txt", "a.txt")]),
            "MO2 radio initialization retains the last recommended option; schema policy keeps the first",
        );
    }
    let flags = r#"<conditionFlags><flag name="shared"> first </flag></conditionFlags>"#;
    add(
        "v5-empty-selection-guard".into(),
        5,
        config(5, &groups(5, "SelectAny", &plugin("A", "a.txt", "Optional", ""))),
        true,
        None,
        None,
        "Manager refuses a zero-file installation; XSD permits this selection",
    );
    let options = plugin("A", "a.txt", "Optional", flags)
        + &plugin("B", "b.txt", "Optional", &flags.replace(" first ", " last "));
    add(
        "v5-first-duplicate-flag".into(),
        5,
        config(5, &groups(5, "SelectAll", &options)),
        true,
        plan_of(&[("shared.txt", "b.txt")]),
        plan_of(&[("shared.txt", "b.txt")]),
        "File tie follows XML document order; flag checks are independently asserted by semantic tests",
    );
    result
}

pub struct Outcome {
    pub plan: Option<BTreeMap<String, String>>,
    pub flags: BTreeMap<String, String>,
    pub error: String,
}

pub fn run_case(case: &Case, package: &Package, policy: &str) -> Outcome {
    let attempt = (|| -> Result<_> {
        let engine = Fomod::new(case.xml.as_bytes(), policy)?;
        let none = Choices::new();
        let environment = Environment::default();
        let plan = engine.plan(package, &none, &environment, &BTreeMap::new(), &Op::none())?;
        let flags = engine
            .evaluate(&none, &environment, &Op::none())?
            .flags;
        Ok((plan, flags))
    })();
    match attempt {
        Ok((plan, flags)) => Outcome {
            plan: Some(plan),
            flags,
            error: String::new(),
        },
        Err(Error::Invalid(error)) => Outcome {
            plan: None,
            flags: BTreeMap::new(),
            error,
        },
        Err(other) => panic!("unexpected non-manager error: {other}"),
    }
}

/// The manifest the external .NET XSD validator consumes: every case's XML plus both policies' results.
pub fn export(root: &Path) -> serde_json::Value {
    std::fs::create_dir_all(root).unwrap();
    let payload = root.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(payload.join(name), "generated reference payload").unwrap();
    }
    let package = open(&payload);
    let outcome = |o: Outcome| json!({"plan": o.plan, "flags": o.flags, "error": o.error});
    let results: Vec<_> = cases()
        .iter()
        .map(|case| {
            let path = root.join(format!("{}.xml", case.name));
            std::fs::write(&path, &case.xml).unwrap();
            json!({
                "name": case.name, "version": case.version, "path": path.to_string_lossy(),
                "xsd_expected": case.xsd_valid, "mo2_expected": case.mo2_plan,
                "schema_expected": case.schema_plan, "exception": case.exception,
                "mo2": outcome(run_case(case, &package, "mo2")),
                "schema": outcome(run_case(case, &package, "schema")),
            })
        })
        .collect();
    let report = json!({
        "mo2_revision": MO2_REVISION, "schema_revision": NMM_REVISION,
        "official_engine_executed": false, "cases": results,
        "coverage": "Pinned XSD validation plus source-derived MO2 semantic expectations; generated payloads only.",
    });
    std::fs::write(
        root.join("corpus.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    report
}
