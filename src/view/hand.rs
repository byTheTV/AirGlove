use super::{ACCENT, BACK, MUTED, WARNING};
use crate::{app::AirGlove, motion::SPREAD};
use eframe::egui::{Color32, Mesh, Pos2, Sense, Shape, Ui, Vec2, vec2};
use glam::{Quat, Vec3, vec3};
use std::sync::LazyLock;

pub(super) const HEIGHT: f32 = 252.;
const FABRIC: Color32 = Color32::from_rgb(99, 138, 158);
const JOINT: Color32 = Color32::from_rgb(58, 83, 101);
const RUBBER: Color32 = Color32::from_rgb(45, 67, 81);
const WRIST_JOINT: Vec3 = vec3(0., -47., 0.);
const SIDES: usize = 14;
static CIRCLE: LazyLock<[(f32, f32); SIDES]> = LazyLock::new(|| {
    std::array::from_fn(|i| (std::f32::consts::TAU * i as f32 / SIDES as f32).sin_cos())
});

const PINCH_CONTACT: Vec3 = vec3(-44., 30., -23.);

fn reach_fingertip(joints: &mut [Vec3], lengths: &[f32], target: Vec3) {
    let base = joints[0];
    let tip = joints.len() - 1;
    for _ in 0..16 {
        joints[tip] = target;
        for i in (0..tip).rev() {
            let direction = (joints[i] - joints[i + 1]).normalize_or_zero();
            joints[i] = joints[i + 1] + direction * lengths[i];
        }
        joints[0] = base;
        for i in 0..tip {
            let direction = (joints[i + 1] - joints[i]).normalize_or_zero();
            joints[i + 1] = joints[i] + direction * lengths[i];
        }
        if joints[tip].distance_squared(target) <= 0.015 {
            break;
        }
    }
}

pub(super) fn channel_color(valid: Option<u8>, channel: usize) -> Color32 {
    match valid {
        Some(mask) if mask & (1 << channel) != 0 => ACCENT,
        Some(_) => WARNING,
        None => MUTED,
    }
}

#[derive(Clone, Copy)]
struct Vertex {
    screen: Pos2,
    depth: f32,
    color: Color32,
}

struct Scene {
    view: Quat,
    articulation: Quat,
    center: Pos2,
    scale: f32,
    vertices: Vec<Vertex>,
    faces: Vec<(f32, [u32; 3])>,
}

impl Scene {
    fn vertex(&mut self, model: Vec3, normal: Vec3, material: Color32) -> u32 {
        let p = self.view * (WRIST_JOINT + self.articulation * (model - WRIST_JOINT));
        let n = self.view * (self.articulation * normal);
        let light =
            0.53 + 0.40 * n.dot(vec3(-0.41, 0.51, 0.75)).max(0.) + 0.12 * (1. - n.z.abs()).powi(2);
        let shaded = |v: u8| (v as f32 * light).min(255.) as u8;
        self.vertices.push(Vertex {
            screen: project(p, self.center, self.scale),
            depth: p.z,
            color: Color32::from_rgb(
                shaded(material.r()),
                shaded(material.g()),
                shaded(material.b()),
            ),
        });
        (self.vertices.len() - 1) as u32
    }

    fn face(&mut self, a: u32, b: u32, c: u32) {
        let [v, w, u] = [a, b, c].map(|i| self.vertices[i as usize]);
        let ab = w.screen - v.screen;
        let ac = u.screen - v.screen;
        // The screen Y axis points down. Only the front surface is visible.
        if ab.x * ac.y - ab.y * ac.x < 0. {
            self.faces.push((v.depth + w.depth + u.depth, [a, b, c]));
        }
    }

    // Closed elliptical rings along the local Y axis. Each section is (Y, half-width, half-depth).
    fn shell(&mut self, origin: Vec3, basis: Quat, rings: &[(f32, f32, f32)], material: Color32) {
        let first = self.vertices.len() as u32;
        for (i, &(y, w, d)) in rings.iter().enumerate() {
            let (y0, w0, d0) = rings[i.saturating_sub(1)];
            let (y1, w1, d1) = rings[(i + 1).min(rings.len() - 1)];
            for &(s, c) in CIRCLE.iter() {
                let tangent = vec3(-w * s, 0., d * c);
                let along = vec3((w1 - w0) * c, y1 - y0, (d1 - d0) * s);
                let normal = along.cross(tangent).normalize_or_zero();
                self.vertex(
                    origin + basis * vec3(w * c, y, d * s),
                    basis * normal,
                    material,
                );
            }
        }
        let sides = SIDES as u32;
        let last = first + (rings.len() as u32 - 1) * sides;
        let cap = |scene: &mut Self, y, normal| {
            scene.vertex(origin + basis * Vec3::Y * y, basis * normal, material)
        };
        let bottom = cap(self, rings[0].0, -Vec3::Y);
        let top = cap(self, rings.last().unwrap().0, Vec3::Y);
        for j in 0..sides {
            let next = (j + 1) % sides;
            self.face(bottom, first + j, first + next);
            self.face(top, last + next, last + j);
            for i in 0..rings.len() as u32 - 1 {
                let a = first + i * sides + j;
                let b = first + i * sides + next;
                self.face(a, a + sides, b + sides);
                self.face(a, b + sides, b);
            }
        }
    }

