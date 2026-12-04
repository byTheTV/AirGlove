use glam::{DMat3, DQuat, DVec3 as V};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct SensorMount([f64; 4]);

impl SensorMount {
    pub fn from_gravity(wrist: [V; 2], finger: [V; 2]) -> Option<Self> {
        let basis = |[level, raised]: [V; 2]| {
            let up = level.try_normalize()?;
            let side = up.cross(raised.try_normalize()?);
            if side.length_squared() < 0.13 {
                return None;
            }
            let east = side.normalize();
            Some(DMat3::from_cols(east.cross(up), east, up))
        };
        let rotation = DQuat::from_mat3(&(basis(wrist)? * basis(finger)?.transpose())).normalize();
        Some(Self(rotation.to_array()))
    }

    pub fn valid(self) -> bool {
        (self.rotation().length_squared() - 1.).abs() < 0.001
    }

    pub fn rotation(self) -> DQuat {
        DQuat::from_array(self.0)
    }
}

pub fn fit_gravity(axes: [Option<(V, V)>; 5], wrist_up: V) -> Option<DQuat> {
    let pairs: Vec<_> = axes.into_iter().flatten().collect();
    if pairs.len() < 3 {
        return None;
    }
    let mut up = wrist_up;
    // At a finger hinge, gravity's component along the axis is unchanged by curl.
    for _ in 0..32 {
        let gradient = pairs
            .iter()
            .fold((up - wrist_up) * 0.08, |sum, &(axis, gravity)| {
                let error = axis.dot(up - gravity);
                sum + axis * error.clamp(-0.26, 0.26)
            });
        up = (up - (gradient - up * up.dot(gradient)) * 0.24).normalize();
    }
    Some(DQuat::from_rotation_arc(up, wrist_up))
}

pub fn gravity_bend(axis: V, straight_up: V, finger_up: V) -> Option<(f64, f64)> {
    let rest = straight_up - axis * straight_up.dot(axis);
    let current = finger_up - axis * finger_up.dot(axis);
    let trust = ((rest.length().min(current.length()) - 0.22) / 0.36).clamp(0., 1.);
    (trust > 0.).then(|| {
        (
            axis.dot(current.cross(rest)).atan2(current.dot(rest)),
            trust,
        )
    })
}

// For a hinge rotation Q, Q * axis == axis. Any change in that axis
// shared by several fingers is evidence of motion of the palm itself.
pub fn fit(hinges: [Option<(V, V)>; 5], previous: DQuat) -> Option<DQuat> {
    let pairs: Vec<_> = hinges.into_iter().flatten().collect();
    if pairs.len() < 3 {
        return None;
    }
    let cost = |rotation: DQuat| -> f64 {
        pairs
            .iter()
            .map(|&(rest, current)| (rotation * rest).distance_squared(current).min(0.35))
            .sum()
    };
    let mut best = previous;
    let mut best_cost = cost(previous);
    let mut observable = false;
    for (i, &(a, b)) in pairs.iter().enumerate() {
        for &(c, d) in &pairs[..i] {
            let normal = a.cross(c);
            let measured_normal = b.cross(d);
            if normal
                .length_squared()
                .min(measured_normal.length_squared())
                < 0.20
                || (a.dot(c) - b.dot(d)).abs() > 0.22
            {
                continue;
            }
            observable = true;
            let build = |axis: V, normal: V| DMat3::from_cols(axis, normal.cross(axis), normal);
            let rest = build(a, normal.normalize());
            let current = build(b, measured_normal.normalize());
            let orientation = DQuat::from_mat3(&(current * rest.transpose())).normalize();
            let error = cost(orientation);
            if error < best_cost {
                best = orientation;
                best_cost = error;
            }
        }
    }
    if !observable {
        return None;
    }
    // Refine from all axes and downweight fingers moving out of the learned plane.
    for _ in 0..5 {
        let mut correction = V::ZERO;
        let mut total = 0.;
        for &(rest, current) in &pairs {
            let predicted = best * rest;
            let residual = predicted.distance(current);
            let weight = 1. / (1. + (residual / 0.25).powi(2));
            correction += predicted.cross(current) * weight;
            total += weight;
        }
        best = (DQuat::from_scaled_axis(correction * (1.2 / total)) * best).normalize();
    }
    let agreeing = pairs
        .iter()
        .filter(|&&(axis, target)| (best * axis).dot(target) > 0.955)
        .count();
    (agreeing >= 3 && best.w.abs() > 0.47).then_some(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_sensor_axes_keep_a_small_curl_when_pointing_down() {
        let wrist_rest = V::Z;
        let wrist_down = V::new(0.1, 0.95, 0.2).normalize();
        let mount = DQuat::from_rotation_z(1.22) * DQuat::from_rotation_y(0.7);
        let finger_gravity = [wrist_rest, wrist_down].map(|up| mount.conjugate() * up);
        let estimate = SensorMount::from_gravity([wrist_rest, wrist_down], finger_gravity).unwrap();
        assert!(estimate.rotation().angle_between(mount) < 1e-7);
        let palm_down = (DQuat::from_rotation_x(0.61) * wrist_down).normalize();
        let directions = [V::Y, V::X, V::X, V::Z, V::new(0.9, 0.3, 0.1).normalize()];
        let angles = [0., 0.19, 0., 0.1, 0.];
        let measured = std::array::from_fn(|i| {
            let axis = directions[i];
            let up = DQuat::from_axis_angle(axis, -angles[i]) * palm_down;
            Some((axis, up))
        });
        let bend = fit_gravity(measured, wrist_down).unwrap();
        let predicted = bend.conjugate() * wrist_down;
        assert!(predicted.angle_between(palm_down) < 0.10);
        let (axis, up) = measured[1].unwrap();
        assert!((gravity_bend(axis, predicted, up).unwrap().0 - angles[1]).abs() < 0.10);
    }

    #[test]
    fn palm_pitch_is_independent_of_fist_and_one_bad_axis() {
        let palm = DQuat::from_rotation_x(-1.28) * DQuat::from_rotation_y(0.22);
        let axes = [V::Y, V::X, V::X, V::new(0.9, 0.2, 0.1).normalize(), V::Z];
        let mut pairs = axes.map(|axis| Some((axis, palm * axis)));
        pairs[3].as_mut().unwrap().1 = -pairs[3].unwrap().1;
        let estimate = fit(pairs, DQuat::IDENTITY).unwrap();
        assert!(palm.angle_between(estimate) < 0.10);
        assert!(fit([Some((V::X, palm * V::X)); 5], DQuat::IDENTITY).is_none());
    }
}
