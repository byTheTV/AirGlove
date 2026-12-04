use glam::{DQuat, DVec3};
use serde::{Deserialize, Serialize};

const MIN_SWEEP: f64 = 7_f64.to_radians();
const HOLD_MS: u32 = 650;
const HOLD_TOLERANCE: f64 = 2.5_f64.to_radians();

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct FingerFlex {
    // Axis expressed in the wrist sensor's neutral coordinate system.
    axis: [f64; 3],
    range: f64,
    #[serde(default)]
    aligned: bool,
}

impl FingerFlex {
    pub fn from_poses(straight: DQuat, bent: DQuat) -> Option<Self> {
        let (axis, range) = shortest(bent * straight.conjugate()).to_axis_angle();
        (range >= MIN_SWEEP).then_some(Self {
            axis: axis.to_array(),
            range,
            aligned: false,
        })
    }

    pub fn valid(self) -> bool {
        (DVec3::from_array(self.axis).length_squared() - 1.).abs() < 0.001
            && (MIN_SWEEP..=std::f64::consts::PI).contains(&self.range)
    }

    pub fn axis(self) -> DVec3 {
        DVec3::from_array(self.axis)
    }

    pub fn aligned(self) -> bool {
        self.aligned
    }

    pub fn with_aligned_axis(self) -> Self {
        Self {
            aligned: true,
            ..self
        }
    }

    pub fn reorient(self, rotation: DQuat) -> Self {
        Self {
            axis: (rotation * self.axis()).normalize().to_array(),
            ..self.with_aligned_axis()
        }
    }

    pub fn measure(self, delta: DQuat) -> (f64, DQuat) {
        let delta = shortest(delta);
        let axis = DVec3::from_array(self.axis);
        let component = DVec3::new(delta.x, delta.y, delta.z).dot(axis);
        let angle = 2. * component.atan2(delta.w);
        let noise = 1_f64.to_radians();
        let fraction = angle.signum() * (angle.abs() - noise).max(0.) / (self.range - noise);
        (
            fraction.clamp(-0.3, 1.12),
            delta * DQuat::from_axis_angle(axis, -angle),
        )
    }
}

fn shortest(rotation: DQuat) -> DQuat {
    let rotation = rotation.normalize();
    if rotation.w < 0. { -rotation } else { rotation }
}

#[derive(Clone, Copy)]
struct Hold {
    start: u32,
    count: u32,
    first: DQuat,
    average: DQuat,
}

pub struct FingerWizard {
    pub finger: usize,
    pub all: bool,
    straight: Option<DQuat>,
    hold: Option<Hold>,
    pub percent: f32,
    pub sweep: f64,
}

impl FingerWizard {
    pub fn new(finger: usize, all: bool) -> Self {
        Self {
            finger,
            all,
            straight: None,
            hold: None,
            percent: 0.,
            sweep: 0.,
        }
    }

    pub fn bending(&self) -> bool {
        self.straight.is_some()
    }