    fn pad(&mut self, origin: Vec3, basis: Quat, size: Vec3, material: Color32) {
        let profile = [
            (-1., 0.15),
            (-0.84, 0.68),
            (-0.52, 0.94),
            (0.50, 1.),
            (0.84, 0.74),
            (1., 0.18),
        ];
        self.shell(
            origin,
            basis,
            &profile.map(|(y, r)| (y * size.y, r * size.x, r * size.z)),
            material,
        );
    }

    fn finger(&mut self, index: usize, angles: glam::Vec2, pinch: f32, led: Color32) {
        let (x, y, length, radius) = [
            (-30., -6., 48., 8.2),
            (-25., 25., 66., 7.8),
            (-8., 29., 73., 8.1),
            (9., 27., 68., 7.5),
            (24., 20., 55., 6.4),
        ][index];
        let lateral = Quat::from_rotation_z(-(SPREAD[index] as f32).to_radians() - angles.y);
        let links: &[(f32, f32)] = if index == 0 {
            &[(0.59, 0.20), (0.41, 1.)]
        } else {
            &[(0.48, 0.13), (0.31, 0.87), (0.21, 1.)]
        };
        let mut joints = [vec3(x, y, 0.); 4];
        let mut axes = [lateral; 3];
        let mut lengths = [0.; 3];
        for (j, &(fraction, curl)) in links.iter().enumerate() {
            axes[j] = lateral * Quat::from_rotation_x(-angles.x * curl);
            lengths[j] = length * fraction;
            joints[j + 1] = joints[j] + axes[j] * Vec3::Y * lengths[j];
        }
        if index < 2 && pinch > 0.01 {
            let tip = links.len();
            let target = joints[tip].lerp(PINCH_CONTACT, pinch);
            joints[1].z -= 5. * pinch;
            reach_fingertip(&mut joints[..=tip], &lengths[..tip], target);
        }
        for j in 0..links.len() {
            let joint = joints[j];
            let end = joints[j + 1];
            let original = axes[j];
            let direction = (end - joint).normalize_or_zero();
            let axis = Quat::from_rotation_arc(original * Vec3::Y, direction) * original;
            let segment = lengths[j];
            let r = radius * (1. - 0.11 * j as f32);
            let hinge = if j == 1 { 1.16 } else { 0.98 };
            self.pad(joint, axis, vec3(r * hinge, r * 0.86, r * 0.92), JOINT);
            self.pad(
                (joint + end) * 0.5,
                axis,
                vec3(r, segment * 0.54, r * 0.82),
                FABRIC,
            );
            if j + 1 == links.len() {
                let socket = joint + axis * vec3(0., segment * 0.59, r * 0.76);
                self.pad(socket, axis, vec3(r * 0.56, segment * 0.31, 1.65), RUBBER);
                self.pad(
                    socket + axis * vec3(0., 0.9, 1.45),
                    axis,
                    vec3(2., 2.4, 0.8),
                    led,
                );
            }
        }
    }

    fn finish(mut self) -> Mesh {
        self.faces.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut mesh = Mesh::default();
        mesh.reserve_vertices(self.vertices.len());
        mesh.reserve_triangles(self.faces.len());
        for v in self.vertices {
            mesh.colored_vertex(v.screen, v.color);
        }
        for (_, [a, b, c]) in self.faces {
            mesh.add_triangle(a, b, c);
        }
        mesh
    }
}

fn project(point: Vec3, origin: Pos2, scale: f32) -> Pos2 {
    origin + vec2(point.x, -point.y) * (scale * 440. / (440. - point.z))
}

