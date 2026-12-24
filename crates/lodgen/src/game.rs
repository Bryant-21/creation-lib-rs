pub enum GameMode {
    Fo4,
}

pub struct Game {
    pub mode: GameMode,
}

impl Game {
    pub fn fo4() -> Self {
        Self { mode: GameMode::Fo4 }
    }

    pub fn cell_size(&self) -> i32 {
        4096
    }

    pub fn posts_per_cell(&self) -> i32 {
        33
    }

    pub fn units_per_post(&self) -> i32 {
        128
    }

    pub fn lod_levels(&self) -> [i32; 4] {
        [4, 8, 16, 32]
    }

    pub fn max_vertices(&self) -> u32 {
        65535
    }

    pub fn max_triangles(&self) -> u64 {
        4_294_967_295
    }
}
