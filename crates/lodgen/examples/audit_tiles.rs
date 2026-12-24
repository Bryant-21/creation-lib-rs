use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().expect("usage: audit_tiles <objects dir> <out.json>"));
    let out = PathBuf::from(args.next().expect("usage: audit_tiles <objects dir> <out.json>"));
    let (summary, audits) = lodgen_native::audit::audit_dir(&dir)?;
    std::fs::write(&out, serde_json::to_vec_pretty(&serde_json::json!({ "summary": summary, "tiles": audits }))?)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