pub(super) fn draw(app: &AirGlove, ui: &mut Ui, height: f32) {
    let (bounds, response) = ui.allocate_exact_size(
        vec2(ui.available_width().max(1.), height),
        Sense::click_and_drag(),
    );
    if !ui.is_rect_visible(bounds) {
        return;
    }
    let id = response.id.with("camera");
    let mut orbit: Vec2 = ui.data(|d| d.get_temp(id)).unwrap_or_default();
    if response.dragged() {
        orbit += response.drag_delta() * 0.012;
        orbit.y = orbit.y.clamp(-1.2, 1.2);
    }
    if response.double_clicked() {
        orbit = Vec2::ZERO;
    }
    ui.data_mut(|d| d.insert_temp(id, orbit));
    response
        .on_hover_text("Потяните мышью, чтобы сменить ракурс. Двойной щелчок вернёт исходный вид.");
    let painter = ui.painter_at(bounds.shrink(1.));
    painter.rect_filled(bounds, 8, BACK);
    let (pitch, azimuth) = if app.hand_side_view {
        (-1.48, -1.34)
    } else {
        (-0.94, -0.34)
    };
    let camera = Quat::from_rotation_x(orbit.y + pitch) * Quat::from_rotation_z(orbit.x + azimuth);
    let scale = (bounds.width() / 246.).min(bounds.height() / 256.);
    let center = bounds.center() + vec2(0., -6.) * scale;
    let grid = |x, y| project(camera * vec3(x, y, -20.), center, scale);
    for line in -4..=4 {
        let at = line as f32 * 25.;
        let color = if line == 0 {
            Color32::from_rgb(43, 62, 77)
        } else {
            Color32::from_rgb(29, 42, 56)
        };
        painter.line_segment([grid(-100., at), grid(100., at)], (1., color));
        painter.line_segment([grid(at, -100.), grid(at, 100.)], (1., color));
    }
    let mut scene = Scene {
        view: camera * app.hand.rotation,
        articulation: app.hand.palm_rotation,
        center,
        scale,
        vertices: Vec::with_capacity(4000),
        faces: Vec::with_capacity(4000),
    };
    let id = Quat::IDENTITY;
    let mask = app.live_mask();
    scene.shell(
        Vec3::ZERO,
        id,
        &[
            (-54., 21., 9.),
            (-47., 25., 12.),
            (-27., 31., 14.),
            (-4., 36., 14.),
            (14., 36., 11.),
            (24., 32., 8.),
            (30., 17., 5.),
        ],
        FABRIC,
    );
    scene.pad(vec3(-6., -8., -12.), id, vec3(17., 25., 3.2), JOINT);
    for (i, angles) in app.hand.fingers.iter().enumerate() {
        let led = if i < 2 && app.hand.pinch >= 0.94 {
            Color32::from_rgb(255, 207, 113)
        } else if app
            .finger_wizard
            .as_ref()
            .is_some_and(|wizard| wizard.finger == i)
        {
            WARNING
        } else {
            channel_color(mask, i + 1)
        };
        scene.finger(i, *angles, app.hand.pinch, led);
    }
    scene.articulation = Quat::IDENTITY;
    scene.pad(WRIST_JOINT, id, vec3(22., 14., 10.), JOINT);
    scene.shell(
        Vec3::ZERO,
        id,
        &[
            (-66., 22., 10.),
            (-63., 25., 12.),
            (-48., 25., 13.),
            (-44., 23., 11.),
        ],
        RUBBER,
    );
    scene.shell(
        Vec3::ZERO,
        id,
        &[(-61., 25., 12.), (-59., 25.6, 12.6), (-57.5, 25., 12.)],
        JOINT,
    );
    // The reference IMU sits on the wrist strap.
    scene.pad(vec3(0., -56., 12.5), id, vec3(12., 9., 3.1), RUBBER);
    scene.pad(
        vec3(0., -56., 15.9),
        id,
        vec3(3.2, 3.5, 1.1),
        channel_color(mask, 0),
    );
    painter.add(Shape::mesh(scene.finish()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_fingertips_reach_the_same_contact_with_fixed_bone_lengths() {
        for (root, length, fractions) in [
            (vec3(-30., -6., 0.), 48., &[0.59, 0.41][..]),
            (vec3(-25., 25., 0.), 66., &[0.48, 0.31, 0.21][..]),
        ] {
            let lengths: Vec<_> = fractions.iter().map(|fraction| length * fraction).collect();
            let mut joints = vec![root];
            for segment in &lengths {
                joints.push(joints.last().unwrap() + Vec3::Y * *segment);
            }
            joints[1].z -= 5.;
            reach_fingertip(&mut joints, &lengths, PINCH_CONTACT);
            assert!(joints.last().unwrap().distance(PINCH_CONTACT) < 0.5);
            assert_eq!(joints[0], root);
            for (pair, segment) in joints.windows(2).zip(lengths) {
                assert!((pair[0].distance(pair[1]) - segment).abs() < 0.001);
            }
        }
    }
}
