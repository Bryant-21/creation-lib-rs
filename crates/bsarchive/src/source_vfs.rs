//! A game's BA2/BSA archives as a [`source_vfs::Source`]: opened once, indexed once, read per file.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::archive_api::MountedArchive;

pub struct ArchiveSource {
    pub skipped: Vec<(PathBuf, String)>,
    archive_paths: Vec<PathBuf>,
    archives: Vec<MountedArchive>,
    /// Each archive's own modified time, which its members report.
    modified: Vec<std::time::SystemTime>,
    /// Sorted keys with the archive that wins for each (later archives override earlier ones).
    members: Vec<Member>,
}

/// `key` is the lowercase lookup key; `name` the same path with the archive's own case.
struct Member {
    key: Box<str>,
    archive: u32,
    entry: u32,
    name: Box<str>,
    size: u64,
}

impl ArchiveSource {
    pub fn open(archive_paths: &[PathBuf]) -> Result<Self, String> {
        let mut archives = Vec::with_capacity(archive_paths.len());
        let mut opened = Vec::with_capacity(archive_paths.len());
        let mut skipped = Vec::new();
        let mut members: Vec<Member> = Vec::new();
        let mut modified = Vec::with_capacity(archive_paths.len());
        for path in archive_paths {
            let (archive, file_sizes) = match MountedArchive::open(path) {
                Ok(archive) => archive,
                Err(error) => {
                    skipped.push((path.clone(), error));
                    continue;
                }
            };
            let index = archives.len() as u32;
            members.extend(file_sizes.into_iter().enumerate().map(|(entry, (m, size))| {
                let name = m.replace('\\', "/").trim_start_matches("./").trim_matches('/').to_owned();
                Member {
                    key: name.to_ascii_lowercase().into_boxed_str(),
                    archive: index,
                    entry: entry as u32,
                    name: name.into_boxed_str(),
                    size,
                }
            }));
            archives.push(archive);
            modified.push(std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH));
            opened.push(path.clone());
        }
        if archives.is_empty() {
            return Err(format!("no source archive could be opened ({} tried)", archive_paths.len()));
        }
        // A stable sort keeps archive order within a key, so the last duplicate is the override.
        members.sort_by(|a, b| a.key.cmp(&b.key));
        let mut winners: Vec<Member> = Vec::with_capacity(members.len());
        for member in members {
            match winners.last_mut() {
                Some(last) if last.key == member.key => *last = member,
                _ => winners.push(member),
            }
        }
        Ok(Self { skipped, archive_paths: opened, archives, modified, members: winners })
    }

    /// Opens `archive_paths` and mounts them at `root` for as long as the guard lives; returns the
    /// file count and the archives that could not be opened.
    pub fn mount(
        root: &Path,
        archive_paths: &[PathBuf],
    ) -> Result<(source_vfs::MountGuard, usize, Vec<(PathBuf, String)>), String> {
        let mut source = Self::open(archive_paths)?;
        let files = source.members.len();
        let skipped = std::mem::take(&mut source.skipped);
        Ok((source_vfs::mount(root, Arc::new(source)), files, skipped))
    }

    pub fn file_count(&self) -> usize {
        self.members.len()
    }

    fn find(&self, key: &str) -> Option<u32> {
        self.member(key).map(|m| m.archive)
    }

    fn member(&self, key: &str) -> Option<&Member> {
        self.members.binary_search_by(|m| (*m.key).cmp(key)).ok().map(|i| &self.members[i])
    }

    fn start_of(&self, prefix: &str) -> usize {
        self.members.partition_point(|m| *m.key < *prefix)
    }
}

impl source_vfs::Source for ArchiveSource {
    fn read(&self, key: &str) -> io::Result<Vec<u8>> {
        let member = self.member(key).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let index = member.archive as usize;
        self.archives[index]
            .read(member.entry, key, None)
            .map_err(|e| io::Error::other(format!("{}!{key}: {e}", self.archive_paths[index].display())))
    }

    fn read_head(&self, key: &str, len: usize) -> io::Result<Vec<u8>> {
        let member = self.member(key).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let index = member.archive as usize;
        self.archives[index]
            .read(member.entry, key, Some(len))
            .map_err(|e| io::Error::other(format!("{}!{key}: {e}", self.archive_paths[index].display())))
    }

