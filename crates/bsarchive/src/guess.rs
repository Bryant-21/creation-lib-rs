use crate::cc;
use core::mem;
use std::io::Read;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileFormat {
    TES4,
    FO4,
}

const BSA: u32 = cc::make_four(b"BSA");
const BTDX: u32 = cc::make_four(b"BTDX");

/// Guesses the archive format for a source. Does not guarantee a well-formed archive: it only reports the format the source
/// would have if it were one.
#[allow(clippy::module_name_repetitions)]
pub fn guess_format<In>(source: &mut In) -> Option<FileFormat>
where
    In: ?Sized + Read,
{
    let mut buf = [0u8; mem::size_of::<u32>()];
    source.read_exact(&mut buf).ok()?;
    let magic = u32::from_le_bytes(buf);
    match magic {
        BSA => Some(FileFormat::TES4),
        BTDX => Some(FileFormat::FO4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::FileFormat;
    use anyhow::Context as _;
    use std::{fs::File, path::Path};

    #[test]
    fn guess() -> anyhow::Result<()> {
        let root = Path::new("data/common_guess_test");
        let tests = [(FileFormat::TES4, "tes4.bsa"), (FileFormat::FO4, "fo4.ba2")];

        for (format, file_name) in tests {
            let mut file = File::open(root.join(file_name))
                .with_context(|| format!("failed to open file: {file_name}"))?;
            let guess = crate::guess_format(&mut file);
            assert_eq!(guess, Some(format));
        }

        Ok(())
    }
}
