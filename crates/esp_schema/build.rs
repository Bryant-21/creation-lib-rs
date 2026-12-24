fn main() {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    let out_dir =
        std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR was not set"));
    for game in ["oblivion", "fo3", "fnv", "fo4", "skyrimse", "fo76", "starfield"] {
        let path = format!("generated/{game}.json");
        println!("cargo:rerun-if-changed={path}");
        let json = std::fs::read(&path).expect("failed to read embedded schema");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder
            .write_all(&json)
            .expect("failed to compress schema");
        let compressed = encoder
            .finish()
            .expect("failed to finish schema compression");
        std::fs::write(out_dir.join(format!("{game}.json.gz")), compressed)
            .expect("failed to write compressed schema");
    }
}
