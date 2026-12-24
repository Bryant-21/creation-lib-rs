//! Decode game voice containers: FUZ -> XWM (+LIP) -> WAV. FUZ and XWM are decoded natively
//! (`crate::lip`, `crate::xwma`); OGG through `crate::decode`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::wwise_vorbis::convert_wem_file;

fn mkdir_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent).map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

fn write_xwm_as_wav(xwm: &[u8], wav_path: &Path, name: &Path) -> Result<PathBuf, String> {
    mkdir_parent(wav_path)?;
    let pcm = crate::xwma::decode(xwm).map_err(|e| format!("XWM decode failed for {}: {e}", name.display()))?;
    crate::xwma::write_wav(wav_path, &pcm)?;
    Ok(wav_path.to_path_buf())
}

pub fn decode_xwm(xwm_path: &Path, wav_path: &Path) -> Result<PathBuf, String> {
    let bytes = source_vfs::read(xwm_path).map_err(|e| format!("XWM not found: {}: {e}", xwm_path.display()))?;
    write_xwm_as_wav(&bytes, wav_path, xwm_path)
}

/// (LIP, XWM) of a FUZ; the LIP is empty for an audio-only FUZ.
fn read_fuz(fuz_path: &Path) -> Result<(Vec<u8>, Vec<u8>), String> {
    let bytes = source_vfs::read(fuz_path).map_err(|e| format!("FUZ not found: {}: {e}", fuz_path.display()))?;
    let lip = crate::lip::fuz_lip(&bytes).ok_or_else(|| format!("not a FUZ: {}", fuz_path.display()))?;
    let audio = crate::lip::fuz_audio(&bytes).unwrap_or_default();
    Ok((lip.to_vec(), audio.to_vec()))
}

fn write_lip(lip: &[u8], fuz_path: &Path, dir: &Path) -> Result<(), String> {
    if lip.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    fs::write(dir.join(format!("{}.lip", stem(fuz_path))), lip).map_err(|e| e.to_string())
}

/// Decode a FUZ into `<output_dir>/<stem>.xwm`, optionally keeping the LIP. Returns the XWM path.
pub fn decode_fuz(fuz_path: &Path, output_dir: &Path, keep_lip: bool) -> Result<PathBuf, String> {
    let (lip, audio) = read_fuz(fuz_path)?;
    fs::create_dir_all(output_dir).map_err(|e| e.to_string())?;
    let target = output_dir.join(format!("{}.xwm", stem(fuz_path)));
    fs::write(&target, audio).map_err(|e| e.to_string())?;
    if keep_lip {
        write_lip(&lip, fuz_path, output_dir)?;
    }
    Ok(target)
}

fn ogg_to_wav(source: &Path, target: &Path) -> Result<PathBuf, String> {
    mkdir_parent(target)?;
    crate::decode::decode_to_wav(source, target).map_err(|e| format!("Audio decode failed for {}: {e}", source.display()))?;
    Ok(target.to_path_buf())
}

/// Decode any supported voice container to WAV in `output_dir`. `.wav` is returned untouched;
/// `.xwm`/`.fuz` decode natively; `.ogg` is decoded natively; `.wem` is rebuilt as Ogg from the
/// codebook table in `wwise_codebooks` (the game executable) and then decoded.
pub fn decode_to_wav(
    path: &Path,
    output_dir: &Path,
    keep_lip: bool,
    wwise_codebooks: Option<&Path>,
) -> Result<PathBuf, String> {
    let target = output_dir.join(format!("{}.wav", stem(path)));
    let suffix = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    match suffix.as_deref() {
        Some("wav") => Ok(path.to_path_buf()),
        Some("xwm") => decode_xwm(path, &target),
        Some("fuz") => {
            let (lip, audio) = read_fuz(path)?;
            if keep_lip {
                write_lip(&lip, path, output_dir)?;
            }
            write_xwm_as_wav(&audio, &target, path)
        }
        Some("ogg") => ogg_to_wav(path, &target),
        Some("wem") => {
            let codebooks = wwise_codebooks.ok_or_else(|| {
                format!(
                    "decoding {} needs wwise_codebooks, the game executable holding them",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )
            })?;
            let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let ogg = tmp.path().join(format!("{}.ogg", stem(path)));
            convert_wem_file(path, &ogg, codebooks)?;
            ogg_to_wav(&ogg, &target)
        }
        _ => Err(format!(
            "Unsupported voice audio format: {}",
            path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default()
        )),
    }
}
