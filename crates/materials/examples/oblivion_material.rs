use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 3 && args.len() != 5 {
        return Err("Usage: oblivion_material <extracted directory> <new output Data directory> [recipe asset-prefix]".into());
    }
    if args.len() == 5 {
        let input = Path::new(&args[1]);
        let export = serde_json::from_slice(&std::fs::read(input.join("manifest.json"))?)?;
        let normalized = materials_native::unreal::normalize_export(&export, args[3].to_str().ok_or("Invalid recipe")?)?;
        let manifest = input.join("normalized.json");
        std::fs::write(&manifest, serde_json::to_vec_pretty(&normalized)?)?;
        return materials_native::unreal::convert_nnrm_file(&manifest, Path::new(&args[2]), args[4].to_str().ok_or("Invalid prefix")?);
    }
    materials_native::unreal::convert_nnrm(Path::new(&args[1]), Path::new(&args[2]), "B21_OblivionPrototype/sewermanholecover01")
}
