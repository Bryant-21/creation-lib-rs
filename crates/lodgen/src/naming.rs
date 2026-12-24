pub fn btr(world: &str, level: i32, x: i32, y: i32) -> String {
    format!("Meshes\\Terrain\\{world}\\{world}.{level}.{x}.{y}.btr")
}

pub fn bto(world: &str, level: i32, x: i32, y: i32, season: &str) -> String {
    format!("Meshes\\Terrain\\{world}\\Objects\\{world}.{level}.{x}.{y}{season}.bto")
}

pub fn terrain_diffuse(world: &str, level: i32, x: i32, y: i32, season: &str) -> String {
    format!("Textures\\Terrain\\{world}\\{world}.{level}.{x}.{y}{season}.dds")
}

pub fn terrain_msn(world: &str, level: i32, x: i32, y: i32, season: &str) -> String {
    format!("Textures\\Terrain\\{world}\\{world}.{level}.{x}.{y}{season}_msn.dds")
}

pub fn terrain_rmaos(world: &str, level: i32, x: i32, y: i32, season: &str) -> String {
    format!("Textures\\Terrain\\{world}\\{world}.{level}.{x}.{y}{season}_rmaos.dds")
}

pub fn terrain_glow(world: &str, level: i32, x: i32, y: i32, season: &str) -> String {
    format!("Textures\\Terrain\\{world}\\{world}.{level}.{x}.{y}{season}_g.dds")
}

pub fn lodsettings(world: &str) -> String {
    format!("LODSettings\\{world}.lod")
}

pub fn object_atlas(world: &str) -> String {
    format!("Textures\\Terrain\\{world}\\Objects\\{world}.Objects.dds")
}

pub fn btt(world: &str, level: i32, x: i32, y: i32) -> String {
    format!("Meshes\\Terrain\\{world}\\Trees\\{world}.{level}.{x}.{y}.btt")
}

pub fn tree_list(world: &str) -> String {
    format!("Meshes\\Terrain\\{world}\\Trees\\{world}.lst")
}

pub fn billboard_atlas(world: &str) -> String {
    format!("Textures\\Terrain\\LODGen\\{world}\\{world}TreeLod.dds")
}

pub fn billboard_manifest(world: &str) -> String {
    format!("{world}_billboard_manifest.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_the_engine_layout() {
        assert_eq!(btr("DLC03FarHarbor", 16, -25, -11), "Meshes\\Terrain\\DLC03FarHarbor\\DLC03FarHarbor.16.-25.-11.btr");
        assert_eq!(terrain_diffuse("Commonwealth", 4, 0, 0, ".Winter"), "Textures\\Terrain\\Commonwealth\\Commonwealth.4.0.0.Winter.dds");
        assert_eq!(bto("W", 4, 0, 0, "Winter"), "Meshes\\Terrain\\W\\Objects\\W.4.0.0Winter.bto");
    }
}
