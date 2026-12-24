/// `\` -> `/`, trimmed, ASCII-lowercased.
pub fn to_forward_lower(path: &str) -> String {
    path.trim().replace('\\', "/").to_ascii_lowercase()
}

/// `\` -> `/`, trimmed, leading `/` removed, case kept.
pub fn to_forward_keep_case(path: &str) -> String {
    path.replace('\\', "/")
        .trim()
        .trim_start_matches('/')
        .to_string()
}

/// `/` -> `\`, ASCII-lowercased: the engine / Creation Kit form.
pub fn to_engine_backslash_lower(path: &str) -> String {
    path.replace('/', "\\").to_ascii_lowercase()
}

/// True for the game-folder names that prefix converted asset paths. Not "oblivion": Oblivion ships its Oblivion-plane
/// assets in a real `oblivion` folder (`meshes\oblivion\architecture\citadel`), which its records name.
pub fn is_known_asset_prefix(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "fo4" | "fo76" | "fnv" | "fo3" | "skyrim" | "skyrimse" | "starfield"
    )
}

/// True when `data[start..]` begins with a (DLC / BYOH) `LOD` directory, case-insensitively.
pub fn is_lod_path_start(data: &[u8], start: usize) -> bool {
    [
        b"LOD\\".as_slice(),
        b"LOD/".as_slice(),
        b"DLC01\\LOD\\".as_slice(),
        b"DLC01/LOD/".as_slice(),
        b"DLC02\\LOD\\".as_slice(),
        b"DLC02/LOD/".as_slice(),
        b"DLC03\\LOD\\".as_slice(),
        b"DLC03/LOD/".as_slice(),
        b"DLC04\\LOD\\".as_slice(),
        b"DLC04/LOD/".as_slice(),
        b"BYOH\\LOD\\".as_slice(),
        b"BYOH/LOD/".as_slice(),
        b"_BYOH\\LOD\\".as_slice(),
        b"_BYOH/LOD/".as_slice(),
    ]
    .iter()
    .any(|prefix| {
        data.get(start..start + prefix.len())
            .is_some_and(|haystack| haystack.eq_ignore_ascii_case(prefix))
    })
}
