#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};

pub const FOMOD_XML: &str = r#"<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
 xsi:noNamespaceSchemaLocation="http://qconsulting.ca/fo3/ModConfig5.0.xsd">
 <moduleName>Fixture texture pack</moduleName>
 <requiredInstallFiles><file source="base.txt" destination="textures/shared.txt" priority="0"/></requiredInstallFiles>
 <installSteps order="Explicit">
  <installStep name="Choose resolution"><optionalFileGroups order="Explicit">
   <group name="Resolution" type="SelectExactlyOne"><plugins order="Explicit">
    <plugin name="Standard"><description>A small texture set.</description>
     <files><folder source="standard" destination="textures" priority="1"/></files>
     <conditionFlags><flag name="quality">standard</flag></conditionFlags>
     <typeDescriptor><type name="Recommended"/></typeDescriptor></plugin>
    <plugin name="High"><description>A larger texture set.</description>
     <files><folder source="high" destination="textures" priority="2"/></files>
     <conditionFlags><flag name="quality">high</flag></conditionFlags>
     <typeDescriptor><type name="Optional"/></typeDescriptor></plugin>
   </plugins></group></optionalFileGroups></installStep>
  <installStep name="Optional compatibility"><visible operator="And"><flagDependency flag="quality" value="high"/></visible>
   <optionalFileGroups><group name="Extras" type="SelectAny"><plugins>
    <plugin name="Detail"><files><file source="detail.txt" destination="textures/detail.txt"/></files>
     <typeDescriptor><dependencyType><defaultType name="Optional"/><patterns>
      <pattern><dependencies><fileDependency file="Fixture.esp" state="Active"/></dependencies><type name="Required"/></pattern>
     </patterns></dependencyType></typeDescriptor></plugin>
   </plugins></group></optionalFileGroups></installStep>
 </installSteps>
 <conditionalFileInstalls><patterns>
  <pattern><dependencies><flagDependency flag="quality" value="high"/></dependencies>
   <files><file source="patch.txt" destination="textures/shared.txt" priority="10"/></files></pattern>
  <pattern><dependencies operator="Or"><fileDependency file="Absent.esp" state="Missing"/>
   <dependencies operator="And"><flagDependency flag="quality" value="high"/><fileDependency file="Fixture.esp" state="Active"/></dependencies>
   </dependencies><files><file source="readme.txt" destination="readme.txt"/></files></pattern>
 </patterns></conditionalFileInstalls>
</config>"#;

fn package_files() -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("fomod/ModuleConfig.xml", FOMOD_XML.as_bytes()),
        ("base.txt", b"base"),
        ("standard/shared.txt", b"standard"),
        ("high/shared.txt", b"high"),
        ("high/extra.txt", b"extra"),
        ("detail.txt", b"detail"),
        ("patch.txt", b"patch"),
        ("readme.txt", b"readme"),
    ]
}

/// `FixtureMod.zip` when `zipped`, else a `package/` folder.
pub fn make_package(directory: &Path, zipped: bool) -> PathBuf {
    if zipped {
        let path = directory.join("FixtureMod.zip");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, data) in package_files() {
            archive.start_file(name, options).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap();
        return path;
    }
    let path = directory.join("package");
    for (name, data) in package_files() {
        let output = path.join(name);
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(output, data).unwrap();
    }
    path
}

pub fn make_mo2(directory: &Path) -> PathBuf {
    let root = directory.join("fixture-mo2");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("ModOrganizer.ini"),
        format!(
            "[General]\ngameName=Fallout 4\n[Settings]\nbase_directory={}\nmod_directory=%BASE_DIR%/mods\nprofiles_directory=%BASE_DIR%/profiles\n",
            root.display()
        ),
    )
    .unwrap();
    std::fs::write(root.join("categories.dat"), "1|Visuals||0\n").unwrap();
    for (name, data) in [("Base", "base"), ("Override", "override"), ("Disabled", "disabled")] {
        let folder = root.join("mods").join(name);
        std::fs::create_dir_all(folder.join("textures")).unwrap();
        std::fs::write(folder.join("textures/shared.txt"), data).unwrap();
        std::fs::write(
            folder.join("meta.ini"),
            "[General]\nversion=1.2\ncategory=1\nnotes=fixture\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("Fixture.esp"),
            "synthetic fixture; not a game plugin",
        )
        .unwrap();
        std::fs::write(folder.join("hidden.mohidden"), "hidden").unwrap();
    }
    std::fs::create_dir_all(root.join("mods/Visual_separator")).unwrap();
    for name in ["Default", "Alternate"] {
        let profile = root.join("profiles").join(name);
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("modlist.txt"),
            "# MO2 reverse order\n-Visual_separator\n-Disabled\n+Override\n+Base\n",
        )
        .unwrap();
        std::fs::write(profile.join("plugins.txt"), "*Fixture.esp\nDisabled.esp\n").unwrap();
        std::fs::write(profile.join("loadorder.txt"), "Fixture.esp\nDisabled.esp\n").unwrap();
        std::fs::write(profile.join("Fallout4.ini"), "[Fixture]\nvalue=unchanged\n").unwrap();
    }
    root
}

/// A temp directory holding an empty manager-owned library marker.
pub struct TempLibrary {
    pub dir: tempfile::TempDir,
    pub id: String,
}

impl TempLibrary {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = uuid_like();
        std::fs::write(
            dir.path().join(".modbox21-library.json"),
            format!("{{\"format\":1,\"id\":\"{id}\"}}"),
        )
        .unwrap();
        Self { dir, id }
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{:032x}", nanos)
}