    pub fn feed(&mut self, stamp: u32, rotation: Option<DQuat>) -> Option<(FingerFlex, DQuat)> {
        self.percent = 0.;
        let Some(rotation) = rotation else {
            self.hold = None;
            return None;
        };
        if let Some(straight) = self.straight {
            self.sweep = shortest(rotation * straight.conjugate()).to_axis_angle().1;
            if self.sweep < MIN_SWEEP {
                self.hold = None;
                return None;
            }
        }
        if self.hold.is_none_or(|hold| {
            hold.first.angle_between(rotation) > HOLD_TOLERANCE
                || hold.average.angle_between(rotation) > HOLD_TOLERANCE
        }) {
            self.hold = Some(Hold {
                start: stamp,
                count: 0,
                first: rotation,
                average: rotation,
            });
        }
        let hold = self.hold.as_mut().unwrap();
        hold.count += 1;
        hold.average = hold.average.slerp(rotation, 1. / f64::from(hold.count));
        let elapsed = stamp.wrapping_sub(hold.start);
        self.percent = (elapsed as f32 / HOLD_MS as f32).min(1.);
        if elapsed < HOLD_MS || hold.count < 4 {
            return None;
        }
        let stable = self.hold.take().unwrap().average;
        self.percent = 0.;
        if let Some(straight) = self.straight {
            Some((FingerFlex::from_poses(straight, stable)?, straight))
        } else {
            self.straight = Some(stable);
            None
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct PinchPose {
    open: [[f64; 4]; 2],
    closed: [[f64; 4]; 2],
}

fn pose_distance(a: [DQuat; 2], b: [DQuat; 2]) -> f64 {
    a[0].angle_between(b[0]).hypot(a[1].angle_between(b[1]))
}

impl PinchPose {
    const CLOSED_RADIUS: f64 = 0.64;

    pub fn valid(self) -> bool {
        self.open
            .into_iter()
            .chain(self.closed)
            .all(|values| (DQuat::from_array(values).length_squared() - 1.).abs() < 0.001)
            && self.travel() >= MIN_SWEEP
    }

    fn travel(self) -> f64 {
        pose_distance(
            self.open.map(DQuat::from_array),
            self.closed.map(DQuat::from_array),
        )
    }

    pub fn position(self, fingers: [DQuat; 2]) -> Option<bool> {
        let closure = self.closure(fingers);
        if closure >= 0.98 {
            Some(true)
        } else if closure <= 0.30 {
            Some(false)
        } else {
            None
        }
    }

    pub fn closure(self, fingers: [DQuat; 2]) -> f64 {
        let travel = self.travel();
        let open = pose_distance(fingers, self.open.map(DQuat::from_array)) / travel;
        let closed = pose_distance(fingers, self.closed.map(DQuat::from_array)) / travel;
        let proximity = (0.95 - closed) / (0.95 - Self::CLOSED_RADIUS);
        proximity.min((open - closed) / 0.22).clamp(0., 1.)
    }
}

#[derive(Default)]
pub struct PinchWizard {
    open: Option<[DQuat; 2]>,
    hold: Option<(u32, [DQuat; 2], [DQuat; 2], u32)>,
    capture_closed: bool,
}

impl PinchWizard {
    pub fn closing(&self) -> bool {
        self.open.is_some()
    }

    pub fn capturing_closed(&self) -> bool {
        self.capture_closed
    }

    pub fn capture_closed(&mut self) {
        self.capture_closed = self.open.is_some();
    }

    pub fn feed(&mut self, millis: u32, pose: Option<[DQuat; 2]>) -> Option<PinchPose> {
        if self.open.is_some() && !self.capture_closed {
            return None;
        }
        let Some(pose) = pose.filter(|pose| {
            self.open
                .is_none_or(|open| pose_distance(open, *pose) >= MIN_SWEEP)
        }) else {
            self.hold = None;
            return None;
        };
        if self
            .hold
            .is_none_or(|(_, first, _, _)| pose_distance(first, pose) > HOLD_TOLERANCE)
        {
            self.hold = Some((millis, pose, pose, 0));
        }
        let (start, _, average, count) = self.hold.as_mut().unwrap();
        *count += 1;
        for (finger, sample) in average.iter_mut().zip(pose) {
            *finger = finger.slerp(sample, 1. / f64::from(*count));
        }
        if millis.wrapping_sub(*start) < HOLD_MS || *count < 4 {
            return None;
        }
        let (_, _, average, _) = self.hold.take().unwrap();
        if let Some(open) = self.open {
            let result = PinchPose {
                open: open.map(|q| q.to_array()),
                closed: average.map(|q| q.to_array()),
            };
            result.valid().then_some(result)
        } else {
            self.open = Some(average);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_wizard_learns_sideways_thumb_motion() {
        let mut wizard = PinchWizard::default();
        let open = [DQuat::IDENTITY; 2];
        let closed = [DQuat::from_rotation_z(0.35), DQuat::from_rotation_y(0.16)];
        for ms in (0..=700).step_by(25) {
            assert!(wizard.feed(ms, Some(open)).is_none());
        }
        assert!(wizard.closing());
        for ms in (725..1500).step_by(25) {
            assert!(wizard.feed(ms, Some(open)).is_none());
        }
        assert!(wizard.feed(1500, Some(closed)).is_none());
        wizard.capture_closed();
        let pose = (1500..=2300)
            .step_by(25)
            .find_map(|ms| wizard.feed(ms, Some(closed)))
            .unwrap();
        let restored: PinchPose =
            serde_json::from_str(&serde_json::to_string(&pose).unwrap()).unwrap();
        assert!(restored.valid());
        assert_eq!(restored.position(open), Some(false));
        assert_eq!(restored.position(closed), Some(true));
        assert_eq!(restored.closure(open), 0.);
        assert_eq!(restored.closure(closed), 1.);
        assert_eq!(
            restored.position([DQuat::from_rotation_x(0.35); 2]),
            Some(false)
        );
    }

    #[test]
    fn small_reversed_flex_is_full_curl_and_orthogonal_motion_is_not() {
        let bent = DQuat::from_rotation_x(-12_f64.to_radians());
        let flex = FingerFlex::from_poses(DQuat::IDENTITY, bent).unwrap();
        assert!(flex.valid());
        assert!((flex.measure(bent).0 - 1.).abs() < 1e-8);
        assert!(flex.measure(bent.conjugate()).0 < 0.);
        assert!(flex.measure(DQuat::from_rotation_z(0.7)).0.abs() < 1e-8);
    }

    #[test]
    fn wizard_waits_for_stable_neutral_and_a_real_bend() {
        let mut wizard = FingerWizard::new(1, false);
        let neutral = DQuat::from_rotation_y(0.4);
        for ms in (0..=700).step_by(25) {
            assert!(wizard.feed(ms, Some(neutral)).is_none());
        }
        assert!(wizard.bending());
        for ms in (725..1500).step_by(25) {
            assert!(wizard.feed(ms, Some(neutral)).is_none());
        }
        let bend = DQuat::from_rotation_y(-0.25) * neutral;
        let captured = (1500..=2300)
            .step_by(25)
            .find_map(|ms| wizard.feed(ms, Some(bend)));
        let (flex, zero) = captured.unwrap();
        assert!((flex.measure(bend * zero.conjugate()).0 - 1.).abs() < 1e-8);
    }
}