    fn has_file(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    fn size(&self, key: &str) -> io::Result<u64> {
        self.member(key).map(|m| m.size).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn modified(&self, key: &str) -> io::Result<std::time::SystemTime> {
        self.find(key).map(|i| self.modified[i as usize]).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn has_dir(&self, key: &str) -> bool {
        let prefix = if key.is_empty() { String::new() } else { format!("{key}/") };
        self.members.get(self.start_of(&prefix)).is_some_and(|m| m.key.starts_with(&prefix))
    }

    fn keys_under(&self, prefix: &str) -> Vec<&str> {
        self.members[self.start_of(prefix)..]
            .iter()
            .take_while(|m| m.key.starts_with(prefix))
            .map(|m| &*m.name)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounted_dds_is_buffered_and_loose_override_streams_with_the_same_receipt() {
        use regen_core::{DataPath, JobKey, JobKind, JobRef, Sink};

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("in.ba2");
        std::fs::copy("data/fo4_dds_test/in.ba2", &archive).unwrap();
        let root = dir.path().join("mounted");
        let (_mount, _, skipped) = ArchiveSource::mount(&root, std::slice::from_ref(&archive)).unwrap();
        assert!(skipped.is_empty());
        let path = source_vfs::walk_files(&root).into_iter().next().unwrap();
        let bytes = source_vfs::read(&path).unwrap();
        let threshold = 1024 * 1024;
        assert!(bytes.starts_with(b"DDS ") && bytes.len() as u64 > threshold);
        let at = DataPath::new("Textures/copy.dds").unwrap();
        let by = JobRef { kind: JobKind::TextureGroup, key: JobKey::new(JobKind::TextureGroup, b"copy", &[]) };
        let expected = Sink::loose(dir.path().join("reference")).put(&at, &bytes, by).unwrap();
        for loose in [false, true] {
            if loose {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, &bytes).unwrap();
            }
            let source = source_vfs::open_copy(&path, 148, threshold).unwrap();
            assert_eq!(source.body.is_some(), loose);
            let out = dir.path().join(if loose { "loose" } else { "archive" });
            let sink = Sink::loose(out.clone());
            assert_eq!(sink.put_copy(&at, source, by).unwrap(), expected);
            assert_eq!(std::fs::read(out.join(at.as_str())).unwrap(), bytes);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::OpenOptions::new().write(true).open(archive).unwrap().set_len(0).unwrap();
        assert!(source_vfs::open_copy(&path, 148, threshold).is_err());
    }

    #[test]
    fn mounted_archives_read_in_place_and_later_archives_win() {
        let dir = tempfile::tempdir().unwrap();
        let pack = |name: &str, files: &[(&str, &[u8])]| {
            let staging = dir.path().join(format!("staging_{name}"));
            for (rel, bytes) in files {
                let path = staging.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            let archive = dir.path().join(name);
            crate::archive_api::pack_archive_impl(&staging, &archive, "fo4", true, 6, false, None, None, vec![], vec![])
                .unwrap();
            archive
        };
        let main = pack("Test - Main.ba2", &[("meshes/a/one.nif", b"one"), ("meshes/a/two.nif", b"old"), ("meshes/a/Big.NIF", b"big")]);
        let update = pack("Test - Update.ba2", &[("meshes/a/two.nif", b"new")]);

        let root = dir.path().join("extracted");
        let broken = dir.path().join("Test - Invalidation.bsa");
        std::fs::write(&broken, b"BSA\0garbage").unwrap();
        let (_guard, files, skipped) = ArchiveSource::mount(&root, &[main, broken.clone(), update]).unwrap();
        assert_eq!(files, 3);
        assert_eq!(skipped.len(), 1, "an unreadable archive is skipped, not fatal");
        assert_eq!(source_vfs::read(root.join("Meshes\\A\\One.nif")).unwrap(), b"one");
        assert_eq!(source_vfs::read(root.join("meshes/a/two.nif")).unwrap(), b"new", "the update archive overrides");
        let mut names: Vec<_> = source_vfs::read_dir(root.join("meshes/a"))
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_ascii_lowercase())
            .collect();
        names.sort();
        // The fo4 packer lowercases names, so this archive can't show case being kept.
        assert_eq!(names, ["big.nif", "one.nif", "two.nif"]);
        assert_eq!(source_vfs::read(root.join("meshes/a/big.nif")).unwrap(), b"big");
        assert_eq!(source_vfs::len(root.join("meshes/a/two.nif")).unwrap(), 3, "size from the index");
        let update_time = std::fs::metadata(dir.path().join("Test - Update.ba2")).unwrap().modified().unwrap();
        assert_eq!(source_vfs::modified(root.join("meshes/a/two.nif")).unwrap(), update_time, "the winning archive's time");
    }
}
