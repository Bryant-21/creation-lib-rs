#[test]
fn invalid_plugin_path_is_reported_as_hard_error() {
    let session = world_renderer_native::model::WorldSession {
        game: world_renderer_native::model::SupportedGame::Fo4,
        plugin_paths: vec!["Z:/missing/Missing.esm".to_string()],
        data_paths: Vec::new(),
        archive_paths: Vec::new(),
    };
    let err = world_renderer_native::records::list_worldspaces(&session).unwrap_err();

    assert!(err.to_string().contains("Missing.esm"));
}

#[test]
fn asset_cache_key_normalizes_mesh_paths() {
    let key_a = world_renderer_native::assets::AssetCacheKey::new("Meshes\\Foo\\Bar.NIF", "loose:");
    let key_b = world_renderer_native::assets::AssetCacheKey::new("meshes/foo/bar.nif", "loose:");

    assert_eq!(key_a, key_b);
}

#[test]
fn missing_model_generates_warning_packet() {
    let session = world_renderer_native::model::WorldSession::synthetic("fo4");
    let mut scene = world_renderer_native::fixtures::tiny_scene();
    scene.instances[1].model_path = "meshes/missing/not_found.nif".to_string();

    let report =
        world_renderer_native::geometry::prepare_scene_geometry(&session, &mut scene).unwrap();
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.code == "missing_model")
    );
}
