use dear_app::imgui::Ui;
use dear_imguizmo::{GuizmoContext, Mode, Operation};
use glam::camera::rh::view::look_at_mat4;
use glam::{Mat4, Vec3};

pub const CUBE_SIZE: f32 = 128.0;
const CUBE_BACKGROUND: u32 = 0x1010_1010;

// Z-up world to ImGuizmo's Y-up: (x, y, z) -> (x, z, -y).
const Z_UP_TO_Y_UP: Mat4 = Mat4::from_cols_array(&[
    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0,
]);
// Y-up back to Z-up: (x, y, z) -> (x, -z, y).
const Y_UP_TO_Z_UP: Mat4 = Mat4::from_cols_array(&[
    1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0,
]);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CubeOrbit {
    pub elevation_deg: f32,
    pub azimuth_deg: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct GizmoInput {
    pub view: Mat4,
    pub projection: Mat4,
    /// Screen-space x, y, width, height of the viewport panel.
    pub viewport: [f32; 4],
    pub selected_world: Option<Mat4>,
    /// Camera eye minus camera target, in Z-up world space.
    pub eye_from_target: Vec3,
    pub distance: f32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GizmoOutput {
    /// The selected node's new world transform, when the gizmo moved it this frame.
    pub manipulated: Option<Mat4>,
    pub cube_orbit: Option<CubeOrbit>,
    pub using: bool,
}

pub struct GizmoManager {
    pub operation: Operation,
    pub mode: Mode,
    pub enabled: bool,
    /// The manipulate gizmo is shown only after W/E/R, until Escape or deselect.
    pub manipulate_active: bool,
    /// Steps of a drag: units for a translation; the first value is degrees for a rotation and a factor for a scale.
    pub snap: Option<[f32; 3]>,
    cube_view: Option<Mat4>,
}

impl Default for GizmoManager {
    fn default() -> Self {
        Self {
            operation: Operation::TRANSLATE,
            mode: Mode::Local,
            enabled: true,
            manipulate_active: false,
            snap: None,
            cube_view: None,
        }
    }
}

impl GizmoManager {
    pub fn set_operation(&mut self, operation: Operation) {
        self.operation = operation;
        self.manipulate_active = true;
    }

    pub fn deactivate_manipulate(&mut self) {
        self.manipulate_active = false;
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub fn draw(&mut self, ui: &Ui, input: &GizmoInput) -> GizmoOutput {
        if !self.enabled {
            return GizmoOutput::default();
        }
        let [x, y, width, height] = input.viewport;
        let gizmo = GuizmoContext::new().begin_frame(ui);
        gizmo.set_orthographic(false);
        gizmo.set_drawlist_window();
        gizmo.set_rect(x, y, width, height);

        let mut out = GizmoOutput::default();
        if let Some(selected) = input.selected_world.filter(|_| self.manipulate_active) {
            let mut world = selected;
            let changed = gizmo.manipulate(
                &input.view,
                &input.projection,
                self.operation,
                self.mode,
                &mut world,
                None,
                self.snap.as_ref(),
                None,
                None,
            );
            if changed {
                out.manipulated = Some(world);
            }
        }

        let cube = self
            .cube_view
            .get_or_insert_with(|| camera_to_cube_view(input.eye_from_target));
        let before = cube.to_cols_array();
        // The plain `view_manipulate` mirrors the cube until something has been manipulated: it goes by that projection.
        gizmo.view_manipulate_with_camera(
            cube,
            &input.projection,
            self.operation,
            self.mode,
            &mut { Mat4::IDENTITY },
            input.distance,
            [x + width - CUBE_SIZE, y],
            [CUBE_SIZE, CUBE_SIZE],
            CUBE_BACKGROUND,
        );
        if cube.to_cols_array() != before {
            out.cube_orbit = cube_orbit_from_view(*cube);
        } else {
            *cube = camera_to_cube_view(input.eye_from_target);
        }
        out.using = gizmo.is_using();
        out
    }
}

pub fn camera_to_cube_view(eye_from_target: Vec3) -> Mat4 {
    let eye_yup = (Z_UP_TO_Y_UP * eye_from_target.extend(1.0)).truncate();
    look_at_mat4(eye_yup, Vec3::ZERO, Vec3::Y)
}

/// `None` when the eye sits on the target.
pub fn cube_orbit_from_view(view: Mat4) -> Option<CubeOrbit> {
    let eye_yup = view.inverse().w_axis.truncate();
    let diff = (Y_UP_TO_Z_UP * eye_yup.extend(0.0)).truncate();
    let dist = diff.length();
    (dist > 1e-6).then(|| CubeOrbit {
        elevation_deg: (diff.z / dist).clamp(-1.0, 1.0).asin().to_degrees(),
        azimuth_deg: diff.y.atan2(diff.x).to_degrees(),
    })
}
