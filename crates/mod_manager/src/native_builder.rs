//! Build, cache and validation of the project filespace DLL (`modbox_vfs.dll`).

use crate::encoding;
use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::op::Op;
use crate::pe_metadata::pe_machine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const PAYLOAD_FILES: [&str; 3] = [
    "modbox_vfs.dll",
    "MinHook-LICENSE.txt",
    "Project-LICENSE.txt",
];

/// Runs one build step; the production runner is [`run_command`].
pub type CommandRunner<'a> = &'a dyn Fn(&[String], &Op) -> Result<()>;

/// Where the filespace comes from. The host supplies the paths (`HostPaths`).
#[derive(Debug, Clone)]
pub struct Builder {
    /// C++ sources, fingerprinted into the build receipt.
    pub source: PathBuf,
    /// Payload shipped with a packaged app; used instead of building when `frozen`.
    pub packaged: PathBuf,
    /// Development build cache holding one generation folder per build plus `<fingerprint>.json`.
    pub cache: PathBuf,
    pub frozen: bool,
    /// `None` searches `search_path`.
    pub cmake: Option<PathBuf>,
    /// Where to look for `cmake`; `None` is the process `PATH`.
    pub search_path: Option<std::ffi::OsString>,
}

/// Exclusive lease on `<root>/build.lock`; released on drop.
pub struct BuildLock(#[allow(dead_code)] File);

pub fn build_lock(root: &Path, op: &Op) -> Result<BuildLock> {
    reject_links(root)?;
    std::fs::create_dir_all(root)?;
    let path = root.join("build.lock");
    reject_links(&path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)?;
    if file.metadata()?.len() == 0 {
        file.write_all(b"0")?;
        file.flush()?;
    }
    let start = Instant::now();
    loop {
        op.check()?;
        if file.try_lock().is_ok() {
            return Ok(BuildLock(file));
        }
        if start.elapsed() > Duration::from_secs(60) {
            return Err(Error::invalid(
                "Another app instance is building the project filespace. Retry shortly.",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn files_under(root: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            files_under(&path, found)?;
        } else if path.is_file() {
            found.push(path);
        }
    }
    Ok(())
}

/// Digest of the relative names and bytes of every source file, in Windows path order.
pub fn source_fingerprint(source: &Path) -> Result<String> {
    let mut paths = Vec::new();
    files_under(source, &mut paths)?;
    let relative = |path: &Path| -> Vec<String> {
        path.strip_prefix(source)
            .unwrap_or(path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    paths.sort_by_cached_key(|path| {
        relative(path)
            .iter()
            .map(|part| part.to_lowercase())
            .collect::<Vec<_>>()
    });
    let mut digest = Sha256::new();
    digest.update(b"ModBox21 native filespace ABI1 /MT x64\n");
    for path in paths {
        digest.update(relative(&path).join("\\").as_bytes());
        digest.update(std::fs::read(&path)?);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn read_json(path: &Path) -> Result<Value> {
    encoding::parse_json(&std::fs::read_to_string(path)?)
}

fn sha256_of(path: &Path) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(std::fs::read(path)?)))
}

/// Pointer text `{"generation": <32 lowercase hex>}`, or the error that means "no current build".
fn generation_of(pointer: &Path) -> Result<String> {
    if !pointer.is_file() || std::fs::metadata(pointer)?.len() > 4096 {
        return Err(Error::invalid("No current native build."));
    }
    let record = read_json(pointer)?;
    let generation = record["generation"].as_str().unwrap_or("");
    if generation.len() != 32
        || !generation
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(Error::invalid("Invalid native build pointer."));
    }
    Ok(generation.to_owned())
}

fn find_on_path(program: &str, search: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let names = [format!("{program}.exe"), program.to_owned()];
    let search = search
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&search)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
}

impl Builder {
    pub fn source_fingerprint(&self) -> Result<String> {
        source_fingerprint(&self.source)
    }

    /// Checks a built payload folder against its receipt and, in a checkout, the current source.
    pub fn validate(&self, root: &Path, op: &Op) -> Result<PathBuf> {
        let root = std::path::absolute(root)?;
        reject_links(&root)?;
        let receipt = root.join("native-receipt.json");
        reject_links(&receipt)?;
        for name in PAYLOAD_FILES {
            reject_links(&root.join(name))?;
        }
        if !receipt.is_file() || std::fs::metadata(&receipt)?.len() > 4096 {
            return Err(Error::invalid(
                "The app's project filespace payload is missing its build receipt.",
            ));
        }
        let record = read_json(&receipt)?;
        if record["abi"] != 1 || (!self.frozen && record["source"] != self.source_fingerprint()?) {
            return Err(Error::invalid(
                "The app's native filespace build differs from its source version. Repair/rebuild this app.",
            ));
        }
        for name in PAYLOAD_FILES {
            op.check()?;
            let path = root.join(name);
            if !path.is_file()
                || std::fs::metadata(&path)?.len() > 16 * 1024 * 1024
                || record[name] != sha256_of(&path)?
            {
                return Err(Error::invalid(format!(
                    "The project's native filespace payload is missing/corrupt: {name}"
                )));
            }
        }
        if pe_machine(root.join(PAYLOAD_FILES[0]))? != 0x8664 {
            return Err(Error::invalid(
                "The project's native filespace must be x64.",
            ));
        }
        Ok(root)
    }

    /// The validated payload folder: the packaged one, else the cached build for the current
    /// source (compiled once, then repeated use needs no compiler).
    pub fn ensure(&self, run: CommandRunner<'_>, op: &Op) -> Result<PathBuf> {
        if !cfg!(windows) {
            return Err(Error::invalid("Project filespace requires x64 Windows."));
        }
        if self.frozen {
            return self.validate(&self.packaged, op);
        }
        let cache = std::path::absolute(&self.cache)?;
        let fingerprint = self.source_fingerprint()?;
        let _lock = build_lock(&cache, op)?;
        let pointer = cache.join(format!("{fingerprint}.json"));
        reject_links(&pointer)?;
        let cached = generation_of(&pointer)
            .and_then(|generation| self.validate(&cache.join(generation), op));
        match cached {
            Ok(root) => return Ok(root),
            Err(Error::Invalid(_) | Error::Io(_)) => op.check()?,
            Err(error) => return Err(error),
        }
        let cmake = self
            .cmake
            .clone()
            .or_else(|| find_on_path("cmake", self.search_path.as_deref()))
            .ok_or_else(|| {
                Error::invalid(
                    "Development needs CMake and MSVC x64 BuildTools to build the project filespace. Packaged apps include it.",
                )
            })?;
        // One build tree for every source version (the build lock serializes it): a source change then
        // rebuilds incrementally instead of a fresh configure + full build that can pass the time limit.
        let build = cache.join("b").join("current");
        op.report(
            None,
            "Building this project's native virtual filespace (offline)",
        );
        let text = |path: &Path| path.to_string_lossy().into_owned();
        run(
            &[
                text(&cmake),
                "-S".into(),
                text(&self.source),
                "-B".into(),
                text(&build),
                "-G".into(),
                "Visual Studio 18 2026".into(),
                "-A".into(),
                "x64".into(),
                "-DMODBOX_VFS_TESTING=OFF".into(),
            ],
            op,
        )?;
        run(
            &[
                text(&cmake),
                "--build".into(),
                text(&build),
                "--config".into(),
                "Release".into(),
            ],
            op,
        )?;
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let root = cache.join(&generation);
        std::fs::create_dir(&root)?;
        let inputs = [
            build.join("Release").join(PAYLOAD_FILES[0]),
            self.source
                .join("vendor")
                .join("minhook")
                .join("LICENSE.txt"),
            self.source.join("LICENSE.txt"),
        ];
        for (input, name) in inputs.iter().zip(PAYLOAD_FILES) {
            op.check()?;
            reject_links(input)?;
            reject_links(&root.join(name))?;
            std::fs::copy(input, root.join(name))?;
        }
        let mut receipt = json!({"abi": 1, "source": fingerprint});
        for name in PAYLOAD_FILES {
            receipt[name] = json!(sha256_of(&root.join(name))?);
        }
        std::fs::write(root.join("native-receipt.json"), receipt.to_string())?;
        self.validate(&root, op)?;
        op.check()?;
        let temporary = cache.join(format!("{generation}.json"));
        std::fs::write(&temporary, json!({"generation": generation}).to_string())?;
        std::fs::rename(&temporary, &pointer)?;
        Ok(root)
    }
}

/// Runs a build tool to completion, killing its whole process tree on cancel or after 240 s.
#[cfg(windows)]
pub fn run_command(argv: &[String], op: &Op) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut output = tempfile::tempfile()?;
    let mut errors = tempfile::tempfile()?;
    let mut child = crate::read_process::ReadProcess::new(argv, &output, &errors)?;
    let waited = (|| {
        let start = Instant::now();
        loop {
            if let Some(code) = child.poll()? {
                return Ok(code);
            }
            op.check()?;
            if start.elapsed() > Duration::from_secs(240) {
                return Err(Error::invalid(
                    "Native filespace build exceeded four minutes.",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })();
    let closed = child.close();
    let code = waited?;
    closed?;
    if code != 0 {
        let mut bytes = Vec::new();
        for stream in [&mut errors, &mut output] {
            stream.seek(SeekFrom::Start(0))?;
            Read::by_ref(stream).take(32000).read_to_end(&mut bytes)?;
        }
        let text = String::from_utf8_lossy(&bytes);
        let skip = text.chars().count().saturating_sub(8000);
        let detail: String = text.chars().skip(skip).collect();
        return Err(Error::invalid(format!(
            "Project filespace build failed: {detail}"
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn run_command(_: &[String], _: &Op) -> Result<()> {
    Err(Error::invalid("Project filespace requires x64 Windows."))
}
