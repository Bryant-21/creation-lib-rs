use std::path::PathBuf;

use dear_app::imgui::{Condition, Context, Ui};
use dear_imguizmo::Operation;
use glam::camera::rh::proj::directx;
use glam::camera::rh::view::look_at_mat4;
use glam::{Mat4, Vec3};
use ui_kit::gizmo::{
    CubeOrbit, GizmoInput, GizmoManager, camera_to_cube_view, cube_orbit_from_view,
};
use ui_kit::screenshot;

const WIDTH: u32 = 800;
const HEIGHT: u32 = 600;

#[test]
fn cube_view_puts_the_z_up_eye_on_the_y_up_axis() {
    let view = camera_to_cube_view(Vec3::new(0.0, -10.0, 0.0));
    let eye = view.inverse().w_axis.truncate();
    assert!(eye.abs_diff_eq(Vec3::new(0.0, 0.0, 10.0), 1e-5), "eye {eye:?}");
}

#[test]
fn cube_orbit_recovers_the_camera_angles() {
    for (elevation, azimuth) in [(-30.0f32, -120.0f32), (0.0, 0.0), (45.0, 60.0), (89.0, 170.0)] {
        let (el, az) = (elevation.to_radians(), azimuth.to_radians());
        let eye_from_target = Vec3::new(el.cos() * az.cos(), el.cos() * az.sin(), el.sin()) * 7.0;
        let orbit = cube_orbit_from_view(camera_to_cube_view(eye_from_target))
            .expect("eye is off the target");
        let expected = CubeOrbit { elevation_deg: elevation, azimuth_deg: azimuth };
        assert!((orbit.elevation_deg - expected.elevation_deg).abs() < 1e-3, "{orbit:?}");
        assert!((orbit.azimuth_deg - expected.azimuth_deg).abs() < 1e-3, "{orbit:?}");
    }
}

#[test]
fn gizmo_frame_renders_a_screenshot() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::var_os("U2_GIZMO_SCREENSHOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| tempfile::tempdir().expect("tempdir").keep().join("gizmo.png"));

    let eye = Vec3::new(3.0, -4.0, 2.5);
    let mut manager = GizmoManager::default();
    manager.set_operation(Operation::TRANSLATE);
    let input = GizmoInput {
        view: look_at_mat4(eye, Vec3::ZERO, Vec3::Z),
        projection: directx::perspective(45f32.to_radians(), WIDTH as f32 / HEIGHT as f32, 0.1, 100.0),
        viewport: [0.0, 0.0, WIDTH as f32, HEIGHT as f32],
        selected_world: Some(Mat4::IDENTITY),
        eye_from_target: eye,
        distance: eye.length(),
    };

    let mut ctx = Context::create();
    ctx.set_ini_filename(None::<PathBuf>)?;
    let mut draw = |ui: &Ui| {
        ui.window("Gizmo")
            .position([0.0, 0.0], Condition::Always)
            .size([WIDTH as f32, HEIGHT as f32], Condition::Always)
            .build(|| {
                manager.draw(ui, &input);
            });
    };
    if let Err(err) = screenshot::render_png(&out, &mut ctx, (WIDTH, HEIGHT), 12, [0.12, 0.12, 0.13, 1.0], &mut draw) {
        if err.downcast_ref::<dear_app::wgpu::RequestAdapterError>().is_some() {
            eprintln!("skipping gizmo screenshot, no GPU adapter: {err}");
            return Ok(());
        }
        return Err(err);
    }

    let pixels = image::ImageReader::open(&out)?.decode()?.to_rgba8();
    let saturated = pixels
        .pixels()
        .filter(|p| {
            let [r, g, b, _] = p.0;
            r.max(g).max(b) - r.min(g).min(b) > 100
        })
        .count();
    assert!(saturated > 300, "only {saturated} saturated pixels in {}", out.display());
    Ok(())
}
